//! The window's controls: a form to connect with, a "connecting" notice, and options over
//! the pictures. Drawn with egui, fed from SDL's events.

use crate::*;
use common::{
    cursor::Shape,
    proto::{Command, Quality},
    roster::Member,
};
use egui::{
    Align2, Color32, Key, Modifiers, PointerButton, Pos2, RichText, Sense, ViewportId, vec2,
};
use sdl2::mouse::{Cursor, MouseButton, SystemCursor};
use std::time::Instant;

/// Everything bigger than egui's defaults, which are small for a window this size.
const ZOOM: f32 = 1.25;

/// They're laid out again at most this often, whatever happens. (Egui's spinner asks for it
/// all the time.)
const GUI_FRAME: Duration = Duration::from_millis(16);

/// How often they show new statistics.
const STATUS_INTERVAL: Duration = Duration::from_millis(500);

// What to choose from.
const RESOLUTIONS: &[(u16, &str)] = &[
    (0, "Original"),
    (2160, "2160p"),
    (1440, "1440p"),
    (1080, "1080p"),
    (720, "720p"),
    (480, "480p"),
    (360, "360p"),
];
const RATES: &[(u16, &str)] = &[
    (0, "Original"),
    (120, "120 fps"),
    (60, "60 fps"),
    (30, "30 fps"),
    (15, "15 fps"),
];
const BITRATES: &[(u32, &str)] = &[
    (0, "No limit"),
    (50_000, "50 Mbps"),
    (30_000, "30 Mbps"),
    (20_000, "20 Mbps"),
    (10_000, "10 Mbps"),
    (5_000, "5 Mbps"),
    (2_000, "2 Mbps"),
    (1_000, "1 Mbps"),
];

/// What the user asked for.
pub enum Action {
    /// Connect to the sharer in the form.
    Connect,
    /// Save the sharer in the form, without connecting.
    Save,
    /// Connect to the saved sharer with this number.
    Open(usize),
    /// Put it in the form, to change it.
    Edit(usize),
    /// Forget it, and its password.
    Forget(usize),
    /// Back to the form.
    Leave,
    /// Give the sharer this one-time code.
    Code(String),
    /// Name a viewer's device (or forget its name, if it's empty).
    Name(u64, String),
    /// As admin, have the sharer do this.
    Order(Command),
}

/// What can be changed while watching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    pub audio: bool,
    pub quality: Quality,
    pub full_screen: bool,
    /// See `Settings::local_cursor`.
    pub local_cursor: bool,
    /// See `Settings::game_mode`.
    pub game_mode: bool,
    /// See `Settings::show_stats`.
    pub show_stats: bool,
    /// See `Settings::corner_transparency`.
    pub corner_transparency: u8,
}

/// How long the corner takes to become as see-through as it's to be, or not.
const CORNER_FADE: f32 = 0.2;

/// What the connect form holds.
#[derive(Default)]
pub struct Form {
    pub alias: String,
    pub address: String,
    pub password: String,
    /// The password is the sharer's one for guests.
    pub watch: bool,
    /// Join as admin.
    pub admin: bool,
    /// Keep the password in the system's keyring.
    pub save_password: bool,
    pub audio: bool,
    /// Why the last connection ended, if it failed, or what happened.
    pub status: Option<String>,
    /// The address of the saved sharer that's being changed.
    pub editing: Option<String>,
    /// Put the cursor in the first empty field, once.
    focus: bool,
}

impl Form {
    pub fn new(address: String, password: String, audio: bool) -> Self {
        Self {
            address,
            password,
            audio,
            focus: true,
            ..Default::default()
        }
    }

    /// Shows the form again, with why the last connection ended.
    pub fn back(&mut self, status: Option<String>) {
        self.status = status;
        self.focus = true;
    }

    /// Fills it in with a saved sharer, to change it or give its password.
    pub fn edit(&mut self, server: &Server, password: Option<String>) {
        self.alias = server.alias.clone();
        self.address = server.address.clone();
        self.password = password.unwrap_or_default();
        self.watch = server.watch;
        self.admin = server.admin;
        self.save_password = server.saved_password;
        self.editing = Some(server.address.clone());
        self.focus = true;
    }

    /// The sharer it describes.
    pub fn server(&self) -> Server {
        Server {
            alias: self.alias.trim().to_owned(),
            address: self.address.trim().to_owned(),
            watch: self.watch,
            admin: self.admin,
            saved_password: self.save_password,
        }
    }
}

/// What's said over the pictures about where they come from.
pub struct Info<'a> {
    /// What the sharer's called, if it has a name.
    pub alias: Option<&'a str>,
    /// Where it is.
    pub address: String,
    /// Who's watching, and the names given to their devices.
    pub members: Vec<(Member, Option<&'a str>)>,
    /// This viewer is admin, which may lend control to others and kick them out.
    pub admin: bool,
    /// The frame rate and latency, if they're to show (above the rest).
    pub corner: Option<String>,
}

