//! Viewers may want less than what's captured: a smaller picture, fewer frames, a lower
//! bitrate. (Or more than 4:2:0 color.) Those who want the same get the same rendition of it,
//! which has an encoder of its own.
//!
//! Opening an encoder takes as long as ten frames or more, and so does closing one. That
//! happens on a thread of its own, so the other renditions' viewers don't go without.

use crate::encoder::{Encoder, EncoderConfig, Source, picture_size};
use crate::*;
use common::{congestion::MIN_BITRATE, proto::Quality};
use std::{
    cmp::Reverse,
    fs::File,
    io::Write,
    sync::mpsc::{self, Receiver},
};

/// The most renditions at once (and encoders, with those left over). Each takes time on the
/// GPU, and one of the encoders the driver allows.
const MOST: usize = 4;

/// With this share of the pixels per second, a rendition gets this power of it of the
/// bitrate: there's more to each pixel when there are fewer.
const DETAIL: f64 = 0.75;

// Limits are rounded down to these, so that viewers who want much the same get the same.
const LINES: &[u16] = &[2160, 1440, 1080, 900, 720, 540, 480, 360];
const RATES: &[u16] = &[240, 165, 144, 120, 90, 60, 45, 30, 20, 15, 10];
const KBPS: &[u32] = &[
    400_000, 200_000, 100_000, 50_000, 30_000, 20_000, 15_000, 10_000, 7_000, 5_000, 3_000, 2_000,
    1_000,
];

/// What's captured, for encoders to read.
pub trait Screen {
    /// A copy of the picture in another size.
    type Copy;

    /// The picture's size, once there's one.
    fn size(&self) -> Option<(u32, u32)>;

    /// Makes a copy of this size.
    fn copy(&mut self, size: (u32, u32)) -> Result<Self::Copy>;

    /// Brings a copy up to date.
    fn refresh(&mut self, copy: &Self::Copy) -> Result<()>;

    /// The picture, or a copy of it, as it is whenever an encoder reads it.
    fn source(&self, copy: Option<&Self::Copy>) -> Result<Source>;

    /// What another thread needs to open and close encoders of it.
    type Worker: Worker;

    fn worker(&self) -> Result<Self::Worker>;
}

/// Readies a thread to open and close encoders.
pub trait Worker: Send + 'static {
    /// Before the first.
    fn enter(&self) -> Result<()>;

    /// After the last.
    fn leave(&self);
}

/// Needs nothing.
impl Worker for () {
    fn enter(&self) -> Result<()> {
        Ok(())
    }

    fn leave(&self) {}
}

enum Job {
    Open {
        ticket: u64,
        source: Source,
        cfg: EncoderConfig,
    },
    /// It reads nothing anymore (see [`Encoder::rest`]).
    Close(Encoder),
}

/// Opens encoders and closes them, on a thread of its own.
struct Opener {
    jobs: mpsc::Sender<Job>,
    /// Those opened, by ticket.
    opened: Receiver<(u64, Result<Encoder>)>,
    thread: thread::JoinHandle<()>,
}

impl Opener {
    /// Starts the thread, which says when one is open with `wake`.
    fn start(worker: impl Worker, wake: Waker) -> Result<Self> {
        let (jobs, inbox) = mpsc::channel();
        let (outbox, opened) = mpsc::channel();
        let work = move || {
            let entered = worker.enter().map_err(|e| format!("{e:#}"));
            for job in inbox {
                match job {
                    Job::Open {
                        ticket,
                        source,
                        cfg,
                    } => {
                        let encoder = match &entered {
                            std::result::Result::Ok(()) => Encoder::new(&source, &cfg),
                            Err(e) => Err(anyhow!("{e}")),
                        };
                        // (Until it's stopped, there's someone to take it.)
                        let _ = outbox.send((ticket, encoder));
                        wake();
                    }
                    Job::Close(encoder) => drop(encoder),
                }
            }
            worker.leave();
        };
        let thread = thread::Builder::new().name("encoders".into()).spawn(work)?;
        Ok(Self {
            jobs,
            opened,
            thread,
        })
    }

    /// Closes an encoder that reads nothing anymore.
    fn close(&self, encoder: Encoder) {
        if let Err(mpsc::SendError(job)) = self.jobs.send(Job::Close(encoder)) {
            drop(job); // here, then
        }
    }

    /// Waits until it's done; returns what it opened meanwhile.
    fn stop(self) -> Vec<(u64, Result<Encoder>)> {
        drop(self.jobs);
        let _ = self.thread.join();
        self.opened.try_iter().collect()
    }
}

/// An encoder being opened.
struct Opening<C> {
    ticket: u64,
    source: Source,
    cfg: EncoderConfig,
    /// What it reads, unless that's the picture itself: it's there until the encoder is.
    copy: Option<C>,
    /// It failed once, with spares open.
    retried: bool,
}

/// Whether a rendition's encoder is ready.
enum Ready {
    Yes,
    /// It's being opened.
    Not,
}

/// `wish`, as one of `steps` (the highest comes first). 0, for no limit, if it's none, or no
/// less than what there is.
fn limit<T: Copy + Ord + Default>(wish: T, steps: &[T], original: T) -> T {
    let none = T::default();
    if wish == none {
        return none;
    }
    let least = steps.last().copied().unwrap_or_default();
    let step = (steps.iter().copied()).find(|step| *step <= wish);
    match step.unwrap_or(least) {
        step if step < original => step,
        _ => none,
    }
}

