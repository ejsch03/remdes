#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod base;
use base::*;

mod generated;
use generated::*;

use anyhow::*;
use clap::Parser;
use common::cursor::{Place, Shape};
use common::input::{Button, Press, usage_of_sdl_scancode};
use common::proto::Command;
use common::*;
use sdl2::{event::*, keyboard::*, mouse::MouseButton, video::*};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::{JoinHandle, spawn},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
pub enum UserEvent {
    /// A new picture from this session is waiting in its [`Latest`] slot.
    Frame(u32),
    /// This session's stream ended.
    Ended(u32),
    /// This session's sharer wants a one-time code (see [`Shared::code_wanted`]).
    Code(u32),
    /// This session's sharer lets the viewer control it now, or stops (see
    /// [`Shared::may_control`]).
    Control(u32),
    /// This session's sharer's pointer moved, or changed shape (see [`Shared::pointer`]).
    Pointer(u32),
    /// This session's sharer says how hard the game controllers should rumble (see
    /// [`Shared::take_rumble`]).
    Rumble(u32),
    /// The system's theme changed (see [`follow_theme`]).
    Theme(Theme),
}

/// The pointer, and the button that opens the options, show for this long after the pointer
/// moved over the pictures...
const LINGER: Duration = Duration::from_secs(2);

/// ...and at first for this long.
const FIRST_LINGER: Duration = Duration::from_secs(4);

/// The keys that hand the mouse and keyboard to a sharer that lets the viewer control it,
/// and take them back.
const CONTROL_KEYS: &str = "Ctrl+Alt+Shift+Z";

/// Whether a key pressed is [`CONTROL_KEYS`].
fn is_control_key(key: Keycode, keymod: Mod) -> bool {
    let held = |a, b| keymod.intersects(a | b);
    key == Keycode::Z
        && held(Mod::LCTRLMOD, Mod::RCTRLMOD)
        && held(Mod::LALTMOD, Mod::RALTMOD)
        && held(Mod::LSHIFTMOD, Mod::RSHIFTMOD)
}

/// The button a mouse button is to the sharer.
const fn button(button: MouseButton) -> Option<Button> {
    Some(match button {
        MouseButton::Left => Button::Left,
        MouseButton::Middle => Button::Middle,
        MouseButton::Right => Button::Right,
        MouseButton::X1 => Button::Back,
        MouseButton::X2 => Button::Forward,
        MouseButton::Unknown => return None,
    })
}

/// What the window shows.
enum Screen {
    /// The connect form.
    Form,
    /// A stream: a "connecting" notice until its first picture, then the pictures.
    Watching(Box<Session>),
}

/// One connection to a sharer.
struct Session {
    id: u32,
    sharer: String,
    stream: Stream,
    latest: Latest,
    shared: Arc<Shared>,
    /// Plays the audio for as long as it lives.
    speaker: Option<Speaker>,
    /// Whether a picture arrived yet.
    pictures: bool,
    /// The sharer to save once a picture arrives (it was entered in the form).
    keep: Option<Keep>,
    /// When the frame of the picture that's about to be shown started to arrive.
    arrived: Option<Instant>,
}

/// A sharer to save, with its password if that's to be saved, in place of the one at
/// `replacing` if that's being changed.
struct Keep {
    server: Server,
    password: Option<String>,
    replacing: Option<String>,
}

/// What's over the pictures.
#[derive(Default)]
struct Overlay {
    /// The options are open.
    open: bool,
    /// A mouse button is held.
    held: bool,
    /// Until when the pointer and the button that opens the options show.
    until: Option<Instant>,
    /// Whether it was there when the window was last drawn.
    drawn: bool,
    /// A menu of it is open.
    pinned: bool,
    /// What the frame rate and latency in the corner said when they were last laid out
    /// without the rest of it, and how see-through it was to become.
    corner: Option<(String, u8)>,
}

impl Overlay {
    /// Shows it for a while.
    fn show(&mut self, linger: Duration) {
        self.until = Some(Instant::now() + linger);
    }

    fn is_visible(&self) -> bool {
        self.open
            || self.held
            || self.pinned
            || self.until.is_some_and(|until| until > Instant::now())
    }

    /// When it goes away, or comes, if nothing happens.
    fn due(&self) -> Option<Instant> {
        match (self.is_visible(), self.drawn) {
            (true, true) => self
                .until
                .filter(|_| !self.open && !self.held && !self.pinned),
            (false, false) => None,
            _ => Some(Instant::now()),
        }
    }
}

struct App {
    cfg: Config,
    sdl: sdl2::Sdl,
    /// When pictures reach the screen, if the system tells. Before `view`: it uses the
    /// window's connection to the display, which goes with the window.
    presentation: Option<Presentation>,
    view: View,
    ev: sdl2::EventSubsystem,
    gl: Arc<glow::Context>,
    video: Video,
    gui: Gui,
    form: Form,
    overlay: Overlay,
    /// What's remembered for next time.
    settings: Settings,
    screen: Screen,
    sessions: u32,
    /// The mouse and keyboard are the sharer's (see [`CONTROL_KEYS`]).
    capture: bool,
    /// The one-time code being typed.
    code: String,
    /// What the menu of a viewer in the list is doing.
    menu: Option<MemberMenu>,
    /// The sharer let this viewer control it, as far as the window knew last.
    had_control: bool,
    /// The sharer's pointer, as the window has it.
    pointer: Pointer,
    /// The game controllers held here, if SDL can read them.
    pads: Option<Pads>,
    /// What they hold may have changed since the sharer was told.
    pads_changed: bool,
    /// The window is the one the keyboard goes to (controllers are only for it then).
    focused: bool,
}

/// The sharer's pointer, where the sharer sends it apart from the pictures: drawn over them,
/// or the viewer's own pointer in its shape (see `Settings::local_cursor`).
#[derive(Default)]
struct Pointer {
    /// The shape whose texture is drawn (by its number).
    texture: Option<u32>,
    /// The system pointer in its shape: for which shape, at which size.
    system: Option<(u32, u32, sdl2::mouse::Cursor)>,
    /// That's the one showing.
    custom: bool,
    /// The mouse's motion goes to the sharer (SDL's relative mode), for a game that hid the
    /// pointer (see `Settings::game_mode`).
    relative: bool,
}

/// What an event calls for.
enum Next {
    Nothing,
    Draw,
    Quit,
}