/// What the menu of a viewer in the list (a right click on it) is doing, if anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemberMenu {
    /// Naming its device (by its number), with the name so far.
    Naming(u64, String),
    /// Asking whether to kick this viewer (by its number) out.
    Kicking(u32),
}

pub struct Gui {
    ctx: egui::Context,
    painter: egui_glow::Painter,
    clipboard: sdl2::clipboard::ClipboardUtil,
    start: Instant,
    events: Vec<egui::Event>,
    modifiers: Modifiers,
    focused: bool,
    /// Something happened since the controls were laid out, and when that was.
    changed: bool,
    laid_out: Instant,
    /// When egui wants to do it again by itself (a blinking cursor, an animation).
    repaint_at: Option<Instant>,
    /// What to draw, and the pixels per point it's for.
    shapes: Vec<egui::ClippedPrimitive>,
    density: f32,
    /// Textures that aren't of use for anything else.
    unused: Vec<egui::TextureId>,
    /// Window coordinates per point.
    units: f32,
    cursors: Vec<(egui::CursorIcon, Cursor)>,
    cursor: egui::CursorIcon,
}

impl Gui {
    pub fn new(gl: Arc<glow::Context>, video: &sdl2::VideoSubsystem, theme: Theme) -> Result<Self> {
        let painter = egui_glow::Painter::new(gl, "", None, true)
            .map_err(|e| anyhow!("can't draw the window's controls: {e}"))?;
        let ctx = egui::Context::default();
        ctx.set_zoom_factor(ZOOM);
        ctx.set_visuals(visuals(theme));
        video.text_input().start();
        Ok(Self {
            ctx,
            painter,
            clipboard: video.clipboard(),
            start: Instant::now(),
            events: Vec::new(),
            modifiers: Modifiers::default(),
            focused: true,
            changed: true,
            laid_out: Instant::now(),
            repaint_at: None,
            shapes: Vec::new(),
            density: ZOOM,
            unused: Vec::new(),
            units: ZOOM,
            cursors: Vec::new(),
            cursor: egui::CursorIcon::Default,
        })
    }

    /// When the controls are to be laid out again, if nothing else happens.
    pub fn due(&self) -> Option<Instant> {
        let soon = self.laid_out + GUI_FRAME;
        match self.changed {
            true => Some(soon),
            false => self.repaint_at.map(|at| at.max(soon)),
        }
    }

    /// The controls look as `theme` says now (the system's changed).
    pub fn set_theme(&mut self, theme: Theme) {
        self.ctx.set_visuals(visuals(theme));
        self.changed = true;
    }

    /// What the controls show changed, or whether they show.
    pub const fn change(&mut self) {
        self.changed = true;
    }

    /// Whether the pointer is over a control, as far as it was when they were laid out.
    pub fn is_pointed_at(&self) -> bool {
        self.ctx.is_pointer_over_egui()
    }

    /// Whether a list to choose from is open.
    pub fn has_popup(&self) -> bool {
        egui::Popup::is_any_open(&self.ctx)
    }