/// `size`, with as many lines as this at most.
fn scaled(size: (u32, u32), lines: u16) -> (u32, u32) {
    let (shorter, lines) = (size.0.min(size.1), u32::from(lines));
    if lines == 0 || shorter <= lines {
        return size;
    }
    let scale = |side: u32| (side * lines + shorter / 2) / shorter;
    picture_size(scale(size.0), scale(size.1))
}

/// A quality, for people to read.
fn name(quality: Quality) -> String {
    let mut words = Vec::new();
    if quality.lines > 0 {
        words.push(format!("{}p", quality.lines));
    }
    if quality.fps > 0 {
        words.push(format!("{} fps", quality.fps));
    }
    if quality.kbps > 0 {
        words.push(format!("{} Mbps", f64::from(quality.kbps) / 1e3));
    }
    if quality.full_color {
        words.push("4:4:4".into());
    }
    match words.is_empty() {
        true => "the original".into(),
        false => words.join(", "),
    }
}

/// Whether `a` takes more than `b` of anything.
fn exceeds(a: Quality, b: Quality) -> bool {
    let more = |a: u32, b: u32| b > 0 && (a == 0 || a > b);
    more(a.lines.into(), b.lines.into())
        || more(a.fps.into(), b.fps.into())
        || more(a.kbps, b.kbps)
        || a.full_color && !b.full_color
}

/// What a quality takes, to compare: the bitrate says most.
fn cost(quality: Quality) -> (u32, u32, u32, bool) {
    // (No limit is the most.)
    let least = |limit: u32| limit.wrapping_sub(1);
    (
        least(quality.kbps),
        least(quality.lines.into()),
        least(quality.fps.into()),
        quality.full_color,
    )
}

/// What comes closest to `wish`, of these: the best that doesn't exceed it, or else the least.
fn closest(wish: Quality, all: impl Iterator<Item = Quality> + Clone) -> Option<Quality> {
    let within = all.clone().filter(|quality| !exceeds(*quality, wish));
    let best = within.max_by_key(|quality| cost(*quality));
    best.or_else(|| all.min_by_key(|quality| cost(*quality)))
}

/// One encoding of what's captured.
struct Rendition<C> {
    quality: Quality,
    /// The encoder, and what it reads unless that's the picture itself. (Dropped in order.)
    encoder: Option<(Encoder, Option<C>)>,
    /// The ticket of the encoder being opened for it, if one is.
    opening: Option<u64>,
    broadcast: Broadcast,
    pace: Pace,
    /// The newest picture wasn't sent yet.
    dirty: bool,
    /// When the newest picture came, if it wasn't sent yet.
    came: Option<Instant>,
}

impl<C> Rendition<C> {
    /// Takes its encoder, which is of use for others.
    fn free(&mut self) -> Option<Encoder> {
        let (mut encoder, _copy) = self.encoder.take()?;
        match encoder.rest() {
            std::result::Result::Ok(()) => Some(encoder),
            Err(e) => {
                eprintln!("{e:#}");
                drop(encoder); // before the copy
                None
            }
        }
    }

    /// When its next frame is due, if no new picture comes; not while its encoder opens.
    fn due(&self) -> Option<Instant> {
        if self.opening.is_some() {
            return None;
        }
        let repair = self.broadcast.repair_due();
        let frame = (self.encoder.as_ref()).map_or(SECOND, |(encoder, _)| encoder.frame_time());
        Some(self.pace.due(Instant::now(), self.dirty, repair, frame))
    }

    /// Encodes the newest picture and sends it to its viewers.
    fn encode(&mut self, screen: &mut impl Screen<Copy = C>) -> Result<()> {
        let Some((encoder, copy)) = &mut self.encoder else {
            return Ok(());
        };
        self.broadcast.frame.clear();
        let started = Instant::now();
        if let Some(copy) = copy
            && self.dirty
        {
            screen.refresh(copy)?;
        }
        let repaired = self.broadcast.prepare(encoder)?;
        let id = self.broadcast.next_frame_id();
        match encoder.encode(&mut self.broadcast, id) {
            Result::Ok(Some(depth)) => {
                let took = self.dirty.then(|| self.came.take()).flatten();
                let took = took.map(|came| came.elapsed());
                self.broadcast.send(depth, started.elapsed(), took);
            }
            Result::Ok(None) => self.broadcast.abandon(),
            Err(e) => {
                self.broadcast.abandon();
                return Err(e);
            }
        }
        // Only after sending: it takes a while (as long as a game's frame, while one keeps
        // the GPU busy), and the frame doesn't need it.
        encoder.release()?;
        let why = match (std::mem::take(&mut self.dirty), repaired) {
            (true, _) => Why::Changed,
            (false, true) => Why::Repaired,
            (false, false) => Why::Repeated,
        };
        self.pace.sent(started, why, encoder.qp());
        Ok(())
    }
}

/// Writes the first rendition to a file, too.
struct Dump {
    file: Arc<File>,
    /// Which rendition it's in the middle of.
    of: Option<Quality>,
}

/// All that viewers get of what's captured.
pub struct Renditions<S: Screen> {
    list: Vec<Rendition<S::Copy>>,
    /// Encoders left over, for as long as there are viewers: they're quick to reuse, while
    /// opening another one takes long. They read nothing.
    spares: Vec<Encoder>,
    /// Opens and closes encoders, once there's a need.
    opener: Option<Opener>,
    opening: Vec<Opening<S::Copy>>,
    tickets: u64,
    /// The sharer's settings, for the best of them.
    cfg: EncoderConfig,
    send: SendConfig,
    /// Shortest time between two new pictures.
    interval: Duration,
    /// The frame rate pictures come at, if that's known.
    rate: Option<u32>,
    /// Those there's no encoder for.
    refused: Vec<Quality>,
    dump: Option<Dump>,
}

