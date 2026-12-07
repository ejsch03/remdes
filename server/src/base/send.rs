#[cfg(any(windows, target_os = "linux"))]
use crate::encoder::{Encoder, Out};
use crate::*;
use common::{
    congestion::{RateControl, Sent},
    proto::*,
};
use std::{
    collections::HashMap,
    fs::File,
    io, mem,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};

/// Wakes the capture.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// Everyone watching, shared by the viewers' sessions and the capture.
pub struct Audience {
    viewers: Mutex<Vec<(u64, Arc<Viewer>)>>,
    next_id: AtomicU64,
    /// Viewers streaming failed for, and why.
    failed: Mutex<HashMap<u64, String>>,
    /// What send times count from, for video and audio alike: viewers measure queueing
    /// delay from both.
    epoch: Instant,
    /// Tells the capture that viewers came, left or need something.
    waker: OnceLock<Waker>,
}

impl Default for Audience {
    fn default() -> Self {
        Self {
            viewers: Mutex::default(),
            next_id: AtomicU64::default(),
            failed: Mutex::default(),
            epoch: Instant::now(),
            waker: OnceLock::new(),
        }
    }
}

impl Audience {
    /// What [`Audience::wake`] does from now on.
    pub fn set_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        let _ = self.waker.set(Arc::new(waker));
    }

    /// What wakes the capture, for others to call.
    pub fn waker(&self) -> Waker {
        match self.waker.get() {
            Some(waker) => waker.clone(),
            None => Arc::new(|| {}),
        }
    }

    /// Tells the capture that viewers came, left or need something, in case the screen
    /// isn't changing.
    pub fn wake(&self) {
        if let Some(waker) = self.waker.get() {
            waker();
        }
    }

    /// Microseconds since the epoch, for a packet's send time (wrapping around).
    pub fn now_us(&self) -> u32 {
        self.epoch.elapsed().as_micros() as u32
    }

    /// Sends a packet of audio to everyone who wants to hear it, except where `lose` says to
    /// drop it (to simulate packet loss).
    pub fn send_audio(&self, packet: &[u8], mut lose: impl FnMut() -> bool) {
        let mut buf = [0; MAX_DATAGRAM];
        let viewers = self.viewers.lock().unwrap();
        let failed = self.failed.lock().unwrap();
        for (id, viewer) in viewers.iter() {
            if !failed.contains_key(id)
                && viewer.wishes().is_some_and(|wishes| wishes.audio)
                && let Some(addr) = viewer.listens_at()
                && !lose()
            {
                // Losing some is fine, and the video's sends report errors already.
                let _ = viewer.send_to(viewer.seal(packet, &mut buf), addr);
            }
        }
    }

    /// Adds a viewer; returns its id.
    pub fn join(&self, viewer: Arc<Viewer>) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.viewers.lock().unwrap().push((id, viewer));
        self.wake();
        id
    }

    /// Everyone watching, with their ids.
    /// (Only Linux captures send the pointer apart from the pictures.)
    #[cfg(target_os = "linux")]
    pub fn viewers(&self) -> Vec<(u64, Arc<Viewer>)> {
        self.viewers.lock().unwrap().clone()
    }

    /// Removes a viewer; returns why streaming to it failed, if it did.
    pub fn leave(&self, id: u64) -> Option<String> {
        self.viewers.lock().unwrap().retain(|(v, _)| *v != id);
        let why = self.failed.lock().unwrap().remove(&id);
        self.wake();
        why
    }

    /// Why streaming to a viewer failed, if it did.
    pub fn failure(&self, id: u64) -> Option<String> {
        self.failed.lock().unwrap().get(&id).cloned()
    }

    /// Streaming failed for everyone watching.
    pub fn fail_all(&self, why: &str) {
        let viewers = self.viewers.lock().unwrap();
        let mut failed = self.failed.lock().unwrap();
        for (id, _) in viewers.iter() {
            failed.entry(*id).or_insert_with(|| why.to_string());
        }
    }

    /// How many watch that streaming hasn't failed for.
    #[cfg(target_os = "linux")]
    pub fn viewer_count(&self) -> usize {
        let viewers = self.viewers.lock().unwrap();
        let failed = self.failed.lock().unwrap();
        viewers
            .iter()
            .filter(|(id, _)| !failed.contains_key(id))
            .count()
    }

    /// Whether anyone is watching that streaming hasn't failed for.
    #[cfg(windows)]
    pub fn is_watched(&self) -> bool {
        self.any(|_| true)
    }

    /// Whether anyone wants to hear something.
    pub fn is_heard(&self) -> bool {
        self.any(|viewer| viewer.wishes().is_some_and(|wishes| wishes.audio))
    }

    /// Whether there's one like that among those watching that streaming hasn't failed for.
    fn any(&self, like: impl Fn(&Viewer) -> bool) -> bool {
        let viewers = self.viewers.lock().unwrap();
        let failed = self.failed.lock().unwrap();
        viewers
            .iter()
            .any(|(id, viewer)| !failed.contains_key(id) && like(viewer))
    }

    /// Those watching that streaming hasn't failed for, and who have said what they want.
    pub fn watching(&self) -> Vec<(u64, Arc<Viewer>, Quality)> {
        let viewers = self.viewers.lock().unwrap();
        let failed = self.failed.lock().unwrap();
        (viewers.iter())
            .filter(|(id, _)| !failed.contains_key(id))
            .filter_map(|(id, viewer)| Some((*id, viewer.clone(), viewer.wishes()?.quality)))
            .collect()
    }

    /// What send times count from.
    pub fn epoch(&self) -> Instant {
        self.epoch
    }
}

