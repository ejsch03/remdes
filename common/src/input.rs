//! The viewer's mouse, keyboard and game controllers, for a sharer that lets it control the
//! computer (see [`crate::handshake`]: that takes a one-time code too).
//!
//! Datagrams get lost, so each one tells all that matters: where the pointer is (or how far
//! the mouse moved in all, for games that take the mouse), how far the wheels turned in all,
//! the numbered presses and releases of the last moments, and the whole state of each game
//! controller. The sharer does what it hasn't done yet, in order, and the viewer tells it
//! again now and then until nothing changed for a while (and for as long as a controller
//! holds anything, so the sharer can tell that from a viewer that's gone).

use crate::crypt::{Opener, SEAL_LEN, Sealer};
use crate::proto::MAX_DATAGRAM;
use bytemuck::{Pod, Zeroable};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Presses and releases a datagram tells, at most: the newest.
pub const MAX_EVENTS: usize = 32;

/// Presses and releases are told again for this long...
pub const RETELL: Duration = Duration::from_secs(1);

/// ...this often...
pub const RETELL_INTERVAL: Duration = Duration::from_millis(50);

/// ...the first time already this soon after a change: the datagram that told it may have
/// been lost, and the next would only come a retelling later.
pub const RETELL_SOON: Duration = Duration::from_millis(5);

/// Game controllers a viewer can use at once.
pub const MAX_PADS: usize = 4;

/// What a game controller holds, laid out as an Xbox controller's (as SDL sees them all).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Pad {
    /// The buttons held ([`Pad::A`] and so on).
    pub buttons: u32,
    /// The sticks, from -32768 to 32767, right and down positive: the left one across and
    /// down, then the right one.
    pub sticks: [i16; 4],
    /// The triggers, from 0 to 32767: left, then right.
    pub triggers: [i16; 2],
}

impl Pad {
    pub const A: u32 = 1;
    pub const B: u32 = 1 << 1;
    pub const X: u32 = 1 << 2;
    pub const Y: u32 = 1 << 3;
    /// Back, View, Share, Select, Minus.
    pub const BACK: u32 = 1 << 4;
    /// The Xbox, PS or Home button.
    pub const GUIDE: u32 = 1 << 5;
    /// Start, Menu, Options, Plus.
    pub const START: u32 = 1 << 6;
    pub const LEFT_STICK: u32 = 1 << 7;
    pub const RIGHT_STICK: u32 = 1 << 8;
    pub const LEFT_SHOULDER: u32 = 1 << 9;
    pub const RIGHT_SHOULDER: u32 = 1 << 10;
    pub const UP: u32 = 1 << 11;
    pub const DOWN: u32 = 1 << 12;
    pub const LEFT: u32 = 1 << 13;
    pub const RIGHT: u32 = 1 << 14;
    /// The extra one: Share on Xbox Series controllers, Capture on Switch ones, the
    /// microphone button on a DualSense.
    pub const MISC: u32 = 1 << 15;
    pub const TOUCHPAD: u32 = 1 << 16;

    /// Nothing held, the sticks in the middle.
    pub fn is_idle(&self) -> bool {
        *self == Self::default()
    }
}

/// A [`Pad`] on the wire.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct WirePad {
    buttons: u32,
    sticks: [i16; 4],
    triggers: [i16; 2],
}

/// What's pressed or released.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Press {
    /// A key, by its USB HID usage (on the keyboard page): which key it is where it is,
    /// not what it means. The sharer's keyboard layout says that.
    Key(u8),
    Button(Button),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Button {
    Left,
    Middle,
    Right,
    /// The side buttons.
    Back,
    Forward,
}

const BUTTONS: [Button; 5] = [
    Button::Left,
    Button::Middle,
    Button::Right,
    Button::Back,
    Button::Forward,
];

// An event on the wire: its kind and whether it's a press, then its code.
const KIND_KEY: u8 = 0;
const KIND_BUTTON: u8 = 1;
const DOWN: u8 = 0x80;

impl Press {
    const fn encode(self, down: bool) -> [u8; 2] {
        let (kind, code) = match self {
            Self::Key(usage) => (KIND_KEY, usage),
            Self::Button(button) => (KIND_BUTTON, button as u8),
        };
        [kind | if down { DOWN } else { 0 }, code]
    }

