use crate::*;
use common::{crypt::Sealer, proto::*, udp::Udp};
use std::{io, sync::Mutex};

/// A viewer that hasn't been heard of for this long isn't sent the stream: it may be gone.
const SILENT_AFTER: Duration = SECOND;

/// A keyframe sent this long ago, that the viewer still asks for, didn't get there.
const KEYFRAME_TIMEOUT: Duration = Duration::from_millis(500);

/// A connected viewer: where it is, what it sees of the stream, and what it needs.
pub struct Viewer {
    udp: Arc<Udp>,
    stream: Sealer,
    state: Mutex<State>,
}

struct State {
    /// Where its reports come from, which a NAT may change during the session.
    addr: SocketAddr,
    /// When the last one came.
    heard: Instant,
    /// What its reports tell of the packet loss.
    loss: LossEstimate,
    /// Reports congestion control hasn't seen yet.
    feedback: Feedback,
    needs: Needs,
    /// What it wants to get, once it has said so.
    wishes: Option<Wishes>,
    /// The newest cursor shape it has all of.
    cursor: u32,
    /// The stamp of its newest report, and when that came (see [`Echo`]).
    stamp: Option<(u32, Instant)>,
    /// How long its pictures took from coming to being sent since the last echo, in all,
    /// and how many; and the average the last echo told.
    took: (Duration, u32, u32),
}

/// The latest reports of each kind from a viewer.
#[derive(Clone, Copy, Debug, Default)]
pub struct Feedback {
    pub loss: Option<f32>,
    pub congestion: Option<Congestion>,
}

/// What viewers need to recover from lost frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repair {
    None,
    /// A viewer can't decode until it gets a keyframe.
    Keyframe,
    /// These frames were lost, and the ones built on them are damaged.
    Lost(Lost),
}

impl Repair {
    /// One repair that does the work of both.
    pub fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Keyframe, _) | (_, Self::Keyframe) => Self::Keyframe,
            (Self::None, repair) | (repair, Self::None) => repair,
            (Self::Lost(a), Self::Lost(b)) => {
                merge_lost(Some(a), Some(b)).map_or(Self::None, Self::Lost)
            }
        }
    }
}

/// What a viewer asks for. It keeps asking until it sees what it asked for, which takes a
/// round trip: until then, that it still asks says nothing new.
#[derive(Debug, Default)]
struct Needs {
    keyframe: bool,
    lost: Option<Lost>,
    /// The newest lost frame that was seen to.
    repaired: Option<u32>,
    /// The last keyframe sent, and when.
    last_keyframe: Option<(u32, Instant)>,
}

impl Needs {
    /// Takes what a report asks for; returns whether that's anything new.
    fn ask(&mut self, report: &Report, now: Instant) -> bool {
        let on_its_way = self.last_keyframe.is_some_and(|(id, sent)| {
            now - sent < KEYFRAME_TIMEOUT && report.newest.is_none_or(|n| !is_newer(n, id))
        });
        let keyframe = report.keyframe && !on_its_way && !self.keyframe;
        self.keyframe |= keyframe;

        let is_new = |(_, last): &Lost| self.repaired.is_none_or(|done| is_newer(*last, done));
        let lost = merge_lost(self.lost, report.lost.filter(is_new));
        let more_lost = lost != self.lost;
        self.lost = lost;
        keyframe || more_lost
    }

    const fn pending(&self) -> Repair {
        match (self.keyframe, self.lost) {
            (true, _) => Repair::Keyframe,
            (false, Some(lost)) => Repair::Lost(lost),
            (false, None) => Repair::None,
        }
    }

    /// Takes what the next frame must repair.
    fn take(&mut self) -> Repair {
        let repair = self.pending();
        if let Some((_, last)) = self.lost.take() {
            self.repaired = Some(self.repaired.map_or(last, |done| newer(done, last)));
        }
        self.keyframe = false;
        repair
    }

