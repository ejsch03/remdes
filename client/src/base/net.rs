use crate::*;
use common::{
    congestion::*,
    crypt::Opener,
    dial, handshake,
    proto::*,
    roster::parse_roster,
    udp::{Received, Udp},
};
use std::{
    sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, channel, sync_channel},
    thread,
    time::Instant,
};

/// How often the sharer hears the packet loss measured here, to size its error correction.
const LOSS_INTERVAL: Duration = Duration::from_millis(500);

/// When the sharer's system refuses what's sent there, and nothing came for this long, the
/// sharer is gone.
const REFUSAL_TIMEOUT: Duration = SECOND;

/// The sharer is told this often that the viewer leaves, this far apart, so it hears at
/// least one...
const GOODBYES: u32 = 3;
const GOODBYE_INTERVAL: Duration = Duration::from_millis(20);

/// A damaged picture is shown as it was before the loss until the sharer has repaired it,
/// which takes a round trip. If it takes this long, something went wrong: ask for a
/// keyframe.
const REPAIR_TIMEOUT: Duration = Duration::from_secs(1);

/// A report that shouldn't wait (of a loss, a keyframe wanted, new wishes) goes again this
/// long after, in case it got lost: the next one would only go a report interval later,
/// and a repair waits for it.
const REPORT_AGAIN: Duration = Duration::from_millis(5);

/// Frames in a row that should show something, but give no picture, after which the
/// decoder needs a keyframe. (It may hold back one or two.)
const MAX_EMPTY: u32 = 8;

/// UDP receive buffer, for bursts that arrive faster than they're read. The OS may cap it.
const RECV_BUFFER: usize = 2 * 1024 * 1024;

/// Frames waiting for the decoder. Enough to ride out a decoder stall (restarting after
/// a resize takes up to ~80 ms); a decoder that can't keep up drops frames instead of
/// showing them ever later.
const DECODE_QUEUE: usize = 8;

/// The newest decoded picture, waiting to be drawn.
/// The newest picture, and when its frame started to arrive.
pub type Latest = Arc<Mutex<Option<(Picture, Instant)>>>;

/// When the first datagram of each of the frames in the making came, by their ids (as
/// many as the reassembler makes at once, and one more).
#[derive(Default)]
struct Arrivals([Option<(u32, Instant)>; 4], usize);

impl Arrivals {
    /// A datagram of frame `id` came `now`.
    fn came(&mut self, id: u32, now: Instant) {
        if !self.0.iter().flatten().any(|(seen, _)| *seen == id) {
            self.0[self.1] = Some((id, now));
            self.1 = (self.1 + 1) % self.0.len();
        }
    }

    /// When frame `id` started to arrive, if it's known.
    fn of(&self, id: u32) -> Option<Instant> {
        self.0
            .iter()
            .flatten()
            .find(|(seen, _)| *seen == id)
            .map(|(_, at)| *at)
    }
}

/// The stream from the sharer, running on a background thread.
pub struct Stream {
    thread: JoinHandle<Result<()>>,
    stop: Arc<AtomicBool>,
}

impl Stream {
    /// Receives, reassembles and decodes frames, leaves the newest picture in `latest`
    /// and wakes the event loop for it ([`UserEvent::Frame`]), and tells it when the
    /// stream ends ([`UserEvent::Ended`]); both carry `session`. Asks for what's wanted
    /// according to `shared`, and follows its changes.
    pub fn start(
        cfg: Config,
        session: u32,
        latest: Latest,
        shared: Arc<Shared>,
        events: EventSender,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = spawn(move || {
            let result = stream(&cfg, session, &latest, shared, &events, &stopped);
            let _ = events.push_custom_event(UserEvent::Ended(session));
            result
        });
        Self { thread, stop }
    }

