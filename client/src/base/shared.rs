//! What the window shares with the threads that receive the stream.

use crate::*;
use common::{
    cursor::{CursorReceiver, Place, Shape},
    input::{InputSender, MAX_PADS, Pad, Press},
    proto::{Command, Motors, Order, Quality, Wishes, is_newer},
    roster::Member,
    udp::Udp,
};
use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{atomic::AtomicU8, mpsc::Sender},
    time::Instant,
};

/// Where decoded audio goes, and is played from.
pub type Sound = Arc<Mutex<AudioBuffer>>;

/// What the viewer wants to get.
#[derive(Clone, Default)]
pub struct Wanted {
    pub quality: Quality,
    /// Where audio goes, if it's wanted.
    pub sound: Option<Sound>,
}

impl Wanted {
    /// The same, as the sharer is told.
    pub const fn wishes(&self) -> Wishes {
        Wishes {
            audio: self.sound.is_some(),
            quality: self.quality,
        }
    }
}

/// The sharer lets the viewer control it now (see [`Shared::roles`]).
const CONTROL: u8 = 1;
/// The viewer is admin.
const ADMIN: u8 = 2;

/// What the window shares with the threads that receive the stream.
#[derive(Default)]
pub struct Shared {
    wanted: Mutex<Wanted>,
    /// How the stream went over the last second.
    summary: Mutex<Option<Summary>>,
    /// Pictures drawn since they were last counted.
    pub shown: AtomicU32,
    /// The sharer wants a one-time code, which goes here.
    prompt: Mutex<Option<CodePrompt>>,
    /// What controls the sharer, if it lets the viewer.
    remote: Mutex<Option<Remote>>,
    /// What the sharer lets the viewer do now ([`CONTROL`], [`ADMIN`]): in one, so that
    /// they're always as the sharer said them together.
    roles: AtomicU8,
    /// The admin's latest order, for the sharer (see `common::proto::Order`).
    order: Mutex<Option<Order>>,
    /// Where the sharer is, once the viewer joined.
    sharer: Mutex<Option<SocketAddr>>,
    /// Who's watching, as the sharer said last, and when it said so.
    roster: Mutex<(Option<u32>, Vec<Member>)>,
    /// What makes up the latency, as far as it's known.
    latency: Mutex<Timings>,
    /// How pictures reached the screen after the swap, since it was last taken, where the
    /// system tells (see [`Presentation`]).
    presented: Mutex<Presented>,
    /// The sharer's pointer, if it sends it apart from the pictures, and what its shape is
    /// like once all of it came.
    pointer: Mutex<(CursorReceiver, Option<Look>)>,
    /// How hard the sharer last said the viewer's game controllers should rumble, until the
    /// window takes it.
    rumble: Mutex<Option<Motors>>,
}

/// What makes up the latency: the sharer's part and the network's as the sharer's
/// heartbeats tell (see [`common::proto::Echo`]), and the viewer's as it shows pictures.
#[derive(Default)]
struct Timings {
    /// The round trip, smoothed, in microseconds.
    round_trip: Option<f64>,
    /// From a picture coming to the sharer to its frame being sent, lately.
    sharer_us: u32,
    /// From frames starting to arrive to their pictures being shown, in all, and how many,
    /// since they were last taken; and the average then.
    shown: (Duration, u32, Option<Duration>),
}

/// How long a picture takes from coming to the sharer to being shown, about, and its parts,
/// in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Latency {
    pub sharer_ms: f64,
    /// Half the round trip.
    pub network_ms: f64,
    pub viewer_ms: f64,
}

impl Latency {
    pub fn total_ms(&self) -> f64 {
        self.sharer_ms + self.network_ms + self.viewer_ms
    }
}

/// What the sharer's pointer's shape is like (see [`Shape`]), without its pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Look {
    /// Its number.
    pub number: u32,
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub scale: u16,
    /// None of it shows (an app hid the pointer, as games that take the mouse do).
    pub invisible: bool,
}