impl App {
    /// Remembers what was entered in the form for next time. Not what the command line
    /// said: that's for this time only.
    fn remember(&mut self) {
        self.settings.address = self.form.address.trim().to_owned();
        if self.cfg.audio() {
            self.settings.audio = self.form.audio;
        }
        self.settings.save();
    }

    /// Opens the speaker, if it can be.
    fn speaker(&self) -> Option<Speaker> {
        Speaker::open(&self.sdl)
            .inspect_err(|e| eprintln!("No audio: {e:#}"))
            .ok()
    }

    /// Connects to the sharer in the form, and saves it once that works.
    fn connect_form(&mut self) {
        let server = self.form.server();
        let password = self.form.password.clone();
        let keep = Keep {
            password: server.saved_password.then(|| password.clone()),
            replacing: self.form.editing.clone(),
            server: server.clone(),
        };
        self.remember();
        self.connect(&server, &password, Some(keep));
    }

    /// Connects to a saved sharer: right away if its password is saved, else once it's
    /// entered in the form.
    fn open(&mut self, i: usize) {
        let Some(server) = self.settings.servers.get(i).cloned() else {
            return;
        };
        let password = server
            .saved_password
            .then(|| saved_password(&server.address));
        self.form.edit(&server, password.clone().flatten());
        match password {
            Some(Some(password)) => {
                self.remember();
                self.connect(&server, &password, None);
            }
            Some(None) => {
                self.form.status =
                    Some("The keyring has no password for it (any more): enter it".into());
            }
            None => self.form.status = Some("Enter its password".into()),
        }
        self.gui.change();
    }

    /// Saves a sharer (and its password, in the keyring, if that's to be saved).
    fn keep_server(&mut self, keep: Keep) {
        let Keep {
            mut server,
            password,
            replacing,
        } = keep;
        if let Some(old) = replacing.as_deref().filter(|old| !server.is_at(old)) {
            forget_password(old);
            forget_login(old);
        }
        match (server.saved_password, password) {
            (true, Some(password)) => {
                if let Err(e) = save_password(&server.address, &password) {
                    server.saved_password = false;
                    self.form.status = Some(format!("The password isn't saved: {e}"));
                }
            }
            (true, None) => {}
            (false, _) => forget_password(&server.address),
        }
        if self.form.editing.as_deref() == replacing.as_deref() {
            self.form.editing = Some(server.address.clone());
        }
        self.settings.keep_server(server, replacing.as_deref());
        self.settings.save();
        self.gui.change();
    }

    /// Forgets a saved sharer, its password, and its login.
    fn forget(&mut self, i: usize) {
        if i >= self.settings.servers.len() {
            return;
        }
        let server = self.settings.servers.remove(i);
        forget_password(&server.address);
        forget_login(&server.address);
        if self
            .form
            .editing
            .as_deref()
            .is_some_and(|at| server.is_at(at))
        {
            self.form.editing = None;
        }
        self.settings.save();
        self.gui.change();
    }

    /// Connects to `server` (its address, as admin or with the password for guests, as it
    /// says) with `password`; saves `keep` once that works.
    fn connect(&mut self, server: &Server, password: &str, keep: Option<Keep>) {
        let address = server.address.trim().to_owned();
        let speaker = self.form.audio.then(|| self.speaker()).flatten();
        let wanted = Wanted {
            quality: self.settings.wishes(),
            sound: speaker.as_ref().map(|speaker| speaker.buffer.clone()),
        };
        self.sessions += 1;
        let (latest, shared) = (Latest::default(), Arc::new(Shared::new(wanted)));
        let stream = Stream::start(
            (self.cfg).connecting_to(&address, password, server.watch, server.admin),
            self.sessions,
            latest.clone(),
            shared.clone(),
            self.ev.event_sender(),
        );
        self.video.forget();
        // Each sharer numbers its pointer's shapes its own way.
        self.pointer = Pointer::default();
        self.gui.forget_cursor();
        let _ = self.view.window.set_title(&format!("remdes - {address}"));
        self.overlay = Overlay::default();
        (self.menu, self.had_control) = (None, false);
        self.gui.change();
        self.screen = Screen::Watching(Box::new(Session {
            id: self.sessions,
            sharer: address,
            stream,
            latest,
            shared,
            speaker,
            pictures: false,
            keep,
            arrived: None,
        }));
    }

    /// Back to the form, saying why if the stream failed.
    fn show_form(&mut self, why: Option<String>) {
        self.set_capture(false);
        self.code.clear();
        if let Some(pads) = &mut self.pads {
            pads.rumble(&Default::default());
        }
        if let Screen::Watching(session) = std::mem::replace(&mut self.screen, Screen::Form) {
            session.stream.cancel();
        }
        // The form hides the picture: let go of it, and of the decoder's GPU.
        self.video.forget();
        if let Some(why) = &why {
            eprintln!("Error: {why}");
        }
        self.form.back(why);
        self.gui.change();
        self.view.set_full_screen(false);
        let _ = self.view.window.set_title("remdes");
    }

    fn session(&mut self, id: u32) -> Option<&mut Session> {
        match &mut self.screen {
            Screen::Watching(session) if session.id == id => Some(session),
            _ => None,
        }
    }

    /// Whether pictures are showing (rather than only the window's controls).
    const fn shows_pictures(&self) -> bool {
        matches!(&self.screen, Screen::Watching(session) if session.pictures)
    }

    /// Whether the window's controls are showing.
    fn shows_gui(&self) -> bool {
        !self.shows_pictures() || self.overlay.is_visible()
    }