    /// Stops the stream, and waits until the decoder is closed; reports why the stream
    /// ended, if it ended on its own.
    pub fn stop(self) -> Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.join().unwrap()
    }

    /// Stops the stream, waiting at most `timeout` for the decoder to close.
    pub fn stop_within(self, timeout: Duration) {
        self.stop.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + timeout;
        while !self.thread.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Stops the stream without waiting: looking up a name may take a few more seconds to
    /// give up. It still sends [`UserEvent::Ended`] when it's done.
    pub fn cancel(self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn stream(
    cfg: &Config,
    session: u32,
    latest: &Latest,
    shared: Arc<Shared>,
    events: &EventSender,
    stop: &AtomicBool,
) -> Result<()> {
    let address = cfg.sharer().unwrap_or_default().trim();
    let password = cfg.password().unwrap_or_default();
    let target = dial::Target::resolve(address)?;
    let udp = Arc::new(cfg.bind()?);
    if let Err(e) = udp.set_receive_buffer(RECV_BUFFER) {
        log::info!("UDP receive buffer: {e}");
    }
    // Opening a GPU decoder can take a while. It's ready before the stream starts.
    let (decoder, door) = thread::scope(|s| {
        let decoder = s.spawn(|| Decoder::new(cfg.hwdec()));
        let join = (handshake::Join::new(password).watching(cfg.watch()))
            .admin(cfg.admin())
            .device(device_key());
        let door = dial::reach(&udp, &target, join, stop);
        (decoder.join().unwrap(), door)
    });
    let door = door.with_context(|| format!("connecting to {address}"))?;
    let decoder = decoder?;
    let Some(door) = door else {
        return Ok(());
    };
    let way = door.sharer();
    let mut given = cfg.code().map(str::to_owned);
    let ask = |left: Option<u32>| {
        // One given on the command line, the first time.
        if left.is_none()
            && let Some(code) = given.take()
        {
            return Some(code);
        }
        ask_code(left, &shared, session, events, stop)
    };
    // A login a code let in stands in for one, for a week.
    let remembered = cfg.admin().then(|| saved_login(address)).flatten();
    let joined =
        (door.enter(stop, remembered, ask)).with_context(|| format!("joining {address}"))?;
    let Some(link) = joined else {
        return Ok(());
    };
    let handshake::Viewer {
        stream: opener,
        reports,
        input,
        admin,
        remember,
    } = link;
    if let Some(secret) = remember {
        save_login(address, &secret);
    }
    shared.joined(way);
    let role = if admin { " as admin" } else { "" };
    println!("Connected to {way}{role}");
    // For when the sharer lets this viewer control it.
    let input = common::input::InputSender::new(input);
    shared.set_remote(Remote::new(udp.clone(), input));

    // Decode on a thread of its own, so nothing delays receiving: neither audio, nor the
    // arrival times congestion control measures.
    let (frames, queued) = sync_channel(DECODE_QUEUE);
    let failed = AtomicBool::new(false);
    let times = Arc::new(DecodeTimes::default());
    let (decoded, ended) = thread::scope(|s| {
        let decoding =
            s.spawn(|| decode(decoder, queued, session, latest, events, &failed, &times));
        let ended = Receive {
            udp,
            opener,
            reports,
            session,
            events: Some(events),
            stats: Stats::new(shared.clone(), times.clone()),
            shared,
            audio: None,
            frames,
        }
        .run(stop, &failed);
        // Closing the queue ended decoding. Its failure explains the rest, if it failed.
        (decoding.join().unwrap(), ended)
    });
    decoded?;
    match ended? {
        Ended::Stopped => Ok(()),
        Ended::Bye(why) => bail!("the sharer ended the stream: {why}"),
        Ended::Silent => bail!("the sharer stopped answering"),
        Ended::Gone => bail!("the sharer is gone"),
    }
}

/// Asks the window for a one-time code; waits until it's given, or `stop` is set.
fn ask_code(
    left: Option<u32>,
    shared: &Shared,
    session: u32,
    events: &EventSender,
    stop: &AtomicBool,
) -> Option<String> {
    let (answer, answered) = channel();
    shared.ask_code(left, answer);
    let _ = events.push_custom_event(UserEvent::Code(session));
    while !stop.load(Ordering::Relaxed) {
        match answered.recv_timeout(Duration::from_millis(100)) {
            std::result::Result::Ok(code) => return code,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
    shared.answer_code(None);
    None
}

/// A frame for the decoder.
struct Queued {
    data: Vec<u8>,
    /// When its first datagram came.
    arrived: Instant,
    keyframe: bool,
    /// Whether to show it: it isn't damaged.
    show: bool,
}

/// Decodes frames from `queued` until it closes. Leaves the newest picture in `latest`,
/// and sets `failed` when decoding fails, so a keyframe gets requested.
fn decode(
    mut decoder: Decoder,
    queued: Receiver<Queued>,
    session: u32,
    latest: &Latest,
    events: &EventSender,
    failed: &AtomicBool,
    times: &DecodeTimes,
) -> Result<()> {
    // Nothing decodes reliably after an error until a keyframe.
    let mut broken = false;
    let mut empty = 0;
    for frame in queued {
        if frame.keyframe {
            decoder.restart();
            (broken, empty) = (false, 0);
        }
        if broken {
            continue;
        }
        let start = Instant::now();
        let decoded = decoder.decode(&frame.data, frame.show);
        times.record(start.elapsed());
        let error = match decoded {
            std::result::Result::Ok(Decoded::Picture(picture)) => {
                empty = 0;
                // Replacing a picture that wasn't drawn yet drops it: the newest frame
                // shown now beats every frame shown late. Wake the event loop only if it
                // isn't already about to draw.
                if latest
                    .lock()
                    .unwrap()
                    .replace((picture, frame.arrived))
                    .is_none()
                {
                    events
                        .push_custom_event(UserEvent::Frame(session))
                        .map_err(Error::msg)?;
                }
                continue;
            }
            std::result::Result::Ok(Decoded::Hidden) => continue,
            std::result::Result::Ok(Decoded::Nothing) => {
                empty += u32::from(frame.show);
                if empty < MAX_EMPTY {
                    continue;
                }
                anyhow!("the decoder gives no pictures")
            }
            Err(e) => e,
        };
        eprintln!("{error:#}");
        broken = true;
        failed.store(true, Ordering::Relaxed);
    }
    Ok(())
}

/// How the stream ended.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    /// The viewer stopped it.
    Stopped,
    /// The sharer ended it, for this reason.
    Bye(String),
    /// Nothing came for too long.
    Silent,
    /// Nothing comes, and the system at the other end says why: nobody's there.
    Gone,
}

/// Receives the stream: reassembles video frames for the decoder, plays audio, and
/// reports to the sharer.
struct Receive<'a> {
    udp: Arc<Udp>,
    /// Opens the stream.
    opener: Opener,
    /// Seals the reports.
    reports: handshake::Reporter,
    session: u32,
    /// Tells the window when the sharer lets the viewer control it, or stops.
    events: Option<&'a EventSender>,
    shared: Arc<Shared>,
    /// While it's wanted.
    audio: Option<AudioReceiver>,
    frames: SyncSender<Queued>,
    stats: Stats,
}

impl Receive<'_> {
    /// Runs until the stream ends, then tells the sharer.
    fn run(mut self, stop: &AtomicBool, failed: &AtomicBool) -> Result<Ended> {
        let ended = self.receive(stop, failed);
        // Not that it matters to a sharer that's gone.
        for i in 0..GOODBYES {
            if i > 0 {
                thread::sleep(GOODBYE_INTERVAL);
            }
            self.report(&Report {
                leaving: true,
                wishes: self.shared.wanted().wishes(),
                ..Default::default()
            });
        }
        ended
    }

    /// Follows what's wanted; returns that, for the sharer.
    fn wishes(&mut self) -> Wishes {
        let wanted = self.shared.wanted();
        let follows = match (&self.audio, &wanted.sound) {
            (Some(audio), Some(sound)) => audio.fills(sound),
            (audio, sound) => audio.is_none() && sound.is_none(),
        };
        if !follows {
            self.audio = match wanted.sound.clone().map(AudioReceiver::new).transpose() {
                std::result::Result::Ok(audio) => audio,
                Err(e) => {
                    eprintln!("No audio: {e:#}");
                    self.shared.want(|wanted| wanted.sound = None);
                    None
                }
            };
        }
        wanted.wishes()
    }

    fn report(&self, report: &Report) {
        self.send(&self.reports.seal(report));
    }

    /// Sends what's sent again and again: a lost datagram is fine, and so is one that can't be
    /// sent.
    fn send(&self, datagram: &[u8]) {
        if let Err(e) = self.udp.send(datagram) {
            log::info!("UDP: {e}");
        }
    }

    fn receive(&mut self, stop: &AtomicBool, failed: &AtomicBool) -> Result<Ended> {
        let mut reassembler = Reassembler::default();
        let mut datagram = [0; MAX_DATAGRAM];
        // Nothing decodes before the first keyframe, nor reliably after a decoding error.
        let mut need_keyframe = true;
        // Lost frames, until the sharer stops predicting from them.
        let mut damage = Damage::default();
        // The newest frame that looked lost, and was told as such.
        let mut doubted: Option<u32> = None;
        let mut damaged_since: Option<Instant> = None;
        // Arrival times count from here.
        let epoch = Instant::now();
        let mut arrivals = Arrivals::default();
        let mut congestion = CongestionMeter::default();
        let (mut last_congestion, mut last_loss) = (epoch, epoch);
        // When the sharer was last heard of, and last told anything.
        let mut heard = epoch;
        let mut last_report: Option<Instant> = None;
        // There's news for it that shouldn't wait.
        let mut urgent = false;
        // What it was told the viewer wants, and the admin's order it was told.
        let mut told = self.wishes();
        let mut ordered = None;
        // When that goes again.
        let mut again: Option<Instant> = None;
        // Wakes up now and then to report, and to notice that nothing comes; sooner while a
        // report is to go again.
        let mut timeout = REPORT_INTERVAL;
        self.udp.set_timeout(Some(timeout))?;

        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(Ended::Stopped);
            }
            let now = Instant::now();
            if now - heard >= TIMEOUT {
                return Ok(Ended::Silent);
            }
            damaged_since = damage.lost().and(damaged_since.or(Some(now)));
            let unrepaired = damaged_since.is_some_and(|since| now - since >= REPAIR_TIMEOUT);
            if (failed.swap(false, Ordering::Relaxed) || unrepaired) && !need_keyframe {
                (need_keyframe, urgent) = (true, true);
                self.stats.keyframes_requested(true);
            }

            self.shared.retell();
            let wishes = self.wishes();
            urgent |= wishes != told;
            told = wishes;
            // The admin's orders go at once, and again in every report after.
            let order = self.shared.latest_order();
            urgent |= order != ordered;
            ordered = order;

            // Frames that look lost go as lost at once, before they're given up, so the
            // repair comes sooner. Nothing waits for them to be repaired: they may still
            // come whole (then the sharer repaired what it needn't have).
            let doubtful = reassembler.doubtful().filter(|_| !need_keyframe);
            if let Some((_, last)) = doubtful
                && doubted.is_none_or(|doubted| is_newer(last, doubted))
            {
                doubted = Some(last);
                urgent = true;
            }

            let mut report = Report {
                keyframe: need_keyframe,
                newest: reassembler.newest(),
                lost: merge_lost(damage.lost(), doubtful),
                looks_lost: damage.lost().is_none() && doubtful.is_some(),
                wishes,
                order,
                cursor: self.shared.newest_pointer_shape(),
                stamp: (now - epoch).as_micros() as u32,
                ..Default::default()
            };
            if now - last_congestion >= CONGESTION_INTERVAL {
                last_congestion = now;
                report.congestion = congestion.report((now - epoch).as_micros() as u64);
                if let Some(congestion) = report.congestion {
                    self.stats.queue(congestion.queue_us);
                }
            }
            if now - last_loss >= LOSS_INTERVAL {
                last_loss = now;
                report.loss = reassembler.take_loss();
                if let Some(loss) = report.loss {
                    self.stats.packet_loss(loss);
                }
                if let Some(audio) = &mut self.audio {
                    self.stats.audio(audio.take_losses(), audio.buffer());
                }
            }
            let interval = if need_keyframe || report.lost.is_some() {
                REPORT_INTERVAL
            } else {
                IDLE_REPORT_INTERVAL
            };
            let is_urgent = std::mem::take(&mut urgent);
            let repeat = again.is_some_and(|at| now >= at);
            if is_urgent
                || repeat
                || report.congestion.is_some()
                || report.loss.is_some()
                || last_report.is_none_or(|last| now - last >= interval)
            {
                last_report = Some(now);
                self.report(&report);
                if is_urgent {
                    again = Some(now + REPORT_AGAIN);
                } else if repeat {
                    again = None;
                }
            }
            // (A millisecond late is fine: it's set less often.)
            let wait = again.map_or(REPORT_INTERVAL, |at| {
                at.saturating_duration_since(Instant::now())
                    .min(REPORT_INTERVAL)
            });
            if wait + Duration::from_millis(1) < timeout
                || (again.is_none() && timeout != REPORT_INTERVAL)
            {
                timeout = wait;
                self.udp.set_timeout(Some(timeout))?;
            }
            let n = match self.udp.receive(&mut datagram)? {
                Received::Datagram(n, _) => n,
                Received::Refused if heard.elapsed() >= REFUSAL_TIMEOUT => {
                    return Ok(Ended::Gone);
                }
                Received::Nothing | Received::Refused => continue,
            };
            let Some(packet) = self.opener.open(&mut datagram[..n]) else {
                continue;
            };
            let Some(header) = PacketHeader::read(packet) else {
                continue;
            };
            heard = Instant::now();
            let now_us = (heard - epoch).as_micros() as u64;
            match header.kind {
                KIND_VIDEO => {
                    congestion.datagram(now_us, header.sent_us, n);
                    arrivals.came(header.frame_id, heard);
                }
                KIND_AUDIO => {
                    // Audio's delay counts, but not its bytes: the sharer compares what
                    // arrives with the video it sent.
                    congestion.datagram(now_us, header.sent_us, 0);
                    if let Some(audio) = &mut self.audio {
                        audio.receive(packet);
                    }
                    continue;
                }
                KIND_CURSOR => {
                    if self.shared.receive_pointer(packet)
                        && let Some(events) = &self.events
                    {
                        let _ = events.push_custom_event(UserEvent::Pointer(self.session));
                    }
                    continue;
                }
                KIND_RUMBLE => {
                    if let Some(motors) = parse_rumble(packet)
                        && let Some(events) = &self.events
                    {
                        self.shared.rumbled(motors);
                        let _ = events.push_custom_event(UserEvent::Rumble(self.session));
                    }
                    continue;
                }
                KIND_ROSTER => {
                    if let Some((sent_us, members)) = parse_roster(packet)
                        && self.shared.set_roster(sent_us, members)
                        && let Some(events) = &self.events
                    {
                        let _ = events.push_custom_event(UserEvent::Control(self.session));
                    }
                    continue;
                }
                _ => {
                    match parse_notice(packet) {
                        Some(Notice::Bye(why)) => {
                            let why = why.chars().filter(|c| !c.is_control()).collect();
                            return Ok(Ended::Bye(why));
                        }
                        Some(Notice::Heartbeat {
                            control,
                            admin,
                            echo,
                        }) => {
                            if let Some(echo) = echo {
                                let since = (now_us as u32).wrapping_sub(echo.stamp);
                                let round_trip = since.checked_sub(echo.held_us);
                                // (A stamp from before a long pause makes no sense.)
                                let round_trip = round_trip.filter(|us| *us < 10_000_000);
                                self.shared.echoed(round_trip, echo.sharer_us);
                            }
                            if self.shared.set_control(control, admin)
                                && let Some(events) = &self.events
                            {
                                let _ = events.push_custom_event(UserEvent::Control(self.session));
                            }
                        }
                        None => {}
                    }
                    continue;
                }
            }
            let Some(frame) = reassembler.push(packet) else {
                continue;
            };
            self.stats
                .received(frame.data.len(), frame.lost, frame.recovered);
            let id = frame.header.frame_id;
            // The sharer stops predicting from the lost frames, so the picture is whole
            // again a round trip later.
            if frame.lost > 0 && !need_keyframe {
                damage.add(id.wrapping_sub(frame.lost), id.wrapping_sub(1));
                urgent = true;
            }
            let whole = damage.repaired_by(&frame.header);
            if need_keyframe && !frame.is_keyframe() {
                continue;
            }
            let queued = Queued {
                data: frame.data.to_vec(),
                arrived: arrivals.of(id).unwrap_or(heard),
                keyframe: frame.is_keyframe(),
                show: whole,
            };
            match self.frames.try_send(queued) {
                std::result::Result::Ok(()) => need_keyframe = false,
                // The decoder is behind: this frame is lost too, and repaired the same way.
                Err(TrySendError::Full(queued)) => {
                    self.stats.dropped();
                    damage.add(id, id);
                    need_keyframe |= queued.keyframe;
                    self.stats.keyframes_requested(queued.keyframe);
                    urgent = true;
                }
                Err(TrySendError::Disconnected(_)) => bail!("decoding stopped"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_timed_from_their_first_datagram() {
        let mut arrivals = Arrivals::default();
        let start = Instant::now();
        let later = start + Duration::from_millis(3);
        arrivals.came(7, start);
        arrivals.came(7, later);
        arrivals.came(8, later);
        assert_eq!(arrivals.of(7), Some(start));
        assert_eq!(arrivals.of(8), Some(later));
        // Only the latest few are kept.
        for id in 9..13 {
            arrivals.came(id, later);
        }
        assert_eq!(arrivals.of(7), None);
        assert_eq!(arrivals.of(12), Some(later));
    }
    use common::{
        gate::Gate,
        handshake::{Join, Sharer, Step, split_report},
    };
    use std::{net::SocketAddr, sync::mpsc};

    /// The sharer's end of a session: what came from the viewer, and what goes there.
    struct Sharing {
        udp: Udp,
        viewer: SocketAddr,
        sharer: Sharer,
    }

    impl Sharing {
        /// The viewer's next report, if it comes within `timeout`.
        fn report(&mut self, timeout: Duration) -> Option<Report> {
            let deadline = Instant::now() + timeout;
            let mut buf = [0; MAX_DATAGRAM];
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return None;
                }
                self.udp.set_timeout(Some(left)).unwrap();
                let Received::Datagram(len, from) = self.udp.receive(&mut buf).unwrap() else {
                    continue;
                };
                // (The viewer may still answer the offer.)
                let Some((session, sealed)) = split_report(&mut buf[..len]) else {
                    continue;
                };
                assert_eq!((session, from), (self.sharer.session, self.viewer));
                let report = self.sharer.reports.open_newest(sealed).unwrap();
                return Report::read(report);
            }
        }

        /// Waits until the viewer leaves; returns how long that took.
        fn left(&mut self, timeout: Duration) -> Option<Duration> {
            let since = Instant::now();
            while since.elapsed() < timeout {
                if self.report(timeout).is_some_and(|report| report.leaving) {
                    return Some(since.elapsed());
                }
            }
            None
        }

        fn send(&self, packet: &[u8]) {
            let mut buf = [0; MAX_DATAGRAM];
            let datagram = self.sharer.stream.seal(packet, &mut buf);
            self.udp.send_to(datagram, self.viewer).unwrap();
        }

        fn notify(&self, notice: Notice) {
            self.send(notice_packet(&mut [0; MAX_PACKET], 0, notice));
        }

        /// Sends a frame of junk, in one packet, which may not arrive.
        fn frame(&self, frame_id: u32, depth: u8, arrives: bool) {
            if arrives {
                let packets = Self::packets(frame_id, depth, 100);
                packets.iter().for_each(|packet| self.send(packet));
            }
        }

        /// The packets of a frame of `len` bytes of junk.
        fn packets(frame_id: u32, depth: u8, len: usize) -> Vec<Vec<u8>> {
            let header = PacketHeader {
                frame_id,
                kind: KIND_VIDEO,
                depth,
                ..Default::default()
            };
            let mut packets = Vec::new();
            let frame = vec![frame_id as u8; len];
            let sent = Packetizer::default().send(&frame, header, Fec::Fixed(0.0), |packet| {
                packets.push(packet.to_vec());
                std::result::Result::Ok(())
            });
            sent.unwrap();
            packets
        }
    }

    /// A sharer that takes one viewer, then does as it's told.
    fn sharer(then: impl FnOnce(Sharing) + Send + 'static) -> SocketAddr {
        let udp = Udp::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = udp.local_addr().unwrap();
        spawn(move || {
            let mut gate = Gate::new("");
            let mut buf = [0; MAX_DATAGRAM];
            loop {
                let Received::Datagram(len, viewer) = udp.receive(&mut buf).unwrap() else {
                    continue;
                };
                let Some(reply) = gate.receive(&buf[..len], viewer, Instant::now()) else {
                    continue;
                };
                udp.send_to(&reply.datagram, viewer).unwrap();
                if let Some(std::result::Result::Ok(sharer)) = reply.outcome {
                    then(Sharing {
                        udp,
                        viewer,
                        sharer,
                    });
                    return;
                }
            }
        });
        addr
    }

    fn stream_from(addr: SocketAddr, ev: &sdl2::EventSubsystem) -> Stream {
        let cfg = Config::try_parse_from(["client", "--hwdec", "none"]).unwrap();
        let cfg = cfg.connecting_to(&addr.to_string(), "", false, false);
        let shared = Arc::default();
        Stream::start(cfg, 1, Latest::default(), shared, ev.event_sender())
    }

    /// A session, and the viewer's end of it.
    fn meet() -> (Sharing, Udp, handshake::Viewer) {
        let bind = || Udp::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let (sharer, viewer) = (bind(), bind());
        let (from, to) = (viewer.local_addr().unwrap(), sharer.local_addr().unwrap());
        let (mut gate, mut join) = (Gate::new(""), Join::new(""));
        let now = Instant::now();
        let offer = gate.receive(&join.knock(to), from, now).unwrap();
        join.receive(&offer.datagram, to).unwrap();
        let reply = gate.receive(&join.answer().unwrap(), from, now).unwrap();
        let Step::Joined(link) = join.receive(&reply.datagram, to).unwrap() else {
            panic!("not let in");
        };
        viewer.connect(to).unwrap();
        let sharing = Sharing {
            udp: sharer,
            viewer: from,
            sharer: reply.outcome.unwrap().unwrap(),
        };
        (sharing, viewer, *link)
    }

    #[test]
    fn it_says_what_it_needs_until_it_gets_it() {
        let (mut sharing, udp, link) = meet();
        let (frames, queued) = sync_channel(2);
        let receive = Receive {
            udp: Arc::new(udp),
            opener: link.stream,
            reports: link.reports,
            session: 0,
            events: None,
            shared: Arc::default(),
            audio: None,
            frames,
            stats: Stats::new(Arc::default(), Arc::default()),
        };
        let (stop, failed) = (AtomicBool::new(false), AtomicBool::new(false));
        thread::scope(|s| {
            let ended = s.spawn(|| receive.run(&stop, &failed));
            let first = sharing.report(SECOND).unwrap();
            assert!(first.keyframe && first.newest.is_none());
            // The last word, once all of it is there.
            let last = |sharing: &mut Sharing| {
                let mut last = None;
                let start = Instant::now();
                while start.elapsed() < Duration::from_millis(200) {
                    last = sharing.report(Duration::from_millis(20)).or(last);
                }
                let report = last.unwrap();
                (report.keyframe, report.newest, report.lost)
            };
            for (id, depth, arrives, says) in [
                (0, 0, false, (true, None, None)),
                (1, 1, true, (true, Some(1), None)),
                (2, 0, true, (false, Some(2), None)),
                (3, 1, true, (false, Some(3), None)),
                (4, 1, false, (false, Some(3), None)),
                (5, 1, true, (false, Some(5), Some((4, 4)))),
                (6, 1, false, (false, Some(5), Some((4, 4)))),
                (7, 1, true, (false, Some(7), Some((4, 6)))),
                // Predicted from frame 3.
                (8, 5, true, (false, Some(8), None)),
            ] {
                sharing.frame(id, depth, arrives);
                assert_eq!(last(&mut sharing), says, "frame {id}");
                // The decoder takes it; it isn't shown damaged.
                if let std::result::Result::Ok(frame) = queued.try_recv() {
                    assert_eq!((frame.data[0], frame.show), (id as u8, says.2.is_none()));
                } else {
                    assert!(!arrives || says.0);
                }
            }
            // Decoding fails.
            failed.store(true, Ordering::Relaxed);
            assert_eq!(last(&mut sharing), (true, Some(8), None));
            sharing.frame(9, 0, true);
            assert_eq!(last(&mut sharing), (false, Some(9), None));
            // The decoder falls behind: there's room for two.
            sharing.frame(10, 1, true);
            assert_eq!(last(&mut sharing), (false, Some(10), None));
            sharing.frame(11, 1, true);
            assert_eq!(last(&mut sharing), (false, Some(11), Some((11, 11))));
            // The repair doesn't come: it takes a keyframe.
            thread::sleep(REPAIR_TIMEOUT);
            assert!(last(&mut sharing).0);
            assert!(!ended.is_finished());
            stop.store(true, Ordering::Relaxed);
            assert_eq!(ended.join().unwrap().unwrap(), Ended::Stopped);
            assert!(sharing.left(SECOND).is_some());
        });
    }

    #[test]
    fn a_loss_is_reported_at_once() {
        let (mut sharing, udp, link) = meet();
        let (frames, _queued) = sync_channel(20);
        let receive = Receive {
            udp: Arc::new(udp),
            opener: link.stream,
            reports: link.reports,
            session: 0,
            events: None,
            shared: Arc::default(),
            audio: None,
            frames,
            stats: Stats::new(Arc::default(), Arc::default()),
        };
        let (stop, failed) = (AtomicBool::new(false), AtomicBool::new(false));
        thread::scope(|s| {
            s.spawn(|| receive.run(&stop, &failed));
            sharing.frame(0, 0, true);
            // Nothing's wrong: reports come now and then.
            while sharing.report(Duration::from_millis(100)).is_some() {}
            let start = Instant::now();
            assert!(sharing.report(SECOND).is_some());
            assert!(start.elapsed() > Duration::from_millis(50), "every 250 ms");
            sharing.frame(2, 1, true);
            let start = Instant::now();
            let report = sharing.report(SECOND).unwrap();
            // Given up, as a later frame is complete: lost for good.
            assert_eq!((report.lost, report.looks_lost), (Some((1, 1)), false));
            assert!(start.elapsed() < Duration::from_millis(30));
            // And soon again, in case that one got lost.
            let first = Instant::now();
            let mut again = None;
            while let Some(report) = sharing.report(Duration::from_millis(20)) {
                let after = first.elapsed();
                assert_eq!(report.lost, Some((1, 1)));
                if after >= REPORT_AGAIN - Duration::from_millis(1) {
                    again = Some(after);
                    break;
                }
            }
            assert!(again.is_some(), "no report again within 20 ms");
            stop.store(true, Ordering::Relaxed);
        });
    }

    #[test]
    fn frames_that_look_lost_are_told_before_they_are_given_up() {
        let (mut sharing, udp, link) = meet();
        let (frames, queued) = sync_channel(20);
        let receive = Receive {
            udp: Arc::new(udp),
            opener: link.stream,
            reports: link.reports,
            session: 0,
            events: None,
            shared: Arc::default(),
            audio: None,
            frames,
            stats: Stats::new(Arc::default(), Arc::default()),
        };
        let (stop, failed) = (AtomicBool::new(false), AtomicBool::new(false));
        thread::scope(|s| {
            s.spawn(|| receive.run(&stop, &failed));
            sharing.frame(0, 0, true);
            while sharing.report(Duration::from_millis(100)).is_some() {}
            // Frame 1 but its last datagram, then the first of frame 2, which went after.
            let (second, third) = (Sharing::packets(1, 1, 3000), Sharing::packets(2, 1, 3000));
            let (last, rest) = second.split_last().unwrap();
            rest.iter().for_each(|packet| sharing.send(packet));
            sharing.send(&third[0]);
            let start = Instant::now();
            // (Frame 1's datagrams may have brought a report on their own, before.)
            let report = std::iter::from_fn(|| sharing.report(SECOND))
                .find(|report| report.lost.is_some())
                .unwrap();
            assert_eq!((report.lost, report.looks_lost), (Some((1, 1)), true));
            assert!(start.elapsed() < Duration::from_millis(30));
            // The last datagram was only late: frame 1 is whole after all.
            sharing.send(last);
            let start = Instant::now();
            while sharing.report(SECOND).unwrap().lost.is_some() {
                assert!(start.elapsed() < Duration::from_millis(200));
            }
            let shown: Vec<_> = queued.try_iter().map(|f| (f.data[0], f.show)).collect();
            assert_eq!(shown, [(0, true), (1, true)]);
            stop.store(true, Ordering::Relaxed);
        });
    }

    #[test]
    fn wishes_are_told_at_once() {
        let (mut sharing, udp, link) = meet();
        let (frames, _queued) = sync_channel(20);
        let quality = Quality {
            lines: 720,
            ..Default::default()
        };
        let shared = Arc::new(Shared::new(Wanted {
            quality,
            sound: None,
        }));
        let receive = Receive {
            udp: Arc::new(udp),
            opener: link.stream,
            reports: link.reports,
            session: 0,
            events: None,
            shared: shared.clone(),
            audio: None,
            frames,
            stats: Stats::new(shared.clone(), Arc::default()),
        };
        let (stop, failed) = (AtomicBool::new(false), AtomicBool::new(false));
        thread::scope(|s| {
            let ended = s.spawn(|| receive.run(&stop, &failed));
            // From the start.
            let told = |sharing: &mut Sharing| sharing.report(SECOND).unwrap().wishes;
            let wishes = told(&mut sharing);
            assert_eq!((wishes.audio, wishes.quality), (false, quality));
            sharing.frame(0, 0, true);
            while sharing.report(Duration::from_millis(100)).is_some() {}
            // And when they change, though reports only come now and then.
            assert!(sharing.report(SECOND).is_some());
            shared.want(|wanted| wanted.sound = Some(Sound::default()));
            let start = Instant::now();
            assert!(told(&mut sharing).audio);
            assert!(start.elapsed() < Duration::from_millis(120));
            shared.want(|wanted| {
                wanted.quality.full_color = true;
                wanted.sound = None;
            });
            let wishes = told(&mut sharing);
            assert!(!wishes.audio && wishes.quality.full_color);
            // They're the same until the end.
            stop.store(true, Ordering::Relaxed);
            assert_eq!(ended.join().unwrap().unwrap(), Ended::Stopped);
            let last = std::iter::from_fn(|| sharing.report(Duration::from_millis(100)));
            assert!(last.last().is_some_and(|r| r.leaving && r.wishes == wishes));
        });
    }

    /// (One test: SDL takes one thread.)
    #[test]
    fn sessions_end() {
        let sdl = sdl2::init().unwrap();
        let ev = sdl.event().unwrap();
        ev.register_custom_event::<UserEvent>().unwrap();

        // Leaving tells the sharer at once.
        let (joined, wait) = mpsc::channel();
        let (left, gone) = mpsc::channel();
        let addr = sharer(move |mut sharing| {
            assert!(!sharing.report(SECOND).unwrap().leaving);
            joined.send(()).unwrap();
            left.send(sharing.left(5 * SECOND)).unwrap();
        });
        let stream = stream_from(addr, &ev);
        wait.recv_timeout(5 * SECOND).unwrap();
        thread::sleep(Duration::from_millis(300));
        stream.cancel();
        let after = gone.recv_timeout(SECOND).unwrap().unwrap();
        assert!(after < Duration::from_millis(600), "{after:?}");

        // The sharer's silence, its goodbye and its end are told apart.
        let ended = |then: fn(Sharing)| {
            let stream = stream_from(sharer(then), &ev);
            let start = Instant::now();
            while !stream.thread.is_finished() && start.elapsed() < 10 * SECOND {
                thread::sleep(Duration::from_millis(10));
            }
            let why = stream.stop().unwrap_err().to_string();
            (why, start.elapsed())
        };
        let (why, _) = ended(|mut sharing| {
            sharing.notify(Notice::Heartbeat {
                control: false,
                admin: false,
                echo: None,
            });
            sharing.notify(Notice::Bye("the window\n\x1b[31m closed"));
            assert!(sharing.left(SECOND).is_some());
        });
        assert_eq!(why, "the sharer ended the stream: the window[31m closed");
        let (why, after) = ended(|sharing| {
            for _ in 0..10 {
                sharing.notify(Notice::Heartbeat {
                    control: false,
                    admin: false,
                    echo: None,
                });
                // Nonsense is neither here nor there.
                sharing.udp.send_to(&[7; 100], sharing.viewer).unwrap();
                thread::sleep(Duration::from_millis(250));
            }
            thread::sleep(8 * SECOND);
        });
        assert_eq!(why, "the sharer stopped answering");
        assert!(after > Duration::from_secs(7), "{after:?}");
        if cfg!(target_os = "linux") {
            let (why, after) = ended(drop);
            assert_eq!(why, "the sharer is gone");
            assert!(after < 3 * SECOND, "{after:?}");
        }
    }
}