    fn decode([kind, code]: [u8; 2]) -> Option<(Self, bool)> {
        let press = match kind & !DOWN {
            KIND_KEY => Self::Key(code),
            KIND_BUTTON => Self::Button(*BUTTONS.get(usize::from(code))?),
            _ => return None,
        };
        Some((press, kind & DOWN != 0))
    }
}

/// The pointer is on the picture.
const POINTER: u8 = 1;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Wire {
    /// Where the pointer is on the picture: 0 at its left (top) edge, 65535 at its right
    /// (bottom) one.
    x: u16,
    y: u16,
    /// How far the wheels turned since the session started, in 120ths of a notch: the
    /// vertical one, then the horizontal one. Away from the user and right are positive.
    wheel: [i32; 2],
    /// How far the mouse moved since the session started, in its own counts (as a mouse
    /// tells them, without the viewer's acceleration): right, then down.
    motion: [i32; 2],
    /// The number of `events[0]`; the others follow.
    first: u32,
    count: u8,
    flags: u8,
    /// Which of `pads` are there, a bit each.
    pads_on: u8,
    unused: u8,
    events: [[u8; 2]; MAX_EVENTS],
    pads: [WirePad; MAX_PADS],
}

/// Size of the session's name, which a datagram starts with (as reports do).
const SESSION_LEN: usize = 8;

/// Size of an input datagram, as it's sent.
pub const INPUT_DATAGRAM_LEN: usize = SESSION_LEN + size_of::<Wire>() + SEAL_LEN;

/// The session an input datagram claims to be from, and the rest, for that session's
/// [`InputReceiver`].
pub fn split_input(datagram: &mut [u8]) -> Option<(u64, &mut [u8])> {
    if datagram.len() != INPUT_DATAGRAM_LEN {
        return None;
    }
    let (session, sealed) = datagram.split_first_chunk_mut::<SESSION_LEN>()?;
    Some((u64::from_le_bytes(*session), sealed))
}

/// What a viewer that may control the sharer seals its input with.
pub struct Controller {
    pub(crate) session: u64,
    pub(crate) sealer: Sealer,
}

/// The viewer's side: keeps what's to be told, and makes the datagrams that tell it.
pub struct InputSender {
    controller: Controller,
    pointer: Option<(u16, u16)>,
    wheel: [i32; 2],
    motion: [i32; 2],
    /// The game controllers, by their slots.
    pads: [Option<Pad>; MAX_PADS],
    /// When the pointer, the wheels, the mouse or a controller last changed.
    changed: Option<Instant>,
    /// The number of the next press or release.
    next: u32,
    /// The latest ones, and when they happened.
    recent: VecDeque<(Instant, [u8; 2])>,
    /// When something was last sent.
    sent: Option<Instant>,
}

impl InputSender {
    pub const fn new(controller: Controller) -> Self {
        Self {
            controller,
            pointer: None,
            wheel: [0; 2],
            motion: [0; 2],
            pads: [None; MAX_PADS],
            changed: None,
            next: 0,
            recent: VecDeque::new(),
            sent: None,
        }
    }