    fn handle(&mut self, event: Event) -> Result<Next> {
        if let Event::Window {
            win_event: change @ (WindowEvent::FocusGained | WindowEvent::FocusLost),
            ..
        } = event
        {
            self.focused = change == WindowEvent::FocusGained;
            self.pads_changed = true;
        }
        Ok(match event {
            Event::Quit { .. } => Next::Quit,
            Event::User { .. } => match event.as_user_event_type::<UserEvent>() {
                Some(UserEvent::Frame(id)) => self.picture(id),
                Some(UserEvent::Ended(id)) => self.ended(id),
                Some(UserEvent::Code(id) | UserEvent::Control(id)) => self.control_changed(id),
                Some(UserEvent::Pointer(id)) if self.session(id).is_some_and(|s| s.pictures) => {
                    Next::Draw
                }
                Some(UserEvent::Pointer(_)) => Next::Nothing,
                Some(UserEvent::Theme(theme)) => {
                    self.gui.set_theme(theme);
                    // The corner is laid out again only when it says something else.
                    self.overlay.corner = None;
                    Next::Draw
                }
                Some(UserEvent::Rumble(id)) => {
                    let motors = self.session(id).and_then(|s| s.shared.take_rumble());
                    if let (Some(motors), Some(pads)) = (motors, &mut self.pads) {
                        pads.rumble(&motors);
                    }
                    Next::Nothing
                }
                None => Next::Nothing,
            },
            event
                if let Some(pads) = &mut self.pads
                    && let Some(happened) = pads.event(&event) =>
            {
                self.pads_changed = true;
                if happened == PadEvent::Plugged {
                    self.gui.change();
                    Next::Draw
                } else {
                    Next::Nothing
                }
            }
            event if self.capture && self.forward(&event) => Next::Nothing,
            // Only the keys give control back: elsewhere, nothing stays pressed meanwhile, and
            // back in the window, the sharer has the mouse and keyboard again.
            Event::Window {
                win_event: WindowEvent::FocusLost,
                ..
            } if self.capture => {
                self.release_held();
                Next::Nothing
            }
            Event::Window {
                win_event: WindowEvent::FocusGained,
                ..
            } if self.capture => {
                self.view.window.set_keyboard_grab(true);
                self.view.window.set_mouse_grab(true);
                self.point_at_mouse();
                Next::Nothing
            }
            Event::Window {
                win_event: WindowEvent::SizeChanged(..) | WindowEvent::Exposed,
                ..
            } => {
                self.gui.change();
                Next::Draw
            }
            Event::KeyDown {
                keycode: Some(key),
                keymod,
                repeat: false,
                ..
            } if self.key(key, keymod) => Next::Draw,
            event => {
                self.point(&event);
                // With nothing but the button there, keys aren't for it.
                let is_key = matches!(
                    event,
                    Event::KeyDown { .. } | Event::KeyUp { .. } | Event::TextInput { .. }
                );
                let only_button =
                    self.shows_pictures() && !self.overlay.open && !self.gui.has_popup();
                if self.shows_gui() && !(is_key && only_button) {
                    self.gui.event(&event);
                }
                Next::Nothing
            }
        })
    }

    /// Takes the newest picture of a session.
    fn picture(&mut self, id: u32) -> Next {
        let gl = self.gl.clone();
        let Some(session) = self.session(id) else {
            return Next::Nothing;
        };
        let Some((picture, arrived)) = session.latest.lock().unwrap().take() else {
            return Next::Nothing;
        };
        session.arrived = Some(arrived);
        session.shared.shown.fetch_add(1, Ordering::Relaxed);
        let is_first = !std::mem::replace(&mut session.pictures, true);
        let keep = session.keep.take();
        let size = picture.size();
        if let Err(e) = self.video.upload(&gl, picture) {
            self.show_form(Some(format!("can't show the video: {e:#}")));
            return Next::Draw;
        }
        if let Some(keep) = keep {
            self.keep_server(keep);
        }
        if is_first {
            self.gui.set_cursor(egui::CursorIcon::Default);
            self.gui.change();
            self.overlay.show(FIRST_LINGER);
            if self.settings.full_screen {
                self.view.set_full_screen(true);
            } else if self.settings.quality.lines == 0 {
                self.view.fit(size);
            }
        }
        Next::Draw
    }

    /// A session's sharer wants a code, or lets the viewer control it, or stops.
    fn control_changed(&mut self, id: u32) -> Next {
        let Some(session) = self.session(id) else {
            return Next::Nothing;
        };
        let (control, admin) = session.shared.roles();
        // The mouse and keyboard come back when control goes (the admin lent it, or took it
        // back), and stay with an admin taking control back.
        if (self.had_control && !control) || !(control || admin) {
            self.set_capture(false);
        }
        self.had_control = control;
        // The sharer gets to know what the controllers hold, once it lets the viewer control it.
        self.pads_changed = true;
        self.gui.change();
        Next::Draw
    }

    /// Tells the sharer what the game controllers hold, if it lets the viewer control it.
    fn tell_pads(&self) {
        let (Screen::Watching(session), Some(pads)) = (&self.screen, &self.pads) else {
            return;
        };
        if session.shared.may_control() {
            session.shared.pads(pads.held(self.focused));
        }
    }

    /// Where the pointer at `(x, y)` in the window is on the picture, from 0 to 1 across it.
    fn on_picture(&self, x: i32, y: i32) -> Option<(f32, f32)> {
        let ((width, height), _) = self.video.shows()?;
        let (w, h) = self.view.window.drawable_size();
        let [left, top, across, down] = letterbox((w as i32, h as i32), (width, height));
        let ratio = pixel_ratio(&self.view.window);
        let (x, y) = (x as f32 * ratio, y as f32 * ratio);
        let fraction =
            |at: f32, start: i32, length: i32| (at - start as f32) / length.max(1) as f32;
        Some((fraction(x, left, across), fraction(y, top, down)))
    }

    /// Hands the mouse and keyboard to the sharer, or takes them back (letting go of all that
    /// was held there).
    fn set_capture(&mut self, on: bool) {
        let Screen::Watching(session) = &self.screen else {
            self.capture = false;
            return;
        };
        let shared = session.shared.clone();
        let sharer = session.sharer.clone();
        if on == self.capture || (on && !(session.pictures && shared.may_take())) {
            return;
        }
        self.capture = on;
        if on {
            // An admin that lent control takes it back.
            if !shared.may_control() {
                shared.order(Command::TakeBack);
            }
            self.point_at_mouse();
        } else {
            self.set_relative(false);
            self.release_held();
        }
        self.view.window.set_keyboard_grab(on);
        self.view.window.set_mouse_grab(on);
        self.overlay.open = false;
        let title = if on {
            format!(
                "remdes - {sharer} - controlling it ({CONTROL_KEYS} gives the mouse and keyboard back)"
            )
        } else {
            format!("remdes - {sharer}")
        };
        let _ = self.view.window.set_title(&title);
        self.gui.change();
    }

    /// Tells the sharer where the pointer is.
    fn point_at_mouse(&self) {
        let Screen::Watching(session) = &self.screen else {
            return;
        };
        let state = self.ep_mouse();
        if let Some((x, y)) = self.on_picture(state.0, state.1) {
            session.shared.control(|input, _| input.point(x, y));
        }
    }