impl<S: Screen> Renditions<S> {
    pub fn new(cfg: EncoderConfig, send: SendConfig, interval: Duration) -> Self {
        let dump = send.dump.clone().map(|file| Dump { file, of: None });
        Self {
            list: Vec::new(),
            spares: Vec::new(),
            opener: None,
            opening: Vec::new(),
            tickets: 0,
            cfg,
            send,
            interval,
            rate: None,
            refused: Vec::new(),
            dump,
        }
    }

    /// Pictures come at this rate, if it's known.
    #[cfg(target_os = "linux")]
    pub fn set_rate(&mut self, rate: Option<u32>) {
        if rate != self.rate {
            // NVENC sizes frames by it.
            self.rate = rate;
            self.release();
        }
    }

    /// Lets go of the picture: its size is about to change.
    pub fn release(&mut self) {
        // Those being opened read it too.
        self.wait_for_encoders();
        for rendition in &mut self.list {
            self.spares.extend(rendition.free());
        }
        self.refused.clear();
    }

    /// Waits until every encoder being opened is, and keeps it as a spare.
    fn wait_for_encoders(&mut self) {
        while !self.opening.is_empty() {
            let Some(opened) = self.opener.as_ref().and_then(|o| o.opened.recv().ok()) else {
                self.opening.clear();
                break;
            };
            let (ticket, encoder) = opened;
            let Some(opening) = self.take_opening(ticket) else {
                continue;
            };
            if let std::result::Result::Ok(encoder) = encoder {
                self.spare(encoder);
            }
            drop(opening); // after its encoder lets go of it
        }
    }

    /// The encoder being opened with this ticket, which nothing waits for anymore.
    fn take_opening(&mut self, ticket: u64) -> Option<Opening<S::Copy>> {
        let at = self.opening.iter().position(|o| o.ticket == ticket)?;
        for rendition in &mut self.list {
            if rendition.opening == Some(ticket) {
                rendition.opening = None;
            }
        }
        Some(self.opening.swap_remove(at))
    }

    /// Keeps an encoder for later, reading nothing.
    fn spare(&mut self, mut encoder: Encoder) {
        match encoder.rest() {
            std::result::Result::Ok(()) => self.spares.push(encoder),
            // Here, where what it reads is.
            Err(e) => eprintln!("{e:#}"),
        }
    }

    /// Closes an encoder that reads nothing.
    fn close(&self, encoder: Encoder) {
        match &self.opener {
            Some(opener) => opener.close(encoder),
            None => drop(encoder),
        }
    }

    /// Closes the encoders left over.
    fn close_spares(&mut self) {
        for spare in std::mem::take(&mut self.spares) {
            self.close(spare);
        }
    }

    /// Takes the encoders opened meanwhile.
    fn collect(&mut self, audience: &Audience, size: Option<(u32, u32)>) -> Result<()> {
        while let Some((ticket, encoder)) =
            (self.opener.as_ref()).and_then(|o| o.opened.try_recv().ok())
        {
            let at = self.list.iter().position(|r| r.opening == Some(ticket));
            let Some(mut opening) = self.take_opening(ticket) else {
                continue;
            };
            match (encoder, at) {
                (std::result::Result::Ok(encoder), Some(i)) => {
                    let rendition = &mut self.list[i];
                    rendition.encoder = Some((encoder, opening.copy.take()));
                    // It starts from nothing.
                    rendition.dirty = true;
                }
                // Nobody wants it anymore.
                (std::result::Result::Ok(encoder), None) => self.spare(encoder),
                (Err(e), Some(i)) if !opening.retried && !self.spares.is_empty() => {
                    // Maybe there are too many.
                    eprintln!("{e:#}; closing the spare encoders and trying again");
                    self.close_spares();
                    opening.retried = true;
                    self.request(i, opening);
                }
                (Err(e), Some(i)) => self.refuse(i, e, audience, size)?,
                (Err(_), None) => {}
            }
        }
        Ok(())
    }

    /// There's no encoder for a rendition: its viewers get another one. Fails if it's the
    /// original, which leaves nothing.
    fn refuse(
        &mut self,
        i: usize,
        e: Error,
        audience: &Audience,
        size: Option<(u32, u32)>,
    ) -> Result<()> {
        let quality = self.list[i].quality;
        if quality == self.original() {
            return Err(e);
        }
        eprintln!("Can't encode {}: {e:#}", name(quality));
        self.refused.push(quality);
        self.assign(audience, size);
        Ok(())
    }

    /// There's a new picture.
    pub fn captured(&mut self) {
        let now = Instant::now();
        for rendition in &mut self.list {
            rendition.dirty = true;
            rendition.came = Some(now);
        }
    }

    /// There's no picture anymore.
    #[cfg(target_os = "linux")]
    pub fn reset(&mut self) {
        for rendition in &mut self.list {
            rendition.dirty = false;
        }
    }

    /// Nobody gets anything anymore.
    #[cfg(target_os = "linux")]
    pub fn clear(&mut self) {
        self.wait_for_encoders();
        for mut rendition in std::mem::take(&mut self.list) {
            self.spares.extend(rendition.free());
        }
        self.close_spares();
        self.refused.clear();
    }

    /// The frame rate pictures come at.
    fn rate(&self) -> u32 {
        self.rate
            .map_or(self.cfg.fps, |rate| rate.min(self.cfg.fps))
            .max(1)
    }

