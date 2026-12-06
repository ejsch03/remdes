//! Game controllers held here, for a sharer that lets the viewer control it. SDL reads them
//! (Xbox, PlayStation 4 and 5, Switch Pro and others, by USB or Bluetooth) and lays them all
//! out as an Xbox controller, which is what the sharer makes of each. Buttons go by where
//! they are, not by what they say: the bottom one is A, as on an Xbox controller, also on a
//! Switch controller, which says B there. Up to [`MAX_PADS`], in the order they came.

use crate::*;
use common::{
    input::{MAX_PADS, Pad},
    proto::Motors,
};
use sdl2::{
    GameControllerSubsystem,
    controller::{Axis, Button, GameController},
    event::Event,
};
use std::collections::HashMap;

/// How long a controller rumbles after the sharer last said it should: it says it again
/// every 100 ms while it does.
const RUMBLE_HOLD_MS: u32 = 250;

/// How far a stick goes from the middle before it counts, out of 32767: what the sharer's
/// controller says is the middle anyway. Sticks that wobble a little at rest would
/// otherwise have the viewer tell the sharer about it all the time.
const MIDDLE: i16 = 128;

/// Controllers whose devices' names start with this are a sharer's on this computer:
/// taking them would go round and round. (SDL names them for what they pass for.)
#[cfg(target_os = "linux")]
const OURS: &str = "remdes ";

/// Each button, and ours for it.
const BUTTONS: [(Button, u32); 17] = [
    (Button::A, Pad::A),
    (Button::B, Pad::B),
    (Button::X, Pad::X),
    (Button::Y, Pad::Y),
    (Button::Back, Pad::BACK),
    (Button::Guide, Pad::GUIDE),
    (Button::Start, Pad::START),
    (Button::LeftStick, Pad::LEFT_STICK),
    (Button::RightStick, Pad::RIGHT_STICK),
    (Button::LeftShoulder, Pad::LEFT_SHOULDER),
    (Button::RightShoulder, Pad::RIGHT_SHOULDER),
    (Button::DPadUp, Pad::UP),
    (Button::DPadDown, Pad::DOWN),
    (Button::DPadLeft, Pad::LEFT),
    (Button::DPadRight, Pad::RIGHT),
    (Button::Misc1, Pad::MISC),
    (Button::Touchpad, Pad::TOUCHPAD),
];

/// What an event said about controllers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PadEvent {
    /// One came or went.
    Plugged,
    /// What one holds changed.
    Held,
}

/// The game controllers held here.
pub struct Pads {
    subsystem: GameControllerSubsystem,
    /// By SDL's joystick instance ids.
    open: HashMap<u32, Held>,
}

struct Held {
    slot: usize,
    controller: GameController,
    /// How hard it was last told to rumble.
    rumble: [u16; 2],
}

impl Pads {
    /// Starts looking for controllers (SDL tells of those plugged in already, too).
    pub fn new(sdl: &sdl2::Sdl) -> Result<Self> {
        let subsystem = sdl.game_controller().map_err(|e| anyhow!(e))?;
        Ok(Self {
            subsystem,
            open: HashMap::new(),
        })
    }

    /// Takes an event, if it's about controllers.
    pub fn event(&mut self, event: &Event) -> Option<PadEvent> {
        match event {
            Event::ControllerDeviceAdded { which, .. } => {
                self.add(*which);
                Some(PadEvent::Plugged)
            }
            Event::ControllerDeviceRemoved { which, .. } => {
                if let Some(held) = self.open.remove(which) {
                    eprintln!("Controller {} is gone", held.slot + 1);
                }
                Some(PadEvent::Plugged)
            }
            Event::ControllerAxisMotion { .. }
            | Event::ControllerButtonDown { .. }
            | Event::ControllerButtonUp { .. }
            | Event::ControllerDeviceRemapped { .. } => Some(PadEvent::Held),
            // The same, as joysticks: the above say it all.
            Event::JoyAxisMotion { .. }
            | Event::JoyBallMotion { .. }
            | Event::JoyHatMotion { .. }
            | Event::JoyButtonDown { .. }
            | Event::JoyButtonUp { .. }
            | Event::JoyDeviceAdded { .. }
            | Event::JoyDeviceRemoved { .. }
            | Event::ControllerTouchpadDown { .. }
            | Event::ControllerTouchpadMotion { .. }
            | Event::ControllerTouchpadUp { .. } => Some(PadEvent::Held),
            _ => None,
        }
    }

