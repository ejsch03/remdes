//! Wire format between sharer and viewer.
//!
//! Everything goes over UDP, through one port of the sharer's. A session starts with a
//! handshake (see [`crate::handshake`]), and every datagram after that is sealed (see
//! [`crate::crypt`]). Multi-byte fields are little-endian (native on every supported
//! target).
//!
//! The sharer sends packets, of at most [`MAX_PACKET`] bytes: a [`PacketHeader`], then up
//! to [`MAX_PAYLOAD`] bytes of what its `kind` says.
//! - Video: each encoded frame is split into `count` data packets, followed by `recovery`
//!   recovery packets (Reed-Solomon forward error correction): any `count` of the frame's
//!   packets rebuild it, so up to `recovery` of them can be lost without losing the frame.
//! - Audio: one Opus packet each, plus a copy of the one before (see [`audio_packet`]).
//! - Notices: that the sharer is still there, every [`HEARTBEAT_INTERVAL`], and at the end
//!   why it ends the session (see [`Notice`]).
//!
//! The viewer sends [`Report`]s, so the sharer knows how the stream arrives, what the viewer
//! wants of it and that the viewer is still there, and NATs on the way keep the path open.
//! The stream starts once the first has come.
//!
//! Whoever hears nothing from the other side for [`TIMEOUT`] takes it for gone.

pub use crate::congestion::Congestion;
use crate::{congestion::CONGESTION_INTERVAL, crypt::SEAL_LEN, input::MAX_PADS};
use bytemuck::{Pod, Zeroable};
use reed_solomon_simd::{ReedSolomonDecoder, ReedSolomonEncoder};
use std::{collections::VecDeque, io, mem, time::Duration};

/// How often the viewer reports while the stream flows, or while it waits for a repair...
pub const REPORT_INTERVAL: Duration = CONGESTION_INTERVAL;

/// ...and otherwise.
pub const IDLE_REPORT_INTERVAL: Duration = Duration::from_millis(250);

/// How often the sharer says that it's there.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(250);

/// How long either side may be silent before it's taken for gone.
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// How good a picture a viewer wants. What's shared may be less than that, and the sharer's
/// settings apply too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quality {
    /// The most pixels its shorter side may have; 0 if there's no limit.
    pub lines: u16,
    /// The most frames per second; 0 if there's no limit.
    pub fps: u16,
    /// The highest bitrate, in kilobits per second; 0 if there's no limit.
    pub kbps: u32,
    /// Full-resolution color (4:4:4), if the sharer can.
    pub full_color: bool,
}

/// What a viewer wants to get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wishes {
    pub audio: bool,
    pub quality: Quality,
}

impl Default for Wishes {
    /// Everything, as it is.
    fn default() -> Self {
        Self {
            audio: true,
            quality: Quality::default(),
        }
    }
}

/// What the viewer tells the sharer. Everything that still matters is in every report, so
/// the next one makes up for one that gets lost, and it can't hurt to hear the same twice.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Report {
    /// The viewer leaves.
    pub leaving: bool,
    /// The viewer can't decode until it gets a keyframe. It means the next one after
    /// `newest`: one that's on its way may do.
    pub keyframe: bool,
    /// The newest frame that's complete, or was given up.
    pub newest: Option<u32>,
    /// Frames lost and not repaired yet. The sharer stops predicting from them (reference
    /// frame invalidation), or sends a keyframe if it can't.
    pub lost: Option<Lost>,
    /// The packet loss measured since the last report that had one, as a fraction. The
    /// sharer sizes its error correction to it.
    pub loss: Option<f32>,
    /// How congested the network is. The sharer sets its bitrate to it.
    pub congestion: Option<Congestion>,
    /// What the viewer wants to get from now on.
    pub wishes: Wishes,
    /// The number of the newest cursor shape it has all of (0 if none): the sharer sends
    /// the current one again while it's another.
    pub cursor: u32,
    /// The admin's latest order, if it gave one this session (said again in every report).
    pub order: Option<Order>,
    /// When the viewer sent it, on its own clock, in microseconds (wrapping): the sharer
    /// gives the newest back (see [`Echo`]), so the viewer can tell the round trip.
    pub stamp: u32,
}

/// What the admin has the sharer do about another viewer: numbered, from 1 on, so the
/// sharer does each once (reports tell the latest again and again, and may come out of
/// order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Order {
    pub number: u32,
    pub what: Command,
}

/// What an [`Order`] is: about viewers by their numbers (see [`crate::roster::Member`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// Let this viewer control the sharer, until the admin takes it back.
    Lend(u32),
    /// The admin controls the sharer again.
    TakeBack,
    /// End this viewer's session, and turn its device away for good.
    Kick(u32),
}

impl Command {
    /// What it is, and which viewer it's about (0 if none), on the wire.
    const fn to_wire(self) -> (u16, u32) {
        match self {
            Self::Lend(member) => (1, member),
            Self::TakeBack => (2, 0),
            Self::Kick(member) => (3, member),
        }
    }

    const fn from_wire(kind: u16, member: u32) -> Option<Self> {
        match kind {
            1 => Some(Self::Lend(member)),
            2 => Some(Self::TakeBack),
            3 => Some(Self::Kick(member)),
            _ => None,
        }
    }
}

/// A [`Report`] on the wire.
#[repr(C)]
#[derive(Clone, Copy, Default, Pod, Zeroable)]
struct WireReport {
    newest: u32,
    lost_first: u32,
    lost_last: u32,
    queue_us: u32,
    received_kbps: u32,
    kbps: u32,
    cursor: u32,
    stamp: u32,
    /// The order's number (0 if there's none), and the viewer it's about.
    order: u32,
    order_member: u32,
    /// In units of 1/10000.
    loss: u16,
    lines: u16,
    fps: u16,
    /// What the report says, and which of the other fields mean something.
    flags: u16,
    /// What the order is (see [`Command::to_wire`]).
    order_kind: u16,
    /// Also makes for a size that's told from all others.
    unused: u16,
}

/// Size of a report. They're all the same, so sizes tell nothing.
pub const REPORT_LEN: usize = size_of::<WireReport>();

impl Report {
    const LEAVING: u16 = 1;
    const KEYFRAME: u16 = 1 << 1;
    const NEWEST: u16 = 1 << 2;
    const LOST: u16 = 1 << 3;
    const LOSS: u16 = 1 << 4;
    const CONGESTION: u16 = 1 << 5;
    const AUDIO: u16 = 1 << 6;
    const FULL_COLOR: u16 = 1 << 7;

    pub fn to_bytes(&self) -> [u8; REPORT_LEN] {
        let Wishes { audio, quality } = self.wishes;
        let mut wire = WireReport {
            lines: quality.lines,
            fps: quality.fps,
            kbps: quality.kbps,
            cursor: self.cursor,
            stamp: self.stamp,
            ..Default::default()
        };
        if let Some(order) = self.order {
            let (kind, member) = order.what.to_wire();
            (wire.order, wire.order_kind, wire.order_member) = (order.number, kind, member);
        }
        for (is, flag) in [
            (self.leaving, Self::LEAVING),
            (self.keyframe, Self::KEYFRAME),
            (audio, Self::AUDIO),
            (quality.full_color, Self::FULL_COLOR),
        ] {
            if is {
                wire.flags |= flag;
            }
        }
        if let Some(newest) = self.newest {
            wire.flags |= Self::NEWEST;
            wire.newest = newest;
        }
        if let Some((first, last)) = self.lost {
            wire.flags |= Self::LOST;
            (wire.lost_first, wire.lost_last) = (first, last);
        }
        if let Some(loss) = self.loss {
            wire.flags |= Self::LOSS;
            let units = (loss.clamp(0.0, 1.0) * 10_000.0).round() as u16;
            // However little, it isn't none: the sharer counts on a clean network to be.
            wire.loss = if loss > 0.0 { units.max(1) } else { units };
        }
        if let Some(congestion) = self.congestion {
            wire.flags |= Self::CONGESTION;
            wire.queue_us = congestion.queue_us;
            wire.received_kbps = congestion.received_kbps;
        }
        bytemuck::cast(wire)
    }