impl Look {
    pub fn of(number: u32, shape: &Shape) -> Self {
        Self {
            number,
            width: shape.width,
            height: shape.height,
            hot_x: shape.hot_x,
            hot_y: shape.hot_y,
            scale: shape.scale,
            invisible: shape
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[3] == 0),
        }
    }
}

/// The sharer wants a one-time code.
pub struct CodePrompt {
    /// If one was given, it was wrong, and this many more guesses are left.
    pub left: Option<u32>,
    /// Where it goes; nothing to give up.
    answer: Sender<Option<String>>,
}

/// Controls the sharer: what the viewer's mouse and keyboard do goes there.
pub struct Remote {
    udp: Arc<Udp>,
    input: InputSender,
    /// What's held down there.
    held: HashSet<Press>,
}

impl Remote {
    pub fn new(udp: Arc<Udp>, input: InputSender) -> Self {
        Self {
            udp,
            input,
            held: HashSet::new(),
        }
    }

    fn send(&mut self) {
        let datagram = self.input.datagram(Instant::now());
        if let Err(e) = self.udp.send(&datagram) {
            log::info!("UDP: {e}");
        }
    }
}

impl Shared {
    pub fn new(wanted: Wanted) -> Self {
        Self {
            wanted: Mutex::new(wanted),
            ..Default::default()
        }
    }

    pub fn wanted(&self) -> Wanted {
        self.wanted.lock().unwrap().clone()
    }

    /// Changes what the viewer wants.
    pub fn want(&self, change: impl FnOnce(&mut Wanted)) {
        change(&mut self.wanted.lock().unwrap());
    }

    pub fn summary(&self) -> Option<Summary> {
        *self.summary.lock().unwrap()
    }

    pub fn summarize(&self, summary: Summary) {
        *self.summary.lock().unwrap() = Some(summary);
    }

    /// Asks for a one-time code, to be given with [`Shared::answer_code`].
    pub fn ask_code(&self, left: Option<u32>, answer: Sender<Option<String>>) {
        *self.prompt.lock().unwrap() = Some(CodePrompt { left, answer });
    }

    /// Whether a code is wanted, and if so, how many guesses are left after a wrong one.
    pub fn code_wanted(&self) -> Option<Option<u32>> {
        self.prompt
            .lock()
            .unwrap()
            .as_ref()
            .map(|prompt| prompt.left)
    }

    /// Gives the code that's wanted, or nothing to give up.
    pub fn answer_code(&self, code: Option<String>) {
        if let Some(prompt) = self.prompt.lock().unwrap().take() {
            let _ = prompt.answer.send(code);
        }
    }

    /// The viewer may control the sharer through this (while it lets it).
    pub fn set_remote(&self, remote: Remote) {
        *self.remote.lock().unwrap() = Some(remote);
    }

    /// Whether the sharer lets the viewer control it now, and whether the viewer is admin
    /// (while the sharer lets anyone control it), which may take control whenever it likes.
    pub fn roles(&self) -> (bool, bool) {
        let roles = self.roles.load(Ordering::Relaxed);
        let remote = self.remote.lock().unwrap().is_some();
        (remote && roles & CONTROL != 0, remote && roles & ADMIN != 0)
    }

    /// Whether the sharer lets the viewer control it now.
    pub fn may_control(&self) -> bool {
        self.roles().0
    }

    /// Whether the viewer is admin, which may take control whenever it likes.
    pub fn is_admin(&self) -> bool {
        self.roles().1
    }

    /// Whether the viewer may take the mouse and keyboard: it controls the sharer, or it's
    /// admin, and takes control back with them.
    pub fn may_take(&self) -> bool {
        let (control, admin) = self.roles();
        control || admin
    }

    /// Follows what the sharer says: whether the viewer controls it, and whether it's admin.
    /// Returns whether that changed.
    pub fn set_control(&self, control: bool, admin: bool) -> bool {
        let roles = if control { CONTROL } else { 0 } | if admin { ADMIN } else { 0 };
        self.roles.swap(roles, Ordering::Relaxed) != roles
    }