    /// The pointer is at `(x, y)` on the picture, from 0 to 1 across it.
    pub fn point(&mut self, x: f32, y: f32) {
        let scale = |v: f32| (v.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16;
        self.pointer = Some((scale(x), scale(y)));
        self.changed = Some(Instant::now());
    }

    /// Stops telling where the pointer is: the mouse only moves it (see
    /// [`InputSender::nudge`]) until [`InputSender::point`] puts it somewhere again.
    pub const fn unpoint(&mut self) {
        self.pointer = None;
    }

    /// The mouse moved this far, in its own counts: what games that take the mouse go by.
    pub fn nudge(&mut self, right: i32, down: i32) {
        self.motion[0] = self.motion[0].wrapping_add(right);
        self.motion[1] = self.motion[1].wrapping_add(down);
        self.changed = Some(Instant::now());
    }

    pub fn press(&mut self, press: Press, down: bool, now: Instant) {
        if self.recent.len() == MAX_EVENTS {
            self.recent.pop_front();
        }
        self.recent.push_back((now, press.encode(down)));
        self.next = self.next.wrapping_add(1);
    }

    /// The game controller in `slot` holds this now (`None`: it's gone). Returns whether
    /// that's news.
    pub fn pad(&mut self, slot: usize, pad: Option<Pad>) -> bool {
        let Some(kept) = self.pads.get_mut(slot).filter(|kept| **kept != pad) else {
            return false;
        };
        *kept = pad;
        self.changed = Some(Instant::now());
        true
    }

    /// The wheels turned, in 120ths of a notch.
    pub fn turn(&mut self, vertical: i32, horizontal: i32) {
        self.wheel[0] = self.wheel[0].wrapping_add(vertical);
        self.wheel[1] = self.wheel[1].wrapping_add(horizontal);
        self.changed = Some(Instant::now());
    }

    /// When to tell it all again, as of `now`, if it's to be told again: [`RETELL_SOON`]
    /// after anything was pressed or released, or moved, then every [`RETELL_INTERVAL`] until
    /// [`RETELL`] after (and for as long as a controller holds anything), in case the
    /// datagrams that told it got lost.
    pub fn due(&self, now: Instant) -> Option<Instant> {
        let changed = self.recent.back().map(|(at, _)| *at).max(self.changed);
        let next = match (self.sent, changed) {
            (Some(sent), Some(changed)) if sent < changed + RETELL_SOON => changed + RETELL_SOON,
            (Some(sent), _) => sent + RETELL_INTERVAL,
            (None, changed) => changed.unwrap_or(now),
        };
        let holding = self.pads.iter().flatten().any(|pad| !pad.is_idle());
        let until = changed.map(|at| at + RETELL);
        (holding || until.is_some_and(|until| now < until && next < until)).then_some(next)
    }

    /// Whether to tell it all again now (see [`InputSender::due`]).
    pub fn is_due(&self, now: Instant) -> bool {
        self.due(now).is_some_and(|at| at <= now)
    }

    /// The datagram that tells it all.
    pub fn datagram(&mut self, now: Instant) -> [u8; INPUT_DATAGRAM_LEN] {
        self.recent.retain(|(at, _)| now - *at < RETELL);
        let mut wire = Wire::zeroed();
        if let Some((x, y)) = self.pointer {
            (wire.x, wire.y, wire.flags) = (x, y, POINTER);
        }
        wire.wheel = self.wheel;
        wire.motion = self.motion;
        for (slot, (pad, out)) in self.pads.iter().zip(&mut wire.pads).enumerate() {
            if let Some(pad) = pad {
                wire.pads_on |= 1 << slot;
                *out = WirePad {
                    buttons: pad.buttons,
                    sticks: pad.sticks,
                    triggers: pad.triggers,
                };
            }
        }
        wire.count = self.recent.len() as u8;
        wire.first = self.next.wrapping_sub(u32::from(wire.count));
        for (slot, (_, event)) in wire.events.iter_mut().zip(&self.recent) {
            *slot = *event;
        }
        self.sent = Some(now);
        let mut datagram = [0; INPUT_DATAGRAM_LEN];
        datagram[..SESSION_LEN].copy_from_slice(&self.controller.session.to_le_bytes());
        let mut buf = [0; MAX_DATAGRAM];
        let sealed = self
            .controller
            .sealer
            .seal(bytemuck::bytes_of(&wire), &mut buf);
        datagram[SESSION_LEN..].copy_from_slice(sealed);
        datagram
    }
}

/// Something for the sharer to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Move the pointer to here on the picture, from 0 to 65535 across it.
    Point(u16, u16),
    /// Turn the wheels this far, in 120ths of a notch (as [`InputSender::turn`] says).
    Turn(i32, i32),
    /// Move the mouse this far, right and down, in its own counts.
    Move(i32, i32),
    /// The game controller in this slot holds this now (`None`: it's gone).
    Pad(u8, Option<Pad>),
    Press(Press, bool),
}

/// The sharer's side: makes sense of the datagrams.
pub struct InputReceiver {
    opener: Opener,
    pointer: Option<(u16, u16)>,
    wheel: [i32; 2],
    motion: [i32; 2],
    pads: [Option<Pad>; MAX_PADS],
    /// The number of the next press or release to do.
    next: u32,
}

impl InputReceiver {
    pub(crate) const fn new(opener: Opener) -> Self {
        Self {
            opener,
            pointer: None,
            wheel: [0; 2],
            motion: [0; 2],
            pads: [None; MAX_PADS],
            next: 0,
        }
    }