    /// Takes an SDL event, if it concerns the controls.
    pub fn event(&mut self, event: &Event) {
        let units = self.units;
        let point = |x: i32, y: i32| Pos2::new(x as f32, y as f32) / units;
        let modifiers = self.modifiers;
        let event = match *event {
            Event::MouseMotion { x, y, .. } => egui::Event::PointerMoved(point(x, y)),
            Event::MouseButtonDown {
                x, y, mouse_btn, ..
            }
            | Event::MouseButtonUp {
                x, y, mouse_btn, ..
            } => {
                let Some(button) = pointer_button(mouse_btn) else {
                    return;
                };
                egui::Event::PointerButton {
                    pos: point(x, y),
                    button,
                    pressed: matches!(event, Event::MouseButtonDown { .. }),
                    modifiers,
                }
            }
            Event::MouseWheel {
                precise_x,
                precise_y,
                ..
            } => egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: vec2(precise_x, precise_y),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers,
            },
            Event::TextInput { ref text, .. } => egui::Event::Text(text.clone()),
            Event::KeyDown {
                keycode,
                keymod,
                repeat,
                ..
            }
            | Event::KeyUp {
                keycode,
                keymod,
                repeat,
                ..
            } => {
                self.modifiers = modifiers_of(keymod);
                let pressed = matches!(event, Event::KeyDown { .. });
                let Some(key) = keycode.and_then(key_of) else {
                    return;
                };
                if pressed && self.modifiers.command {
                    match key {
                        Key::C => self.events.push(egui::Event::Copy),
                        Key::X => self.events.push(egui::Event::Cut),
                        Key::V => {
                            if let std::result::Result::Ok(text) = self.clipboard.clipboard_text() {
                                self.events.push(egui::Event::Paste(text));
                            }
                        }
                        _ => {}
                    }
                }
                egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat,
                    modifiers: self.modifiers,
                }
            }
            Event::Window { win_event, .. } => match win_event {
                WindowEvent::Leave => egui::Event::PointerGone,
                WindowEvent::FocusGained | WindowEvent::FocusLost => {
                    self.focused = matches!(win_event, WindowEvent::FocusGained);
                    egui::Event::WindowFocused(self.focused)
                }
                _ => return,
            },
            _ => return,
        };
        self.events.push(event);
        self.changed = true;
    }

    /// Draws the controls over what's in the window, as they were laid out last.
    pub fn draw(&mut self, window: &Window) {
        let (width, height) = window.drawable_size();
        (self.painter).paint_primitives([width, height], self.density, &self.shapes);
    }

    /// Lays out the controls with `ui`.
    pub fn lay_out<T>(&mut self, window: &Window, ui: impl FnMut(&mut egui::Ui) -> T) -> T {
        let (width, height) = window.drawable_size();
        let native = display_scale(window);
        let pixels_per_point = native * self.ctx.zoom_factor();
        self.units = pixels_per_point / pixel_ratio(window);
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                vec2(width as f32, height as f32) / pixels_per_point,
            )),
            time: Some(self.start.elapsed().as_secs_f64()),
            max_texture_side: Some(self.painter.max_texture_side()),
            events: std::mem::take(&mut self.events),
            focused: self.focused,
            ..Default::default()
        };
        input
            .viewports
            .entry(ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(native);

        let mut ui = ui;
        let mut result = None;
        let mut output = self.ctx.run_ui(input, |root| result = Some(ui(root)));

        self.density = output.pixels_per_point;
        self.shapes = self.ctx.tessellate(output.shapes, self.density);
        for id in self.unused.drain(..) {
            self.painter.free_texture(id);
        }
        self.unused.extend(output.textures_delta.free.drain());
        for (id, images) in output.textures_delta.set.drain() {
            for image in images {
                self.painter.set_texture(id, &image);
            }
        }

        for command in output.platform_output.commands {
            if let egui::OutputCommand::CopyText(text) = command {
                let _ = self.clipboard.set_clipboard_text(&text);
            }
        }
        self.set_cursor(output.platform_output.cursor_icon);
        (self.changed, self.laid_out) = (false, Instant::now());
        self.repaint_at = output
            .viewport_output
            .get(&ViewportId::ROOT)
            .and_then(|viewport| Instant::now().checked_add(viewport.repaint_delay));
        result.unwrap()
    }

    /// Shows `icon` as the mouse pointer.
    pub fn set_cursor(&mut self, icon: egui::CursorIcon) {
        if icon == self.cursor {
            return;
        }
        let system = match icon {
            egui::CursorIcon::Text => SystemCursor::IBeam,
            egui::CursorIcon::PointingHand => SystemCursor::Hand,
            egui::CursorIcon::Wait | egui::CursorIcon::Progress => SystemCursor::WaitArrow,
            _ => SystemCursor::Arrow,
        };
        if !self.cursors.iter().any(|(i, _)| *i == icon)
            && let std::result::Result::Ok(cursor) = Cursor::from_system(system)
        {
            self.cursors.push((icon, cursor));
        }
        if let Some((_, cursor)) = self.cursors.iter().find(|(i, _)| *i == icon) {
            cursor.set();
        }
        self.cursor = icon;
    }

    /// Forgets which pointer shows, so the next [`Gui::set_cursor`] sets it whatever it is
    /// (after another was set behind its back).
    pub const fn forget_cursor(&mut self) {
        self.cursor = egui::CursorIcon::None;
    }

    /// Gives the sharer's pointer, which [`Gui::draw_pointer`] draws, this shape.
    pub fn set_pointer_shape(&mut self, shape: &Shape) {
        let size = [usize::from(shape.width), usize::from(shape.height)];
        let image = egui::ColorImage::from_rgba_unmultiplied(size, &shape.rgba);
        let delta = egui::epaint::ImageDelta::full(image, egui::TextureOptions::LINEAR);
        self.painter.set_texture(POINTER_TEXTURE, &delta);
    }

    /// Draws the sharer's pointer over the pictures, at `rect` in the window's pixels.
    pub fn draw_pointer(&mut self, window: &Window, rect: egui::Rect) {
        let (width, height) = window.drawable_size();
        let mut mesh = egui::Mesh::with_texture(POINTER_TEXTURE);
        let whole = egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        mesh.add_rect_with_uv(rect, whole, Color32::WHITE);
        let primitive = egui::ClippedPrimitive {
            clip_rect: egui::Rect::from_min_size(Pos2::ZERO, vec2(width as f32, height as f32)),
            primitive: egui::epaint::Primitive::Mesh(mesh),
        };
        self.painter
            .paint_primitives([width, height], 1.0, &[primitive]);
    }

    pub fn destroy(&mut self) {
        self.painter.destroy();
    }
}

/// The texture of the sharer's pointer: one egui leaves alone.
const POINTER_TEXTURE: egui::TextureId = egui::TextureId::User(u64::MAX);