    /// As admin, has the sharer do this.
    pub fn order(&self, what: Command) {
        let mut order = self.order.lock().unwrap();
        let number = order.map_or(1, |order| order.number + 1);
        *order = Some(Order { number, what });
    }

    /// The latest order, to tell the sharer again and again.
    pub fn latest_order(&self) -> Option<Order> {
        *self.order.lock().unwrap()
    }

    /// Has the sharer do this with what the viewer's mouse and keyboard did; sends it
    /// there.
    pub fn control(&self, act: impl FnOnce(&mut InputSender, &mut HashSet<Press>)) {
        if let Some(remote) = self.remote.lock().unwrap().as_mut() {
            act(&mut remote.input, &mut remote.held);
            remote.send();
        }
    }

    /// Tells the sharer what the viewer's game controllers hold, if that changed.
    pub fn pads(&self, held: [Option<Pad>; MAX_PADS]) {
        if let Some(remote) = self.remote.lock().unwrap().as_mut() {
            let mut changed = false;
            for (slot, pad) in held.into_iter().enumerate() {
                changed |= remote.input.pad(slot, pad);
            }
            if changed {
                remote.send();
            }
        }
    }

    /// The sharer says the viewer's game controllers should rumble this hard.
    pub fn rumbled(&self, motors: Motors) {
        *self.rumble.lock().unwrap() = Some(motors);
    }

    /// How hard the sharer last said they should, if it said anything since last time.
    pub fn take_rumble(&self) -> Option<Motors> {
        self.rumble.lock().unwrap().take()
    }

    /// The viewer joined the sharer at `sharer`.
    pub fn joined(&self, sharer: SocketAddr) {
        *self.sharer.lock().unwrap() = Some(sharer);
    }

    /// Where the sharer is, once the viewer joined.
    pub fn sharer(&self) -> Option<SocketAddr> {
        *self.sharer.lock().unwrap()
    }

    /// Follows what the sharer said at `sent_us` about who's watching, unless it said
    /// something newer already; returns whether that changed.
    pub fn set_roster(&self, sent_us: u32, members: Vec<Member>) -> bool {
        let mut roster = self.roster.lock().unwrap();
        if roster.0.is_some_and(|last| is_newer(last, sent_us)) {
            return false;
        }
        roster.0 = Some(sent_us);
        std::mem::replace(&mut roster.1, members) != roster.1
    }

    /// Who's watching, as the sharer says.
    pub fn roster(&self) -> Vec<Member> {
        self.roster.lock().unwrap().1.clone()
    }

    /// The sharer told the round trip (if it makes sense) and its own part of the latency.
    pub fn echoed(&self, round_trip_us: Option<u32>, sharer_us: u32) {
        let mut latency = self.latency.lock().unwrap();
        if let Some(sample) = round_trip_us.map(f64::from) {
            // Smoothed a little: a sample now and then waits for something else.
            let smoothed = latency
                .round_trip
                .map_or(sample, |rt| rt + (sample - rt) * 0.25);
            latency.round_trip = Some(smoothed);
        }
        if sharer_us > 0 {
            latency.sharer_us = sharer_us;
        }
    }

    /// A picture was shown, `time` after its frame started to arrive.
    pub fn shown_after(&self, time: Duration) {
        let shown = &mut self.latency.lock().unwrap().shown;
        shown.0 += time;
        shown.1 += 1;
    }

    /// Pictures reached the screen (or never did) as `presented` tells.
    pub fn presented(&self, presented: Presented) {
        self.presented.lock().unwrap().add(presented);
    }

    /// How pictures reached the screen since the last call, if the system told about any.
    pub fn take_presented(&self) -> Option<Presented> {
        let presented = std::mem::take(&mut *self.presented.lock().unwrap());
        (!presented.is_empty()).then_some(presented)
    }