    /// The best there is.
    fn original(&self) -> Quality {
        Quality {
            full_color: self.cfg.yuv444,
            ..Default::default()
        }
    }

    /// The highest bitrate for this quality, in bits per second.
    fn bitrate(&self, quality: Quality, size: Option<(u32, u32)>) -> u32 {
        let all = f64::from(self.cfg.bitrate);
        let pixels = size.map_or(1.0, |size| {
            let area = |(width, height): (u32, u32)| f64::from(width) * f64::from(height);
            area(scaled(size, quality.lines)) / area(size)
        });
        let frames = match quality.fps {
            0 => 1.0,
            fps => (f64::from(fps) / f64::from(self.rate())).min(1.0),
        };
        let least = f64::from(MIN_BITRATE).min(all);
        let bitrate = (all * (pixels * frames).powf(DETAIL)).max(least) as u32;
        match quality.kbps {
            0 => bitrate,
            kbps => bitrate.min(kbps * 1000),
        }
    }

    /// What a viewer gets that wants this, if it can be had.
    fn settle(&self, wish: Quality, size: Option<(u32, u32)>) -> Quality {
        let small = |n: u32| u16::try_from(n).unwrap_or(u16::MAX);
        let lines = size.map_or(u16::MAX, |(width, height)| small(width.min(height)));
        let mut settled = Quality {
            lines: limit(wish.lines, LINES, lines),
            fps: limit(wish.fps, RATES, small(self.rate())),
            kbps: 0,
            // Each viewer chooses (`--yuv444` makes only the original full color).
            full_color: wish.full_color,
        };
        settled.kbps = limit(wish.kbps, KBPS, self.bitrate(settled, size) / 1000);
        let plain = Quality {
            full_color: false,
            ..settled
        };
        let possible = [settled, plain, self.original()];
        let refused = |quality: &Quality| self.refused.contains(quality);
        (possible.into_iter().find(|quality| !refused(quality))).unwrap_or(self.original())
    }

    /// Which rendition to give a viewer that wants this and has the `current` one so far.
    fn choose(&self, wish: Quality, current: Option<usize>, id: u64) -> Quality {
        let has_room = self.list.len() < MOST
            // It makes room itself.
            || current.is_some_and(|i| self.list[i].broadcast.has_only(id));
        let qualities = self.list.iter().map(|rendition| rendition.quality);
        match has_room || qualities.clone().any(|quality| quality == wish) {
            true => wish,
            false => closest(wish, qualities).unwrap_or(wish),
        }
    }

    /// Follows viewers as they join, leave and change their minds, and takes the encoders
    /// opened meanwhile. The picture has this size, if there's one. Fails if there's no
    /// encoder for the original.
    pub fn sync(&mut self, audience: &Audience, size: Option<(u32, u32)>) -> Result<()> {
        self.collect(audience, size)?;
        if self.assign(audience, size) {
            // What one encoder needed is free for another.
            self.refused.clear();
        }
        Ok(())
    }

    /// Gives viewers the renditions they want; returns whether one isn't wanted anymore.
    fn assign(&mut self, audience: &Audience, size: Option<(u32, u32)>) -> bool {
        let watching = audience.watching();
        for rendition in &mut self.list {
            let broadcast = &mut rendition.broadcast;
            broadcast.retain(|id| watching.iter().any(|(watching, ..)| *watching == id));
        }
        for (id, viewer, wish) in watching {
            let current = (self.list.iter()).position(|rendition| rendition.broadcast.has(id));
            let quality = self.choose(self.settle(wish, size), current, id);
            if current.is_some_and(|i| self.list[i].quality == quality) {
                continue;
            }
            let sender = current.and_then(|i| self.list[i].broadcast.remove(id));
            if sender.is_some() || quality != self.original() {
                println!("Viewer {} gets {}", viewer.name(), name(quality));
            }
            let sender = sender.unwrap_or_else(|| {
                Sender::new(id, viewer, self.cfg.bitrate, &self.send, audience.epoch())
            });
            self.rendition(quality, size).broadcast.add(sender);
        }
        let before = self.list.len();
        let unwatched = |rendition: &mut Rendition<_>| !rendition.broadcast.is_watched();
        for mut rendition in self.list.extract_if(.., unwatched) {
            self.spares.extend(rendition.free());
        }
        if self.list.is_empty() {
            self.close_spares();
        }
        self.list.len() < before
    }

    /// The rendition of this quality, which there may not be yet.
    fn rendition(&mut self, quality: Quality, size: Option<(u32, u32)>) -> &mut Rendition<S::Copy> {
        if let Some(i) = (self.list.iter()).position(|rendition| rendition.quality == quality) {
            return &mut self.list[i];
        }
        let name = match quality == self.original() {
            true => String::new(),
            false => format!("[{}] ", name(quality)),
        };
        let interval = match quality.fps {
            0 => self.interval,
            fps => self.interval.max(SECOND / u32::from(fps)),
        };
        self.list.push(Rendition {
            quality,
            encoder: None,
            opening: None,
            broadcast: Broadcast::new(name, self.bitrate(quality, size)),
            pace: Pace::new(interval),
            dirty: false,
            came: None,
        });
        self.list.last_mut().unwrap()
    }

    /// When the next frame is due, if no new picture comes; `None` if that's up to viewers
    /// (or encoders being opened).
    pub fn due(&self) -> Option<Instant> {
        self.list.iter().filter_map(Rendition::due).min()
    }