    pub fn read(bytes: &[u8]) -> Option<Self> {
        let wire: WireReport = bytemuck::try_pod_read_unaligned(bytes).ok()?;
        let has = |flag: u16| wire.flags & flag != 0;
        Some(Self {
            leaving: has(Self::LEAVING),
            keyframe: has(Self::KEYFRAME),
            newest: has(Self::NEWEST).then_some(wire.newest),
            lost: has(Self::LOST).then_some((wire.lost_first, wire.lost_last)),
            loss: has(Self::LOSS).then(|| f32::from(wire.loss.min(10_000)) / 10_000.0),
            congestion: has(Self::CONGESTION).then_some(Congestion {
                queue_us: wire.queue_us,
                received_kbps: wire.received_kbps,
            }),
            wishes: Wishes {
                audio: has(Self::AUDIO),
                quality: Quality {
                    lines: wire.lines,
                    fps: wire.fps,
                    kbps: wire.kbps,
                    full_color: has(Self::FULL_COLOR),
                },
            },
            cursor: wire.cursor,
            order: (wire.order != 0)
                .then(|| Command::from_wire(wire.order_kind, wire.order_member))
                .flatten()
                .map(|what| Order {
                    number: wire.order,
                    what,
                }),
            stamp: wire.stamp,
        })
    }
}

/// What the sharer tells the viewer apart from the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice<'a> {
    /// The sharer is there, and lets the viewer control it now, or not; whether the viewer
    /// is admin (while the sharer lets anyone control it), so it may take control whenever it
    /// likes; and what the sharer can tell of the latency, once the viewer sent a report.
    Heartbeat {
        control: bool,
        admin: bool,
        echo: Option<Echo>,
    },
    /// The sharer ends the session, for this reason.
    Bye(&'a str),
}

/// What the sharer tells of the latency.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Echo {
    /// The stamp of the newest report that came ([`Report::stamp`])...
    pub stamp: u32,
    /// ...and how long the sharer had it, in microseconds: the rest of the time since the
    /// viewer sent it is the round trip.
    pub held_us: u32,
    /// How long pictures took on average from coming to the sharer to their frames being
    /// sent, in microseconds, lately (0 if none came).
    pub sharer_us: u32,
}

const ECHO_LEN: usize = 12;

/// The longest reason a [`Notice::Bye`] gives, in bytes.
const MAX_REASON: usize = 500;

/// In a notice's header, `frame_id` has flags: it's a heartbeat, which may let the viewer
/// control the sharer, may say it's admin, and may have an echo.
const HEARTBEAT: u32 = 2;
const CONTROL: u32 = 1;
const ECHO: u32 = 4;
const ADMIN: u32 = 8;

/// A packet with a notice, sent at `sent_us`.
pub fn notice_packet<'a>(buf: &'a mut [u8; MAX_PACKET], sent_us: u64, notice: Notice) -> &'a [u8] {
    let mut echoed = [0; ECHO_LEN];
    let (flags, payload) = match notice {
        Notice::Heartbeat {
            control,
            admin,
            echo,
        } => {
            let mut flags = HEARTBEAT | (u32::from(control) * CONTROL) | (u32::from(admin) * ADMIN);
            if let Some(echo) = echo {
                flags |= ECHO;
                let words = [echo.stamp, echo.held_us, echo.sharer_us];
                for (out, word) in echoed.as_chunks_mut::<4>().0.iter_mut().zip(words) {
                    *out = word.to_le_bytes();
                }
            }
            let len = if echo.is_some() { ECHO_LEN } else { 0 };
            (flags, &echoed[..len])
        }
        // There's always a reason.
        Notice::Bye("") => (0, "no reason given".as_bytes()),
        Notice::Bye(why) => (0, &why.as_bytes()[..why.floor_char_boundary(MAX_REASON)]),
    };
    let header = PacketHeader {
        sent_us,
        kind: KIND_NOTICE,
        frame_id: flags,
        ..Default::default()
    };
    let len = HEADER_LEN + payload.len();
    buf[..HEADER_LEN].copy_from_slice(bytemuck::bytes_of(&header));
    buf[HEADER_LEN..len].copy_from_slice(payload);
    &buf[..len]
}

/// Reads a [`notice_packet`].
pub fn parse_notice(packet: &[u8]) -> Option<Notice<'_>> {
    let header = PacketHeader::read(packet)?;
    if header.kind != KIND_NOTICE {
        return None;
    }
    let payload = &packet[HEADER_LEN..];
    if header.frame_id & HEARTBEAT == 0 {
        return Some(Notice::Bye(str::from_utf8(payload).ok()?));
    }
    let (words, _) = payload.as_chunks::<4>();
    let has_echo = header.frame_id & ECHO != 0 && payload.len() == ECHO_LEN;
    let echo = has_echo.then(|| Echo {
        stamp: u32::from_le_bytes(words[0]),
        held_us: u32::from_le_bytes(words[1]),
        sharer_us: u32::from_le_bytes(words[2]),
    });
    Some(Notice::Heartbeat {
        control: header.frame_id & CONTROL != 0,
        admin: header.frame_id & ADMIN != 0,
        echo,
    })
}

/// Folds a new loss report into the sharer's estimate: rising loss counts at once,
/// falling loss only gradually, so error correction backs off with some caution.
pub fn smooth_loss(estimate: f32, report: f32) -> f32 {
    if report >= estimate {
        report
    } else {
        estimate + (report - estimate) * 0.2
    }
}

/// What the sharer knows of the packet loss on the way to a viewer, from its reports: what
/// error correction is sized to (see [`adaptive_recovery`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LossEstimate {
    /// The loss reported, smoothed (see [`smooth_loss`]), as a fraction.
    pub loss: f32,
    /// Datagrams in a row that arrived, as far as the reports tell.
    pub clean: u64,
    /// Datagrams sent since the last report of the loss: the next one tells of them, give
    /// or take the few still on their way.
    unjudged: u64,
}

impl LossEstimate {
    /// `count` more datagrams went to the viewer.
    pub fn sent(&mut self, count: usize) {
        self.unjudged = self.unjudged.saturating_add(count as u64);
    }

    /// Takes what a report from the viewer tells of the loss.
    pub fn report(&mut self, report: &Report) {
        if let Some(loss) = report.loss {
            self.loss = smooth_loss(self.loss, loss);
            let judged = mem::take(&mut self.unjudged);
            self.clean = match loss > 0.0 {
                true => 0,
                false => self.clean.saturating_add(judged),
            };
        }
        // A frame lost for good was datagrams lost. Every report says so until it's
        // repaired, sooner than the next loss report, and a loss report that gets lost
        // is never told again.
        if report.lost.is_some() {
            (self.clean, self.unjudged) = (0, 0);
        }
    }
}

/// Largest UDP payload sent. Small enough to never be IP-fragmented
/// (IPv6's minimum MTU is 1280 bytes, minus the IP and UDP headers).
pub const MAX_DATAGRAM: usize = 1200;

/// Largest datagram before it's sealed.
pub const MAX_PACKET: usize = MAX_DATAGRAM - SEAL_LEN;

/// Size of [`PacketHeader`] on the wire.
pub const HEADER_LEN: usize = size_of::<PacketHeader>();

/// Bytes of encoded frame carried by one datagram.
pub const MAX_PAYLOAD: usize = MAX_PACKET - HEADER_LEN;

/// Size of the shards error correction works on, for a frame of `frame_len` bytes: a
/// datagram's worth, or just the frame (shards have even sizes) when it fits one datagram.
/// Small frames are the most common, and their recovery should be no bigger than them.
fn shard_len(frame_len: usize) -> usize {
    frame_len.next_multiple_of(2).min(MAX_PAYLOAD)
}

const _: () = assert!(MAX_PAYLOAD.is_multiple_of(2));

/// The payload is HEVC video (Annex B byte stream).
pub const KIND_VIDEO: u8 = 0;

/// The payload is Opus audio (see [`audio_packet`]).
pub const KIND_AUDIO: u8 = 1;

/// The payload is a [`Notice`].
pub const KIND_NOTICE: u8 = 2;

/// The payload is where the sharer's cursor is, and maybe a piece of its shape (see
/// [`crate::cursor`]).
pub const KIND_CURSOR: u8 = 3;

/// A packet that tells who's watching: see [`crate::roster`].
pub const KIND_ROSTER: u8 = 4;

/// A packet that tells how hard the viewer's game controllers are to rumble (see
/// [`rumble_packet`]).
pub const KIND_RUMBLE: u8 = 5;

/// How hard each of a viewer's game controllers is to rumble: the strong (low frequency)
/// motor, then the weak (high frequency) one, from 0 to `u16::MAX`.
pub type Motors = [[u16; 2]; MAX_PADS];