    /// Opens the controller with this device index, in the first free slot.
    fn add(&mut self, index: u32) {
        if is_ours(index) {
            return;
        }
        let controller = match self.subsystem.open(index) {
            std::result::Result::Ok(controller) => controller,
            Err(e) => {
                eprintln!("Can't use a game controller: {e}");
                return;
            }
        };
        let name = controller.name();
        let id = controller.instance_id();
        if self.open.contains_key(&id) {
            return;
        }
        let taken = |slot: usize| self.open.values().any(|held| held.slot == slot);
        let Some(slot) = (0..MAX_PADS).find(|&slot| !taken(slot)) else {
            eprintln!("{name} is left out: {MAX_PADS} controllers at most");
            return;
        };
        eprintln!("Controller {}: {name}", slot + 1);
        let held = Held {
            slot,
            controller,
            rumble: [0; 2],
        };
        self.open.insert(id, held);
    }

    /// What each slot holds: `None` without a controller, nothing at all unless `focused`
    /// (the window is the one the keyboard goes to: elsewhere, the controllers aren't for
    /// the sharer).
    pub fn held(&self, focused: bool) -> [Option<Pad>; MAX_PADS] {
        let mut pads = [None; MAX_PADS];
        for held in self.open.values() {
            pads[held.slot] = Some(if focused {
                state(&held.controller)
            } else {
                Pad::default()
            });
        }
        pads
    }

    /// The controllers there are, by slot, by name.
    pub fn names(&self) -> Vec<(usize, String)> {
        let mut names: Vec<_> = (self.open.values())
            .map(|held| (held.slot, held.controller.name()))
            .collect();
        names.sort_unstable();
        names
    }

    /// Rumbles each controller as hard as the sharer says (for a moment: it says it again
    /// while it should go on).
    pub fn rumble(&mut self, motors: &Motors) {
        for held in self.open.values_mut() {
            let strength = motors[held.slot];
            if strength == [0; 2] && held.rumble == [0; 2] {
                continue;
            }
            held.rumble = strength;
            let hold = if strength == [0; 2] {
                0
            } else {
                RUMBLE_HOLD_MS
            };
            let [strong, weak] = strength;
            // Some don't rumble: nothing to do about that.
            let _ = held.controller.set_rumble(strong, weak, hold);
        }
    }
}

/// Whether the controller with this device index is a sharer's on this computer: its
/// device's name says so.
#[cfg(target_os = "linux")]
fn is_ours(index: u32) -> bool {
    // SAFETY: SDL's own string, or null, which lives until SDL is asked for others.
    let path = unsafe { sdl2::sys::SDL_GameControllerPathForIndex(index as libc::c_int) };
    if path.is_null() {
        return false;
    }
    // SAFETY: as above.
    let path = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
    let Some(event) = path.strip_prefix("/dev/input/") else {
        return false;
    };
    let name = std::fs::read_to_string(format!("/sys/class/input/{event}/device/name"));
    name.is_ok_and(|name| name.starts_with(OURS))
}

/// Sharers here don't make controllers.
#[cfg(not(target_os = "linux"))]
const fn is_ours(_: u32) -> bool {
    false
}

/// What a controller holds now.
fn state(controller: &GameController) -> Pad {
    let mut buttons = 0;
    for (button, bit) in BUTTONS {
        if controller.button(button) {
            buttons |= bit;
        }
    }
    let sticks = [Axis::LeftX, Axis::LeftY, Axis::RightX, Axis::RightY].map(|axis| {
        let at = controller.axis(axis);
        if at.unsigned_abs() <= MIDDLE.unsigned_abs() {
            0
        } else {
            at
        }
    });
    let triggers = [Axis::TriggerLeft, Axis::TriggerRight].map(|axis| controller.axis(axis).max(0));
    Pad {
        buttons,
        sticks,
        triggers,
    }
}