    /// Lets go of whatever the sharer was told is pressed.
    fn release_held(&self) {
        let Screen::Watching(session) = &self.screen else {
            return;
        };
        let now = Instant::now();
        session.shared.control(|input, held| {
            for press in held.drain() {
                input.press(press, false, now);
            }
        });
    }

    /// Where the pointer is in the window.
    fn ep_mouse(&self) -> (i32, i32) {
        let mut position = (0, 0);
        // SAFETY: SDL is running, on this thread.
        unsafe { sdl2::sys::SDL_GetMouseState(&mut position.0, &mut position.1) };
        position
    }

    /// Hands an event to the sharer, if it's the mouse's or keyboard's; returns whether it
    /// was.
    fn forward(&mut self, event: &Event) -> bool {
        let Screen::Watching(session) = &self.screen else {
            return false;
        };
        let shared = session.shared.clone();
        let now = Instant::now();
        let press = |shared: &Shared, press: Press, down: bool| {
            shared.control(|input, held| {
                let changed = if down {
                    held.insert(press)
                } else {
                    held.remove(&press)
                };
                if changed {
                    input.press(press, down, now);
                }
            });
        };
        match *event {
            Event::KeyDown {
                keycode: Some(key),
                keymod,
                ..
            } if is_control_key(key, keymod) => {
                self.set_capture(false);
            }
            Event::KeyDown {
                scancode, repeat, ..
            } => {
                let usage = scancode.and_then(|code| usage_of_sdl_scancode(code as i32));
                if let Some(usage) = usage.filter(|_| !repeat) {
                    press(&shared, Press::Key(usage), true);
                }
            }
            Event::KeyUp { scancode, .. } => {
                if let Some(usage) = scancode.and_then(|code| usage_of_sdl_scancode(code as i32)) {
                    press(&shared, Press::Key(usage), false);
                }
            }
            Event::MouseMotion { xrel, yrel, .. } if self.pointer.relative => {
                shared.control(|input, _| input.nudge(xrel, yrel));
            }
            Event::MouseMotion { x, y, .. } => {
                if let Some((x, y)) = self.on_picture(x, y) {
                    shared.control(|input, _| input.point(x, y));
                }
            }
            Event::MouseButtonDown {
                mouse_btn, x, y, ..
            }
            | Event::MouseButtonUp {
                mouse_btn, x, y, ..
            } => {
                if !self.pointer.relative
                    && let Some((x, y)) = self.on_picture(x, y)
                {
                    shared.control(|input, _| input.point(x, y));
                }
                let down = matches!(event, Event::MouseButtonDown { .. });
                if let Some(button) = button(mouse_btn) {
                    press(&shared, Press::Button(button), down);
                }
            }
            Event::MouseWheel {
                precise_x,
                precise_y,
                ..
            } => {
                let notches = |turn: f32| (turn * 120.0).round() as i32;
                shared.control(|input, _| input.turn(notches(precise_y), notches(precise_x)));
            }
            // Typed text is the sharer's to make of the keys.
            Event::TextInput { .. } | Event::TextEditing { .. } => {}
            _ => return false,
        }
        true
    }

    /// A session's stream ended.
    fn ended(&mut self, id: u32) -> Next {
        if self.session(id).is_none() {
            return Next::Nothing;
        }
        if let Screen::Watching(session) = std::mem::replace(&mut self.screen, Screen::Form) {
            let why = session.stream.stop().err().map(|e| {
                // It takes the device's ID to put it on the sharer's list.
                let not_admin = e.downcast_ref() == Some(&common::handshake::Refusal::NotAdmin);
                match not_admin {
                    true => format!(
                        "{e:#}. To let this device in as admin, put its ID on the sharer's list (admins.txt): {}",
                        device_key().id()
                    ),
                    false => format!("{e:#}"),
                }
            });
            self.show_form(why);
        }
        Next::Draw
    }

    /// Does what a key is for, if it's for the window itself.
    fn key(&mut self, key: Keycode, keymod: Mod) -> bool {
        let alt = keymod.intersects(Mod::LALTMOD | Mod::RALTMOD);
        if is_control_key(key, keymod) {
            self.set_capture(true);
            return self.capture;
        }
        match key {
            Keycode::Escape if self.shows_pictures() => {
                if self.gui.has_popup() {
                    return false;
                }
                if self.overlay.open {
                    self.overlay.open = false;
                } else if self.view.is_full_screen() {
                    self.set_full_screen(false);
                } else {
                    self.show_form(None);
                }
            }
            Keycode::Escape if matches!(self.screen, Screen::Watching(_)) => self.show_form(None),
            Keycode::F1 if self.shows_pictures() => self.overlay.open = !self.overlay.open,
            Keycode::F11 if self.shows_pictures() => {
                self.set_full_screen(!self.view.is_full_screen());
            }
            Keycode::Return if alt && self.shows_pictures() => {
                self.set_full_screen(!self.view.is_full_screen());
            }
            _ => return false,
        }
        self.gui.change();
        true
    }

    /// Follows the pointer over the pictures.
    fn point(&mut self, event: &Event) {
        if !self.shows_pictures() {
            return;
        }
        match *event {
            // (Windows come and go under a pointer that rests, too.)
            Event::MouseMotion { xrel, yrel, .. } if (xrel, yrel) != (0, 0) => {
                self.overlay.show(LINGER);
            }
            Event::MouseButtonDown {
                mouse_btn, clicks, ..
            } => {
                let is_over_control = self.overlay.is_visible() && self.gui.is_pointed_at();
                self.overlay.held = true;
                self.overlay.show(LINGER);
                if mouse_btn == MouseButton::Left && clicks == 2 && !is_over_control {
                    self.set_full_screen(!self.view.is_full_screen());
                }
            }
            Event::MouseButtonUp { .. } => self.overlay.held = false,
            _ => {}
        }
    }

    /// Goes full screen or back, and remembers it.
    fn set_full_screen(&mut self, on: bool) {
        self.view.set_full_screen(on);
        self.settings.full_screen = on;
        self.settings.save();
    }