    /// Takes a datagram ([`split_input`] gives what's sealed), and gives what to do about
    /// it, in order: nothing if it isn't authentic or newer than those before. Returns
    /// whether it was (which says that the viewer is there, even if nothing changed).
    pub fn receive(&mut self, sealed: &mut [u8], mut act: impl FnMut(Action)) -> bool {
        let Some(wire) = self.opener.open_newest(sealed) else {
            return false;
        };
        let Ok(wire) = bytemuck::try_pod_read_unaligned::<Wire>(wire) else {
            return false;
        };
        if wire.flags & POINTER != 0 && self.pointer != Some((wire.x, wire.y)) {
            self.pointer = Some((wire.x, wire.y));
            act(Action::Point(wire.x, wire.y));
        }
        for (slot, (kept, sent)) in self.pads.iter_mut().zip(&wire.pads).enumerate() {
            let pad = (wire.pads_on & (1 << slot) != 0).then_some(Pad {
                buttons: sent.buttons,
                sticks: sent.sticks,
                triggers: sent.triggers.map(|t| t.max(0)),
            });
            if *kept != pad {
                *kept = pad;
                act(Action::Pad(slot as u8, pad));
            }
        }
        let moved = [0, 1].map(|i| wire.motion[i].wrapping_sub(self.motion[i]));
        if moved != [0, 0] {
            self.motion = wire.motion;
            act(Action::Move(moved[0], moved[1]));
        }
        let turned = [0, 1].map(|i| wire.wheel[i].wrapping_sub(self.wheel[i]));
        if turned != [0, 0] {
            self.wheel = wire.wheel;
            act(Action::Turn(turned[0], turned[1]));
        }
        let count = usize::from(wire.count).min(MAX_EVENTS);
        for (i, event) in wire.events[..count].iter().enumerate() {
            let number = wire.first.wrapping_add(i as u32);
            // Done already (or older than numbers wrap around to).
            if (number.wrapping_sub(self.next) as i32) < 0 {
                continue;
            }
            self.next = number.wrapping_add(1);
            if let Some((press, down)) = Press::decode(*event) {
                act(Action::Press(press, down));
            }
        }
        true
    }
}