/// How frames are sent; the same for every viewer.
#[derive(Clone, Debug)]
pub struct SendConfig {
    /// Lower the bitrate while the network is congested.
    pub congestion_control: bool,
    pub fec: FecSetting,
    /// Also write the encoded stream to this file.
    pub dump: Option<Arc<File>>,
    /// Drop this fraction of datagrams on purpose, to test loss recovery.
    pub simulate_loss: f32,
    /// Send through a simulated bottleneck of these capacities (Mbps), to test
    /// congestion control. See [`SimulatedLink`].
    pub simulate_link: Vec<f32>,
}

/// xorshift64, for simulated loss.
pub struct Rng(u64);

impl Rng {
    pub fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64);
        Self(nanos | 1)
    }

    pub fn chance(&mut self, p: f32) -> bool {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 40) as f32 / (1u64 << 24) as f32) < p
    }
}

/// Sends the stream to one viewer, with error correction and congestion control of
/// its own.
pub struct Sender {
    pub id: u64,
    pub viewer: Arc<Viewer>,
    /// The viewer's number for the frame it gets next. Viewers count without gaps, whatever
    /// rendition they get.
    next: u32,
    /// What to add to the rendition's numbers for the viewer's; nothing until the viewer gets
    /// a keyframe of it, as there's nothing to send before that.
    offset: Option<u32>,
    packetizer: Packetizer,
    /// Where the frame being sent goes, unless it doesn't go anywhere.
    sending: Option<SocketAddr>,
    wire: Wire,
    fec: FecSetting,
    /// What frames' send times count from.
    epoch: Instant,
    /// The most it's sent, in bits per second.
    bitrate: u32,
    /// Congestion control, unless it's off.
    rate: Option<RateControl>,
    /// Bytes of video, and bytes in all, sent since the last congestion report came.
    video_bytes: usize,
    sent_bytes: usize,
    since_report: Instant,
    stats: ViewerStats,
}

/// How a viewer's datagrams go, and what those of the frame being sent add up to.
struct Wire {
    /// The datagram being sent, sealed.
    datagram: Box<[u8; MAX_DATAGRAM]>,
    simulate_loss: f32,
    link: Option<SimulatedLink>,
    rng: Rng,
    datagrams: usize,
    data_bytes: usize,
    recovery_bytes: usize,
}