/// A packet with how hard the viewer's game controllers are to rumble, sent whenever that
/// changes and again and again while any is: the viewer stops a little after the last, so
/// a lost one costs no more than a moment.
pub fn rumble_packet<'a>(buf: &'a mut [u8; MAX_PACKET], motors: &Motors) -> &'a [u8] {
    let header = PacketHeader {
        kind: KIND_RUMBLE,
        ..Default::default()
    };
    buf[..HEADER_LEN].copy_from_slice(bytemuck::bytes_of(&header));
    let payload = &mut buf[HEADER_LEN..HEADER_LEN + RUMBLE_LEN];
    for (out, motor) in payload
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(motors.as_flattened())
    {
        *out = motor.to_le_bytes();
    }
    &buf[..HEADER_LEN + RUMBLE_LEN]
}

const RUMBLE_LEN: usize = size_of::<Motors>();

/// Reads a [`rumble_packet`].
pub fn parse_rumble(packet: &[u8]) -> Option<Motors> {
    let header = PacketHeader::read(packet)?;
    let payload = &packet[HEADER_LEN..];
    if header.kind != KIND_RUMBLE || payload.len() != RUMBLE_LEN {
        return None;
    }
    let mut motors = Motors::default();
    for (motor, bytes) in motors
        .as_flattened_mut()
        .iter_mut()
        .zip(payload.as_chunks::<2>().0)
    {
        *motor = u16::from_le_bytes(*bytes);
    }
    Some(motors)
}

/// Audio sample rate, in Hz.
pub const AUDIO_RATE: u32 = 48_000;

/// Audio channels (stereo), interleaved in decoded samples.
pub const AUDIO_CHANNELS: usize = 2;

/// Samples per channel in one audio packet: 10 ms.
pub const AUDIO_FRAME: usize = 480;

/// The largest Opus packet that fits a datagram twice.
pub const MAX_AUDIO_PACKET: usize = MAX_PAYLOAD / 2;

/// Packs Opus packet number `seq`, followed by a copy of packet `seq - 1` (`previous`,
/// possibly empty): losing one costs nothing as long as the next one arrives. In the
/// header, `frame_id` is `seq`, `frame_len` the Opus packet's length and `recovery` the
/// copy's.
pub fn audio_packet<'a>(
    buf: &'a mut [u8; MAX_PACKET],
    sent_us: u64,
    seq: u32,
    packet: &[u8],
    previous: &[u8],
) -> &'a [u8] {
    let (packet, previous) = (fit_audio(packet), fit_audio(previous));
    let header = PacketHeader {
        sent_us,
        frame_id: seq,
        frame_len: packet.len() as u32,
        index: 0,
        count: 1,
        kind: KIND_AUDIO,
        depth: 0,
        recovery: previous.len() as u16,
    };
    let len = HEADER_LEN + packet.len() + previous.len();
    buf[..HEADER_LEN].copy_from_slice(bytemuck::bytes_of(&header));
    buf[HEADER_LEN..][..packet.len()].copy_from_slice(packet);
    buf[HEADER_LEN + packet.len()..len].copy_from_slice(previous);
    &buf[..len]
}

fn fit_audio(packet: &[u8]) -> &[u8] {
    &packet[..packet.len().min(MAX_AUDIO_PACKET)]
}

/// What an [`audio_packet`] carries.
#[derive(Debug, PartialEq, Eq)]
pub struct AudioPacket<'a> {
    pub seq: u32,
    pub packet: &'a [u8],
    /// Packet `seq - 1`, if there's a copy.
    pub previous: Option<&'a [u8]>,
}

/// Reads an [`audio_packet`].
pub fn parse_audio(packet: &[u8]) -> Option<AudioPacket<'_>> {
    let header = PacketHeader::read(packet)?;
    let (len, previous) = (header.frame_len as usize, usize::from(header.recovery));
    let payload = &packet[HEADER_LEN..];
    if header.kind != KIND_AUDIO || payload.len() != len + previous {
        return None;
    }
    Some(AudioPacket {
        seq: header.frame_id,
        packet: &payload[..len],
        previous: (previous > 0).then(|| &payload[len..]),
    })
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Pod, Zeroable)]
pub struct PacketHeader {
    /// When the sharer sent the frame, on its clock, in microseconds. The viewer tells
    /// queueing delay from it (see [`crate::congestion`]).
    pub sent_us: u64,
    /// Wrapping frame counter; a gap means a frame was lost.
    pub frame_id: u32,
    /// Size of the whole encoded frame in bytes.
    pub frame_len: u32,
    /// Position of this datagram within the frame: data datagrams are
    /// `0..count`, recovery datagrams `count..count + recovery`.
    pub index: u16,
    /// Number of data datagrams the frame was split into.
    pub count: u16,
    /// What the payload carries (`KIND_*`).
    pub kind: u8,
    /// How many frames before this one the newest it's predicted from is. 0 if it's
    /// predicted from none: it's a keyframe, and a decoder can start here.
    pub depth: u8,
    /// Number of recovery datagrams sent after the data.
    pub recovery: u16,
}

impl PacketHeader {
    /// The header at the start of `datagram`, if it's long enough to have one.
    pub fn read(datagram: &[u8]) -> Option<Self> {
        Some(bytemuck::pod_read_unaligned(datagram.get(..HEADER_LEN)?))
    }
}

/// How much error correction to add to each frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fec {
    /// A fixed fraction of each frame's datagrams (0.2 = 20%); 0 disables it.
    Fixed(f32),
    /// Just enough for the packet loss the viewer measures: see [`adaptive_recovery`].
    Adaptive(LossEstimate),
}

impl Fec {
    /// Recovery datagrams for a frame of `count` data datagrams.
    pub fn recovery(self, count: usize) -> usize {
        match self {
            Self::Fixed(fec) => recovery_count(count, fec),
            Self::Adaptive(estimate) => adaptive_recovery(count, estimate.loss, estimate.clean),
        }
    }
}

/// The chance of losing a frame that [`adaptive_recovery`] aims to stay under.
const FRAME_LOSS_TARGET: f64 = 0.001;

/// The packet loss that `clean` datagrams in a row arriving put a bound on: were it any
/// higher, a run that long would come less than once in 20 times (the "rule of three").
fn loss_bound(clean: u64) -> f64 {
    (3.0 / clean as f64).min(1.0)
}

/// Caps `recovery` to what the header (16-bit indices) and the codec support.
fn fit_recovery(count: usize, recovery: usize) -> usize {
    let mut recovery = recovery.min(usize::from(u16::MAX).saturating_sub(count));
    while recovery > 0 && !ReedSolomonEncoder::supports(count, recovery) {
        recovery -= 1;
    }
    recovery
}

/// How many recovery datagrams protect a frame of `count` data datagrams with an
/// overhead of `fec` (0.2 = 20%): rounded up, and at least one unless `fec` is 0.
pub fn recovery_count(count: usize, fec: f32) -> usize {
    if count == 0 || fec.is_nan() || fec <= 0.0 {
        return 0;
    }
    fit_recovery(count, ((count as f32 * fec).ceil() as usize).max(1))
}

/// Probability that more than `k` of `n` datagrams are lost, each independently with
/// probability `p`.
fn more_lost_than(n: usize, k: usize, p: f64) -> f64 {
    let q = 1.0 - p;
    // Sum P(exactly i lost) for i = 0..=k, each term from the one before.
    let mut term = q.powi(n as i32);
    let mut kept = term;
    for i in 0..k.min(n) {
        term *= (n - i) as f64 / (i + 1) as f64 * p / q;
        kept += term;
    }
    (1.0 - kept).max(0.0)
}

/// The fewest recovery datagrams that keep the chance of losing a frame of `count`
/// datagrams under one in a thousand at packet loss `loss`, and at most half of `count`.
///
/// At least one, so the odd loss on a clean network costs nothing, until the network has
/// shown it can do without: `clean` datagrams in a row arrived, enough to make it unlikely
/// that a frame with none would be lost more often than that, and `loss` has come down as
/// far (it falls slowly after a loss). Bigger frames take longer runs. The first loss after
/// that costs a repair, a round trip, and brings the recovery back.
pub fn adaptive_recovery(count: usize, loss: f32, clean: u64) -> usize {
    if count == 0 {
        return 0;
    }
    let p = f64::from(loss).clamp(0.0, 0.5);
    if more_lost_than(count, 0, p.max(loss_bound(clean))) <= FRAME_LOSS_TARGET {
        return 0;
    }
    let enough = |recovery| more_lost_than(count + recovery, recovery, p) <= FRAME_LOSS_TARGET;
    // The fewest that are enough, if any up to `max` are. Each one more helps, so halving
    // the range finds it.
    let (mut least, mut max) = (1, (count / 2).max(1));
    while least < max {
        let middle = (least + max) / 2;
        if enough(middle) {
            max = middle;
        } else {
            least = middle + 1;
        }
    }
    fit_recovery(count, least)
}