/// The USB HID usage of an SDL scancode (which are those, up to the right GUI key), or of
/// the media keys SDL numbers otherwise.
pub fn usage_of_sdl_scancode(scancode: i32) -> Option<u8> {
    match scancode {
        4..=231 => Some(scancode as u8),
        258 => Some(0xeb), // next track
        259 => Some(0xea), // previous track
        260 => Some(0xe9), // stop
        261 => Some(0xe8), // play/pause
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (InputSender, InputReceiver) {
        let key = [7; 32];
        let controller = Controller {
            session: 42,
            sealer: Sealer::new(&key),
        };
        (
            InputSender::new(controller),
            InputReceiver::new(Opener::new(&key)),
        )
    }

    fn deliver(datagram: &mut [u8], receiver: &mut InputReceiver) -> Vec<Action> {
        let (session, sealed) = split_input(datagram).unwrap();
        assert_eq!(session, 42);
        let mut actions = Vec::new();
        receiver.receive(sealed, |action| actions.push(action));
        actions
    }

    #[test]
    fn lost_datagrams_are_made_up_for() {
        let (mut sender, mut receiver) = pair();
        let now = Instant::now();
        sender.point(0.5, 1.0);
        sender.press(Press::Button(Button::Left), true, now);
        let _lost = sender.datagram(now);
        sender.turn(120, 0);
        sender.press(Press::Button(Button::Left), false, now);
        sender.press(Press::Key(4), true, now);
        let mut second = sender.datagram(now);
        let mut third = sender.datagram(now);
        assert_eq!(
            deliver(&mut second, &mut receiver),
            [
                Action::Point(32768, 65535),
                Action::Turn(120, 0),
                Action::Press(Press::Button(Button::Left), true),
                Action::Press(Press::Button(Button::Left), false),
                Action::Press(Press::Key(4), true),
            ]
        );
        // What's done isn't done again.
        sender.press(Press::Key(4), false, now);
        let mut fourth = sender.datagram(now);
        assert_eq!(
            deliver(&mut fourth, &mut receiver),
            [Action::Press(Press::Key(4), false)]
        );
        // Older datagrams come too late.
        assert_eq!(deliver(&mut third, &mut receiver), []);
    }

    #[test]
    fn mouse_motion_adds_up_across_losses() {
        let (mut sender, mut receiver) = pair();
        let now = Instant::now();
        sender.point(0.25, 0.25);
        sender.unpoint();
        sender.nudge(5, -3);
        let _lost = sender.datagram(now);
        sender.nudge(2, 1);
        let mut second = sender.datagram(now);
        // No position, once it's only the mouse that moves the pointer.
        assert_eq!(deliver(&mut second, &mut receiver), [Action::Move(7, -2)]);
        let mut again = sender.datagram(now);
        assert_eq!(deliver(&mut again, &mut receiver), []);
        sender.point(0.5, 0.5);
        let mut third = sender.datagram(now);
        assert_eq!(
            deliver(&mut third, &mut receiver),
            [Action::Point(32768, 32768)]
        );
    }

    #[test]
    fn controllers_tell_their_whole_state() {
        let (mut sender, mut receiver) = pair();
        let now = Instant::now();
        let held = Pad {
            buttons: Pad::A | Pad::LEFT_SHOULDER,
            sticks: [-32768, 32767, 5, -5],
            triggers: [0, 32767],
        };
        sender.pad(1, Some(held));
        let _lost = sender.datagram(now);
        let mut second = sender.datagram(now);
        assert_eq!(
            deliver(&mut second, &mut receiver),
            [Action::Pad(1, Some(held))]
        );
        // The same again does nothing; letting go does, and so does unplugging it.
        let mut again = sender.datagram(now);
        assert_eq!(deliver(&mut again, &mut receiver), []);
        sender.pad(1, Some(Pad::default()));
        sender.pad(0, Some(Pad::default()));
        let mut third = sender.datagram(now);
        assert_eq!(
            deliver(&mut third, &mut receiver),
            [
                Action::Pad(0, Some(Pad::default())),
                Action::Pad(1, Some(Pad::default()))
            ]
        );
        sender.pad(0, None);
        let mut fourth = sender.datagram(now);
        assert_eq!(deliver(&mut fourth, &mut receiver), [Action::Pad(0, None)]);
        // Slots that don't exist are ignored.
        sender.pad(MAX_PADS, Some(held));
    }

    #[test]
    fn held_controllers_are_retold_for_as_long_as_they_hold() {
        let (mut sender, _) = pair();
        let start = Instant::now();
        sender.pad(
            0,
            Some(Pad {
                buttons: Pad::B,
                ..Pad::default()
            }),
        );
        let _ = sender.datagram(start);
        let much_later = start + RETELL * 10;
        assert!(sender.is_due(much_later));
        sender.pad(0, Some(Pad::default()));
        let _ = sender.datagram(much_later);
        assert!(!sender.is_due(much_later + RETELL + RETELL_INTERVAL));
    }

    #[test]
    fn movements_are_retold_in_case_the_last_got_lost() {
        let (mut sender, _) = pair();
        sender.nudge(1, 0);
        let start = Instant::now();
        let _ = sender.datagram(start);
        assert!(!sender.is_due(start));
        assert!(sender.is_due(start + RETELL_INTERVAL));
        assert!(!sender.is_due(start + RETELL + RETELL_INTERVAL));
    }

    #[test]
    fn retold_until_it_is_old() {
        let (mut sender, _) = pair();
        let start = Instant::now();
        assert!(!sender.is_due(start));
        sender.press(Press::Key(4), true, start);
        assert!(sender.is_due(start));
        sender.datagram(start);
        // Soon again, in case that one got lost...
        assert_eq!(sender.due(start), Some(start + RETELL_SOON));
        assert!(!sender.is_due(start + RETELL_SOON / 2));
        assert!(sender.is_due(start + RETELL_SOON));
        let soon = start + RETELL_SOON;
        sender.datagram(soon);
        // ...then now and then...
        assert_eq!(sender.due(soon), Some(soon + RETELL_INTERVAL));
        assert!(!sender.is_due(start + RETELL_INTERVAL));
        assert!(sender.is_due(soon + RETELL_INTERVAL));
        // ...until it's old, when there's nothing to wait for.
        assert!(!sender.is_due(start + RETELL));
        assert_eq!(sender.due(start + RETELL), None);
    }

    #[test]
    fn forgeries_do_nothing() {
        let (mut sender, mut receiver) = pair();
        sender.press(Press::Key(4), true, Instant::now());
        let mut datagram = sender.datagram(Instant::now());
        datagram[20] ^= 1;
        assert_eq!(deliver(&mut datagram, &mut receiver), []);
    }
}