    /// Encodes and sends what's due.
    pub fn send_due(&mut self, audience: &Audience, screen: &mut S) -> Result<()> {
        self.collect(audience, screen.size())?;
        let mut i = 0;
        while i < self.list.len() {
            if self.list[i].due().is_none_or(|due| due > Instant::now()) {
                i += 1;
                continue;
            }
            match self.open(i, audience, screen) {
                std::result::Result::Ok(Ready::Yes) => {}
                std::result::Result::Ok(Ready::Not) => {
                    i += 1;
                    continue;
                }
                Err(e) => {
                    // Its viewers get something else, then.
                    self.refuse(i, e, audience, screen.size())?;
                    i = 0;
                    continue;
                }
            }
            self.list[i].encode(screen)?;
            if i == 0 {
                self.dump();
            }
            i += 1;
        }
        Ok(())
    }

    /// Gets a rendition's encoder ready, unless it is: reuses one that's left over, or
    /// starts opening another.
    fn open(&mut self, i: usize, audience: &Audience, screen: &mut S) -> Result<Ready> {
        let quality = self.list[i].quality;
        if self.list[i].opening.is_some() {
            return Ok(Ready::Not);
        }
        let Some(size) = screen.size().filter(|_| self.list[i].encoder.is_none()) else {
            return Ok(Ready::Yes);
        };
        let cfg = EncoderConfig {
            bitrate: self.bitrate(quality, Some(size)),
            fps: match quality.fps {
                0 => self.rate(),
                fps => self.rate().min(fps.into()),
            },
            yuv444: quality.full_color,
            ..self.cfg.clone()
        };
        let rendition = &mut self.list[i];
        rendition.broadcast.set_bitrate(cfg.bitrate);
        let scaled = scaled(size, quality.lines);
        let copy = match scaled == size {
            true => None,
            false => Some(screen.copy(scaled)?),
        };
        if let Some(copy) = &copy {
            // Whether it can be done.
            screen.refresh(copy)?;
        }
        let source = screen.source(copy.as_ref())?;
        if let Some(encoder) = self.reuse(&source, &cfg) {
            let rendition = &mut self.list[i];
            rendition.encoder = Some((encoder, copy));
            // It starts from nothing.
            rendition.dirty = true;
            return Ok(Ready::Yes);
        }
        if self.opener.is_none() {
            self.opener = Some(Opener::start(screen.worker()?, audience.waker())?);
        }
        // Large ones are of more use.
        self.spares.sort_by_key(|spare| Reverse(spare.room()));
        let open = self.list.iter().filter(|r| r.encoder.is_some()).count();
        let room = MOST.saturating_sub(open + self.opening.len() + 1);
        for spare in self.spares.split_off(room.min(self.spares.len())) {
            self.close(spare);
        }
        self.tickets += 1;
        let opening = Opening {
            ticket: self.tickets,
            source,
            cfg,
            copy,
            retried: false,
        };
        self.request(i, opening);
        Ok(Ready::Not)
    }

    /// Asks for an encoder for the rendition at `i`.
    fn request(&mut self, i: usize, opening: Opening<S::Copy>) {
        let opener = self.opener.as_ref().expect("an opener");
        let job = Job::Open {
            ticket: opening.ticket,
            source: opening.source.clone(),
            cfg: opening.cfg.clone(),
        };
        // It runs until this is gone.
        let _ = opener.jobs.send(job);
        self.list[i].opening = Some(opening.ticket);
        self.opening.push(opening);
    }

    /// An encoder of `source` that's left over, if one will do.
    fn reuse(&mut self, source: &Source, cfg: &EncoderConfig) -> Option<Encoder> {
        let fitting = self.spares.iter().enumerate();
        let fitting = fitting.filter(|(_, spare)| spare.fits(source, cfg));
        let (i, _) = fitting.min_by_key(|(_, spare)| spare.room())?;
        let mut spare = self.spares.swap_remove(i);
        match spare.reuse(source, cfg) {
            std::result::Result::Ok(()) => Some(spare),
            Err(e) => {
                eprintln!("{e:#}; opening another encoder");
                // It may read the picture still.
                drop(spare);
                None
            }
        }
    }

    /// Writes the first rendition's last frame to the file, if there's one to write to.
    fn dump(&mut self) {
        let (Some(dump), Some(rendition)) = (&mut self.dump, self.list.first()) else {
            return;
        };
        // Another one is of use from a keyframe on.
        let (quality, broadcast) = (rendition.quality, &rendition.broadcast);
        if dump.of != Some(quality) && !broadcast.is_at_keyframe() {
            return;
        }
        dump.of = Some(quality);
        if let Err(e) = (&*dump.file).write_all(&broadcast.frame) {
            eprintln!("Writing the dump failed, and ends here: {e}");
            self.dump = None;
        }
    }
}

