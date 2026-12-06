//! Acts on the computer as a keyboard and a mouse would: through virtual devices that the
//! kernel makes (uinput), which the desktop takes like any others, even on its lock screen.
//! The pointer is put where the viewer has it by one that tells positions; games that take
//! the mouse go by motion, which another one tells.
//! Game controllers come as Xbox 360 controllers (see [`super::pad`]).
//! Needs write access to /dev/uinput, which udev gives the user at the computer on most
//! systems (Steam's rules do, for instance).

use super::pad::Pads;
use anyhow::{Context, Result};
use common::input::{Action, Button, Press};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::Write,
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::OpenOptionsExt,
    },
};

// From linux/input-event-codes.h.
pub(super) const EV_SYN: u16 = 0;
pub(super) const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
pub(super) const EV_ABS: u16 = 3;
pub(super) const EV_FF: u16 = 0x15;
const SYN_REPORT: u16 = 0;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const REL_WHEEL_HI_RES: u16 = 11;
const REL_HWHEEL_HI_RES: u16 = 12;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;
pub(super) const BUS_USB: u16 = 3;
const BUS_VIRTUAL: u16 = 6;

// From linux/uinput.h: _IO('U', n) and _IOW('U', n, size).
const fn io(n: u64) -> u64 {
    (b'U' as u64) << 8 | n
}
pub(super) const fn iow(n: u64, size: usize) -> u64 {
    1 << 30 | (size as u64) << 16 | io(n)
}
pub(super) const fn iowr(n: u64, size: usize) -> u64 {
    3 << 30 | (size as u64) << 16 | io(n)
}
const UI_DEV_CREATE: u64 = io(1);
const UI_DEV_DESTROY: u64 = io(2);
const UI_DEV_SETUP: u64 = iow(3, size_of::<libc::uinput_setup>());
const UI_ABS_SETUP: u64 = iow(4, size_of::<libc::uinput_abs_setup>());
const UI_SET_EVBIT: u64 = iow(100, size_of::<libc::c_int>());
const UI_SET_KEYBIT: u64 = iow(101, size_of::<libc::c_int>());
const UI_SET_RELBIT: u64 = iow(102, size_of::<libc::c_int>());
const UI_SET_ABSBIT: u64 = iow(103, size_of::<libc::c_int>());
const UI_SET_FFBIT: u64 = iow(107, size_of::<libc::c_int>());

/// The pointer's position, from 0 to this across the picture.
const ABS_MAX: i32 = u16::MAX as i32;

/// A wheel notch, in the units [`Action::Turn`] counts.
const NOTCH: i32 = 120;

/// The evdev key code of each USB HID usage on the keyboard page (as the kernel's own HID
/// driver maps them: `hid_keyboard` in drivers/hid/hid-input.c). 0 for none.
#[rustfmt::skip]
const KEYS: [u8; 256] = [
      0,  0,  0,  0, 30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38,
     50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44,  2,  3,
      4,  5,  6,  7,  8,  9, 10, 11, 28,  1, 14, 15, 57, 12, 13, 26,
     27, 43, 43, 39, 40, 41, 51, 52, 53, 58, 59, 60, 61, 62, 63, 64,
     65, 66, 67, 68, 87, 88, 99, 70,119,110,102,104,111,107,109,106,
    105,108,103, 69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77, 71,
     72, 73, 82, 83, 86,127,116,117,183,184,185,186,187,188,189,190,
    191,192,193,194,134,138,130,132,128,129,131,137,133,135,136,113,
    115,114,  0,  0,  0,121,  0, 89, 93,124, 92, 94, 95,  0,  0,  0,
    122,123, 90, 91, 85,  0,  0,  0,  0,  0,  0,  0,111,  0,  0,  0,
      0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,
      0,  0,  0,  0,  0,  0,179,180,  0,  0,  0,  0,  0,  0,  0,  0,
      0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,
      0,  0,  0,  0,  0,  0,  0,  0,111,  0,  0,  0,  0,  0,  0,  0,
     29, 42, 56,125, 97, 54,100,126,164,166,165,163,161,115,114,113,
    150,158,159,128,136,177,178,176,142,152,173,140,  0,  0,  0,  0,
];