fn pointer_button(button: MouseButton) -> Option<PointerButton> {
    Some(match button {
        MouseButton::Left => PointerButton::Primary,
        MouseButton::Right => PointerButton::Secondary,
        MouseButton::Middle => PointerButton::Middle,
        MouseButton::X1 => PointerButton::Extra1,
        MouseButton::X2 => PointerButton::Extra2,
        MouseButton::Unknown => return None,
    })
}

fn modifiers_of(keymod: Mod) -> Modifiers {
    let ctrl = keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD);
    let mac_cmd = cfg!(target_os = "macos") && keymod.intersects(Mod::LGUIMOD | Mod::RGUIMOD);
    Modifiers {
        alt: keymod.intersects(Mod::LALTMOD | Mod::RALTMOD),
        ctrl,
        shift: keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD),
        mac_cmd,
        command: if cfg!(target_os = "macos") {
            mac_cmd
        } else {
            ctrl
        },
    }
}

/// The keys the controls use: editing, moving around, and shortcuts.
fn key_of(keycode: Keycode) -> Option<Key> {
    Some(match keycode {
        Keycode::Return | Keycode::KpEnter => Key::Enter,
        Keycode::Tab => Key::Tab,
        Keycode::Backspace => Key::Backspace,
        Keycode::Delete => Key::Delete,
        Keycode::Escape => Key::Escape,
        Keycode::Space => Key::Space,
        Keycode::Left => Key::ArrowLeft,
        Keycode::Right => Key::ArrowRight,
        Keycode::Up => Key::ArrowUp,
        Keycode::Down => Key::ArrowDown,
        Keycode::Home => Key::Home,
        Keycode::End => Key::End,
        Keycode::A => Key::A,
        Keycode::C => Key::C,
        Keycode::V => Key::V,
        Keycode::X => Key::X,
        Keycode::Y => Key::Y,
        Keycode::Z => Key::Z,
        _ => return None,
    })
}

/// The connect form, in the middle of the window, with the saved sharers beside it.
pub fn connect_form(root: &mut egui::Ui, form: &mut Form, servers: &[Server]) -> Option<Action> {
    let mut action = None;
    egui::CentralPanel::default().show(root, |_| {});
    egui::Area::new(egui::Id::unique("connect"))
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .show(root.ctx(), |ui| {
            egui::Frame::window(ui.style())
                .inner_margin(20.0)
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| ui.heading("remdes"));
                    ui.add_space(12.0);
                    ui.horizontal_top(|ui| {
                        if !servers.is_empty() {
                            ui.vertical(|ui| {
                                ui.set_width(240.0);
                                action = action.take().or(server_list(ui, servers));
                            });
                            ui.separator();
                        }
                        ui.vertical(|ui| {
                            ui.set_width(300.0);
                            action = action.take().or(form_fields(ui, form));
                        });
                    });
                });
        });
    action
}

/// The saved sharers: a click connects, a right click offers to change or forget them.
fn server_list(ui: &mut egui::Ui, servers: &[Server]) -> Option<Action> {
    let mut action = None;
    ui.label("Saved sharers");
    ui.add_space(4.0);
    egui::ScrollArea::vertical()
        .max_height(320.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (i, server) in servers.iter().enumerate() {
                let mut job = egui::text::LayoutJob::default();
                let style = ui.style().clone();
                let append = |text: RichText, job: &mut egui::text::LayoutJob| {
                    text.append_to(job, &style, egui::FontSelection::Default, egui::Align::Min);
                };
                append(RichText::new(server.label()).strong(), &mut job);
                let mut under = String::new();
                if server.label() != server.address.trim() {
                    under += server.address.trim();
                }
                for (is, what) in [(server.watch, "guest"), (server.admin, "admin")] {
                    if is {
                        under += if under.is_empty() { "" } else { " · " };
                        under += what;
                    }
                }
                if !under.is_empty() {
                    append(RichText::new(format!("\n{under}")).small().weak(), &mut job);
                }
                let button = egui::Button::new(job)
                    .min_size(vec2(ui.available_width(), 0.0))
                    .wrap_mode(egui::TextWrapMode::Truncate);
                let response = ui.add(button).on_hover_text(match server.saved_password {
                    true => "Click to connect. Right-click to change or forget it.",
                    false => {
                        "Click to connect (with its password). Right-click to change or forget it."
                    }
                });
                if response.clicked() {
                    action = Some(Action::Open(i));
                }
                response.context_menu(|ui| {
                    if ui.button("Change").clicked() {
                        action = Some(Action::Edit(i));
                        ui.close();
                    }
                    if ui.button("Forget").clicked() {
                        action = Some(Action::Forget(i));
                        ui.close();
                    }
                });
            }
        });
    action
}