impl<S: Screen> Drop for Renditions<S> {
    fn drop(&mut self) {
        // The thread is done before what its encoders read is gone, and so is the GPU.
        if let Some(opener) = self.opener.take() {
            for (_, encoder) in opener.stop() {
                drop(encoder); // here, while what it reads is still there
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::{
        crypt::Sealer,
        proto::{Report, Wishes},
        udp::Udp,
    };

    const SIZE: (u32, u32) = (2560, 1440);

    const ORIGINAL: Quality = Quality {
        lines: 0,
        fps: 0,
        kbps: 0,
        full_color: false,
    };

    /// No encoder works on it.
    struct Broken;

    impl Screen for Broken {
        type Copy = ();

        fn size(&self) -> Option<(u32, u32)> {
            Some(SIZE)
        }

        fn copy(&mut self, _: (u32, u32)) -> Result<()> {
            Ok(())
        }

        fn refresh(&mut self, _: &()) -> Result<()> {
            Ok(())
        }

        fn source(&self, _: Option<&()>) -> Result<Source> {
            bail!("no encoder")
        }

        type Worker = ();

        fn worker(&self) -> Result<()> {
            Ok(())
        }
    }

    /// At 100 fps and 20 Mbps.
    fn renditions() -> Renditions<Broken> {
        let cfg = EncoderConfig {
            bitrate: 20_000_000,
            fps: 100,
            preset: 1,
            yuv444: false,
            whole_frames: false,
        };
        let send = SendConfig {
            congestion_control: true,
            fec: FecSetting::Auto,
            dump: None,
            simulate_loss: 0.0,
            simulate_link: Vec::new(),
        };
        Renditions::new(cfg, send, SECOND / 100)
    }

    fn lines(lines: u16) -> Quality {
        Quality { lines, ..ORIGINAL }
    }

    fn want(viewer: &Viewer, quality: Quality) {
        let report = Report {
            wishes: Wishes {
                audio: false,
                quality,
            },
            ..Default::default()
        };
        viewer.report(&report, viewer.addr());
    }

    fn join(audience: &Audience) -> (u64, Arc<Viewer>) {
        let udp = Arc::new(Udp::bind("127.0.0.1:0".parse().unwrap()).unwrap());
        let addr = udp.local_addr().unwrap();
        let viewer = Arc::new(Viewer::new(udp, addr, Sealer::new(&[0; 32])));
        (audience.join(viewer.clone()), viewer)
    }

    /// What viewers get, and who gets it.
    fn given(renditions: &Renditions<Broken>, ids: &[u64]) -> Vec<(Quality, Vec<u64>)> {
        (renditions.list.iter())
            .map(|rendition| {
                let has = |id: &u64| rendition.broadcast.has(*id);
                (rendition.quality, ids.iter().copied().filter(has).collect())
            })
            .collect()
    }

    #[test]
    fn limits_are_steps_below_the_original() {
        assert_eq!(limit(0, LINES, 1440), 0);
        assert_eq!(limit(1080, LINES, 1440), 1080);
        assert_eq!(limit(1100, LINES, 1440), 1080);
        assert_eq!(limit(1440, LINES, 1440), 0);
        assert_eq!(limit(2160, LINES, 1440), 0);
        assert_eq!(limit(u16::MAX, LINES, 1440), 0);
        assert_eq!(limit(1, LINES, 1440), 360);
        assert_eq!(limit(1, LINES, 200), 0);
    }

    #[test]
    fn scaled_pictures_keep_their_shape() {
        assert_eq!(scaled(SIZE, 0), SIZE);
        assert_eq!(scaled(SIZE, 1080), (1920, 1080));
        assert_eq!(scaled(SIZE, 1440), SIZE);
        assert_eq!(scaled((1440, 2560), 1080), (1080, 1920));
        assert_eq!(scaled((3440, 1440), 1080), (2580, 1080));
        assert_eq!(scaled((1366, 768), 720), (1280, 720));
        assert_eq!(scaled((640, 480), 720), (640, 480));
    }

    #[test]
    fn what_cannot_differ_is_the_same() {
        let mut renditions = renditions();
        let settle = |wish| renditions.settle(wish, Some(SIZE));
        assert_eq!(settle(ORIGINAL), ORIGINAL);
        let more = Quality {
            lines: 2160,
            fps: 120,
            kbps: 50_000,
            full_color: false,
        };
        assert_eq!(settle(more), ORIGINAL);
        let less = Quality {
            lines: 720,
            fps: 30,
            kbps: 2500,
            full_color: true,
        };
        assert_eq!(settle(less), Quality { kbps: 2000, ..less });
        // A picture that small doesn't take that much anyway.
        let small = Quality {
            kbps: 15_000,
            ..lines(720)
        };
        assert_eq!(settle(small), lines(720));
        // Once there's no encoder for it, it's without full color, or the original.
        let settled = settle(less);
        renditions.refused.push(settled);
        let plain = Quality {
            full_color: false,
            ..settled
        };
        assert_eq!(renditions.settle(less, Some(SIZE)), plain);
        renditions.refused.push(plain);
        assert_eq!(renditions.settle(less, Some(SIZE)), ORIGINAL);
    }

    #[test]
    fn less_takes_less() {
        let renditions = renditions();
        let bitrate = |quality| renditions.bitrate(quality, Some(SIZE));
        assert_eq!(bitrate(ORIGINAL), 20_000_000);
        // A quarter of the pixels gets more than a quarter of the bitrate.
        assert!((5_500_000..8_500_000).contains(&bitrate(lines(720))));
        assert!(bitrate(lines(360)) < bitrate(lines(720)));
        let slow = Quality {
            fps: 30,
            ..ORIGINAL
        };
        assert!((6_500_000..9_500_000).contains(&bitrate(slow)));
        let cheap = Quality {
            kbps: 1000,
            ..lines(1080)
        };
        assert_eq!(bitrate(cheap), 1_000_000);
        let least = Quality {
            lines: 360,
            fps: 10,
            ..ORIGINAL
        };
        assert_eq!(renditions.bitrate(least, Some((7680, 4320))), MIN_BITRATE);
    }

    #[test]
    fn the_closest_exceeds_nothing_if_possible() {
        let all = [ORIGINAL, lines(1080), lines(720)];
        let closest = |wish| closest(wish, all.into_iter()).unwrap();
        assert_eq!(closest(lines(1440)), lines(1080));
        assert_eq!(closest(lines(900)), lines(720));
        assert_eq!(closest(lines(360)), lines(720));
        let slow = Quality {
            fps: 30,
            ..ORIGINAL
        };
        assert_eq!(closest(slow), lines(720));
    }

    #[test]
    fn viewers_share_renditions() {
        let (mut renditions, audience) = (renditions(), Audience::default());
        let ((a, first), (b, second)) = (join(&audience), join(&audience));
        // They haven't said yet what they want.
        renditions.sync(&audience, Some(SIZE)).unwrap();
        assert_eq!(given(&renditions, &[a, b]), []);
        assert_eq!(renditions.due(), None);
        want(&first, ORIGINAL);
        want(&second, lines(1080));
        renditions.sync(&audience, Some(SIZE)).unwrap();
        let both = [(ORIGINAL, vec![a]), (lines(1080), vec![b])];
        assert_eq!(given(&renditions, &[a, b]), both);
        assert!(renditions.due().is_some_and(|due| due <= Instant::now()));
        // It changes its mind.
        want(&second, lines(1440));
        renditions.sync(&audience, Some(SIZE)).unwrap();
        assert_eq!(given(&renditions, &[a, b]), [(ORIGINAL, vec![a, b])]);
        // The picture got larger.
        renditions.sync(&audience, Some((3840, 2160))).unwrap();
        let both = [(ORIGINAL, vec![a]), (lines(1440), vec![b])];
        assert_eq!(given(&renditions, &[a, b]), both);
        // Whoever leaves gets nothing.
        audience.leave(a);
        renditions.sync(&audience, Some((3840, 2160))).unwrap();
        assert_eq!(given(&renditions, &[a, b]), [(lines(1440), vec![b])]);
        audience.leave(b);
        renditions.sync(&audience, Some((3840, 2160))).unwrap();
        assert_eq!(given(&renditions, &[a, b]), []);
    }

    #[test]
    fn there_are_not_too_many_renditions() {
        let (mut renditions, audience) = (renditions(), Audience::default());
        let viewers: Vec<_> = (0..MOST + 2).map(|_| join(&audience)).collect();
        for ((_, viewer), lines_wanted) in viewers.iter().zip(LINES[2..].iter()) {
            want(viewer, lines(*lines_wanted));
        }
        renditions.sync(&audience, Some(SIZE)).unwrap();
        assert_eq!(renditions.list.len(), MOST);
        let last = viewers[MOST].0;
        assert_eq!(renditions.list[MOST - 1].quality, lines(540));
        assert!(renditions.list[MOST - 1].broadcast.has(last));
        // Nothing changes by itself.
        renditions.sync(&audience, Some(SIZE)).unwrap();
        assert!(renditions.list[MOST - 1].broadcast.has(last));
        // There's room once one isn't wanted anymore.
        audience.leave(viewers[0].0);
        renditions.sync(&audience, Some(SIZE)).unwrap();
        renditions.sync(&audience, Some(SIZE)).unwrap();
        assert_eq!(renditions.list.len(), MOST);
        let own = renditions.list.iter().find(|r| r.broadcast.has(last));
        assert_eq!(own.unwrap().quality, lines(480));
        // Whoever has one alone may have another instead.
        let (id, viewer) = &viewers[1];
        want(viewer, lines(1080));
        renditions.sync(&audience, Some(SIZE)).unwrap();
        let own = renditions.list.iter().find(|r| r.broadcast.has(*id));
        assert_eq!(own.unwrap().quality, lines(1080));
    }

    #[test]
    fn each_viewer_chooses_full_color() {
        let mut renditions = renditions();
        renditions.cfg.yuv444 = true;
        let settle = |wish| renditions.settle(wish, Some(SIZE));
        let colorful = Quality {
            full_color: true,
            ..ORIGINAL
        };
        // The original is full color, and so is what a viewer that wants it gets...
        assert_eq!(renditions.original(), colorful);
        assert_eq!(settle(colorful), colorful);
        // ...but a viewer that turned it off doesn't get it.
        assert_eq!(settle(ORIGINAL), ORIGINAL);
        assert_eq!(settle(lines(1080)), lines(1080));
        // And without `--yuv444`, a viewer that wants it does.
        renditions.cfg.yuv444 = false;
        let settle = |wish| renditions.settle(wish, Some(SIZE));
        let sharp = Quality {
            full_color: true,
            ..lines(1080)
        };
        assert_eq!(settle(sharp), sharp);
        assert_eq!(settle(lines(1080)), lines(1080));
    }

    #[test]
    fn what_cannot_be_encoded_is_replaced() {
        let (mut renditions, audience) = (renditions(), Audience::default());
        let (a, viewer) = join(&audience);
        let colorful = Quality {
            full_color: true,
            ..lines(720)
        };
        want(&viewer, colorful);
        renditions.sync(&audience, Some(SIZE)).unwrap();
        assert_eq!(given(&renditions, &[a]), [(colorful, vec![a])]);
        // Nothing works, the original neither: that's the end of it.
        let error = renditions.send_due(&audience, &mut Broken).unwrap_err();
        assert_eq!(error.to_string(), "no encoder");
        assert_eq!(given(&renditions, &[a]), [(ORIGINAL, vec![a])]);
        assert_eq!(renditions.refused, [colorful, lines(720)]);
        // It doesn't try again each time.
        renditions.sync(&audience, Some(SIZE)).unwrap();
        assert_eq!(given(&renditions, &[a]), [(ORIGINAL, vec![a])]);
        // Another size may be different.
        renditions.release();
        renditions.sync(&audience, Some(SIZE)).unwrap();
        assert_eq!(given(&renditions, &[a]), [(colorful, vec![a])]);
    }

    /// With NVENC: encoders open while the others' viewers keep getting frames, and a new
    /// picture size waits for those being opened.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs an NVIDIA GPU"]
    fn encoders_open_meanwhile() {
        use crate::screencast::Gpu;
        let mut gpu = Gpu::new(None).unwrap();
        let picture = |gpu: &mut Gpu, (w, h): (u32, u32)| {
            let pixels = vec![99; (w * h * 4) as usize];
            gpu.upload(&pixels, w, h, w * 4, false).unwrap();
        };
        picture(&mut gpu, (1280, 720));
        let (mut renditions, audience) = (
            Renditions::<Gpu>::new(
                EncoderConfig {
                    bitrate: 10_000_000,
                    fps: 60,
                    preset: 1,
                    yuv444: false,
                    whole_frames: false,
                },
                renditions().send.clone(),
                SECOND / 60,
            ),
            Audience::default(),
        );
        let ((a, first), (b, second)) = (join(&audience), join(&audience));
        // What the second one wants; they say it again and again, as viewers do.
        let wish = std::cell::Cell::new(lines(360));
        let say = || {
            want(&first, ORIGINAL);
            want(&second, wish.get());
        };
        say();
        let frames = |renditions: &Renditions<Gpu>, id: u64| {
            let rendition = renditions.list.iter().find(|r| r.broadcast.has(id));
            rendition.map_or(0, |r| r.broadcast.next_frame_id())
        };
        // Runs for a while, with a new picture every 2 ms; returns the longest time the first
        // viewer got no frame.
        let run = |renditions: &mut Renditions<Gpu>, gpu: &mut Gpu, ms: u64| {
            let start = Instant::now();
            let (mut last, mut longest) = ((frames(renditions, a), Instant::now()), Duration::ZERO);
            while start.elapsed() < Duration::from_millis(ms) {
                say();
                renditions.captured();
                renditions.sync(&audience, gpu.size()).unwrap();
                renditions.send_due(&audience, gpu).unwrap();
                let now = (frames(renditions, a), Instant::now());
                if now.0 != last.0 {
                    longest = longest.max(now.1 - last.1);
                    last = now;
                }
                thread::sleep(Duration::from_millis(2));
            }
            longest
        };
        // Runs until nothing opens (which takes longer while other tests use the GPU).
        let settle = |renditions: &mut Renditions<Gpu>, gpu: &mut Gpu| {
            let (start, mut longest) = (Instant::now(), Duration::ZERO);
            while !renditions.opening.is_empty() && start.elapsed() < Duration::from_secs(5) {
                longest = longest.max(run(renditions, gpu, 50));
            }
            longest
        };
        renditions.captured();
        renditions.sync(&audience, gpu.size()).unwrap();
        renditions.send_due(&audience, &mut gpu).unwrap();
        // Both are opening.
        assert_eq!(renditions.opening.len(), 2);
        assert_eq!(renditions.due(), None);
        settle(&mut renditions, &mut gpu);
        assert!(renditions.opening.is_empty());
        run(&mut renditions, &mut gpu, 300);
        assert!(frames(&renditions, a) > 10 && frames(&renditions, b) > 10);
        // Another one opens for the second viewer, while the first sees no gap.
        wish.set(lines(540));
        say();
        let start = Instant::now();
        renditions.captured();
        renditions.sync(&audience, gpu.size()).unwrap();
        renditions.send_due(&audience, &mut gpu).unwrap();
        assert_eq!(renditions.opening.len(), 1, "the 360p one isn't free yet");
        assert!(start.elapsed() < Duration::from_millis(50));
        let longest = settle(&mut renditions, &mut gpu).max(run(&mut renditions, &mut gpu, 100));
        eprintln!("Longest wait for a frame while another encoder opened: {longest:?}");
        assert!(longest < Duration::from_millis(60), "{longest:?}");
        assert!(renditions.opening.is_empty());
        assert_eq!(renditions.spares.len(), 1, "the 360p one");
        // Full color takes another session (4:2:0 ones can't). Another picture size, while
        // it opens, waits for it.
        let colorful = |quality| Quality {
            full_color: true,
            ..quality
        };
        wish.set(colorful(lines(540)));
        say();
        renditions.captured();
        renditions.sync(&audience, gpu.size()).unwrap();
        renditions.send_due(&audience, &mut gpu).unwrap();
        assert_eq!(renditions.opening.len(), 1);
        renditions.release();
        assert!(renditions.opening.is_empty());
        assert!(
            renditions
                .list
                .iter()
                .all(|r| r.encoder.is_none() && r.opening.is_none())
        );
        assert_eq!(renditions.spares.len(), 4);
        // Spares have room for a picture a bit smaller.
        picture(&mut gpu, (1200, 700));
        run(&mut renditions, &mut gpu, 100);
        assert!(renditions.opening.is_empty(), "spares fit");
        assert!(renditions.list.iter().all(|r| r.encoder.is_some()));
        // Everyone leaves while one opens: it's closed too, in the end.
        wish.set(colorful(ORIGINAL));
        say();
        run(&mut renditions, &mut gpu, 20);
        assert_eq!(renditions.opening.len(), 1);
        audience.leave(a);
        audience.leave(b);
        settle(&mut renditions, &mut gpu);
        run(&mut renditions, &mut gpu, 50);
        assert!(renditions.list.is_empty());
        assert!(renditions.spares.is_empty() && renditions.opening.is_empty());
        drop(renditions); // before the GPU
    }
}