impl Wire {
    /// Seals `packet` for `viewer` and sends it to `addr`.
    fn send(&mut self, viewer: &Viewer, addr: SocketAddr, packet: &[u8]) -> io::Result<()> {
        self.datagrams += 1;
        let datagram = viewer.seal(packet, &mut self.datagram);
        match PacketHeader::read(packet).is_some_and(|h| h.is_recovery()) {
            true => self.recovery_bytes += datagram.len(),
            false => self.data_bytes += datagram.len(),
        }
        if self.simulate_loss > 0.0 && self.rng.chance(self.simulate_loss) {
            return io::Result::Ok(());
        }
        match &mut self.link {
            Some(link) => {
                link.send(datagram, addr);
                io::Result::Ok(())
            }
            None => viewer.send_to(datagram, addr),
        }
    }
}

impl Sender {
    /// Sends `bitrate` at most.
    pub fn new(
        id: u64,
        viewer: Arc<Viewer>,
        bitrate: u32,
        cfg: &SendConfig,
        epoch: Instant,
    ) -> Self {
        let link = (!cfg.simulate_link.is_empty())
            .then(|| SimulatedLink::new(&cfg.simulate_link, viewer.udp()));
        Self {
            id,
            next: 0,
            offset: None,
            packetizer: Packetizer::default(),
            sending: None,
            wire: Wire {
                datagram: Box::new([0; MAX_DATAGRAM]),
                simulate_loss: cfg.simulate_loss,
                link,
                rng: Rng::new(),
                datagrams: 0,
                data_bytes: 0,
                recovery_bytes: 0,
            },
            fec: cfg.fec,
            epoch,
            bitrate,
            rate: cfg.congestion_control.then(|| RateControl::new(bitrate)),
            video_bytes: 0,
            sent_bytes: 0,
            since_report: Instant::now(),
            stats: ViewerStats::default(),
            viewer,
        }
    }

    /// Sends `bitrate` at most from now on.
    fn set_bitrate(&mut self, bitrate: u32) {
        self.bitrate = bitrate;
        if let Some(rate) = &mut self.rate {
            rate.set_max(bitrate);
        }
    }

    /// The rendition's frame `id` is a keyframe.
    fn keyframe(&mut self, id: u32) {
        self.offset = Some(self.next.wrapping_sub(id));
        self.viewer.keyframe_sent(self.next);
    }

    /// What the viewer asks for, as the rendition counts frames.
    fn needs(&self, repair: impl FnOnce(&Viewer) -> Repair) -> Repair {
        // The keyframe it waits for repairs everything.
        let Some(offset) = self.offset else {
            return Repair::None;
        };
        match repair(&self.viewer) {
            Repair::Lost((first, last)) => {
                Repair::Lost((first.wrapping_sub(offset), last.wrapping_sub(offset)))
            }
            repair => repair,
        }
    }

    /// The bitrate this viewer can take, in bits per second: the configured one, or
    /// lower while the network on the way is congested.
    fn bitrate(&mut self) -> u32 {
        let feedback = self.viewer.take_feedback();
        let now_us = self.epoch.elapsed().as_micros() as u64;
        let Some(rate) = &mut self.rate else {
            return self.bitrate;
        };
        if let Some(loss) = feedback.loss {
            rate.loss(now_us, loss);
        }
        if let Some(report) = feedback.congestion {
            let secs = mem::replace(&mut self.since_report, Instant::now())
                .elapsed()
                .as_secs_f64()
                .max(1e-3);
            let bps = |bytes: usize| bytes as f64 * 8.0 / secs;
            let sent = Sent {
                video_bps: bps(mem::take(&mut self.video_bytes)),
                total_bps: bps(mem::take(&mut self.sent_bytes)),
            };
            rate.congestion(now_us, report, sent);
        }
        rate.bitrate()
    }

    /// Starts sending the rendition's frame `id`, predicted from `depth` frames before.
    fn start(&mut self, id: u32, depth: u8) {
        self.sending = None;
        let Some(offset) = self.offset else {
            return;
        };
        let frame_id = id.wrapping_add(offset);
        self.next = frame_id.wrapping_add(1);
        let Some(addr) = self.viewer.listens_at() else {
            self.stats.silent = true;
            return;
        };
        self.packetizer.start(PacketHeader {
            sent_us: self.epoch.elapsed().as_micros() as u32,
            frame_id,
            kind: KIND_VIDEO,
            depth,
            ..Default::default()
        });
        self.sending = Some(addr);
    }