/// The fields to connect with, or save a sharer with.
fn form_fields(ui: &mut egui::Ui, form: &mut Form) -> Option<Action> {
    let mut action = None;
    let mut enter = false;
    let mut field = |ui: &mut egui::Ui, label: &str, text: &mut String, hint: &str, hide: bool| {
        ui.label(label);
        let response = ui.add(
            egui::TextEdit::singleline(text)
                .password(hide)
                .hint_text(hint)
                .desired_width(f32::INFINITY),
        );
        enter |= response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        ui.add_space(6.0);
        response
    };
    let address = field(
        ui,
        "Sharer's address",
        &mut form.address,
        "host name or IP",
        false,
    );
    field(
        ui,
        "Name",
        &mut form.alias,
        "for the list (if you like)",
        false,
    );
    let password = field(
        ui,
        "Password",
        &mut form.password,
        "if the sharer has one",
        true,
    );
    ui.checkbox(&mut form.save_password, "Save the password")
        .on_hover_text("Kept in the system's keyring, so a click on the sharer connects");
    ui.add_enabled(
        !form.watch,
        egui::Checkbox::new(&mut form.admin, "Join as admin"),
    )
    .on_hover_text(
        "To control the sharer, and lend that to others: after the password, a code from \
             your authenticator app. Only devices the sharer lists may, one at a time. \
             Otherwise you watch.",
    )
    .on_disabled_hover_text("The password for guests is for watching");
    ui.add_enabled(
        !form.admin,
        egui::Checkbox::new(&mut form.watch, "Guest password"),
    )
    .on_hover_text("The password is the sharer's second one, for guests, who watch")
    .on_disabled_hover_text("Admins give the sharer's password");
    ui.checkbox(&mut form.audio, "Play audio");
    ui.add_space(10.0);

    if std::mem::take(&mut form.focus) {
        if form.address.trim().is_empty() {
            address.request_focus();
        } else {
            password.request_focus();
        }
    }
    let ready = !form.address.trim().is_empty();
    ui.horizontal(|ui| {
        let button =
            egui::Button::new(RichText::new("Connect").strong()).min_size(vec2(120.0, 0.0));
        if ui.add_enabled(ready, button).clicked() || (enter && ready) {
            action = Some(Action::Connect);
        }
        let save = if form.editing.is_some() {
            "Save changes"
        } else {
            "Save"
        };
        if (ui.add_enabled(ready, egui::Button::new(save)))
            .on_hover_text("Keep it in the list, without connecting")
            .clicked()
        {
            action = Some(Action::Save);
        }
    });
    if let Some(status) = &form.status {
        ui.add_space(10.0);
        ui.label(RichText::new(status).color(error_ink(ui.visuals())));
    }
    action
}

/// Shown over the black window until the first picture arrives.
pub fn connecting(root: &mut egui::Ui, sharer: &str) -> Option<Action> {
    let mut action = None;
    egui::Area::new(egui::Id::unique("connecting"))
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .show(root.ctx(), |ui| {
            egui::Frame::window(ui.style())
                .inner_margin(16.0)
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add(egui::Spinner::new());
                        ui.label(format!("Connecting to {sharer}..."));
                        ui.add_space(6.0);
                        if ui.button("Cancel").clicked() {
                            action = Some(Action::Leave);
                        }
                    });
                });
        });
    action
}

/// Asks for a one-time code, for a sharer that lets viewers control it. If the last one
/// was wrong, `left` more guesses are left.
pub fn code_form(
    root: &mut egui::Ui,
    sharer: &str,
    code: &mut String,
    left: Option<u32>,
) -> Option<Action> {
    let mut action = None;
    egui::Area::new(egui::Id::unique("code"))
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .show(root.ctx(), |ui| {
            egui::Frame::window(ui.style())
                .inner_margin(20.0)
                .show(ui, |ui| {
                    ui.set_width(320.0);
                    ui.vertical_centered(|ui| ui.heading("Two-factor code"));
                    ui.add_space(8.0);
                    ui.label(format!(
                        "To join {sharer} as admin, enter the 6-digit code from your \
                         authenticator app."
                    ));
                    ui.add_space(8.0);
                    let field = ui.add(
                        egui::TextEdit::singleline(code)
                            .hint_text("123456")
                            .char_limit(6)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(f32::INFINITY),
                    );
                    code.retain(|c| c.is_ascii_digit());
                    if !field.has_focus() {
                        field.request_focus();
                    }
                    let ready = code.len() == 6;
                    let enter = ui.input(|i| i.key_pressed(Key::Enter));
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        let button = egui::Button::new(RichText::new("Continue").strong());
                        if ui.add_enabled(ready, button).clicked() || (enter && ready) {
                            action = Some(Action::Code(std::mem::take(code)));
                        }
                        if ui.button("Cancel").clicked() {
                            action = Some(Action::Leave);
                        }
                    });
                    if let Some(left) = left {
                        let wrong = match left {
                            0 => "Wrong code, and no more guesses for now".to_owned(),
                            1 => "Wrong code: 1 more guess".to_owned(),
                            n => format!("Wrong code: {n} more guesses"),
                        };
                        ui.add_space(10.0);
                        ui.label(RichText::new(wrong).color(error_ink(ui.visuals())));
                    }
                });
        });
    action
}