    /// Frame `id` is a keyframe, which is all that's needed.
    const fn keyframe_sent(&mut self, id: u32, now: Instant) {
        self.keyframe = false;
        self.lost = None;
        self.repaired = Some(id);
        self.last_keyframe = Some((id, now));
    }
}

impl Viewer {
    /// A viewer at this address.
    pub fn new(udp: Arc<Udp>, addr: SocketAddr, stream: Sealer) -> Self {
        Self {
            udp,
            stream,
            state: Mutex::new(State {
                addr,
                heard: Instant::now(),
                loss: LossEstimate::default(),
                feedback: Feedback::default(),
                needs: Needs::default(),
                wishes: None,
                cursor: 0,
                stamp: None,
                took: (Duration::ZERO, 0, 0),
            }),
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.state.lock().unwrap().addr
    }

    /// The viewer, for people to read.
    pub fn name(&self) -> String {
        self.addr().to_string()
    }

    /// How long ago the last report came.
    pub fn silence(&self) -> Duration {
        self.state.lock().unwrap().heard.elapsed()
    }

    /// What its reports tell of the packet loss.
    pub fn loss(&self) -> LossEstimate {
        self.state.lock().unwrap().loss
    }

    /// `count` more datagrams of the stream went to it.
    pub fn sent(&self, count: usize) {
        self.state.lock().unwrap().loss.sent(count);
    }

    /// What it wants to get, once it has said so.
    pub fn wishes(&self) -> Option<Wishes> {
        self.state.lock().unwrap().wishes
    }

    /// Takes a report, the newest so far, that came from `from`. Returns whether the viewer
    /// needs or wants something it didn't before.
    pub fn report(&self, report: &Report, from: SocketAddr) -> bool {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap();
        // Its port may change, but it can't have its stream sent to someone else.
        if state.addr.ip() != from.ip() {
            return false;
        }
        if state.addr != from {
            println!("Viewer at {} moved to {from}", state.addr);
            state.addr = from;
        }
        state.heard = now;
        state.loss.report(report);
        if report.loss.is_some() {
            state.feedback.loss = report.loss;
        }
        if report.congestion.is_some() {
            state.feedback.congestion = report.congestion;
        }
        let wishes = state.wishes.replace(report.wishes);
        state.cursor = report.cursor;
        state.stamp = Some((report.stamp, now));
        let more = state.needs.ask(report, now);
        more || wishes != Some(report.wishes)
    }

    /// A picture it gets took this long from coming to starting to go out.
    pub fn took(&self, time: Duration) {
        let took = &mut self.state.lock().unwrap().took;
        took.0 += time;
        took.1 += 1;
    }

    /// What to tell it of the latency, once it sent a report (see [`Echo`]).
    pub fn echo(&self) -> Option<Echo> {
        let mut state = self.state.lock().unwrap();
        let (stamp, at) = state.stamp?;
        let (total, count, last) = &mut state.took;
        if *count > 0 {
            *last = (total.as_micros() / u128::from(*count))
                .try_into()
                .unwrap_or(u32::MAX);
            (*total, *count) = (Duration::ZERO, 0);
        }
        Some(Echo {
            stamp,
            held_us: at.elapsed().as_micros().try_into().unwrap_or(u32::MAX),
            sharer_us: *last,
        })
    }

    /// The newest cursor shape it has all of, as it said last.
    /// (Only Linux captures send the pointer apart from the pictures.)
    #[cfg(target_os = "linux")]
    pub fn cursor(&self) -> u32 {
        self.state.lock().unwrap().cursor
    }

    /// Takes the reports congestion control hasn't seen yet.
    pub fn take_feedback(&self) -> Feedback {
        std::mem::take(&mut self.state.lock().unwrap().feedback)
    }

    /// What the viewer is waiting for.
    pub fn pending(&self) -> Repair {
        self.state.lock().unwrap().needs.pending()
    }

    /// Takes what the viewer is waiting for: what the next frame must repair.
    pub fn take_repair(&self) -> Repair {
        self.state.lock().unwrap().needs.take()
    }

    /// Frame `id`, which is sent now, is a keyframe.
    pub fn keyframe_sent(&self, id: u32) {
        let now = Instant::now();
        self.state.lock().unwrap().needs.keyframe_sent(id, now);
    }

    /// Where to send the stream; nowhere while the viewer is silent.
    pub fn listens_at(&self) -> Option<SocketAddr> {
        let state = self.state.lock().unwrap();
        (state.heard.elapsed() < SILENT_AFTER).then_some(state.addr)
    }

    /// Seals a packet into `buf`.
    pub fn seal<'a>(&self, packet: &[u8], buf: &'a mut [u8; MAX_DATAGRAM]) -> &'a [u8] {
        self.stream.seal(packet, buf)
    }

    pub fn send_to(&self, datagram: &[u8], addr: SocketAddr) -> io::Result<()> {
        self.udp.send_to(datagram, addr)
    }

    /// The socket its stream goes through.
    pub fn udp(&self) -> Arc<Udp> {
        self.udp.clone()
    }

    /// Sends a notice, at `now_us` as the stream counts it.
    pub fn notify(&self, notice: Notice, now_us: u32) {
        let mut packet = [0; MAX_PACKET];
        self.tell(notice_packet(&mut packet, now_us, notice));
    }

    /// Sends a packet that's sent again later, if it's lost (a notice, say).
    pub fn tell(&self, packet: &[u8]) {
        let mut datagram = [0; MAX_DATAGRAM];
        // Losing one is fine, and so is one that can't be sent.
        let _ = (self.udp).send_to(self.stream.seal(packet, &mut datagram), self.addr());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer(addr: &str) -> Viewer {
        let udp = Arc::new(Udp::bind("127.0.0.1:0".parse().unwrap()).unwrap());
        Viewer::new(udp, addr.parse().unwrap(), Sealer::new(&[0; 32]))
    }

    #[test]
    fn repairs_combine() {
        let lost = |first, last| Repair::Lost((first, last));
        assert_eq!(Repair::None.and(Repair::None), Repair::None);
        assert_eq!(Repair::None.and(lost(3, 4)), lost(3, 4));
        assert_eq!(lost(3, 4).and(Repair::Keyframe), Repair::Keyframe);
        assert_eq!(lost(3, 4).and(lost(6, 9)), lost(3, 9));
        assert_eq!(lost(u32::MAX, 1).and(lost(0, 5)), lost(u32::MAX, 5));
    }

    #[test]
    fn asking_again_changes_nothing() {
        let (mut needs, now) = (Needs::default(), Instant::now());
        let lost = |first, last| Report {
            lost: Some((first, last)),
            ..Default::default()
        };
        assert!(needs.ask(&lost(5, 6), now));
        assert!(!needs.ask(&lost(5, 6), now), "nothing new");
        assert_eq!(needs.take(), Repair::Lost((5, 6)));
        // The viewer keeps reporting it until the repair gets there.
        assert!(!needs.ask(&lost(5, 6), now));
        assert_eq!(needs.pending(), Repair::None);
        // The repair got lost too, or what came between.
        assert!(needs.ask(&lost(5, 9), now));
        assert_eq!(needs.take(), Repair::Lost((5, 9)));
        // A report of the first loss that comes late.
        assert!(!needs.ask(&lost(5, 6), now));
        // A loss that comes on top of one that's waiting.
        assert!(needs.ask(&lost(5, 10), now));
        assert!(needs.ask(&lost(5, 12), now));
        assert_eq!(needs.take(), Repair::Lost((5, 12)));
        assert_eq!(needs.take(), Repair::None);
        // Ids wrap around.
        needs.repaired = Some(u32::MAX - 1);
        assert!(!needs.ask(&lost(u32::MAX - 3, u32::MAX - 1), now));
        assert!(needs.ask(&lost(u32::MAX - 3, 2), now));
    }

    #[test]
    fn keyframes_are_sent_once() {
        let (mut needs, now) = (Needs::default(), Instant::now());
        let blank = |newest| Report {
            keyframe: true,
            newest,
            lost: Some((2, 3)),
            ..Default::default()
        };
        // Nothing was sent yet.
        assert!(needs.ask(&blank(None), now));
        assert!(!needs.ask(&blank(None), now));
        assert_eq!(needs.take(), Repair::Keyframe);
        needs.keyframe_sent(7, now);
        // It's on its way; the older losses don't matter anymore.
        assert!(!needs.ask(&blank(None), now));
        assert!(!needs.ask(&blank(Some(6)), now));
        assert!(!needs.ask(&blank(Some(7)), now));
        assert_eq!(needs.pending(), Repair::None);
        // It was overtaken, so it's lost...
        assert!(needs.ask(&blank(Some(8)), now));
        needs.keyframe_sent(9, now);
        // ...or it's taking too long.
        assert!(!needs.ask(&blank(Some(9)), now + KEYFRAME_TIMEOUT / 2));
        assert!(needs.ask(&blank(Some(9)), now + KEYFRAME_TIMEOUT));
        // One that comes for another reason will do.
        needs.keyframe_sent(10, now);
        assert_eq!(needs.take(), Repair::None);
    }

    #[test]
    fn wishes_are_news_once() {
        let viewer = viewer("198.51.100.7:4000");
        assert_eq!(viewer.wishes(), None);
        let mut report = Report::default();
        assert!(viewer.report(&report, viewer.addr()));
        assert_eq!(viewer.wishes(), Some(Wishes::default()));
        assert!(!viewer.report(&report, viewer.addr()));
        report.wishes.quality.lines = 720;
        assert!(viewer.report(&report, viewer.addr()));
        assert!(!viewer.report(&report, viewer.addr()));
        report.wishes.audio = false;
        assert!(viewer.report(&report, viewer.addr()));
        assert_eq!(viewer.wishes(), Some(report.wishes));
    }

    #[test]
    fn viewers_move_but_not_away() {
        let viewer = viewer("198.51.100.7:4000");
        let report = Report::default();
        let at = |addr: &str| addr.parse().unwrap();
        viewer.report(&report, at("198.51.100.7:5000"));
        assert_eq!(viewer.addr(), at("198.51.100.7:5000"));
        let keyframe = Report {
            keyframe: true,
            ..report
        };
        assert!(!viewer.report(&keyframe, at("203.0.113.5:5000")));
        assert_eq!(viewer.addr(), at("198.51.100.7:5000"));
        assert_eq!(viewer.pending(), Repair::None);
    }

    #[test]
    fn silent_viewers_are_not_sent_the_stream() {
        let viewer = viewer("198.51.100.7:4000");
        assert_eq!(viewer.listens_at(), Some(viewer.addr()));
        let long_ago = Instant::now() - SILENT_AFTER;
        viewer.state.lock().unwrap().heard = long_ago;
        assert_eq!(viewer.listens_at(), None);
        viewer.report(&Report::default(), viewer.addr());
        assert_eq!(viewer.listens_at(), Some(viewer.addr()));
    }

    #[test]
    fn feedback_is_taken_once() {
        let viewer = viewer("198.51.100.7:4000");
        let report = Report {
            loss: Some(0.02),
            congestion: Some(Congestion::default()),
            ..Default::default()
        };
        viewer.report(&report, viewer.addr());
        // What a report doesn't say doesn't take back what others did.
        viewer.report(&Report::default(), viewer.addr());
        let feedback = viewer.take_feedback();
        assert_eq!(feedback.loss, Some(0.02));
        assert!(feedback.congestion.is_some());
        let feedback = viewer.take_feedback();
        assert!(feedback.loss.is_none() && feedback.congestion.is_none());
        assert_eq!(viewer.loss().loss, 0.02);
    }
}