/// Writes `header` and `payload` into `buf` and sends the result.
fn send_datagram(
    buf: &mut [u8; MAX_PACKET],
    header: &PacketHeader,
    payload: &[u8],
    send: &mut impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let len = HEADER_LEN + payload.len();
    buf[..HEADER_LEN].copy_from_slice(bytemuck::bytes_of(header));
    buf[HEADER_LEN..len].copy_from_slice(payload);
    send(&buf[..len])
}

fn fec_error(e: reed_solomon_simd::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, e)
}

/// Splits frames into datagrams and adds their recovery datagrams. Reuse one for
/// every frame: it keeps its buffers.
pub struct Packetizer {
    datagram: Box<[u8; MAX_PACKET]>,
    /// The frame's last shard, zero-padded to full size for the encoder.
    last: Box<[u8; MAX_PAYLOAD]>,
    encoder: Option<ReedSolomonEncoder>,
}

impl Default for Packetizer {
    fn default() -> Self {
        Self {
            datagram: Box::new([0; MAX_PACKET]),
            last: Box::new([0; MAX_PAYLOAD]),
            encoder: None,
        }
    }
}

impl Packetizer {
    /// Passes `frame` to `send` as datagrams: the data first, so nothing waits for
    /// the error correction, then `fec`'s recovery datagrams.
    ///
    /// `header` supplies the per-frame fields; `frame_len`, `index`, `count` and
    /// `recovery` are filled in here. Returns the number of recovery datagrams.
    pub fn send(
        &mut self,
        frame: &[u8],
        mut header: PacketHeader,
        fec: Fec,
        mut send: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<usize> {
        let count = frame.len().div_ceil(MAX_PAYLOAD);
        let recovery = fec.recovery(count);
        header.frame_len = u32::try_from(frame.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
        header.count = u16::try_from(count).map_err(|_| io::ErrorKind::InvalidInput)?;
        header.recovery = recovery as u16;

        let Self {
            datagram,
            last,
            encoder,
        } = self;
        for (index, chunk) in frame.chunks(MAX_PAYLOAD).enumerate() {
            header.index = index as u16;
            send_datagram(datagram, &header, chunk, &mut send)?;
        }
        if recovery == 0 {
            return Ok(0);
        }

        let shard_len = shard_len(frame.len());
        let encoder = match encoder {
            Some(encoder) => {
                encoder
                    .reset(count, recovery, shard_len)
                    .map_err(fec_error)?;
                encoder
            }
            slot => {
                slot.insert(ReedSolomonEncoder::new(count, recovery, shard_len).map_err(fec_error)?)
            }
        };
        for chunk in frame.chunks(MAX_PAYLOAD) {
            let shard = if chunk.len() == shard_len {
                chunk
            } else {
                last.fill(0);
                last[..chunk.len()].copy_from_slice(chunk);
                &last[..shard_len]
            };
            encoder.add_original_shard(shard).map_err(fec_error)?;
        }
        let encoded = encoder.encode().map_err(fec_error)?;
        for (i, shard) in encoded.recovery_iter().enumerate() {
            header.index = (count + i) as u16;
            send_datagram(datagram, &header, shard, &mut send)?;
        }
        Ok(recovery)
    }
}

/// A frame rebuilt by [`Reassembler`].
#[derive(Debug)]
pub struct Received<'a> {
    pub header: PacketHeader,
    pub data: &'a [u8],
    /// Frames lost between the previously received frame and this one.
    pub lost: u32,
    /// Data datagrams were lost and rebuilt from recovery datagrams.
    pub recovered: bool,
}

impl Received<'_> {
    pub fn is_keyframe(&self) -> bool {
        self.header.depth == 0
    }
}

/// Frames that were lost, as the ids of the first and the last. Those between are as good
/// as lost: they're predicted from the first, directly or not.
pub type Lost = (u32, u32);

/// What two losses damage together.
pub fn merge_lost(a: Option<Lost>, b: Option<Lost>) -> Option<Lost> {
    match (a, b) {
        (Some((first, last)), Some((f, l))) => Some((older(first, f), newer(last, l))),
        (lost, None) | (None, lost) => lost,
    }
}

/// Tells which frames show the whole picture after some were lost: those that aren't
/// predicted from a lost one, or from one that is.
#[derive(Debug, Default)]
pub struct Damage {
    lost: Option<Lost>,
}

impl Damage {
    /// Frames `first..=last` were lost.
    pub fn add(&mut self, first: u32, last: u32) {
        self.lost = merge_lost(self.lost, Some((first, last)));
    }

    /// What was lost and hasn't been repaired.
    pub const fn lost(&self) -> Option<Lost> {
        self.lost
    }

    /// Whether the frame with this header, the next one to decode, shows the whole
    /// picture.
    pub fn repaired_by(&mut self, header: &PacketHeader) -> bool {
        let base = header.frame_id.wrapping_sub(header.depth.into());
        // What was lost before it doesn't matter to it, nor to what's predicted from it.
        if header.depth == 0 || self.lost.is_some_and(|(first, _)| is_newer(first, base)) {
            self.lost = None;
        }
        self.lost.is_none()
    }
}

/// Frames that can be in the making at once.
const MAX_FRAMES: usize = 3;

/// When more frames than this in a row never show up at all, it's not that datagrams get
/// lost now and then, but that none came for a while.
const MAX_MISSED: u32 = 8;

/// Rebuilds frames from their datagrams. A frame is complete once all its data datagrams
/// arrived, or as soon as enough datagrams of any kind did to rebuild it.
///
/// Datagrams may overtake others on the way, also those of older frames. A frame is given up
/// as lost when a newer one is complete (waiting any longer would add latency to every frame
/// after it), or when [`MAX_FRAMES`] newer ones started arriving.
#[derive(Default)]
pub struct Reassembler {
    /// The newest frames, by id. Those that are complete, or given up, are only counted.
    frames: VecDeque<Rebuild>,
    /// Frames that are over, for their buffers.
    spare: Vec<Rebuild>,
    /// Id of the last frame returned.
    last: Option<u32>,
    /// Id of the newest frame that's complete or given up.
    settled: Option<u32>,
    decoder: Option<ReedSolomonDecoder>,
    /// Id of the last frame that's over, and counts for the packet loss.
    counted: Option<u32>,
    /// Datagrams sent and arrived in the frames counted since the last `take_loss`.
    sent: u64,
    arrived: u64,
}

/// A frame in the making.
#[derive(Default)]
struct Rebuild {
    header: PacketHeader,
    /// Its data shards, `MAX_PAYLOAD` bytes apart (the last one zero-padded).
    data: Vec<u8>,
    /// Its recovery shards, `MAX_PAYLOAD` bytes apart.
    recovery: Vec<u8>,
    /// Which datagrams have arrived: data, then recovery.
    arrived: Vec<bool>,
    data_arrived: usize,
    total_arrived: usize,
}

impl Rebuild {
    /// Starts over with another frame: to rebuild it, or only to count its datagrams.
    fn start(&mut self, header: PacketHeader, rebuild: bool) {
        self.header = header;
        let (count, recovery) = (usize::from(header.count), usize::from(header.recovery));
        self.data.clear();
        self.recovery.clear();
        if rebuild {
            self.data.resize(count * MAX_PAYLOAD, 0);
            self.recovery.resize(recovery * MAX_PAYLOAD, 0);
        }
        self.arrived.clear();
        self.arrived.resize(count + recovery, false);
        (self.data_arrived, self.total_arrived) = (0, 0);
    }