/// The evdev code of what's pressed, if there's one.
fn code(press: Press) -> Option<u16> {
    Some(match press {
        Press::Key(usage) => match KEYS[usize::from(usage)] {
            0 => return None,
            code => u16::from(code),
        },
        Press::Button(Button::Left) => BTN_LEFT,
        Press::Button(Button::Middle) => BTN_MIDDLE,
        Press::Button(Button::Right) => BTN_RIGHT,
        Press::Button(Button::Back) => BTN_SIDE,
        Press::Button(Button::Forward) => BTN_EXTRA,
    })
}

/// Who a device says it is.
#[derive(Clone, Copy)]
pub(super) struct Id {
    pub bus: u16,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
}

/// Ours, for devices that needn't pass for anything else.
const REMDES: Id = Id {
    bus: BUS_VIRTUAL,
    vendor: 0x7265,  // "re"
    product: 0x6d64, // "md"
    version: 1,
};

/// An axis a device has: its code, its range, and how much of a change is noise (`fuzz`)
/// and how far from the middle counts as the middle (`flat`).
#[derive(Clone, Copy)]
pub(super) struct Axis {
    pub code: u16,
    pub min: i32,
    pub max: i32,
    pub fuzz: i32,
    pub flat: i32,
}

impl Axis {
    const fn new(code: u16, min: i32, max: i32) -> Self {
        Self {
            code,
            min,
            max,
            fuzz: 0,
            flat: 0,
        }
    }
}

/// What a device is.
pub(super) struct Spec<'a> {
    pub name: &'a str,
    pub id: Id,
    pub keys: &'a [u16],
    pub rels: &'a [u16],
    pub axes: &'a [Axis],
    /// The force feedback effects it takes, and how many at once.
    pub effects: &'a [u16],
    pub most_effects: u32,
}

impl Spec<'_> {
    const NONE: Spec<'static> = Spec {
        name: "",
        id: REMDES,
        keys: &[],
        rels: &[],
        axes: &[],
        effects: &[],
        most_effects: 0,
    };
}

/// A virtual input device, for as long as it lives.
pub(super) struct Device {
    file: File,
}

impl Device {
    /// Makes a device as `spec` says.
    pub fn new(spec: &Spec) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/uinput")
            .context("can't open /dev/uinput, which acting as a keyboard and mouse takes")?;
        let fd = file.as_raw_fd();
        let ioctl = |request: u64, arg: libc::c_ulong| -> Result<()> {
            // SAFETY: requests that take an int (or nothing) by value.
            let done = unsafe { libc::ioctl(fd, request as _, arg) };
            (done >= 0)
                .then_some(())
                .context(std::io::Error::last_os_error())
        };
        let kinds = [
            (EV_KEY, UI_SET_KEYBIT, spec.keys.to_vec()),
            (EV_REL, UI_SET_RELBIT, spec.rels.to_vec()),
            (
                EV_ABS,
                UI_SET_ABSBIT,
                spec.axes.iter().map(|a| a.code).collect(),
            ),
            (EV_FF, UI_SET_FFBIT, spec.effects.to_vec()),
        ];
        for (kind, bit, codes) in kinds {
            if codes.is_empty() {
                continue;
            }
            ioctl(UI_SET_EVBIT, kind.into())?;
            for code in codes {
                ioctl(bit, code.into())?;
            }
        }
        for axis in spec.axes {
            // SAFETY: plain data.
            let mut setup: libc::uinput_abs_setup = unsafe { std::mem::zeroed() };
            setup.code = axis.code;
            setup.absinfo.minimum = axis.min;
            setup.absinfo.maximum = axis.max;
            setup.absinfo.fuzz = axis.fuzz;
            setup.absinfo.flat = axis.flat;
            // SAFETY: a pointer to the struct the request takes.
            let done = unsafe { libc::ioctl(fd, UI_ABS_SETUP as _, &setup) };
            (done >= 0)
                .then_some(())
                .context(std::io::Error::last_os_error())?;
        }
        // SAFETY: plain data.
        let mut setup: libc::uinput_setup = unsafe { std::mem::zeroed() };
        setup.id.bustype = spec.id.bus;
        setup.id.vendor = spec.id.vendor;
        setup.id.product = spec.id.product;
        setup.id.version = spec.id.version;
        setup.ff_effects_max = spec.most_effects;
        for (to, from) in setup.name.iter_mut().zip(spec.name.bytes()) {
            *to = from as libc::c_char;
        }
        // SAFETY: a pointer to the struct the request takes.
        let done = unsafe { libc::ioctl(fd, UI_DEV_SETUP as _, &setup) };
        (done >= 0)
            .then_some(())
            .context(std::io::Error::last_os_error())?;
        ioctl(UI_DEV_CREATE, 0).context("creating the virtual device")?;
        Ok(Self { file })
    }

    /// What it's read and asked through (for what programs ask of it: force feedback).
    pub fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    /// Sends events, then a report that ends them.
    pub fn send(&self, events: &[(u16, u16, i32)]) -> Result<()> {
        let mut bytes = Vec::with_capacity((events.len() + 1) * size_of::<libc::input_event>());
        for &(type_, code, value) in events.iter().chain([&(EV_SYN, SYN_REPORT, 0)]) {
            // SAFETY: plain data; the kernel stamps the time.
            let mut event: libc::input_event = unsafe { std::mem::zeroed() };
            (event.type_, event.code, event.value) = (type_, code, value);
            // SAFETY: the struct is plain data, all of it initialized.
            bytes.extend_from_slice(unsafe {
                std::slice::from_raw_parts(
                    (&raw const event).cast::<u8>(),
                    size_of::<libc::input_event>(),
                )
            });
        }
        (&self.file).write_all(&bytes).context("sending input")
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: the request takes nothing.
        unsafe { libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY as _) };
    }
}