/// The panels over the pictures, in the theme's colors: `transparency` percent see-through,
/// on top of the little they always are. Their text stays as it is.
fn panel(visuals: &egui::Visuals, transparency: f32) -> egui::Frame {
    let opacity = 1.0 - transparency.clamp(0.0, 100.0) / 100.0;
    let mut stroke = visuals.window_stroke;
    stroke.color = stroke.color.gamma_multiply(opacity);
    egui::Frame::new()
        .fill(panel_fill(visuals, opacity))
        .stroke(stroke)
        .corner_radius(6.0)
        .inner_margin(egui::Margin::symmetric(10, 7))
}

/// What the panels are filled with, as opaque as `opacity` says (of the most they are).
fn panel_fill(visuals: &egui::Visuals, opacity: f32) -> Color32 {
    let [r, g, b, _] = visuals.window_fill.to_array();
    Color32::from_rgba_unmultiplied(r, g, b, (238.0 * opacity).round() as u8)
}

/// The frame rate and latency, in the top left corner while nothing else of the overlay
/// shows, becoming `transparency` percent see-through.
pub fn stats_corner(root: &mut egui::Ui, text: &str, transparency: u8) {
    egui::Area::new(egui::Id::unique("corner"))
        .anchor(Align2::LEFT_TOP, vec2(10.0, 10.0))
        .interactable(false)
        .show(root.ctx(), |ui| corner_panel(ui, text, transparency));
}

/// The corner's panel: it fades to `transparency` quickly, so it doesn't jump.
fn corner_panel(ui: &mut egui::Ui, text: &str, transparency: u8) {
    let id = egui::Id::unique("corner see-through");
    let now = ui
        .ctx()
        .animate_value_with_time(id, f32::from(transparency), CORNER_FADE);
    let ink = ink(ui.visuals());
    panel(ui.visuals(), now).show(ui, |ui| {
        let text = RichText::new(text).color(ink).monospace();
        ui.add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Extend));
    });
}

/// A square button with a cog on it, as tall as a panel with a line of text.
fn cog_button(ui: &mut egui::Ui) -> egui::Response {
    let side = ui.text_style_height(&egui::TextStyle::Body) + 14.0;
    let (rect, response) = ui.allocate_exact_size(vec2(side, side), Sense::click());
    let visuals = ui.visuals();
    let fill = match response.hovered() {
        true => visuals.widgets.hovered.weak_bg_fill,
        false => panel_fill(visuals, 1.0),
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        6.0,
        fill,
        visuals.window_stroke,
        egui::StrokeKind::Inside,
    );
    let (center, ink) = (rect.center(), ink(visuals));
    let unit = side / 30.0;
    let (body, tip) = (6.0 * unit, 9.6 * unit);
    for tooth in 0..8 {
        let angle = tooth as f32 * std::f32::consts::TAU / 8.0;
        let out = vec2(angle.cos(), angle.sin());
        let across = vec2(-out.y, out.x);
        let corners = [
            center + out * (body - unit) + across * 2.1 * unit,
            center + out * tip + across * 1.5 * unit,
            center + out * tip - across * 1.5 * unit,
            center + out * (body - unit) - across * 2.1 * unit,
        ];
        painter.add(egui::Shape::convex_polygon(
            corners.to_vec(),
            ink,
            egui::Stroke::NONE,
        ));
    }
    painter.circle_filled(center, body, ink);
    painter.circle_filled(center, 2.6 * unit, fill);
    response
}

/// A small × in the top right corner of `rect`, which closes what's there.
fn close_button(ui: &mut egui::Ui, rect: egui::Rect) -> egui::Response {
    let side = 22.0;
    let at = egui::Rect::from_min_size(
        Pos2::new(rect.right() - side - 6.0, rect.top() + 6.0),
        vec2(side, side),
    );
    let response = ui.interact(at, egui::Id::unique("close options"), Sense::click());
    let visuals = ui.visuals();
    if response.hovered() {
        ui.painter()
            .rect_filled(at, 4.0, visuals.widgets.hovered.weak_bg_fill);
    }
    let stroke = egui::Stroke::new(1.6, visuals.widgets.inactive.fg_stroke.color);
    let x = at.shrink(7.0);
    ui.painter()
        .line_segment([x.left_top(), x.right_bottom()], stroke);
    ui.painter()
        .line_segment([x.right_top(), x.left_bottom()], stroke);
    response
}