    /// Changes the options while watching, and remembers them.
    fn change(&mut self, from: Options, to: Options) {
        let speaker = match (from.audio, to.audio) {
            (false, true) => self.speaker(),
            _ => None,
        };
        let Screen::Watching(session) = &mut self.screen else {
            return;
        };
        if from.audio != to.audio {
            let sound = speaker.as_ref().map(|speaker| speaker.buffer.clone());
            session.shared.want(|wanted| wanted.sound = sound);
            session.speaker = speaker;
            self.settings.audio = to.audio;
            self.form.audio = to.audio;
        }
        self.settings.quality = to.quality;
        self.settings.game_mode = to.game_mode;
        let wishes = self.settings.wishes();
        session.shared.want(|wanted| wanted.quality = wishes);
        if from.full_screen != to.full_screen {
            self.view.set_full_screen(to.full_screen);
            self.settings.full_screen = to.full_screen;
        }
        self.settings.local_cursor = to.local_cursor;
        self.settings.show_stats = to.show_stats;
        self.settings.corner_transparency = to.corner_transparency;
        self.settings.save();
        self.gui.change();
    }
}

/// The frame rate the viewer shows, and the latency, for the corner.
fn corner_text(summary: &Summary) -> String {
    let fps = format!("{:.0} fps", summary.shown_fps);
    match summary.latency {
        Some(latency) => format!("{fps}  ·  {:.0} ms", latency.total_ms()),
        None => fps,
    }
}

/// Where the sharer's pointer goes over the pictures, in the window's pixels.
fn pointer_rect(video: &Video, window: &Window, place: &Place, look: &Look) -> Option<egui::Rect> {
    let (picture, _) = video.shows()?;
    pointer_rect_in(window.drawable_size(), picture, place, look)
}

/// Where the sharer's pointer goes over a picture of `picture` pixels, shown in a window of
/// `drawable` pixels.
fn pointer_rect_in(
    (w, h): (u32, u32),
    picture: (i32, i32),
    place: &Place,
    shape: &Look,
) -> Option<egui::Rect> {
    let (x, y) = place.fraction()?;
    let [left, top, across, down] = letterbox((w as i32, h as i32), picture);
    // The picture's pixels per pixel of the sharer's screen, and the shape's.
    let scale = across as f32 / f32::from(place.width.max(1)) * f32::from(shape.scale);
    let hot = egui::vec2(f32::from(shape.hot_x), f32::from(shape.hot_y)) * scale;
    let at = egui::pos2(
        left as f32 + x * across as f32,
        top as f32 + y * down as f32,
    ) - hot;
    let size = egui::vec2(f32::from(shape.width), f32::from(shape.height)) * scale;
    Some(egui::Rect::from_min_size(at, size))
}

/// A system pointer of `shape`, `side` pixels across (it's scaled to that), if the system
/// takes it.
fn system_pointer(shape: &Shape, side: u32) -> Option<sdl2::mouse::Cursor> {
    let Scaled {
        width,
        height,
        mut rgba,
        hot,
    } = scaled(shape, side);
    // RGBA bytes are SDL's ABGR8888 on little-endian systems.
    let surface = sdl2::surface::Surface::from_data(
        &mut rgba,
        width,
        height,
        width * 4,
        sdl2::pixels::PixelFormatEnum::ABGR8888,
    )
    .ok()?;
    let cursor = sdl2::mouse::Cursor::from_surface(surface, hot.0, hot.1);
    cursor
        .inspect_err(|e| log::info!("no pointer of the sharer's shape: {e}"))
        .ok()
}

/// A pointer's shape, scaled.
#[derive(Debug, PartialEq)]
struct Scaled {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    hot: (i32, i32),
}

/// `shape`, scaled to `side` pixels across (and at most 256 down), by nearest pixels:
/// pointers are mostly hard edges.
fn scaled(shape: &Shape, side: u32) -> Scaled {
    let (width, height) = (
        u32::from(shape.width).max(1),
        u32::from(shape.height).max(1),
    );
    let side = side.clamp(1, 256);
    let scale = side as f32 / width as f32;
    let new_height = ((height as f32 * scale).round() as u32).clamp(1, 256);
    let mut rgba = Vec::with_capacity((side * new_height * 4) as usize);
    for y in 0..new_height {
        let from_y = (((y as f32 + 0.5) / scale) as u32).min(height - 1);
        for x in 0..side {
            let from_x = (((x as f32 + 0.5) / scale) as u32).min(width - 1);
            let at = ((from_y * width + from_x) * 4) as usize;
            rgba.extend_from_slice(shape.rgba.get(at..at + 4).unwrap_or(&[0; 4]));
        }
    }
    let hot = |at: u16, most: u32| ((f32::from(at) * scale).round() as i32).min(most as i32 - 1);
    Scaled {
        width: side,
        height: new_height,
        rgba,
        hot: (hot(shape.hot_x, side), hot(shape.hot_y, new_height)),
    }
}

/// What the keys that hand over the mouse and keyboard do now, if anything.
fn hint(shared: &Shared) -> Option<String> {
    if shared.may_control() {
        Some(format!(
            "{CONTROL_KEYS}: control the sharer's mouse and keyboard"
        ))
    } else if shared.is_admin() {
        Some(format!("{CONTROL_KEYS}: take control back"))
    } else {
        None
    }
}

/// Where the pictures come from, and who's watching, with the names `settings` gives.
fn info<'a>(settings: &'a Settings, session: &Session) -> Info<'a> {
    let typed = session.sharer.trim();
    let alias = (settings.server(typed)).map(|server| server.alias.trim());
    let is_ip =
        typed.parse::<std::net::IpAddr>().is_ok() || typed.parse::<std::net::SocketAddr>().is_ok();
    let address = match session.shared.sharer() {
        Some(addr) if is_ip => addr.to_string(),
        Some(addr) => format!("{typed}  ({addr})"),
        None => typed.to_owned(),
    };
    let members = session.shared.roster().into_iter();
    let admin = session.shared.is_admin();
    Info {
        alias: alias.filter(|alias| !alias.is_empty()),
        address,
        members: members.map(|m| (m, settings.name_of(m.device))).collect(),
        admin,
        corner: None,
    }
}

