//! Viewers' game controllers, each a virtual Xbox 360 controller here: the kind that games,
//! Steam and Proton take without being told anything about it. Each viewer's controllers are
//! their own (two viewers with one each are players one and two). It has the buttons, sticks
//! and triggers the kernel's own driver for one (xpad) gives, with its ids, so programs that
//! know that controller map it right; and it rumbles, which goes back to the viewer.
//!
//! What a viewer holds stays held until it says otherwise, so a controller lets go by itself
//! once its viewer goes quiet (it tells what's held again and again while anything is) and
//! takes it up again once it's heard from.

use super::uinput::{Axis, BUS_USB, Device, EV_ABS, EV_FF, EV_KEY, Id, Spec, iow, iowr};
use anyhow::Result;
use common::{
    input::{MAX_PADS, Pad},
    proto::Motors,
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

// From linux/input-event-codes.h.
const BTN_A: u16 = 0x130;
const BTN_B: u16 = 0x131;
const BTN_X: u16 = 0x133;
const BTN_Y: u16 = 0x134;
const BTN_TL: u16 = 0x136;
const BTN_TR: u16 = 0x137;
const BTN_SELECT: u16 = 0x13a;
const BTN_START: u16 = 0x13b;
const BTN_MODE: u16 = 0x13c;
const BTN_THUMBL: u16 = 0x13d;
const BTN_THUMBR: u16 = 0x13e;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const ABS_Z: u16 = 2;
const ABS_RX: u16 = 3;
const ABS_RY: u16 = 4;
const ABS_RZ: u16 = 5;
const ABS_HAT0X: u16 = 0x10;
const ABS_HAT0Y: u16 = 0x11;
const FF_RUMBLE: u16 = 0x50;
const FF_GAIN: u16 = 0x60;

// From linux/uinput.h.
const EV_UINPUT: u16 = 0x0101;
const UI_FF_UPLOAD: u16 = 1;
const UI_FF_ERASE: u16 = 2;
const UI_BEGIN_FF_UPLOAD: u64 = iowr(200, size_of::<libc::uinput_ff_upload>());
const UI_END_FF_UPLOAD: u64 = iow(201, size_of::<libc::uinput_ff_upload>());
const UI_BEGIN_FF_ERASE: u64 = iowr(202, size_of::<libc::uinput_ff_erase>());
const UI_END_FF_ERASE: u64 = iow(203, size_of::<libc::uinput_ff_erase>());

/// A wired Xbox 360 controller.
const XBOX_360: Id = Id {
    bus: BUS_USB,
    vendor: 0x045e,
    product: 0x028e,
    version: 0x0114,
};

/// Its buttons, by ours.
const BUTTONS: [(u32, u16); 11] = [
    (Pad::A, BTN_A),
    (Pad::B, BTN_B),
    (Pad::X, BTN_X),
    (Pad::Y, BTN_Y),
    (Pad::LEFT_SHOULDER, BTN_TL),
    (Pad::RIGHT_SHOULDER, BTN_TR),
    (Pad::BACK, BTN_SELECT),
    (Pad::START, BTN_START),
    (Pad::GUIDE, BTN_MODE),
    (Pad::LEFT_STICK, BTN_THUMBL),
    (Pad::RIGHT_STICK, BTN_THUMBR),
];

/// Its axes, in the order [`axes`] gives them: the sticks, the triggers, the D-pad.
const AXES: [Axis; 8] = [
    stick(ABS_X),
    stick(ABS_Y),
    stick(ABS_RX),
    stick(ABS_RY),
    trigger(ABS_Z),
    trigger(ABS_RZ),
    hat(ABS_HAT0X),
    hat(ABS_HAT0Y),
];

const fn stick(code: u16) -> Axis {
    Axis {
        code,
        min: -32768,
        max: 32767,
        fuzz: 16,
        flat: 128,
    }
}

/// How far a trigger goes, from 0.
const TRIGGER_MAX: i32 = 255;

const fn trigger(code: u16) -> Axis {
    Axis {
        code,
        min: 0,
        max: TRIGGER_MAX,
        fuzz: 0,
        flat: 0,
    }
}

const fn hat(code: u16) -> Axis {
    Axis {
        code,
        min: -1,
        max: 1,
        fuzz: 0,
        flat: 0,
    }
}

/// Rumble effects a game may have at once.
const MOST_EFFECTS: u32 = 16;

/// How long a viewer can be quiet while holding something before its controllers let go.
/// It tells what it holds every 50 ms, so that's a good many lost in a row.
pub const SILENCE: Duration = Duration::from_millis(500);

/// How often a controller looks for what games ask of it, and how its rumble changes.
const TICK: Duration = Duration::from_millis(10);

/// How often a viewer is told again how hard a controller rumbles, while it does: it stops
/// by itself a little after the last time.
pub const RUMBLE_RETELL: Duration = Duration::from_millis(100);

/// What a controller's device says for what's held: (type, code, value) events.
fn axes(pad: &Pad) -> [i32; 8] {
    let [lx, ly, rx, ry] = pad.sticks.map(i32::from);
    let [lt, rt] = (pad.triggers).map(|t| (i32::from(t.max(0)) * TRIGGER_MAX + 16383) / 32767);
    let held = |button| i32::from(pad.buttons & button != 0);
    let across = held(Pad::RIGHT) - held(Pad::LEFT);
    let down = held(Pad::DOWN) - held(Pad::UP);
    [lx, ly, rx, ry, lt, rt, across, down]
}

/// The events that change what a controller's device tells from `from` to `to`.
fn events(from: &Pad, to: &Pad) -> Vec<(u16, u16, i32)> {
    let mut events = Vec::new();
    for (button, code) in BUTTONS {
        if (from.buttons ^ to.buttons) & button != 0 {
            events.push((EV_KEY, code, i32::from(to.buttons & button != 0)));
        }
    }
    for ((axis, was), is) in AXES.iter().zip(axes(from)).zip(axes(to)) {
        if was != is {
            events.push((EV_ABS, axis.code, is));
        }
    }
    events
}

/// Each viewer's game controllers, by session.
#[derive(Default)]
pub struct Pads {
    viewers: HashMap<u64, Held>,
}

/// A viewer's game controllers.
struct Held {
    pads: [Option<Gamepad>; MAX_PADS],
    viewer: Arc<Holder>,
}

/// Tells a viewer how hard its controllers rumble.
pub type Tell = Box<dyn Fn(&Motors) + Send + Sync>;

/// What a viewer's controllers share with the threads that look after them.
struct Holder {
    /// When the viewer was last heard from.
    heard: Mutex<Instant>,
    /// How hard each rumbles.
    motors: Mutex<Motors>,
    tell: Tell,
}

impl Holder {
    /// The controller in `slot` rumbles this hard now (or still).
    fn rumble(&self, slot: usize, strength: [u16; 2]) {
        let mut motors = self.motors.lock().unwrap();
        motors[slot] = strength;
        (self.tell)(&motors);
    }
}

impl Pads {
    /// The game controller in a viewer's `slot` holds `pad` now (`None`: it's gone). A new
    /// one tells the viewer how hard it rumbles with what `tell` makes. Returns whether a
    /// controller came or went.
    pub fn set(
        &mut self,
        viewer: u64,
        slot: u8,
        pad: Option<Pad>,
        tell: impl FnOnce() -> Tell,
    ) -> Result<bool> {
        let slot = usize::from(slot);
        if slot >= MAX_PADS {
            return Ok(false);
        }
        let held = self.viewers.entry(viewer).or_insert_with(|| Held {
            pads: Default::default(),
            viewer: Arc::new(Holder {
                heard: Mutex::new(Instant::now()),
                motors: Mutex::default(),
                tell: tell(),
            }),
        });
        let changed = held.pads[slot].is_some() != pad.is_some();
        match pad {
            None => held.pads[slot] = None,
            Some(pad) => {
                if held.pads[slot].is_none() {
                    held.pads[slot] = Some(Gamepad::new(slot, held.viewer.clone())?);
                }
                if let Some(gamepad) = &held.pads[slot] {
                    gamepad.hold(pad)?;
                }
            }
        }
        if held.pads.iter().all(Option::is_none) {
            self.viewers.remove(&viewer);
        }
        Ok(changed)
    }

    /// The viewer was heard from: its controllers hold what it holds (again).
    pub fn heard(&self, viewer: u64) {
        if let Some(held) = self.viewers.get(&viewer) {
            *held.viewer.heard.lock().unwrap() = Instant::now();
            for gamepad in held.pads.iter().flatten() {
                let _ = gamepad.show();
            }
        }
    }

    /// A viewer's controllers go (it left).
    pub fn unplug(&mut self, viewer: u64) {
        self.viewers.remove(&viewer);
    }

    /// Everyone's go.
    pub fn unplug_all(&mut self) {
        self.viewers.clear();
    }

    /// How many there are, of everyone's.
    #[cfg(test)]
    fn count(&self) -> usize {
        let pads = self
            .viewers
            .values()
            .flat_map(|held| held.pads.iter().flatten());
        pads.count()
    }
}

/// One controller, for as long as it lives.
struct Gamepad {
    shared: Arc<Shared>,
    thread: Option<thread::JoinHandle<()>>,
}

/// What a controller shares with its thread.
struct Shared {
    device: Device,
    /// What the viewer holds, and what the device tells (nothing, while the viewer is
    /// quiet).
    state: Mutex<(Pad, Pad)>,
    stop: AtomicBool,
}

impl Gamepad {
    fn new(slot: usize, viewer: Arc<Holder>) -> Result<Self> {
        let name = format!("remdes Xbox 360 controller {}", slot + 1);
        let keys = BUTTONS.map(|(_, code)| code);
        let device = Device::new(&Spec {
            name: &name,
            id: XBOX_360,
            keys: &keys,
            rels: &[],
            axes: &AXES,
            effects: &[FF_RUMBLE, FF_GAIN],
            most_effects: MOST_EFFECTS,
        })?;
        let shared = Arc::new(Shared {
            device,
            state: Mutex::default(),
            stop: AtomicBool::new(false),
        });
        let looked_after = shared.clone();
        let thread = thread::Builder::new()
            .name(format!("pad {}", slot + 1))
            .spawn(move || look_after(&looked_after, slot, &viewer))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// The viewer holds this now.
    fn hold(&self, pad: Pad) -> Result<()> {
        let mut state = self.shared.state.lock().unwrap();
        state.0 = pad;
        self.shared.show(&mut state)
    }

    /// Tells what the viewer holds, if it doesn't already.
    fn show(&self) -> Result<()> {
        self.shared.show(&mut self.shared.state.lock().unwrap())
    }
}

impl Shared {
    fn show(&self, state: &mut (Pad, Pad)) -> Result<()> {
        self.tell(state, state.0)
    }

    /// Makes the device tell `pad`.
    fn tell(&self, state: &mut (Pad, Pad), pad: Pad) -> Result<()> {
        let events = events(&state.1, &pad);
        state.1 = pad;
        if events.is_empty() {
            return Ok(());
        }
        self.device.send(&events)
    }
}

impl Drop for Gamepad {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A rumble a game uploaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Effect {
    strength: [u16; 2],
    /// How long it plays each time (`None`: until it's stopped).
    length: Option<Duration>,
    delay: Duration,
}

/// When a playing effect starts and stops (`None`: when it's stopped).
#[derive(Clone, Copy, Debug)]
struct Playing {
    from: Instant,
    until: Option<Instant>,
}

/// The rumble effects a game uploaded to a controller, and which play.
#[derive(Default)]
struct Rumble {
    effects: HashMap<i16, Effect>,
    playing: HashMap<i16, Playing>,
    /// How much of their strength they get, out of `u16::MAX` (`None`: all).
    gain: Option<u16>,
}

impl Rumble {
    /// The game plays the effect `id` this many times from now (0: stops it).
    fn play(&mut self, id: i16, times: i32, now: Instant) {
        let Some(effect) = self.effects.get(&id).filter(|_| times > 0) else {
            self.playing.remove(&id);
            return;
        };
        let from = now + effect.delay;
        let until = (effect.length).map(|length| from + length * times.unsigned_abs());
        self.playing.insert(id, Playing { from, until });
    }

    /// How hard it rumbles now: all that plays, together.
    fn strength(&mut self, now: Instant) -> [u16; 2] {
        self.playing
            .retain(|_, p| p.until.is_none_or(|until| until > now));
        let gain = u64::from(self.gain.unwrap_or(u16::MAX));
        let mut sum = [0u64; 2];
        for (id, playing) in &self.playing {
            if let Some(effect) = self.effects.get(id).filter(|_| playing.from <= now) {
                for (sum, motor) in sum.iter_mut().zip(effect.strength) {
                    *sum += u64::from(motor);
                }
            }
        }
        sum.map(|sum| (sum * gain / u64::from(u16::MAX)).min(u64::from(u16::MAX)) as u16)
    }

    /// Takes the effect a game uploads (only rumble), and tells the kernel how that went.
    fn upload(&mut self, fd: i32, request: u32) {
        // SAFETY: plain data.
        let mut upload: libc::uinput_ff_upload = unsafe { std::mem::zeroed() };
        upload.request_id = request;
        // SAFETY: a pointer to the struct the request takes.
        if unsafe { libc::ioctl(fd, UI_BEGIN_FF_UPLOAD as _, &mut upload) } < 0 {
            return;
        }
        let effect = &upload.effect;
        upload.retval = if effect.type_ == FF_RUMBLE {
            // The union starts with struct ff_rumble_effect: the strong motor, the weak one.
            let bytes = effect.u[0].to_ne_bytes();
            let strong = u16::from_ne_bytes([bytes[0], bytes[1]]);
            let weak = u16::from_ne_bytes([bytes[2], bytes[3]]);
            let ms = |ms: u16| Duration::from_millis(ms.into());
            let length = effect.replay.length;
            let uploaded = Effect {
                strength: [strong, weak],
                length: (length != 0).then(|| ms(length)),
                delay: ms(effect.replay.delay),
            };
            self.effects.insert(effect.id, uploaded);
            0
        } else {
            -libc::EINVAL
        };
        // SAFETY: as above.
        unsafe { libc::ioctl(fd, UI_END_FF_UPLOAD as _, &upload) };
    }

    /// Lets go of the effect a game erases.
    fn erase(&mut self, fd: i32, request: u32) {
        // SAFETY: plain data.
        let mut erase: libc::uinput_ff_erase = unsafe { std::mem::zeroed() };
        erase.request_id = request;
        // SAFETY: a pointer to the struct the request takes.
        if unsafe { libc::ioctl(fd, UI_BEGIN_FF_ERASE as _, &mut erase) } < 0 {
            return;
        }
        let id = erase.effect_id as i16;
        self.effects.remove(&id);
        self.playing.remove(&id);
        erase.retval = 0;
        // SAFETY: as above.
        unsafe { libc::ioctl(fd, UI_END_FF_ERASE as _, &erase) };
    }
}

/// Answers what games ask of a controller, tells its viewer how hard it rumbles, and lets go
/// of what it holds while its viewer is quiet, until it's to stop.
fn look_after(shared: &Shared, slot: usize, viewer: &Holder) {
    let fd = shared.device.fd();
    let mut rumble = Rumble::default();
    // How hard the viewer was told it rumbles, and when.
    let mut told: Option<([u16; 2], Instant)> = None;
    // SAFETY: plain data.
    let mut events: [libc::input_event; 16] = unsafe { std::mem::zeroed() };
    while !shared.stop.load(Ordering::Relaxed) {
        let mut wait = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd, which lives through the call.
        unsafe { libc::poll(&mut wait, 1, TICK.as_millis() as i32) };
        loop {
            // SAFETY: reads whole events into the buffer, which has room for that many.
            let read = unsafe { libc::read(fd, events.as_mut_ptr().cast(), size_of_val(&events)) };
            let Ok(read) = usize::try_from(read) else {
                break;
            };
            if read == 0 {
                break;
            }
            let now = Instant::now();
            for event in &events[..read / size_of::<libc::input_event>()] {
                match (event.type_, event.code) {
                    (EV_UINPUT, UI_FF_UPLOAD) => rumble.upload(fd, event.value as u32),
                    (EV_UINPUT, UI_FF_ERASE) => rumble.erase(fd, event.value as u32),
                    (EV_FF, FF_GAIN) => rumble.gain = Some(event.value.clamp(0, 0xffff) as u16),
                    (EV_FF, id) => rumble.play(id as i16, event.value, now),
                    _ => {}
                }
            }
        }
        if viewer.heard.lock().unwrap().elapsed() > SILENCE {
            let mut state = shared.state.lock().unwrap();
            let _ = shared.tell(&mut state, Pad::default());
        }
        let now = Instant::now();
        let strength = rumble.strength(now);
        let due = match told {
            None => strength != [0; 2],
            Some((was, at)) => was != strength || (strength != [0; 2] && now - at >= RUMBLE_RETELL),
        };
        if due {
            viewer.rumble(slot, strength);
            told = Some((strength, now));
        }
    }
    if told.is_some_and(|(strength, _)| strength != [0; 2]) {
        viewer.rumble(slot, [0; 2]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        io::Read,
        os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    };

    #[test]
    fn what_is_held_becomes_events() {
        let idle = Pad::default();
        assert!(events(&idle, &idle).is_empty());
        let held = Pad {
            buttons: Pad::A | Pad::GUIDE | Pad::LEFT | Pad::UP,
            sticks: [-32768, 32767, 0, 100],
            triggers: [32767, 16384],
        };
        let mut told = events(&idle, &held);
        told.sort_unstable();
        assert_eq!(
            told,
            [
                (EV_KEY, BTN_A, 1),
                (EV_KEY, BTN_MODE, 1),
                (EV_ABS, ABS_X, -32768),
                (EV_ABS, ABS_Y, 32767),
                (EV_ABS, ABS_Z, 255),
                (EV_ABS, ABS_RY, 100),
                (EV_ABS, ABS_RZ, 128),
                (EV_ABS, ABS_HAT0X, -1),
                (EV_ABS, ABS_HAT0Y, -1),
            ]
        );
        // Letting go tells only what changes back.
        let mut back = events(&held, &idle);
        back.sort_unstable();
        assert_eq!(back.len(), told.len());
        assert!(back.iter().all(|&(.., value)| value == 0));
    }

    #[test]
    fn rumbles_add_up_and_end() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut rumble = Rumble::default();
        let strong = Effect {
            strength: [40000, 0],
            length: Some(ms(100)),
            delay: Duration::ZERO,
        };
        let weak = Effect {
            strength: [30000, 20000],
            length: None,
            delay: ms(50),
        };
        rumble.effects.insert(0, strong);
        rumble.effects.insert(1, weak);
        assert_eq!(rumble.strength(start), [0, 0]);
        rumble.play(0, 2, start);
        rumble.play(1, 1, start);
        assert_eq!(rumble.strength(start), [40000, 0]);
        // Together they'd be too strong.
        assert_eq!(rumble.strength(start + ms(60)), [65535, 20000]);
        // Twice 100 ms, then only the one with no end.
        assert_eq!(rumble.strength(start + ms(201)), [30000, 20000]);
        rumble.gain = Some(u16::MAX / 2);
        assert_eq!(rumble.strength(start + ms(300)), [14999, 9999]);
        rumble.play(1, 0, start + ms(300));
        assert_eq!(rumble.strength(start + ms(300)), [0, 0]);
        // Effects that weren't uploaded don't play.
        rumble.play(7, 1, start);
        assert!(rumble.playing.is_empty());
    }

    #[test]
    fn ioctls_are_the_headers() {
        assert_eq!(size_of::<libc::uinput_ff_upload>(), 104);
        assert_eq!(UI_BEGIN_FF_UPLOAD, 0xc068_55c8);
        assert_eq!(UI_END_FF_UPLOAD, 0x4068_55c9);
        assert_eq!(UI_BEGIN_FF_ERASE, 0xc00c_55ca);
        assert_eq!(UI_END_FF_ERASE, 0x400c_55cb);
    }

    /// Where a device by this name is, in /dev/input.
    fn event_device(name: &str) -> String {
        let devices = std::fs::read_to_string("/proc/bus/input/devices").unwrap();
        let device = devices
            .split("\n\n")
            .find(|d| d.contains(&format!("Name=\"{name}\"")))
            .unwrap_or_else(|| panic!("no {name}"));
        let event = device
            .split(['=', ' ', '\n'])
            .find(|w| w.starts_with("event"))
            .unwrap();
        format!("/dev/input/{event}")
    }

    /// What `EVIOCSFF` takes, as a game would ask for a rumble.
    const EVIOCSFF: u64 = 1 << 30 | (size_of::<libc::ff_effect>() as u64) << 16 | 0x4580;

    /// Makes a controller for a viewer, as a game sees it: udev takes it as a joystick that
    /// the user here may read, its buttons and sticks come through, and a rumble the game
    /// plays goes back to the viewer. It's what Steam and games would see, so it presses
    /// nothing that does anything outside a game (not the Guide button).
    #[test]
    #[ignore = "makes a game controller on this computer"]
    fn a_controller_is_a_controller_to_games() {
        let told: Arc<Mutex<Vec<Motors>>> = Arc::default();
        let mut pads = Pads::default();
        let held = Pad {
            buttons: Pad::A,
            sticks: [1000, -2000, 0, 0],
            triggers: [0, 32767],
        };
        let tells = told.clone();
        let tell = move || -> Tell {
            Box::new(move |motors: &Motors| tells.lock().unwrap().push(*motors))
        };
        assert!(pads.set(7, 2, Some(Pad::default()), tell.clone()).unwrap());
        assert_eq!(pads.count(), 1);
        thread::sleep(Duration::from_millis(500));
        let path = event_device("remdes Xbox 360 controller 3");
        let info = std::process::Command::new("udevadm")
            .args(["info", &path])
            .output()
            .unwrap();
        let info = String::from_utf8_lossy(&info.stdout);
        eprintln!(
            "{path}: {:?}",
            info.lines()
                .filter(|l| l.contains("ID_"))
                .collect::<Vec<_>>()
        );
        assert!(
            info.contains("ID_INPUT_JOYSTICK=1"),
            "not taken as a joystick"
        );
        // As a game: open it, see what's held, rumble.
        let mut game = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();
        pads.heard(7);
        assert!(!pads.set(7, 2, Some(held), tell.clone()).unwrap());
        thread::sleep(Duration::from_millis(50));
        // SAFETY: plain data.
        let mut seen: [libc::input_event; 32] = unsafe { std::mem::zeroed() };
        // SAFETY: reads whole events into the buffer.
        let read = unsafe {
            libc::read(
                game.as_raw_fd(),
                seen.as_mut_ptr().cast(),
                size_of_val(&seen),
            )
        };
        let seen: Vec<_> = seen[..read as usize / size_of::<libc::input_event>()]
            .iter()
            .filter(|e| e.type_ != 0)
            .map(|e| (e.type_, e.code, e.value))
            .collect();
        eprintln!("the game saw {seen:?}");
        for event in [
            (EV_KEY, BTN_A, 1),
            (EV_ABS, ABS_X, 1000),
            (EV_ABS, ABS_Y, -2000),
            (EV_ABS, ABS_RZ, 255),
        ] {
            assert!(seen.contains(&event), "{event:?} didn't come through");
        }
        // A rumble, as SDL asks for one: strong 0x8000, weak 0x4000, for 300 ms.
        // SAFETY: plain data.
        let mut effect: libc::ff_effect = unsafe { std::mem::zeroed() };
        effect.type_ = FF_RUMBLE;
        effect.id = -1;
        effect.replay.length = 300;
        effect.u[0] = 0x8000 | 0x4000 << 16;
        // SAFETY: a pointer to the struct the request takes; the kernel fills in the id.
        let done = unsafe { libc::ioctl(game.as_raw_fd(), EVIOCSFF as _, &mut effect) };
        assert!(done >= 0, "uploading: {}", std::io::Error::last_os_error());
        let mut play = |value: i32| {
            // SAFETY: plain data.
            let mut event: libc::input_event = unsafe { std::mem::zeroed() };
            (event.type_, event.code, event.value) = (EV_FF, effect.id as u16, value);
            // SAFETY: the struct is plain data.
            let bytes = unsafe {
                std::slice::from_raw_parts((&raw const event).cast::<u8>(), size_of_val(&event))
            };
            std::io::Write::write_all(&mut game, bytes).unwrap();
        };
        play(1);
        thread::sleep(Duration::from_millis(500));
        let motors = told.lock().unwrap().clone();
        eprintln!(
            "the viewer was told {} times: {:?} ... {:?}",
            motors.len(),
            motors.first(),
            motors.last()
        );
        assert_eq!(motors.first().map(|m| m[2]), Some([0x8000, 0x4000]));
        // Told again while it rumbles, then that it stopped.
        assert!(motors.len() >= 3, "told {} times", motors.len());
        assert_eq!(motors.last().map(|m| m[2]), Some([0, 0]));
        // Quiet viewers let go; heard again, they hold it again.
        let mut drain = || {
            let mut buf = [0u8; 24 * 64];
            let read = game.read(&mut buf).unwrap_or(0);
            let events: Vec<_> = buf[..read]
                .as_chunks::<24>()
                .0
                .iter()
                .map(|e| {
                    let at = |i: usize| u16::from_ne_bytes([e[i], e[i + 1]]);
                    (
                        at(16),
                        at(18),
                        i32::from_ne_bytes([e[20], e[21], e[22], e[23]]),
                    )
                })
                .filter(|&(kind, ..)| kind == EV_KEY || kind == EV_ABS)
                .collect::<Vec<_>>();
            events
        };
        pads.heard(7);
        let _ = drain();
        thread::sleep(SILENCE / 2);
        assert_eq!(drain(), [], "it let go too soon");
        thread::sleep(SILENCE / 2 + Duration::from_millis(100));
        let let_go = drain();
        eprintln!("quiet: {let_go:?}");
        assert!(
            let_go.contains(&(EV_KEY, BTN_A, 0)),
            "a quiet viewer's controller didn't let go"
        );
        pads.heard(7);
        thread::sleep(Duration::from_millis(20));
        let back = drain();
        eprintln!("heard again: {back:?}");
        assert!(
            back.contains(&(EV_KEY, BTN_A, 1)),
            "it didn't hold it again"
        );
        pads.heard(7);
        pads.unplug(7);
        assert_eq!(pads.count(), 0);
    }
}