    /// The latency, once the sharer told the round trip and a picture was shown; averages
    /// the viewer's part since the last call.
    pub fn take_latency(&self) -> Option<Latency> {
        let mut latency = self.latency.lock().unwrap();
        let (total, count, last) = &mut latency.shown;
        if *count > 0 {
            *last = Some(*total / *count);
            (*total, *count) = (Duration::ZERO, 0);
        }
        let viewer = (*last)?;
        Some(Latency {
            sharer_ms: f64::from(latency.sharer_us) / 1e3,
            network_ms: latency.round_trip? / 2e3,
            viewer_ms: viewer.as_secs_f64() * 1e3,
        })
    }

    /// Takes a cursor packet; returns whether that changed what's drawn.
    pub fn receive_pointer(&self, packet: &[u8]) -> bool {
        let mut pointer = self.pointer.lock().unwrap();
        let (receiver, look) = &mut *pointer;
        let changed = receiver.receive(packet);
        if changed.place || changed.shape {
            let number = receiver.place().map_or(0, |place| place.shape);
            *look = receiver.shape().map(|shape| Look::of(number, shape));
        }
        changed.place || changed.shape
    }

    /// Where the sharer's pointer is, and what its shape is like once all of it came; `None`
    /// if the sharer doesn't send it (then it's in the pictures).
    pub fn pointer(&self) -> Option<(Place, Option<Look>)> {
        let pointer = self.pointer.lock().unwrap();
        Some((pointer.0.place()?, pointer.1))
    }

    /// The shape of the sharer's pointer, if it's still the one numbered so.
    pub fn pointer_shape(&self, number: u32) -> Option<Shape> {
        let pointer = self.pointer.lock().unwrap();
        let current = pointer.1.is_some_and(|look| look.number == number);
        current.then(|| pointer.0.shape().cloned()).flatten()
    }

    /// The newest shape of the pointer that all of came, for reports.
    pub fn newest_pointer_shape(&self) -> u32 {
        self.pointer.lock().unwrap().0.complete()
    }

    /// When to tell the sharer again what it may have missed (see [`Shared::retell`]).
    pub fn retell_at(&self) -> Option<Instant> {
        let remote = self.remote.lock().unwrap();
        remote.as_ref()?.input.due(Instant::now())
    }

    /// Tells the sharer again what it may have missed, if it's time.
    pub fn retell(&self) {
        let mut remote = self.remote.lock().unwrap();
        if let Some(remote) = remote.as_mut().filter(|r| r.input.is_due(Instant::now())) {
            remote.send();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_adds_up_its_parts() {
        let shared = Shared::default();
        // Nothing to tell until the sharer echoed and a picture was shown.
        assert_eq!(shared.take_latency(), None);
        shared.echoed(Some(4000), 1500);
        assert_eq!(shared.take_latency(), None);
        shared.shown_after(Duration::from_millis(2));
        shared.shown_after(Duration::from_millis(4));
        let latency = shared.take_latency().unwrap();
        assert_eq!(
            (latency.sharer_ms, latency.network_ms, latency.viewer_ms),
            (1.5, 2.0, 3.0)
        );
        assert_eq!(latency.total_ms(), 6.5);
        // The round trip is smoothed; the viewer's part stays until more pictures show; a
        // sharer that had no pictures lately leaves its part as it was.
        shared.echoed(Some(8000), 0);
        let latency = shared.take_latency().unwrap();
        assert_eq!(
            (latency.sharer_ms, latency.network_ms, latency.viewer_ms),
            (1.5, 2.5, 3.0)
        );
    }

    #[test]
    fn control_and_admin_change_together() {
        let shared = Shared::default();
        let roles = || shared.roles.load(Ordering::Relaxed);
        assert!(!shared.set_control(false, false));
        assert!(shared.set_control(true, false));
        assert_eq!(roles(), CONTROL);
        assert!(!shared.set_control(true, false));
        // Both at once: never one without the other in between.
        assert!(shared.set_control(false, true));
        assert_eq!(roles(), ADMIN);
        assert!(shared.set_control(true, true));
        assert_eq!(roles(), CONTROL | ADMIN);
        // Neither counts before there's a way to control the sharer.
        assert_eq!(shared.roles(), (false, false));
    }
}