    /// Restores the missing data shards from the shards that arrived.
    fn restore(&mut self, decoder: &mut Option<ReedSolomonDecoder>) -> Option<()> {
        let (count, recovery, shard_len) = (
            usize::from(self.header.count),
            usize::from(self.header.recovery),
            shard_len(self.header.frame_len as usize),
        );
        let decoder = match decoder {
            Some(decoder) => {
                decoder.reset(count, recovery, shard_len).ok()?;
                decoder
            }
            slot => slot.insert(ReedSolomonDecoder::new(count, recovery, shard_len).ok()?),
        };
        for (index, _) in (self.arrived.iter().enumerate()).filter(|(_, arrived)| **arrived) {
            if index < count {
                let shard = &self.data[index * MAX_PAYLOAD..][..shard_len];
                decoder.add_original_shard(index, shard).ok()?;
            } else {
                let shard = &self.recovery[(index - count) * MAX_PAYLOAD..][..shard_len];
                decoder.add_recovery_shard(index - count, shard).ok()?;
            }
        }
        let restored = decoder.decode().ok()?;
        for (index, shard) in restored.restored_original_iter() {
            self.data[index * MAX_PAYLOAD..][..shard_len].copy_from_slice(shard);
        }
        Some(())
    }
}

/// Whether frame id `a` comes after `b`, allowing for wraparound.
pub const fn is_newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// The older of two frame ids.
pub const fn older(a: u32, b: u32) -> u32 {
    if is_newer(a, b) { b } else { a }
}

/// The newer of two frame ids.
pub const fn newer(a: u32, b: u32) -> u32 {
    if is_newer(a, b) { a } else { b }
}

impl Reassembler {
    /// Adds a datagram; returns the frame once it is complete. Datagrams that are
    /// malformed, duplicated or belong to a finished or abandoned frame are ignored.
    pub fn push(&mut self, datagram: &[u8]) -> Option<Received<'_>> {
        let header = PacketHeader::read(datagram)?;
        let payload = &datagram[HEADER_LEN..];
        if header.kind != KIND_VIDEO {
            return None;
        }

        // Accept only what `Packetizer` produces.
        let (len, count, recovery, index) = (
            header.frame_len as usize,
            usize::from(header.count),
            usize::from(header.recovery),
            usize::from(header.index),
        );
        if count == 0 || count != len.div_ceil(MAX_PAYLOAD) || index >= count + recovery {
            return None;
        }
        let expected = match index < count {
            true => (len - index * MAX_PAYLOAD).min(MAX_PAYLOAD),
            false => shard_len(len),
        };
        if payload.len() != expected {
            return None;
        }

        let id = header.frame_id;
        let is_over = self.last.is_some_and(|last| !is_newer(id, last));
        let at = match self.frames.iter().position(|f| f.header.frame_id == id) {
            Some(at) => at,
            None => self.start(header, !is_over)?,
        };
        let frame = &mut self.frames[at];
        let shape = |h: &PacketHeader| (h.frame_len, h.count, h.recovery);
        if shape(&frame.header) != shape(&header) || mem::replace(&mut frame.arrived[index], true) {
            return None;
        }
        frame.data_arrived += usize::from(index < count);
        frame.total_arrived += 1;
        if is_over {
            return None;
        }
        let shard = match index < count {
            true => &mut frame.data[index * MAX_PAYLOAD..][..MAX_PAYLOAD],
            false => &mut frame.recovery[(index - count) * MAX_PAYLOAD..][..MAX_PAYLOAD],
        };
        shard[..payload.len()].copy_from_slice(payload);

        let recovered = if frame.data_arrived == count {
            false
        } else if frame.total_arrived == count {
            frame.restore(&mut self.decoder)?;
            true
        } else {
            return None;
        };