/// A keyboard and a mouse that viewers act through.
pub struct Injector {
    keyboard: Device,
    pointer: Device,
    /// A mouse that only moves (its buttons are there so it's taken as a mouse).
    mouse: Device,
    /// What's held down.
    pressed: HashSet<Press>,
    /// Wheel turns short of a whole notch, which older programs count in.
    partial: [i32; 2],
    /// Viewers' game controllers.
    pub pads: Pads,
}

impl Injector {
    pub fn new() -> Result<Self> {
        let mut keys: Vec<u16> = KEYS
            .iter()
            .filter(|&&c| c != 0)
            .map(|&c| c.into())
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let keyboard = Device::new(&Spec {
            name: "remdes keyboard",
            keys: &keys,
            ..Spec::NONE
        })?;
        let buttons = [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA];
        let pointer = Device::new(&Spec {
            name: "remdes pointer",
            keys: &buttons,
            rels: &[REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES],
            axes: &[Axis::new(ABS_X, 0, ABS_MAX), Axis::new(ABS_Y, 0, ABS_MAX)],
            ..Spec::NONE
        })?;
        let mouse = Device::new(&Spec {
            name: "remdes mouse",
            keys: &buttons,
            rels: &[REL_X, REL_Y],
            ..Spec::NONE
        })?;
        Ok(Self {
            keyboard,
            pointer,
            mouse,
            pressed: HashSet::new(),
            partial: [0; 2],
            pads: Pads::default(),
        })
    }