    /// Sends what `frame`, the start of the frame being sent, has that can go already.
    fn more(&mut self, frame: &[u8]) {
        let Some(addr) = self.sending else {
            return;
        };
        let (wire, viewer) = (&mut self.wire, &self.viewer);
        if let Err(e) = self
            .packetizer
            .more(frame, |packet| wire.send(viewer, addr, packet))
        {
            self.stats.send_error(&e);
            self.sending = None;
        }
    }

    /// Sends the rest of `frame`, the frame being sent, with its error correction.
    fn finish(&mut self, frame: &[u8]) {
        // It gets none of it, or no more (a send failed).
        let Some(addr) = self.sending.take() else {
            self.settle(0);
            return;
        };
        let loss = self.viewer.loss();
        let fec = match self.fec {
            FecSetting::Auto => Fec::Adaptive(loss),
            FecSetting::Fixed(fec) => Fec::Fixed(fec),
        };
        let (wire, viewer) = (&mut self.wire, &self.viewer);
        let sent = (self.packetizer).finish(frame, fec, |packet| wire.send(viewer, addr, packet));
        if let Err(e) = sent {
            self.stats.send_error(&e);
        }
        self.settle(frame.len());
        self.stats.loss = loss.loss;
        if let Some(rate) = &self.rate {
            self.stats.queue_us = rate.queue_us();
            self.stats.lowered_bitrate = (rate.bitrate() < self.bitrate).then(|| rate.bitrate());
        }
    }

    /// Sends nothing more of the frame being sent.
    fn abandon(&mut self) {
        self.sending = None;
        self.settle(0);
    }

    /// Counts what went of a frame that's over, of which `video_bytes` were video.
    fn settle(&mut self, video_bytes: usize) {
        let wire = &mut self.wire;
        self.viewer.sent(mem::take(&mut wire.datagrams));
        let data_bytes = mem::take(&mut wire.data_bytes);
        let recovery_bytes = mem::take(&mut wire.recovery_bytes);
        self.video_bytes += video_bytes;
        self.sent_bytes += data_bytes + recovery_bytes;
        self.stats.fec_bytes += recovery_bytes;
    }
}

/// Keyframes follow each other at least this far apart. They're big and rough, and
/// everyone gets them: a viewer that keeps asking shouldn't spoil the stream for the rest.
const KEYFRAME_SPACING: Duration = Duration::from_millis(100);

/// The stream of a rendition: encoded once, then sent to each viewer its own way. Viewers
/// share the encoder, so they share its bitrate (the lowest any of them can take), keyframes
/// and repairs.
pub struct Broadcast {
    /// What it's called in the statistics.
    name: String,
    /// The most it takes, in bits per second.
    bitrate: u32,
    senders: Vec<Sender>,
    frame_id: u32,
    /// A viewer joined or can't decode, and needs a keyframe.
    keyframe_wanted: bool,
    last_keyframe: Option<Instant>,
    /// The last frame was one.
    at_keyframe: bool,
    /// The frame to send next; encoders write into it (see [`Out`]).
    pub frame: Vec<u8>,
    /// The frame being encoded started going out: its id, and what it's predicted from...
    sending: Option<(u32, u8)>,
    /// ...and when.
    early_at: Option<Instant>,
    /// What went out of it isn't its start after all.
    spoiled: bool,
    stats: Stats,
}

impl Broadcast {
    pub fn new(name: String, bitrate: u32) -> Self {
        Self {
            name,
            bitrate,
            senders: Vec::new(),
            frame_id: 0,
            keyframe_wanted: false,
            last_keyframe: None,
            at_keyframe: false,
            frame: Vec::new(),
            sending: None,
            early_at: None,
            spoiled: false,
            stats: Stats::default(),
        }
    }

    /// It takes `bitrate` at most from now on.
    pub fn set_bitrate(&mut self, bitrate: u32) {
        self.bitrate = bitrate;
        for sender in &mut self.senders {
            sender.set_bitrate(bitrate);
        }
    }