/// Shown over the pictures: the options and `status`, or a button that opens them, with
/// `hint` beside it; and where the pictures come from, and who's watching (`info`), with
/// their menus (of which `menu` is doing something).
pub fn overlay(
    root: &mut egui::Ui,
    open: &mut bool,
    options: &mut Options,
    status: &[String],
    hint: Option<&str>,
    info: &Info,
    menu: &mut Option<MemberMenu>,
) -> Option<Action> {
    let mut action = None;
    egui::Area::new(egui::Id::unique("where"))
        .anchor(Align2::LEFT_TOP, vec2(10.0, 10.0))
        .show(root.ctx(), |ui| {
            if let Some(text) = &info.corner {
                // Not see-through while the mouse and keyboard are the window's.
                corner_panel(ui, text, 0);
                ui.add_space(6.0);
            }
            panel(ui.visuals(), 0.0).show(ui, |ui| {
                ui.visuals_mut().override_text_color = Some(ink(ui.visuals()));
                action = where_from(ui, info, menu);
            });
        });
    egui::Area::new(egui::Id::unique("overlay"))
        .anchor(Align2::RIGHT_TOP, vec2(-10.0, 10.0))
        .show(root.ctx(), |ui| {
            if !*open {
                // The hint to the left of the button (the options say it too).
                ui.horizontal(|ui| {
                    if let Some(hint) = hint {
                        let ink = ink(ui.visuals());
                        panel(ui.visuals(), 0.0).show(ui, |ui| {
                            let hint = RichText::new(hint).color(ink);
                            ui.add(egui::Label::new(hint).wrap_mode(egui::TextWrapMode::Extend));
                        });
                        ui.add_space(2.0);
                    }
                    *open = cog_button(ui).on_hover_text("Options (F1)").clicked();
                });
                return;
            }
            let window = egui::Frame::window(ui.style())
                .inner_margin(14.0)
                .show(ui, |ui| {
                    ui.set_width(220.0);
                    ui.heading("Options");
                    ui.add_space(8.0);
                    ui.checkbox(&mut options.audio, "Play audio");
                    ui.add_space(8.0);
                    ui.checkbox(&mut options.game_mode, "Game mode")
                        .on_hover_text(
                            "For games: every frame, as soon as it can be, in plain color (which \
                         games hardly look different in, and which is quicker to send). While \
                         you control the sharer and a game hides its pointer, the mouse's \
                         motion goes to the game, for games that turn with the mouse.",
                        );
                    ui.add_space(8.0);
                    let (game, quality) = (options.game_mode, &mut options.quality);
                    let for_games = "Game mode takes every frame, in plain color";
                    egui::Grid::new("quality").num_columns(2).show(ui, |ui| {
                        choice(ui, "Resolution", &mut quality.lines, RESOLUTIONS, None);
                        let fps = &mut quality.fps;
                        choice(ui, "Frame rate", fps, RATES, game.then_some(for_games));
                        choice(ui, "Bitrate", &mut quality.kbps, BITRATES, None);
                    });
                    ui.add_space(4.0);
                    ui.add_enabled(
                        !game,
                        egui::Checkbox::new(&mut quality.full_color, "Full color"),
                    )
                    .on_hover_text("Sharper colored text, but more work to decode")
                    .on_disabled_hover_text(for_games);
                    ui.add_space(8.0);
                    ui.checkbox(&mut options.full_screen, "Full screen")
                        .on_hover_text("F11, or a double click");
                    ui.checkbox(&mut options.show_stats, "Frame rate and latency")
                        .on_hover_text(
                            "In the corner: pictures shown a second, and about how long they \
                             take from the sharer's screen to yours",
                        );
                    ui.add_enabled_ui(options.show_stats, |ui| {
                        ui.horizontal(|ui| {
                            ui.add_space(24.0);
                            ui.add(
                                egui::Slider::new(&mut options.corner_transparency, 0..=100)
                                    .trailing_fill(true)
                                    .suffix("%")
                                    .text("see-through"),
                            )
                            .on_hover_text(
                                "How much of the picture shows through the corner's \
                                 background while the mouse and keyboard are the sharer's \
                                 (its text stays as it is)",
                            );
                        });
                    });
                    ui.checkbox(&mut options.local_cursor, "My own pointer")
                        .on_hover_text(
                            "While you control the sharer, your pointer shows, shaped as the \
                             sharer's, without waiting for the pictures (if the sharer can tell \
                             its shape). Off, the sharer's pointer shows where the sharer has it.",
                        );
                    ui.separator();
                    if let Some(hint) = hint {
                        ui.label(hint);
                    }
                    for line in status {
                        ui.label(line);
                    }
                    ui.add_space(8.0);
                    ui.vertical_centered(|ui| {
                        if ui.button("Disconnect").clicked() {
                            action = Some(Action::Leave);
                        }
                    });
                });
            if close_button(ui, window.response.rect)
                .on_hover_text("F1")
                .clicked()
            {
                *open = false;
            }
            ui.ctx().request_repaint_after(STATUS_INTERVAL);
        });
    action
}

/// What the list calls a viewer: the name given to its device, else where it is (if this
/// viewer may know), else its number.
fn label_of(member: &Member, name: Option<&str>) -> String {
    match (name, member.addr) {
        (Some(name), _) => name.to_owned(),
        (None, Some(addr)) => addr.to_string(),
        (None, None) => format!("Viewer {}", member.number),
    }
}