    /// Does what a viewer did. The pointer's position is across the whole desktop (which is
    /// what's shared, when that's its only screen).
    pub fn act(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Point(x, y) => {
                let events = [(EV_ABS, ABS_X, i32::from(x)), (EV_ABS, ABS_Y, i32::from(y))];
                self.pointer.send(&events)
            }
            Action::Move(right, down) => {
                let events = [(EV_REL, REL_X, right), (EV_REL, REL_Y, down)];
                let moved: Vec<_> = events.into_iter().filter(|(.., n)| *n != 0).collect();
                self.mouse.send(&moved)
            }
            Action::Turn(vertical, horizontal) => {
                let mut events = Vec::new();
                let axes = [
                    (REL_WHEEL_HI_RES, REL_WHEEL),
                    (REL_HWHEEL_HI_RES, REL_HWHEEL),
                ];
                for (i, (turn, (hi_res, notches))) in
                    [vertical, horizontal].iter().zip(axes).enumerate()
                {
                    if *turn == 0 {
                        continue;
                    }
                    events.push((EV_REL, hi_res, *turn));
                    self.partial[i] += turn;
                    let whole = self.partial[i] / NOTCH;
                    if whole != 0 {
                        self.partial[i] -= whole * NOTCH;
                        events.push((EV_REL, notches, whole));
                    }
                }
                self.pointer.send(&events)
            }
            // Each viewer's controllers are their own: see `Pads::set`.
            Action::Pad(..) => Ok(()),
            Action::Press(press, down) => {
                let Some(code) = code(press) else {
                    return Ok(());
                };
                // Releasing what isn't held, or pressing again what is, would confuse.
                let changed = if down {
                    self.pressed.insert(press)
                } else {
                    self.pressed.remove(&press)
                };
                if !changed {
                    return Ok(());
                }
                let device = match press {
                    Press::Key(_) => &self.keyboard,
                    Press::Button(_) => &self.pointer,
                };
                device.send(&[(EV_KEY, code, i32::from(down))])
            }
        }
    }

    /// Lets go of everything that's held.
    pub fn release_all(&mut self) {
        for press in self.pressed.clone() {
            let _ = self.act(Action::Press(press, false));
        }
        self.partial = [0; 2];
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_map_as_the_kernel_does() {
        // a, z, 1, Enter, Escape, Space, F1, F12, right arrow, keypad Enter, left Ctrl,
        // right GUI.
        let pairs = [
            (0x04, 30),
            (0x1d, 44),
            (0x1e, 2),
            (0x28, 28),
            (0x29, 1),
            (0x2c, 57),
            (0x3a, 59),
            (0x45, 88),
            (0x4f, 106),
            (0x58, 96),
            (0xe0, 29),
            (0xe7, 126),
        ];
        for (usage, evdev) in pairs {
            assert_eq!(code(Press::Key(usage)), Some(evdev), "{usage:#x}");
        }
        assert_eq!(code(Press::Key(0)), None);
        assert_eq!(code(Press::Key(0xa5)), None);
    }

    /// Makes the devices, and says how udev sees them (which is how the desktop takes them).
    #[test]
    #[ignore = "makes input devices on this computer"]
    fn devices_are_a_keyboard_and_a_mouse() {
        let injector = Injector::new().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(500));
        let devices = std::fs::read_to_string("/proc/bus/input/devices").unwrap();
        for name in ["remdes keyboard", "remdes pointer", "remdes mouse"] {
            let device = devices
                .split("\n\n")
                .find(|d| d.contains(&format!("Name=\"{name}\"")))
                .unwrap_or_else(|| panic!("no {name}"));
            let event = device
                .split(['=', ' ', '\n'])
                .find(|w| w.starts_with("event"))
                .unwrap();
            let info = std::process::Command::new("udevadm")
                .args(["info", &format!("/dev/input/{event}")])
                .output()
                .unwrap();
            let info = String::from_utf8_lossy(&info.stdout);
            let props: Vec<_> = info.lines().filter(|l| l.contains("ID_INPUT")).collect();
            eprintln!("{name} ({event}): {props:?}");
            let wanted = match name {
                "remdes keyboard" => "ID_INPUT_KEYBOARD=1",
                _ => "ID_INPUT_MOUSE=1",
            };
            assert!(info.contains(wanted), "{name} isn't taken as it should be");
        }
        drop(injector);
    }

    /// Moves the pointer to a quarter of the desktop's width and height, then to three
    /// quarters, three seconds each, for something else to see where it went.
    #[test]
    #[ignore = "moves the pointer on this computer"]
    fn pointer_goes_where_it_is_told() {
        let mut injector = Injector::new().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        for at in [16384, 49152] {
            injector.act(Action::Point(at, at)).unwrap();
            std::thread::sleep(std::time::Duration::from_secs(3));
        }
    }

    /// Moves the pointer by the mouse's motion, 60 counts right after 1.5 seconds and back
    /// after 3, for something else to see that it went and came back.
    #[test]
    #[ignore = "moves the pointer on this computer"]
    fn the_mouse_moves_the_pointer() {
        let mut injector = Injector::new().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        for way in [1, -1] {
            // As a mouse would tell it: a little at a time.
            for _ in 0..10 {
                injector.act(Action::Move(6 * way, 0)).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(8));
            }
            std::thread::sleep(std::time::Duration::from_millis(1500));
        }
    }

    /// Presses Caps Lock, then again two seconds later, for something else to see the
    /// keyboards' lights follow.
    #[test]
    #[ignore = "presses Caps Lock on this computer"]
    fn keys_get_to_the_desktop() {
        let mut injector = Injector::new().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        for _ in 0..2 {
            injector.act(Action::Press(Press::Key(0x39), true)).unwrap();
            injector
                .act(Action::Press(Press::Key(0x39), false))
                .unwrap();
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    }

    #[test]
    fn ioctls_are_the_headers() {
        assert_eq!(UI_DEV_CREATE, 0x5501);
        assert_eq!(UI_DEV_SETUP, 0x405c_5503);
        assert_eq!(UI_ABS_SETUP, 0x401c_5504);
        assert_eq!(UI_SET_EVBIT, 0x4004_5564);
    }
}