    /// Whether the last frame was a keyframe.
    pub fn is_at_keyframe(&self) -> bool {
        self.at_keyframe
    }

    /// Whether anyone gets it.
    pub fn is_watched(&self) -> bool {
        !self.senders.is_empty()
    }

    /// Whether this viewer gets it.
    pub fn has(&self, id: u64) -> bool {
        self.senders.iter().any(|sender| sender.id == id)
    }

    /// Whether nobody but this viewer gets it.
    pub fn has_only(&self, id: u64) -> bool {
        self.senders.iter().all(|sender| sender.id == id)
    }

    /// Sends it to one more.
    pub fn add(&mut self, mut sender: Sender) {
        // It has nothing of this one's yet.
        sender.offset = None;
        sender.set_bitrate(self.bitrate);
        self.senders.push(sender);
        self.keyframe_wanted = true;
    }

    /// Doesn't send it to this viewer anymore.
    pub fn remove(&mut self, id: u64) -> Option<Sender> {
        let i = self.senders.iter().position(|sender| sender.id == id)?;
        Some(self.senders.swap_remove(i))
    }

    /// Doesn't send it to anyone but viewers like this anymore.
    pub fn retain(&mut self, like: impl Fn(u64) -> bool) {
        self.senders.retain(|sender| like(sender.id));
    }

    /// The id the next frame sent will carry. Encoders tag frames with it, so a loss
    /// a viewer reports names the encoder's own frames.
    pub fn next_frame_id(&self) -> u32 {
        self.frame_id
    }

    /// What viewers are waiting for, without taking it.
    fn pending(&self) -> Repair {
        let wanted = match self.keyframe_wanted {
            true => Repair::Keyframe,
            false => Repair::None,
        };
        self.senders.iter().fold(wanted, |repair, sender| {
            repair.and(sender.needs(Viewer::pending))
        })
    }

    /// When the next keyframe may go out.
    fn keyframe_due(&self) -> Instant {
        let now = Instant::now();
        self.last_keyframe
            .map_or(now, |last| now.max(last + KEYFRAME_SPACING))
    }

    /// When to repair what viewers are waiting for, if they are.
    pub fn repair_due(&self) -> Option<Instant> {
        match self.pending() {
            Repair::None => None,
            Repair::Keyframe => Some(self.keyframe_due()),
            Repair::Lost(_) => Some(Instant::now()),
        }
    }

    /// Takes the viewers' pending requests: what the next frame must repair.
    fn take_repair(&mut self) -> Repair {
        let repair = self.senders.iter().fold(Repair::None, |repair, sender| {
            repair.and(sender.needs(Viewer::take_repair))
        });
        if !self.keyframe_wanted && repair != Repair::Keyframe {
            return repair;
        }
        // A keyframe repairs the rest too; until it's due, nothing else needs to.
        self.keyframe_wanted = self.keyframe_due() > Instant::now();
        match self.keyframe_wanted {
            true => Repair::None,
            false => Repair::Keyframe,
        }
    }

    /// Has `encoder` repair what viewers are waiting for with its next frame, at the most
    /// bitrate they can all take. Returns whether there's anything it repairs.
    #[cfg(any(windows, target_os = "linux"))]
    pub fn prepare(&mut self, encoder: &mut Encoder) -> Result<bool> {
        let bitrates = self.senders.iter_mut().map(Sender::bitrate);
        let bitrate = bitrates.min().unwrap_or(self.bitrate);
        encoder.set_bitrate(bitrate, self.bitrate);
        let mut repair = self.take_repair();
        if let Repair::Lost((first, last)) = repair {
            // Intra refresh would heal the picture too, but that takes a second or two of
            // frames, with the damage in sight meanwhile.
            if encoder.invalidate(first, last)? {
                self.stats.invalidations += 1;
                return Ok(true);
            }
            self.keyframe_wanted = true;
            repair = self.take_repair();
        }
        if repair == Repair::Keyframe {
            encoder.request_keyframe();
        }
        Ok(repair == Repair::Keyframe)
    }