impl App {
    /// What's shown and how the stream goes, for people to read.
    fn status(&self, session: &Session) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(((width, height), full_color)) = self.video.shows() {
            let color = if full_color { ", full color" } else { "" };
            lines.push(format!("{width} x {height}{color}"));
        }
        if let Some(summary) = session.shared.summary() {
            lines.push(format!("{:.0} fps, {:.1} Mbps", summary.fps, summary.mbps));
            if let Some(latency) = summary.latency {
                lines.push(format!(
                    "{:.0} ms latency: sharer {:.1}, network {:.1}, here {:.1}",
                    latency.total_ms(),
                    latency.sharer_ms,
                    latency.network_ms,
                    latency.viewer_ms,
                ));
            }
            if let Some(presented) = summary.presented {
                lines.push(format!(
                    "on screen {:.1} ms after the swap, {:.0}% never",
                    presented.after_ms(),
                    presented.discarded_share() * 100.0,
                ));
            }
            lines.push(format!("decoded in {:.1} ms", summary.decode_ms));
            lines.push(format!("{:.1} ms in network queues", summary.queue_ms));
            lines.push(format!("{:.1}% packet loss", summary.loss * 100.0));
        }
        let names = self.pads.as_ref().map(Pads::names).unwrap_or_default();
        let unused = if session.shared.may_control() {
            ""
        } else {
            " (unused: the sharer doesn't let this viewer control it)"
        };
        for (slot, name) in names {
            lines.push(format!("controller {}: {name}{unused}", slot + 1));
        }
        lines
    }

    /// Draws the window; returns what the user asked for with the controls, if anything.
    fn draw(&mut self) -> Option<Action> {
        self.video.resize(self.view.window.drawable_size());
        let is_due = self.gui.due().is_some_and(|due| due <= Instant::now());
        let has_overlay = self.shows_pictures() && self.overlay.is_visible() && !self.capture;
        // The sharer's pointer, if it sends it apart from the pictures.
        let pointer = match &self.screen {
            Screen::Watching(session) if session.pictures => session.shared.pointer(),
            _ => None,
        };
        // A game that takes the mouse hides the pointer: in game mode, the mouse's motion
        // goes to it then.
        let hidden = (pointer.as_ref()).is_some_and(|(place, look)| {
            place.fraction().is_none() || look.is_some_and(|look| look.invisible)
        });
        self.set_relative(self.capture && self.settings.game_mode && hidden);
        // While it's controlled, the viewer's pointer may be the sharer's...
        let own = self.capture && self.settings.local_cursor && pointer.is_some();
        let shows = match (&pointer, own) {
            (Some((place, look)), true) => self.own_pointer(place, *look),
            _ => {
                if std::mem::take(&mut self.pointer.custom) {
                    self.gui.forget_cursor();
                }
                // ...else it comes and goes with the overlay (and the sharer's shows in the
                // pictures, or over them).
                !self.capture && (has_overlay || !self.shows_pictures())
            }
        };
        (self.sdl.mouse()).show_cursor(shows);
        let was_there = std::mem::replace(&mut self.overlay.drawn, has_overlay);
        let comes = has_overlay && !was_there;
        let mut action = None;
        match &self.screen {
            Screen::Form => {
                if is_due {
                    let (form, servers) = (&mut self.form, &self.settings.servers);
                    action =
                        (self.gui).lay_out(&self.view.window, |ui| connect_form(ui, form, servers));
                }
                self.gui.draw(&self.view.window);
            }
            Screen::Watching(session) if !session.pictures => {
                self.video.draw(&self.gl);
                if is_due {
                    let sharer = session.sharer.as_str();
                    let code = &mut self.code;
                    action = match session.shared.code_wanted() {
                        Some(left) => (self.gui)
                            .lay_out(&self.view.window, |ui| code_form(ui, sharer, code, left)),
                        None => (self.gui).lay_out(&self.view.window, |ui| connecting(ui, sharer)),
                    };
                }
                self.gui.draw(&self.view.window);
            }
            Screen::Watching(session) => {
                self.video.draw(&self.gl);
                let summary = session
                    .shared
                    .summary()
                    .filter(|_| self.settings.show_stats);
                let corner = summary.map(|summary| corner_text(&summary));
                if let Some((place, Some(look))) = &pointer
                    && !own
                    && !look.invisible
                    && let Some(rect) = pointer_rect(&self.video, &self.view.window, place, look)
                {
                    if self.pointer.texture != Some(look.number)
                        && let Some(shape) = session.shared.pointer_shape(look.number)
                    {
                        self.gui.set_pointer_shape(&shape);
                        self.pointer.texture = Some(look.number);
                    }
                    if self.pointer.texture == Some(look.number) {
                        self.gui.draw_pointer(&self.view.window, rect);
                    }
                }
                if has_overlay {
                    if is_due || comes {
                        let options = Options {
                            audio: session.speaker.is_some(),
                            quality: self.settings.quality,
                            full_screen: self.view.is_full_screen(),
                            local_cursor: self.settings.local_cursor,
                            game_mode: self.settings.game_mode,
                            show_stats: self.settings.show_stats,
                            corner_transparency: self.settings.corner_transparency,
                        };
                        let status = self.status(session);
                        let hint = hint(&session.shared);
                        let info = Info {
                            corner: corner.clone(),
                            ..info(&self.settings, session)
                        };
                        let (open, mut chosen) = (&mut self.overlay.open, options);
                        let menu = &mut self.menu;
                        action = self.gui.lay_out(&self.view.window, |ui| {
                            overlay(ui, open, &mut chosen, &status, hint.as_deref(), &info, menu)
                        });
                        self.overlay.pinned = self.gui.has_popup();
                        self.overlay.corner = None;
                        if chosen != options {
                            self.change(options, chosen);
                        }
                    }
                    self.gui.draw(&self.view.window);
                } else if let Some(text) = corner {
                    // See-through only while the mouse and keyboard are the sharer's (the
                    // pictures are what matters then); else as the other panels are.
                    let transparency = match self.capture {
                        true => self.settings.corner_transparency,
                        false => 0,
                    };
                    let corner = Some((text, transparency));
                    // Laid out again only when it says something else (or egui asks, while
                    // it fades).
                    if self.overlay.corner != corner || is_due {
                        if let Some((text, transparency)) = &corner {
                            (self.gui).lay_out(&self.view.window, |ui| {
                                stats_corner(ui, text, *transparency);
                            });
                        }
                        self.overlay.corner = corner;
                    }
                    self.gui.draw(&self.view.window);
                }
            }
        }
        match (&self.screen, &mut self.presentation) {
            (Screen::Watching(_), Some(presentation)) => presentation.swap(&self.view.window),
            _ => self.view.window.gl_swap_window(),
        }
        if let Screen::Watching(session) = &mut self.screen {
            if let Some(arrived) = session.arrived.take() {
                session.shared.shown_after(arrived.elapsed());
            }
            if let Some(presentation) = &mut self.presentation {
                session.shared.presented(presentation.take());
            }
        }
        #[cfg(debug_assertions)]
        unsafe {
            glow::HasContext::finish(&*self.gl); // benchmarking
        }
        action
    }

    /// Makes the viewer's pointer the sharer's, of `shape` once all of it came; returns
    /// whether it shows (not while the sharer's is hidden).
    fn own_pointer(&mut self, place: &Place, look: Option<Look>) -> bool {
        if place.fraction().is_none() || look.is_some_and(|look| look.invisible) {
            return false;
        }
        let Some(look) = look else {
            // Until the shape comes, an arrow.
            if std::mem::take(&mut self.pointer.custom) {
                self.gui.forget_cursor();
            }
            self.gui.set_cursor(egui::CursorIcon::Default);
            return true;
        };
        let window = &self.view.window;
        let Some(rect) = pointer_rect(&self.video, window, place, &look) else {
            return false;
        };
        // In the window's coordinates, which may be fewer than its pixels.
        let side = (rect.width() / pixel_ratio(window))
            .round()
            .clamp(1.0, 256.0) as u32;
        let number = look.number;
        let current =
            (self.pointer.system.as_ref()).is_some_and(|(n, s, _)| (*n, *s) == (number, side));
        if !current && let Screen::Watching(session) = &self.screen {
            let shape = session.shared.pointer_shape(number);
            let system = shape.and_then(|shape| system_pointer(&shape, side));
            self.pointer.system = system.map(|cursor| (number, side, cursor));
            self.pointer.custom = false;
        }
        match &self.pointer.system {
            Some((.., cursor)) if !self.pointer.custom => {
                cursor.set();
                self.pointer.custom = true;
            }
            Some(_) => {}
            None => self.gui.set_cursor(egui::CursorIcon::Default),
        }
        true
    }

    /// Sends the mouse's motion to the sharer, rather than where the pointer is, or stops.
    fn set_relative(&mut self, on: bool) {
        if on == self.pointer.relative {
            return;
        }
        self.pointer.relative = on;
        let Screen::Watching(session) = &self.screen else {
            self.sdl.mouse().set_relative_mouse_mode(false);
            return;
        };
        if on {
            session.shared.control(|input, _| input.unpoint());
            self.sdl.mouse().set_relative_mouse_mode(true);
            return;
        }
        // The viewer's pointer comes back where the sharer's is (a warp while it's still
        // relative is how Wayland allows it), so it doesn't jump when it's next moved.
        if let Some((place, _)) = session.shared.pointer()
            && let Some((x, y)) = place.fraction()
            && let Some(((width, height), _)) = self.video.shows()
        {
            let window = &self.view.window;
            let (w, h) = window.drawable_size();
            let [left, top, across, down] = letterbox((w as i32, h as i32), (width, height));
            let ratio = pixel_ratio(window);
            let at =
                |start: i32, size: i32, f: f32| ((start as f32 + f * size as f32) / ratio) as i32;
            (self.sdl.mouse()).warp_mouse_in_window(window, at(left, across, x), at(top, down, y));
        }
        self.sdl.mouse().set_relative_mouse_mode(false);
    }

    /// When the window is to be drawn again, if nothing happens before.
    fn due(&self) -> Option<Instant> {
        // Pictures come with events of their own.
        let gui = self.gui.due().filter(|_| self.shows_gui());
        let overlay = self.overlay.due().filter(|_| self.shows_pictures());
        gui.into_iter().chain(overlay).min()
    }

    /// When to tell the sharer again what it may have missed of the input.
    fn retell_at(&self) -> Option<Instant> {
        match &self.screen {
            Screen::Watching(session) => session.shared.retell_at(),
            Screen::Form => None,
        }
    }

    /// Runs until the window closes.
    fn run(&mut self, ep: &mut sdl2::EventPump) -> Result<()> {
        let mut dirty = true;
        loop {
            if dirty || self.due().is_some_and(|due| due <= Instant::now()) {
                dirty = false;
                match self.draw() {
                    Some(Action::Connect) => self.connect_form(),
                    Some(Action::Save) => {
                        let server = self.form.server();
                        let keep = Keep {
                            password: server.saved_password.then(|| self.form.password.clone()),
                            replacing: self.form.editing.clone(),
                            server,
                        };
                        self.form.status = None;
                        self.keep_server(keep);
                    }
                    Some(Action::Open(i)) => self.open(i),
                    Some(Action::Edit(i)) => {
                        if let Some(server) = self.settings.servers.get(i).cloned() {
                            let password = (server.saved_password)
                                .then(|| saved_password(&server.address))
                                .flatten();
                            self.form.edit(&server, password);
                            self.form.status = None;
                            self.gui.change();
                        }
                    }
                    Some(Action::Forget(i)) => self.forget(i),
                    Some(Action::Name(device, name)) => {
                        self.settings.name(device, &name);
                        self.settings.save();
                        self.gui.change();
                    }
                    Some(Action::Order(what)) => {
                        if let Screen::Watching(session) = &self.screen {
                            session.shared.order(what);
                        }
                        self.gui.change();
                    }
                    Some(Action::Leave) => self.show_form(None),
                    Some(Action::Code(code)) => {
                        if let Screen::Watching(session) = &self.screen {
                            session.shared.answer_code(Some(code));
                        }
                    }
                    None => {}
                }
            }
            // (Input the sharer may have missed goes again from here too: soon after it
            // changed, which the network's thread wouldn't wake up for.)
            let first = match self.due().into_iter().chain(self.retell_at()).min() {
                Some(due) => {
                    let wait = due.saturating_duration_since(Instant::now());
                    // (Rounded up, so it's due then.)
                    ep.wait_event_timeout(wait.as_micros().div_ceil(1000).clamp(1, 1000) as u32)
                }
                None => Some(ep.wait_event()),
            };
            let events: Vec<Event> = first.into_iter().chain(ep.poll_iter()).collect();
            for event in events {
                match self.handle(event)? {
                    Next::Nothing => {}
                    Next::Draw => dirty = true,
                    Next::Quit => {
                        if let Screen::Watching(session) =
                            std::mem::replace(&mut self.screen, Screen::Form)
                        {
                            session.stream.stop_within(Duration::from_secs(1));
                        }
                        return Ok(());
                    }
                }
            }
            // What the controllers hold goes to the sharer once for all the events.
            if std::mem::take(&mut self.pads_changed) {
                self.tell_pads();
            }
            if let Screen::Watching(session) = &self.screen {
                session.shared.retell();
            }
        }
    }
}