        let lost = self.last.map_or(0, |last| id.wrapping_sub(last) - 1);
        self.last = Some(id);
        self.settle(id);
        let frame = &self.frames[at];
        Some(Received {
            header: frame.header,
            data: &frame.data[..len],
            lost,
            recovered,
        })
    }

    /// Makes room for a frame; returns its place, unless it's too late for it.
    fn start(&mut self, header: PacketHeader, rebuild: bool) -> Option<usize> {
        let id = header.frame_id;
        if self.counted.is_some_and(|counted| !is_newer(id, counted)) {
            return None;
        }
        let mut at = (self.frames).partition_point(|f| is_newer(id, f.header.frame_id));
        if self.frames.len() == MAX_FRAMES {
            // The oldest is over, unless that's this one.
            at = at.checked_sub(1)?;
            let oldest = self.frames.pop_front()?;
            self.settle(oldest.header.frame_id);
            self.count(&oldest);
            self.spare.push(oldest);
        }
        let mut frame = self.spare.pop().unwrap_or_default();
        frame.start(header, rebuild);
        self.frames.insert(at, frame);
        Some(at)
    }

    /// A frame is complete, or given up.
    fn settle(&mut self, id: u32) {
        self.settled = Some(self.settled.map_or(id, |settled| newer(settled, id)));
    }

    /// Counts the datagrams of a frame that's over.
    fn count(&mut self, frame: &Rebuild) {
        let id = frame.header.frame_id;
        let missed = self.counted.map_or(0, |last| id.wrapping_sub(last) - 1);
        // Frames that never showed up were probably about this size.
        let frames = 1 + if missed <= MAX_MISSED { missed } else { 0 };
        self.sent += frame.arrived.len() as u64 * u64::from(frames);
        self.arrived += frame.total_arrived as u64;
        self.counted = Some(id);
    }

    /// The newest frame that's complete, or was given up.
    pub const fn newest(&self) -> Option<u32> {
        self.settled
    }

    /// The share of datagrams lost since the last call, if any frames were counted.
    pub fn take_loss(&mut self) -> Option<f32> {
        let (sent, arrived) = (mem::take(&mut self.sent), mem::take(&mut self.arrived));
        (sent > 0).then(|| (1.0 - arrived as f64 / sent as f64).max(0.0) as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Packetizes a frame of `len` bytes whose content depends on `id`.
    fn datagrams(id: u32, len: usize, fec: f32) -> (Vec<u8>, Vec<Vec<u8>>) {
        datagrams_with(id, len, Fec::Fixed(fec))
    }

    fn datagrams_with(id: u32, len: usize, fec: Fec) -> (Vec<u8>, Vec<Vec<u8>>) {
        let frame: Vec<u8> = (0..len).map(|i| (i * 7 + id as usize) as u8).collect();
        let header = PacketHeader {
            frame_id: id,
            sent_us: 42,
            ..Default::default()
        };
        let mut out = Vec::new();
        Packetizer::default()
            .send(&frame, header, fec, |d| {
                out.push(d.to_vec());
                Ok(())
            })
            .unwrap();
        (frame, out)
    }

    /// Feeds datagrams; returns (id, data, lost, recovered) of each completed frame.
    fn feed<'a>(
        r: &mut Reassembler,
        ds: impl IntoIterator<Item = &'a Vec<u8>>,
    ) -> Vec<(u32, Vec<u8>, u32, bool)> {
        ds.into_iter()
            .filter_map(|d| {
                r.push(d)
                    .map(|f| (f.header.frame_id, f.data.to_vec(), f.lost, f.recovered))
            })
            .collect()
    }

    /// Lengths around shard boundaries, and a big keyframe.
    const LENGTHS: [usize; 6] = [
        1,
        MAX_PAYLOAD - 1,
        MAX_PAYLOAD,
        MAX_PAYLOAD + 1,
        10 * MAX_PAYLOAD + 7,
        250_000,
    ];

    #[test]
    fn header_is_24_bytes() {
        assert_eq!(HEADER_LEN, 24);
    }

    #[test]
    fn splits_frames_into_datagrams() {
        for len in LENGTHS {
            let (frame, ds) = datagrams(9, len, 0.0);
            assert_eq!(ds.len(), len.div_ceil(MAX_PAYLOAD));
            let mut rebuilt = Vec::new();
            for (i, d) in ds.iter().enumerate() {
                assert!(d.len() <= MAX_PACKET);
                let h: PacketHeader = bytemuck::pod_read_unaligned(&d[..HEADER_LEN]);
                assert_eq!((h.index as usize, h.count as usize), (i, ds.len()));
                assert_eq!(
                    (h.frame_len as usize, h.frame_id, h.sent_us, h.recovery),
                    (len, 9, 42, 0)
                );
                rebuilt.extend_from_slice(&d[HEADER_LEN..]);
            }
            assert_eq!(rebuilt, frame);
        }
    }

    #[test]
    fn a_frame_predicted_from_before_the_loss_is_whole() {
        let mut damage = Damage::default();
        let mut whole = |lost: &[u32], frame_id: u32, depth| {
            lost.iter().for_each(|id| damage.add(*id, *id));
            damage.repaired_by(&PacketHeader {
                frame_id,
                depth,
                ..Default::default()
            })
        };
        assert!(whole(&[], 5, 0));
        assert!(whole(&[], 6, 1));
        assert!(!whole(&[7], 8, 1));
        assert!(!whole(&[], 9, 1));
        assert!(!whole(&[], 10, 3), "predicted from 7");
        // Another loss meanwhile.
        assert!(!whole(&[11], 12, 2));
        assert!(whole(&[], 13, 7), "predicted from 6");
        assert!(whole(&[], 14, 1));
        // The repair of a loss repairs later ones, but not the other way around.
        assert!(!whole(&[16, 15], 17, 2));
        assert!(!whole(&[18], 19, 4));
        assert!(whole(&[], 20, 6));
        // A keyframe repairs everything; ids wrap around.
        assert!(!whole(&[u32::MAX], 0, 1));
        assert!(whole(&[], 1, 0));
        assert!(!whole(&[u32::MAX], 0, 1));
        assert!(whole(&[], 1, 3));
    }

    #[test]
    fn recovery_is_no_bigger_than_the_frame() {
        for len in LENGTHS {
            let (_, ds) = datagrams(0, len, 0.25);
            let recovery = ds.last().unwrap().len() - HEADER_LEN;
            assert!(recovery <= len + 1 && recovery <= MAX_PAYLOAD, "{len}");
        }
    }

    #[test]
    fn recovery_counts() {
        assert_eq!(recovery_count(0, 0.2), 0);
        assert_eq!(recovery_count(10, 0.0), 0);
        assert_eq!(recovery_count(1, 0.2), 1);
        assert_eq!(recovery_count(10, 0.2), 2);
        assert_eq!(recovery_count(11, 0.2), 3);
        assert_eq!(recovery_count(65_535, 0.2), 0);
    }

    #[test]
    fn rebuilds_frames_from_any_complete_set() {
        for len in LENGTHS {
            let (frame, ds) = datagrams(0, len, 0.25);
            let count = len.div_ceil(MAX_PAYLOAD);
            let recovery = ds.len() - count;
            assert_eq!(recovery, recovery_count(count, 0.25));

            // All datagrams: complete as soon as the data is in, no rebuilding.
            let mut r = Reassembler::default();
            assert_eq!(feed(&mut r, &ds), [(0, frame.clone(), 0, false)]);

            // Lose `recovery` datagrams at the start, the end, or spread out.
            let spread: Vec<usize> = (0..recovery).map(|i| i * ds.len() / recovery).collect();
            for lost in [(0..recovery).collect(), (count..ds.len()).collect(), spread] {
                let kept = ds.iter().enumerate().filter(|(i, _)| !lost.contains(i));
                let mut r = Reassembler::default();
                let got = feed(&mut r, kept.map(|(_, d)| d));
                let rebuilt = lost.iter().any(|&i| i < count);
                assert_eq!(
                    got,
                    [(0, frame.clone(), 0, rebuilt)],
                    "len {len}, lost {lost:?}"
                );
            }

            // One more loss than there is recovery for: the frame is gone.
            let kept = ds.iter().skip(recovery + 1);
            assert!(feed(&mut Reassembler::default(), kept).is_empty());
        }
    }

    #[test]
    fn adaptive_recovery_follows_loss() {
        // A network that hasn't shown it's clean still gets one recovery datagram per frame.
        assert_eq!(adaptive_recovery(35, 0.0, 0), 1);
        assert_eq!(adaptive_recovery(1, 0.0, 0), 1);
        // More loss, more recovery; never more than half the frame. A clean run before
        // the loss doesn't matter.
        let counts: Vec<usize> = [0.003, 0.02, 0.05, 0.3]
            .iter()
            .map(|&loss| adaptive_recovery(35, loss, u64::MAX))
            .collect();
        assert!(counts.windows(2).all(|w| w[0] < w[1]), "{counts:?}");
        assert_eq!(adaptive_recovery(35, 1.0, 0), 17);
        // Each choice is the smallest that keeps frame loss under the target.
        for (&loss, &k) in [0.003, 0.02, 0.05].iter().zip(&counts) {
            assert!(more_lost_than(35 + k, k, loss) <= FRAME_LOSS_TARGET);
            assert!(k == 1 || more_lost_than(35 + k - 1, k - 1, loss) > FRAME_LOSS_TARGET);
        }
    }

    #[test]
    fn a_clean_network_goes_without_recovery() {
        // Once enough datagrams in a row arrived for the frame's size: 10 datagrams take
        // some 30 000, 38 some 114 000.
        assert_eq!(adaptive_recovery(10, 0.0, 29_000), 1);
        assert_eq!(adaptive_recovery(10, 0.0, 31_000), 0);
        assert_eq!(adaptive_recovery(38, 0.0, 31_000), 1);
        assert_eq!(adaptive_recovery(38, 0.0, 110_000), 1);
        assert_eq!(adaptive_recovery(38, 0.0, 120_000), 0);
        assert_eq!(adaptive_recovery(1, 0.0, 3_100), 0);
        // Not while the loss reported before is still coming down.
        assert_eq!(adaptive_recovery(10, 0.001, u64::MAX), 1);
        assert_eq!(adaptive_recovery(10, 0.000_05, u64::MAX), 0);
        // The frame is lost no more often than the target, if the loss is at the bound.
        for count in [1, 10, 38, 200] {
            let clean = (1..u64::MAX)
                .find(|&clean| adaptive_recovery(count, 0.0, clean * 1000) == 0)
                .unwrap()
                * 1000;
            assert!(more_lost_than(count, 0, 3.0 / clean as f64) <= FRAME_LOSS_TARGET);
            assert_eq!(adaptive_recovery(count, 0.0, clean - 1000), 1, "{count}");
        }
        // Nothing to protect.
        assert_eq!(adaptive_recovery(0, 0.3, 0), 0);
    }

    #[test]
    fn clean_runs_count_what_reports_say_arrived() {
        let mut estimate = LossEstimate::default();
        let report = |loss: Option<f32>, lost: Option<Lost>| Report {
            loss,
            lost,
            ..Default::default()
        };
        // Datagrams count once a loss report tells of them.
        estimate.sent(1000);
        estimate.report(&report(None, None));
        assert_eq!(estimate.clean, 0);
        estimate.report(&report(Some(0.0), None));
        assert_eq!(estimate.clean, 1000);
        estimate.sent(500);
        estimate.report(&report(Some(0.0), None));
        assert_eq!(estimate.clean, 1500);
        // Loss starts the run over, and counts at once.
        estimate.sent(500);
        estimate.report(&report(Some(0.002), None));
        assert_eq!((estimate.clean, estimate.loss), (0, 0.002));
        estimate.sent(700);
        estimate.report(&report(Some(0.0), None));
        assert_eq!(estimate.clean, 700);
        assert!(estimate.loss < 0.002);
        // So does a frame lost for good, which every report tells, and what was sent
        // before it doesn't count.
        estimate.sent(300);
        estimate.report(&report(None, Some((5, 5))));
        assert_eq!(estimate.clean, 0);
        estimate.sent(200);
        estimate.report(&report(Some(0.0), Some((5, 5))));
        assert_eq!(estimate.clean, 0);
        estimate.sent(400);
        estimate.report(&report(Some(0.0), None));
        assert_eq!(estimate.clean, 400);
        // Error correction follows.
        let recovery = |estimate| Fec::Adaptive(estimate).recovery(10);
        assert_eq!(recovery(estimate), 1);
        estimate.sent(40_000);
        estimate.loss = 0.0;
        estimate.report(&report(Some(0.0), None));
        assert_eq!(recovery(estimate), 0);
        estimate.report(&report(Some(0.0), Some((9, 9))));
        assert_eq!(recovery(estimate), 1);
    }

    #[test]
    fn measures_packet_loss() {
        let mut r = Reassembler::default();
        assert_eq!((r.take_loss(), r.newest()), (None, None));
        // Frame 0 arrives whole, frame 1 loses 1 of 3 datagrams, frame 2 is lost.
        let ds: Vec<_> = (0..20).map(|id| datagrams(id, 3000, 0.0).1).collect();
        let mut loss = |lost: &[(u32, usize)], ids: std::ops::Range<u32>| {
            for id in ids {
                let kept = (0..3).filter(|i| !lost.contains(&(id, *i)));
                feed(&mut r, kept.map(|i| &ds[id as usize][i]));
            }
            r.take_loss()
        };
        assert_eq!(loss(&[], 0..0), None);
        // Frames count once they're over: 0 and 1 are when 3 and 4 start.
        assert_eq!(loss(&[(1, 0)], 0..3), None);
        let some = loss(&[], 3..5).unwrap();
        assert!((some - 1.0 / 6.0).abs() < 1e-6, "{some}");
        assert_eq!(loss(&[], 5..8), Some(0.0));
        // Frame 8 never shows up.
        let all_of_8 = [(8, 0), (8, 1), (8, 2)];
        let some = loss(&all_of_8, 8..13).unwrap();
        assert!((some - 3.0 / 15.0).abs() < 1e-6, "{some}");
    }

    #[test]
    fn outages_are_no_packet_loss() {
        let mut r = Reassembler::default();
        let mut frame = |id| drop(feed(&mut r, &datagrams(id, 3000, 0.0).1));
        (0..5).for_each(&mut frame);
        (4 + MAX_MISSED + 2..4 + MAX_MISSED + 10).for_each(&mut frame);
        assert_eq!(r.take_loss(), Some(0.0));
    }

    #[test]
    fn late_datagrams_are_not_lost() {
        let mut r = Reassembler::default();
        let ds: Vec<_> = (0..12).map(|id| datagrams(id, 3000, 0.0).1).collect();
        // The last one of each comes after the next frame, which is complete by then.
        for pair in ds.chunks(2) {
            feed(
                &mut r,
                pair[0][..2].iter().chain(&pair[1]).chain(&pair[0][2..]),
            );
        }
        assert_eq!(r.take_loss(), Some(0.0));
    }

    #[test]
    fn damage_spans_every_loss_since_the_repair() {
        let mut damage = Damage::default();
        assert_eq!(damage.lost(), None);
        damage.add(7, 8);
        damage.add(5, 5);
        damage.add(u32::MAX, 0);
        assert_eq!(damage.lost(), Some((u32::MAX, 8)));
        let mut frame = |frame_id, depth| {
            damage.repaired_by(&PacketHeader {
                frame_id,
                depth,
                ..Default::default()
            });
            damage.lost()
        };
        assert_eq!(frame(9, 1), Some((u32::MAX, 8)));
        assert_eq!(frame(10, 12), None, "predicted from before the first");
    }

    #[test]
    fn losses_merge() {
        assert_eq!(merge_lost(None, None), None);
        assert_eq!(merge_lost(Some((3, 4)), None), Some((3, 4)));
        assert_eq!(merge_lost(None, Some((3, 4))), Some((3, 4)));
        assert_eq!(merge_lost(Some((6, 9)), Some((3, 4))), Some((3, 9)));
        let wrapped = merge_lost(Some((u32::MAX, 1)), Some((0, 0)));
        assert_eq!(wrapped, Some((u32::MAX, 1)));
    }

    #[test]
    fn reports_round_trip() {
        let full = Report {
            leaving: true,
            keyframe: true,
            newest: Some(u32::MAX),
            lost: Some((7, 0)),
            loss: Some(0.0234),
            congestion: Some(Congestion {
                queue_us: 12_345,
                received_kbps: 54_321,
            }),
            wishes: Wishes {
                audio: false,
                quality: Quality {
                    lines: 1440,
                    fps: 144,
                    kbps: 800_000,
                    full_color: true,
                },
            },
            cursor: 77,
            order: Some(Order {
                number: u32::MAX,
                what: Command::Kick(0xfeed_beef),
            }),
            stamp: 0x8000_0001,
        };
        let back = Report::read(&full.to_bytes()).unwrap();
        assert!((back.loss.unwrap() - 0.0234).abs() < 1e-6);
        let loss = full.loss;
        assert_eq!(Report { loss, ..back }, full);
        // Nothing to say, and each thing by itself: a zero isn't nothing.
        let each: [fn(&mut Report); 16] = [
            |_| {},
            |r| r.leaving = true,
            |r| r.keyframe = true,
            |r| r.newest = Some(0),
            |r| r.lost = Some((0, 0)),
            |r| r.loss = Some(0.0),
            |r| r.congestion = Some(Congestion::default()),
            |r| r.wishes.audio = false,
            |r| r.wishes.quality.lines = u16::MAX,
            |r| r.wishes.quality.fps = 1,
            |r| r.wishes.quality.kbps = u32::MAX,
            |r| r.wishes.quality.full_color = true,
            |r| r.cursor = u32::MAX,
            |r| {
                r.order = Some(Order {
                    number: 1,
                    what: Command::Lend(0),
                })
            },
            |r| {
                r.order = Some(Order {
                    number: 2,
                    what: Command::TakeBack,
                })
            },
            |r| {
                r.order = Some(Order {
                    number: 3,
                    what: Command::Kick(u32::MAX),
                })
            },
        ];
        for say in each {
            let mut report = Report::default();
            say(&mut report);
            assert_eq!(Report::read(&report.to_bytes()), Some(report));
        }
        // Loss too little to tell is still some.
        let little = Report {
            loss: Some(1e-6),
            ..Default::default()
        };
        assert_eq!(Report::read(&little.to_bytes()).unwrap().loss, Some(1e-4));
        // Read from anywhere in a buffer; nothing of another size is taken for one.
        let mut buf = [0; REPORT_LEN + 1];
        buf[1..].copy_from_slice(&full.to_bytes());
        assert!(Report::read(&buf[1..]).is_some_and(|r| r.leaving));
        assert_eq!(Report::read(&buf), None);
        assert_eq!(Report::read(&[]), None);
        // Nonsense still makes some sense.
        let nonsense = Report::read(&[0xff; REPORT_LEN]).unwrap();
        assert_eq!(nonsense.loss, Some(1.0));
    }

    #[test]
    fn loss_estimates_rise_at_once_and_fall_slowly() {
        assert_eq!(smooth_loss(0.01, 0.05), 0.05);
        assert!((smooth_loss(0.05, 0.0) - 0.04).abs() < 1e-6);
    }

    #[test]
    fn notices_round_trip() {
        let mut buf = [0; MAX_PACKET];
        let echo = Echo {
            stamp: u32::MAX,
            held_us: 1234,
            sharer_us: 5678,
        };
        for control in [false, true] {
            for admin in [false, true] {
                for echo in [None, Some(echo)] {
                    let heartbeat = Notice::Heartbeat {
                        control,
                        admin,
                        echo,
                    };
                    let packet = notice_packet(&mut buf, 42, heartbeat).to_vec();
                    assert_eq!(parse_notice(&packet), Some(heartbeat));
                }
            }
        }
        let heartbeat = Notice::Heartbeat {
            control: false,
            admin: false,
            echo: None,
        };
        let packet = notice_packet(&mut buf, 42, heartbeat).to_vec();
        assert_eq!(PacketHeader::read(&packet).unwrap().sent_us, 42);
        let bye = Notice::Bye("the window closed");
        let packet = notice_packet(&mut buf, 0, bye).to_vec();
        assert_eq!(parse_notice(&packet), Some(bye));
        // A reason that's too long is cut, between characters, and an empty one isn't
        // taken for a heartbeat.
        let long = format!("a{}", "ü".repeat(1000));
        let packet = notice_packet(&mut buf, 0, Notice::Bye(&long)).to_vec();
        let cut = &long[..MAX_REASON - 1];
        assert_eq!(parse_notice(&packet), Some(Notice::Bye(cut)));
        let packet = notice_packet(&mut buf, 0, Notice::Bye("")).to_vec();
        assert!(matches!(parse_notice(&packet), Some(Notice::Bye(_))));
        // Nothing else is one, and the other way around.
        let (_, video) = datagrams(0, 100, 0.0);
        assert_eq!(parse_notice(&video[0]), None);
        assert_eq!(parse_notice(&[]), None);
        assert!(Reassembler::default().push(&packet).is_none());
        assert_eq!(parse_audio(&packet), None);
    }

    #[test]
    fn rumble_goes_by_controller() {
        let mut buf = [0; MAX_PACKET];
        let mut motors = Motors::default();
        motors[0] = [65535, 0];
        motors[3] = [1, 40000];
        let packet = rumble_packet(&mut buf, &motors).to_vec();
        assert_eq!(parse_rumble(&packet), Some(motors));
        assert_eq!(parse_rumble(&packet[..packet.len() - 1]), None);
        let notice = notice_packet(&mut buf, 0, Notice::Bye("no")).to_vec();
        assert_eq!(parse_rumble(&notice), None);
    }

    #[test]
    fn audio_packets_round_trip() {
        let mut buf = [0; MAX_PACKET];
        let datagram = audio_packet(&mut buf, 7, 42, &[1, 2, 3], &[4, 5]).to_vec();
        let expected = AudioPacket {
            seq: 42,
            packet: &[1, 2, 3],
            previous: Some(&[4, 5]),
        };
        assert_eq!(parse_audio(&datagram), Some(expected));
        assert_eq!(PacketHeader::read(&datagram).unwrap().sent_us, 7);
        // Video reassembly leaves audio alone, and the other way around.
        assert!(Reassembler::default().push(&datagram).is_none());
        let (_, video) = datagrams(0, 100, 0.0);
        assert_eq!(parse_audio(&video[0]), None);
        // No copy, and oversized packets cut to fit.
        let big = vec![9; 2000];
        let datagram = audio_packet(&mut buf, 0, 0, &big, &[]).to_vec();
        let parsed = parse_audio(&datagram).unwrap();
        assert_eq!(
            (parsed.packet.len(), parsed.previous),
            (MAX_AUDIO_PACKET, None)
        );
    }

    #[test]
    fn adaptive_frames_survive_their_planned_loss() {
        let estimate = LossEstimate {
            loss: 0.05,
            ..Default::default()
        };
        let (frame, ds) = datagrams_with(0, 40_000, Fec::Adaptive(estimate));
        let count = 40_000usize.div_ceil(MAX_PAYLOAD);
        let recovery = ds.len() - count;
        assert_eq!(recovery, adaptive_recovery(count, 0.05, 0));
        let kept = ds.iter().skip(recovery);
        assert_eq!(
            feed(&mut Reassembler::default(), kept),
            [(0, frame, 0, true)]
        );
    }

    #[test]
    fn reassembles_in_order_and_reordered() {
        let mut r = Reassembler::default();
        let (f0, d0) = datagrams(0, 3000, 0.2);
        let (f1, mut d1) = datagrams(1, 5000, 0.2);
        d1.reverse(); // recovery datagrams first: rebuilt before the data is all in
        assert_eq!(feed(&mut r, &d0), [(0, f0, 0, false)]);
        assert_eq!(feed(&mut r, &d1), [(1, f1, 0, true)]);
    }

    #[test]
    fn duplicates_do_not_complete_a_frame() {
        let mut r = Reassembler::default();
        let (f, d) = datagrams(0, 3000, 0.0);
        assert!(feed(&mut r, [&d[0], &d[0], &d[1], &d[1]]).is_empty());
        assert_eq!(feed(&mut r, [&d[2], &d[2]]), [(0, f, 0, false)]);
    }

    #[test]
    fn counts_lost_frames() {
        let mut r = Reassembler::default();
        let (f0, d0) = datagrams(0, 3000, 0.0);
        let (_, d1) = datagrams(1, 3000, 0.0);
        let (_, d2) = datagrams(2, 3000, 0.0);
        let (f3, d3) = datagrams(3, 3000, 0.0);
        assert_eq!(feed(&mut r, &d0), [(0, f0, 0, false)]);
        // Frame 1 is incomplete when frame 3 arrives, frame 2 never arrives at all.
        assert!(feed(&mut r, &d1[..2]).is_empty());
        assert_eq!(r.newest(), Some(0));
        assert_eq!(feed(&mut r, &d3), [(3, f3, 2, false)]);
        assert_eq!(r.newest(), Some(3));
        // Stragglers of abandoned or finished frames are ignored.
        assert!(feed(&mut r, d1.iter().chain(&d2).chain(&d3)).is_empty());
        assert_eq!(r.newest(), Some(3));
    }

    #[test]
    fn newer_frames_may_overtake_the_last_of_older_ones() {
        for len in [10, 3000, 100_000] {
            let mut r = Reassembler::default();
            let (f0, d0) = datagrams(0, len, 0.0);
            let (f1, d1) = datagrams(1, len, 0.0);
            let (f2, d2) = datagrams(2, len, 0.0);
            let last = d0.len() - 1;
            assert!(feed(&mut r, &d0[..last]).is_empty());
            assert!(feed(&mut r, d1[..last].iter().chain(&d2[..last])).is_empty());
            assert_eq!(r.newest(), None, "nothing's decided yet");
            assert_eq!(feed(&mut r, &d0[last..]), [(0, f0, 0, false)]);
            assert_eq!(feed(&mut r, &d1[last..]), [(1, f1, 0, false)]);
            assert_eq!(feed(&mut r, &d2[last..]), [(2, f2, 0, false)]);
        }
    }

    #[test]
    fn a_complete_frame_waits_for_no_older_one() {
        let mut r = Reassembler::default();
        let (_, d0) = datagrams(0, 3000, 0.0);
        let (f1, d1) = datagrams(1, 3000, 0.0);
        let (f2, d2) = datagrams(2, 3000, 0.0);
        assert!(feed(&mut r, &d0[..2]).is_empty());
        assert_eq!(feed(&mut r, &d1), [(1, f1, 0, false)]);
        assert!(feed(&mut r, &d0[2..]).is_empty(), "too late");
        assert_eq!(feed(&mut r, &d2), [(2, f2, 0, false)]);
    }

    #[test]
    fn a_frame_is_given_up_when_several_newer_ones_come() {
        let mut r = Reassembler::default();
        let ds: Vec<_> = (0..6).map(|id| datagrams(id, 3000, 0.0)).collect();
        // None of them is complete.
        for (id, (_, d)) in ds[..5].iter().enumerate() {
            assert!(feed(&mut r, &d[..2]).is_empty());
            let given_up = id.checked_sub(MAX_FRAMES);
            assert_eq!(r.newest(), given_up.map(|id| id as u32));
        }
        assert!(feed(&mut r, &ds[1].1[2..]).is_empty(), "too late");
        let (id, frame) = (2, ds[2].0.clone());
        assert_eq!(feed(&mut r, &ds[2].1[2..]), [(id, frame, 0, false)]);
        // One that's late altogether still has a place among them.
        let mut r = Reassembler::default();
        assert!(feed(&mut r, ds[0].1[..2].iter().chain(&ds[2].1[..2])).is_empty());
        assert_eq!(feed(&mut r, &ds[1].1), [(1, ds[1].0.clone(), 0, false)]);
        assert_eq!(
            feed(&mut r, &ds[2].1[2..]),
            [(2, ds[2].0.clone(), 0, false)]
        );
    }

    #[test]
    fn frames_survive_any_order_within_reach() {
        // Datagrams are up to a frame and a half out of place, and some are lost.
        let mut seed = 1u32;
        let mut random = move |below: usize| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as usize % below
        };
        let (mut r, mut frames) = (Reassembler::default(), Vec::new());
        let mut sent = Vec::new();
        for id in 0..200u32 {
            let (frame, ds) = datagrams(id, 12_000, 0.3);
            let per_frame = ds.len();
            frames.push(frame);
            for (i, d) in ds.into_iter().enumerate() {
                let place = id as usize * per_frame + i + random(per_frame * 3 / 2);
                if random(100) >= 5 {
                    sent.push((place, d));
                }
            }
        }
        sent.sort_by_key(|(place, _)| *place);
        let got = feed(&mut r, sent.iter().map(|(_, d)| d));
        assert!(got.len() > 190, "{}", got.len());
        for (id, data, ..) in &got {
            assert_eq!(data, &frames[*id as usize]);
        }
        assert!(got.windows(2).all(|w| w[0].0 < w[1].0), "in order");
        let loss = r.take_loss().unwrap();
        assert!((loss - 0.05).abs() < 0.02, "{loss}");
    }

    #[test]
    fn frame_ids_wrap_around() {
        let mut r = Reassembler::default();
        let (_, a) = datagrams(u32::MAX, 10, 0.2);
        let (f, b) = datagrams(0, 10, 0.2);
        feed(&mut r, &a);
        assert_eq!(feed(&mut r, &b), [(0, f, 0, false)]);
    }

    #[test]
    fn rejects_malformed_datagrams() {
        let mut r = Reassembler::default();
        let (_, d) = datagrams(0, 3000, 0.2);
        let mut bad_count = d[0].clone();
        bad_count[18] = 9; // `count` no longer matches `frame_len`
        let truncated = d[0][..HEADER_LEN + 5].to_vec();
        let short_recovery = d[d.len() - 1][..d[d.len() - 1].len() - 1].to_vec();
        let junk = [
            &d[0][..10].to_vec(),
            &bad_count,
            &truncated,
            &short_recovery,
        ];
        assert!(feed(&mut r, junk).is_empty());
    }
}