    /// Starts sending a frame predicted from `depth` frames before (0: it's a keyframe);
    /// returns its id.
    fn start(&mut self, depth: u8) -> u32 {
        let keyframe = depth == 0;
        self.at_keyframe = keyframe;
        let id = self.frame_id;
        self.frame_id = self.frame_id.wrapping_add(1);
        if keyframe {
            self.last_keyframe = Some(Instant::now());
            self.keyframe_wanted = false;
        }
        for sender in &mut self.senders {
            if keyframe {
                sender.keyframe(id);
            }
            sender.start(id, depth);
        }
        id
    }

    /// Sends the rest of [`Broadcast::frame`] to every viewer, or all of it if none went
    /// early; it's predicted from `depth` frames before (0: it's a keyframe). It took
    /// `encode_time` to encode, and it's of a picture that came `took` ago, if it's a new
    /// one.
    pub fn send(&mut self, depth: u8, encode_time: Duration, took: Option<Duration>) {
        let early = self.sending.take();
        let ahead = self.early_at.take().map(|at| at.elapsed());
        let spoiled = mem::take(&mut self.spoiled) || early.is_some_and(|(_, d)| d != depth);
        if early.is_none() {
            self.start(depth);
        }
        for sender in &mut self.senders {
            if spoiled {
                sender.abandon();
                continue;
            }
            sender.finish(&self.frame);
            if let Some(took) = took {
                // Until it started going: the viewer's part starts with its first packet.
                sender
                    .viewer
                    .took(took.saturating_sub(ahead.unwrap_or_default()));
            }
        }

        self.stats.record(self.frame.len(), encode_time, depth == 0);
        self.stats.early += u32::from(early.is_some());
        self.stats.ahead += ahead.unwrap_or_default();
        self.stats.withheld += u32::from(spoiled);
        if let Some(secs) = self.stats.due() {
            self.stats.print(&self.name, secs);
            for sender in &mut self.senders {
                sender.stats.print(&sender.viewer.name(), secs);
            }
            println!();
        }
    }

    /// The frame being encoded won't be: what went of it is all there is.
    pub fn abandon(&mut self) {
        self.spoiled = false;
        self.early_at = None;
        if self.sending.take().is_some() {
            self.senders.iter_mut().for_each(Sender::abandon);
        }
    }
}

/// An encoder puts frames into it, and what's done of them goes out at once.
#[cfg(any(windows, target_os = "linux"))]
impl Out for Broadcast {
    fn frame(&mut self) -> &mut Vec<u8> {
        &mut self.frame
    }

    fn early(&mut self, depth: u8) {
        match self.sending {
            _ if self.spoiled => return,
            Some((_, started)) if started != depth => {
                self.spoiled = true;
                return;
            }
            Some(_) => {}
            None => {
                self.sending = Some((self.start(depth), depth));
                self.early_at = Some(Instant::now());
            }
        }
        for sender in &mut self.senders {
            sender.more(&self.frame);
        }
    }