fn main() {
    #[cfg(windows)]
    let console = attach_console();
    #[cfg(not(windows))]
    let console = true;
    // Errors go where they can be seen: the terminal, or a message box without one.
    let fail = |message: String, code| -> ! {
        eprintln!("{message}");
        if !console {
            let _ = sdl2::messagebox::show_simple_message_box(
                sdl2::messagebox::MessageBoxFlag::ERROR,
                "remdes",
                &message,
                None,
            );
        }
        std::process::exit(code)
    };
    let cfg = match Config::try_parse() {
        std::result::Result::Ok(cfg) => cfg,
        Err(e) if e.use_stderr() => fail(e.to_string(), e.exit_code()),
        Err(e) => e.exit(), // --help, --version
    };
    if cfg.device_id() {
        let id = device_key().id();
        if console {
            println!("{id}");
        } else {
            let _ = sdl2::messagebox::show_simple_message_box(
                sdl2::messagebox::MessageBoxFlag::INFORMATION,
                "remdes",
                &format!("This device's ID:\n\n{id}"),
                None,
            );
        }
        return;
    }
    if let Err(e) = run(cfg) {
        fail(format!("Error: {e:?}"), 1);
    }
}

/// Released Windows builds are GUI programs, which get no console: use the one they were
/// started from, if any, so output shows in the terminal. Returns whether there's one.
#[cfg(windows)]
fn attach_console() -> bool {
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process: u32) -> i32;
    }
    // Debug builds are console programs, which have one already.
    cfg!(debug_assertions) || unsafe { AttachConsole(ATTACH_PARENT_PROCESS) != 0 }
}