/// Where the pictures come from, and who's watching them. A right click on a viewer opens
/// its menu: to name its device (which only this viewer sees), and, for the admin, to lend
/// it control or take that back, or to kick it out.
fn where_from(ui: &mut egui::Ui, info: &Info, menu: &mut Option<MemberMenu>) -> Option<Action> {
    let mut action = None;
    if let Some(alias) = info.alias {
        ui.label(RichText::new(alias).strong());
    }
    ui.label(&info.address);
    if info.members.is_empty() {
        return None;
    }
    ui.add_space(6.0);
    let (ink, faint) = (ink(ui.visuals()), faint_ink(ui.visuals()));
    let notice = notice_ink(ui.visuals());
    ui.label(RichText::new("Watching").small().color(faint));
    for (member, name) in &info.members {
        let label = label_of(member, *name);
        let mut job = egui::text::LayoutJob::default();
        let style = ui.style().clone();
        let mut append = |text: RichText| {
            text.append_to(
                &mut job,
                &style,
                egui::FontSelection::Default,
                egui::Align::Center,
            );
        };
        append(RichText::new(&label).color(ink));
        if name.is_some()
            && let Some(addr) = member.addr
        {
            append(RichText::new(format!("  {addr}")).color(faint));
        }
        if member.you {
            append(RichText::new("  (you)").color(faint));
        }
        if member.admin {
            append(RichText::new("  admin").color(faint));
        }
        if member.control {
            append(RichText::new("  • has input").color(notice));
        }
        let manages = info.admin && !member.you;
        let response = ui
            .add(
                egui::Label::new(job)
                    .sense(Sense::click())
                    .wrap_mode(egui::TextWrapMode::Extend),
            )
            .on_hover_text(match manages {
                true => "Right-click to rename, lend control, or kick",
                false => "Right-click to rename",
            });
        // A fresh menu each time.
        if response.secondary_clicked() {
            *menu = None;
        }
        egui::Popup::context_menu(&response)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.visuals_mut().override_text_color = None;
                match menu {
                    // Pages of their own, wider than the menu (and not justified, as its
                    // labels are).
                    Some(MemberMenu::Naming(device, text)) if *device == member.device => {
                        ui.vertical(|ui| {
                            ui.set_width(220.0);
                            ui.label("Name (only you see it)");
                            let field =
                                ui.add(egui::TextEdit::singleline(text).desired_width(220.0));
                            if !field.has_focus() && !field.lost_focus() {
                                field.request_focus();
                            }
                            let enter =
                                field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                            ui.horizontal(|ui| {
                                if ui.button("Save").clicked() || enter {
                                    action = Some(Action::Name(*device, std::mem::take(text)));
                                }
                                if ui.button("Forget the name").clicked() {
                                    action = Some(Action::Name(*device, String::new()));
                                }
                            });
                            let note = "It stays with the device when its address changes.";
                            ui.label(RichText::new(note).small());
                        });
                    }
                    Some(MemberMenu::Kicking(number)) if *number == member.number => {
                        ui.vertical(|ui| {
                            ui.set_width(240.0);
                            ui.label(format!(
                                "Kick {label} out? Its device won't get back in (until it's \
                                 taken off the sharer's banned.txt)."
                            ));
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                let kick = RichText::new("Kick out").color(error_ink(ui.visuals()));
                                if ui.button(kick).clicked() {
                                    action = Some(Action::Order(Command::Kick(member.number)));
                                }
                                if ui.button("Cancel").clicked() {
                                    ui.close();
                                }
                            });
                        });
                    }
                    _ => {
                        if ui.button("Rename").clicked() {
                            *menu = Some(MemberMenu::Naming(
                                member.device,
                                name.unwrap_or_default().to_owned(),
                            ));
                        }
                        if manages {
                            let lend = match member.control {
                                true => ("Take control back", Command::TakeBack),
                                false => ("Give control", Command::Lend(member.number)),
                            };
                            if ui.button(lend.0).clicked() {
                                action = Some(Action::Order(lend.1));
                            }
                            if ui.button("Kick").clicked() {
                                *menu = Some(MemberMenu::Kicking(member.number));
                            }
                        }
                    }
                }
                if action.is_some() {
                    ui.close();
                }
            });
    }
    if action.is_some() {
        *menu = None;
    }
    action
}

/// A row of the options: a limit to choose, unless something else decides it (and says
/// why).
fn choice<T: Copy + PartialEq + ToString>(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut T,
    choices: &[(T, &str)],
    decided: Option<&str>,
) {
    ui.label(label);
    let known = choices.iter().find(|(choice, _)| choice == value);
    let text = known.map_or_else(|| value.to_string(), |(_, text)| (*text).to_owned());
    let combo = ui.add_enabled_ui(decided.is_none(), |ui| {
        egui::ComboBox::from_id_salt(label)
            .width(110.0)
            .selected_text(text)
            .show_ui(ui, |ui| {
                for (choice, text) in choices {
                    ui.selectable_value(value, *choice, *text);
                }
            });
    });
    if let Some(why) = decided {
        combo.response.on_disabled_hover_text(why);
    }
    ui.end_row();
}