    fn spoiled(&mut self) {
        self.spoiled = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::{
        crypt::{Opener, Sealer},
        udp::{self, Udp},
    };

    fn sender(id: u64) -> (Sender, Arc<Viewer>) {
        let cfg = SendConfig {
            congestion_control: true,
            fec: FecSetting::Auto,
            dump: None,
            simulate_loss: 0.0,
            simulate_link: Vec::new(),
        };
        let udp = Arc::new(Udp::bind("127.0.0.1:0".parse().unwrap()).unwrap());
        let addr = udp.local_addr().unwrap();
        let viewer = Arc::new(Viewer::new(udp, addr, Sealer::new(&[0; 32])));
        let sender = Sender::new(id, viewer.clone(), 1_000_000, &cfg, Instant::now());
        (sender, viewer)
    }

    fn broadcast_to_one() -> (Broadcast, Arc<Viewer>) {
        let mut broadcast = Broadcast::new(String::new(), 1_000_000);
        let (sender, viewer) = sender(0);
        broadcast.add(sender);
        (broadcast, viewer)
    }

    #[test]
    fn keyframes_keep_apart() {
        let (mut broadcast, viewer) = broadcast_to_one();
        let report = |report: Report| viewer.report(&report, viewer.addr());
        // A viewer that got something newer than the last keyframe, and needs another.
        let ask = |newest| {
            report(Report {
                keyframe: true,
                newest: Some(newest),
                ..Default::default()
            })
        };
        let lost = |first, last| {
            report(Report {
                lost: Some((first, last)),
                ..Default::default()
            })
        };
        // For the viewer that joined.
        assert!(broadcast.repair_due().unwrap() <= Instant::now());
        assert_eq!(broadcast.take_repair(), Repair::Keyframe);
        broadcast.send(0, Duration::ZERO, None);
        assert_eq!(broadcast.repair_due(), None);
        assert_eq!(broadcast.take_repair(), Repair::None);

        // Asked for again at once, it comes a little later, along with every repair.
        assert!(ask(1));
        assert!(lost(3, 4));
        let due = broadcast.repair_due().unwrap();
        assert!(due > Instant::now());
        assert_eq!(broadcast.take_repair(), Repair::None);
        broadcast.send(1, Duration::ZERO, None);
        assert_eq!(broadcast.repair_due(), Some(due));
        thread::sleep(KEYFRAME_SPACING);
        assert_eq!(broadcast.take_repair(), Repair::Keyframe);
        broadcast.send(0, Duration::ZERO, None);
        assert_eq!(broadcast.take_repair(), Repair::None);

        // Other repairs don't wait.
        assert!(lost(5, 5));
        assert!(broadcast.repair_due().unwrap() <= Instant::now());
        assert_eq!(broadcast.take_repair(), Repair::Lost((5, 5)));

        // A keyframe that comes anyway (the size changed) will do.
        assert!(ask(6));
        assert_eq!(broadcast.take_repair(), Repair::None);
        broadcast.send(0, Duration::ZERO, None);
        assert_eq!(broadcast.repair_due(), None);
    }

    /// What the viewer got since this was last called: opened, in order.
    fn received(viewer: &Viewer, opener: &mut Opener) -> Vec<Vec<u8>> {
        let udp = viewer.udp();
        udp.set_timeout(Some(Duration::from_millis(100))).unwrap();
        let mut buf = [0; MAX_DATAGRAM];
        let mut got = Vec::new();
        while let udp::Received::Datagram(len, _) = udp.receive(&mut buf).unwrap() {
            got.push(opener.open(&mut buf[..len]).unwrap().to_vec());
        }
        got
    }

    #[test]
    fn frames_go_out_while_they_are_encoded() {
        let (mut broadcast, viewer) = broadcast_to_one();
        let mut opener = Opener::new(&[0; 32]);
        let mut reassembler = Reassembler::default();
        let mut got = |broadcast: &Broadcast| {
            let datagrams = received(&viewer, &mut opener);
            let frames = (datagrams.iter())
                .filter_map(|d| {
                    reassembler
                        .push(d)
                        .map(|f| (f.header.frame_id, f.data.to_vec()))
                })
                .collect::<Vec<_>>();
            assert!(broadcast.sending.is_none() || frames.is_empty());
            (datagrams, frames)
        };
        let frame = |seed: usize| (0..5000).map(|i| (i * 7 + seed) as u8).collect::<Vec<u8>>();
        // Comes `early`, the start of the frame, then all of it.
        let encode = |broadcast: &mut Broadcast, frame: &[u8], early: &[u8]| {
            broadcast.frame = frame[..2500].to_vec();
            Out::early(broadcast, 1);
            assert_eq!(broadcast.sending.map(|(_, depth)| depth), Some(1));
            broadcast.frame = early.to_vec();
            Out::early(broadcast, 1);
            broadcast.frame = frame.to_vec();
        };

        broadcast.frame = frame(0);
        broadcast.send(0, Duration::ZERO, None);
        assert_eq!(got(&broadcast).1, [(0, frame(0))]);

        // What's done goes at once, as far as it fills datagrams; the rest once it's all
        // encoded.
        let first = frame(1);
        encode(&mut broadcast, &first, &first[..2500]);
        let (early, none) = got(&broadcast);
        assert_eq!((early.len(), none), (2, vec![]));
        assert!(
            early
                .iter()
                .all(|d| PacketHeader::read(d).unwrap().count == 0)
        );
        thread::sleep(Duration::from_millis(5));
        broadcast.send(1, Duration::ZERO, None);
        assert_eq!(got(&broadcast).1, [(1, first)]);
        assert!(broadcast.stats.ahead >= Duration::from_millis(5));

        // A frame that turned out otherwise than what went goes no further...
        let second = frame(2);
        encode(&mut broadcast, &second, &second[..2500]);
        Out::spoiled(&mut broadcast);
        broadcast.send(1, Duration::ZERO, None);
        let (early, none) = got(&broadcast);
        let payloads: Vec<_> = early.iter().map(|d| &d[HEADER_LEN..]).collect();
        let chunks: Vec<_> = second.chunks(MAX_PAYLOAD).take(2).collect();
        assert_eq!((payloads, none), (chunks, vec![]));
        // ...nor one predicted otherwise than it said...
        let third = frame(3);
        encode(&mut broadcast, &third, &third[..4000]);
        broadcast.send(2, Duration::ZERO, None);
        assert_eq!(got(&broadcast).1, []);
        // ...nor one that the encoder gave up on.
        let fourth = frame(4);
        encode(&mut broadcast, &fourth, &fourth[..2500]);
        broadcast.abandon();
        assert_eq!(got(&broadcast).1, []);
        assert_eq!(broadcast.stats.withheld, 2);

        // Those count as lost.
        let fifth = frame(5);
        broadcast.frame = fifth.clone();
        broadcast.send(1, Duration::ZERO, None);
        assert_eq!(got(&broadcast).1, [(5, fifth)]);
        assert_eq!(reassembler.newest(), Some(5));
    }

    #[test]
    fn viewers_count_on_when_they_move() {
        let lost = |viewer: &Viewer, first, last| {
            let report = Report {
                lost: Some((first, last)),
                ..Default::default()
            };
            viewer.report(&report, viewer.addr())
        };
        let next = |broadcast: &Broadcast, i: usize| broadcast.senders[i].next;
        let (mut first, one) = broadcast_to_one();
        let mut second = Broadcast::new("[720p] ".into(), 500_000);
        let (sender, other) = sender(1);
        second.add(sender);
        // Three frames of the first, and five of the second.
        for frame in 0..3 {
            first.send(frame.min(1), Duration::ZERO, None);
        }
        for frame in 0..5 {
            second.send(frame.min(1), Duration::ZERO, None);
        }
        assert_eq!((next(&first, 0), next(&second, 0)), (3, 5));

        // It moves, and gets nothing before there's a keyframe. What it lost until then
        // doesn't matter anymore.
        assert!(first.has_only(0));
        second.add(first.remove(0).unwrap());
        assert!(!first.is_watched() && second.has(0) && !second.has_only(0));
        assert!(lost(&one, 1, 2));
        assert_eq!(second.pending(), Repair::Keyframe);
        second.send(1, Duration::ZERO, None);
        assert_eq!((next(&second, 0), next(&second, 1)), (6, 3));
        thread::sleep(KEYFRAME_SPACING);
        assert_eq!(second.take_repair(), Repair::Keyframe);
        second.send(0, Duration::ZERO, None);
        assert_eq!((next(&second, 0), next(&second, 1)), (7, 4));
        assert_eq!(second.pending(), Repair::None);
        assert!(!lost(&one, 1, 3));

        // Both lose the same frame, which each calls something else.
        second.send(1, Duration::ZERO, None);
        second.send(1, Duration::ZERO, None);
        assert_eq!((next(&second, 0), next(&second, 1)), (9, 6));
        assert!(lost(&one, 4, 4) && lost(&other, 7, 7));
        assert_eq!(second.take_repair(), Repair::Lost((7, 7)));

        // Silence doesn't confuse anyone, nor does another keyframe.
        second.send(0, Duration::ZERO, None);
        assert!(lost(&one, 7, 8) && lost(&other, 11, 11));
        assert_eq!(second.take_repair(), Repair::Lost((10, 11)));
    }
}