fn run(cfg: Config) -> Result<()> {
    env_logger::init();

    // Setup SDL and OpenGL
    let (sdl, video_subsystem, view, ev, mut ep, _ctx, gl) = init()?;
    let gl = Arc::new(gl);
    let progs = Shaders::init(&gl)?;
    drawn_by(&unsafe { glow::HasContext::get_parameter_string(&*gl, glow::VENDOR) });
    let video = Video::new(&gl, progs.video().native())?;
    let theme = follow_theme(ev.event_sender());
    let gui = Gui::new(gl.clone(), &video_subsystem, theme)?;

    // The form starts with what the command line says, or else what was used last.
    let connect = cfg.sharer().is_some();
    let settings = Settings::load();
    let form = Form::new(
        cfg.sharer().unwrap_or(&settings.address).to_owned(),
        cfg.password().unwrap_or_default().to_owned(),
        cfg.audio() && (connect || settings.audio),
    );
    let pads = (Pads::new(&sdl))
        .inspect_err(|e| eprintln!("Game controllers won't work: {e:#}"))
        .ok();
    let mut app = App {
        cfg,
        sdl,
        presentation: Presentation::new(&view.window),
        view,
        ev,
        gl: gl.clone(),
        video,
        gui,
        form,
        overlay: Overlay::default(),
        settings,
        screen: Screen::Form,
        sessions: 0,
        capture: false,
        code: String::new(),
        menu: None,
        had_control: false,
        pointer: Pointer::default(),
        pads,
        pads_changed: false,
        focused: true,
    };
    if connect {
        let server = Server {
            address: app.form.address.clone(),
            watch: app.cfg.watch(),
            admin: app.cfg.admin(),
            ..Default::default()
        };
        let password = app.form.password.clone();
        app.connect(&server, &password, None);
    }
    let result = app.run(&mut ep);

    app.gui.destroy();
    app.video.delete(&gl);
    progs.delete(&gl);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrow() -> Shape {
        // 2x3: opaque red, then see-through, row after row.
        let rgba = [[255, 0, 0, 255], [0, 0, 0, 0]].repeat(3).concat();
        Shape {
            width: 2,
            height: 3,
            hot_x: 1,
            hot_y: 2,
            scale: 1,
            rgba,
        }
    }

    fn look(shape: &Shape) -> Look {
        Look::of(1, shape)
    }

    #[test]
    fn the_pointer_goes_where_the_picture_shows_it() {
        let place = Place {
            x: 640,
            y: 360,
            width: 1280,
            height: 720,
            shape: 1,
        };
        // The picture fills the window: one to one.
        let rect = pointer_rect_in((1280, 720), (1280, 720), &place, &look(&arrow())).unwrap();
        assert_eq!(
            rect,
            egui::Rect::from_min_size(egui::pos2(639.0, 358.0), egui::vec2(2.0, 3.0))
        );
        // Twice as large, and in the middle of a wider window: the hot spot stays on the spot.
        let rect = pointer_rect_in((3000, 1440), (1280, 720), &place, &look(&arrow())).unwrap();
        assert_eq!(
            rect,
            egui::Rect::from_min_size(egui::pos2(1498.0, 716.0), egui::vec2(4.0, 6.0))
        );
        // A shape shrunk to half (each of its pixels covers two) is drawn twice as large.
        let halved = Shape {
            scale: 2,
            ..arrow()
        };
        let rect = pointer_rect_in((1280, 720), (1280, 720), &place, &look(&halved)).unwrap();
        assert_eq!(rect.size(), egui::vec2(4.0, 6.0));
        // A hidden pointer isn't drawn.
        let hidden = Place { shape: 0, ..place };
        assert_eq!(
            pointer_rect_in((1280, 720), (1280, 720), &hidden, &look(&arrow())),
            None
        );
    }

    #[test]
    fn system_pointers_are_scaled_by_nearest_pixels() {
        let same = scaled(&arrow(), 2);
        assert_eq!((same.width, same.height, same.hot), (2, 3, (1, 2)));
        assert_eq!(same.rgba, arrow().rgba);
        let twice = scaled(&arrow(), 4);
        assert_eq!((twice.width, twice.height, twice.hot), (4, 6, (2, 4)));
        // Each row: two red pixels, then two see-through ones.
        let row = [[255, 0, 0, 255], [255, 0, 0, 255], [0; 4], [0; 4]].concat();
        assert_eq!(twice.rgba, row.repeat(6));
        // Never more than 256 pixels, and the hot spot stays on it.
        let huge = scaled(&arrow(), 10_000);
        assert_eq!((huge.width, huge.height), (256, 256));
        assert!(huge.hot.0 < 256 && huge.hot.1 < 256);
    }
}
