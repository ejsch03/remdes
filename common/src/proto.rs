//! Wire format between sharer and viewer.
//!
//! Everything goes over UDP, through one port of the sharer's. A session starts with a
//! handshake (see [`crate::handshake`]), and every datagram after that is sealed (see
//! [`crate::crypt`]). Multi-byte fields are little-endian (native on every supported
//! target).
//!
//! The sharer sends packets, of at most [`MAX_PACKET`] bytes: a [`PacketHeader`], then up
//! to [`MAX_PAYLOAD`] bytes of what its `kind` says.
//! - Video: each encoded frame, and a byte that marks its end, is split into `count` data
//!   packets of [`MAX_PAYLOAD`] bytes (the last may be shorter), followed by `recovery`
//!   recovery packets (Reed-Solomon forward error correction): any `count` of the frame's
//!   packets rebuild it, so up to `recovery` of them can be lost without losing the frame.
//!   Data packets may go out while the rest of the frame is still being encoded (see
//!   [`Packetizer::more`]): those can't tell `count` and `recovery` yet, but the last data
//!   packet and the recovery packets always do.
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
    /// Frames lost and not repaired yet, or that look lost (see [`Reassembler::doubtful`]).
    /// The sharer stops predicting from them (reference frame invalidation), or sends a
    /// keyframe if it can't.
    pub lost: Option<Lost>,
    /// All of `lost` only looks lost: it may still come whole (datagrams that overtook
    /// others look like that), so it doesn't tell that datagrams were lost.
    pub looks_lost: bool,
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
    const LOOKS_LOST: u16 = 1 << 8;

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
            (self.looks_lost, Self::LOOKS_LOST),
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
            looks_lost: has(Self::LOOKS_LOST),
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
pub fn notice_packet<'a>(buf: &'a mut [u8; MAX_PACKET], sent_us: u32, notice: Notice) -> &'a [u8] {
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
        // is never told again. (One that only looks lost may be whole yet.)
        if report.lost.is_some() && !report.looks_lost {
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

/// Follows a frame's last byte on the wire. What the last data datagram is padded with
/// for error correction is zeros, which the frame may end with too: when that datagram is
/// rebuilt, the end mark tells where the frame ended.
const FRAME_END: u8 = 0x80;

/// Data datagrams of a frame of `len` bytes: all but the last are full, and the last has
/// the end mark.
pub const fn data_count(len: usize) -> usize {
    len / MAX_PAYLOAD + 1
}

/// Size of the shards error correction works on, for a frame of `count` data datagrams,
/// the last of them `last_len` bytes long: a datagram's worth, or just that one (shards
/// have even sizes) when there's only one. Small frames are the most common, and their
/// recovery should be no bigger than them.
const fn shard_len(count: usize, last_len: usize) -> usize {
    match count {
        1 => last_len.next_multiple_of(2),
        _ => MAX_PAYLOAD,
    }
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
/// header, `frame_id` is `seq` and `recovery` the copy's length.
pub fn audio_packet<'a>(
    buf: &'a mut [u8; MAX_PACKET],
    sent_us: u32,
    seq: u32,
    packet: &[u8],
    previous: &[u8],
) -> &'a [u8] {
    let (packet, previous) = (fit_audio(packet), fit_audio(previous));
    let header = PacketHeader {
        sent_us,
        frame_id: seq,
        kind: KIND_AUDIO,
        recovery: previous.len() as u16,
        ..Default::default()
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
    let payload = &packet[HEADER_LEN..];
    let previous = usize::from(header.recovery);
    let len = payload.len().checked_sub(previous)?;
    if header.kind != KIND_AUDIO {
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
    /// When the sharer sent it (a frame: started sending it), on its clock, in
    /// microseconds, wrapping around every 71 minutes. The viewer tells queueing delay
    /// from it (see [`crate::congestion`]).
    pub sent_us: u32,
    /// Wrapping frame counter; a gap means a frame was lost.
    pub frame_id: u32,
    /// Position of this datagram within the frame: data datagrams are
    /// `0..count`, recovery datagrams `count..count + recovery`.
    pub index: u16,
    /// What the payload carries (`KIND_*`).
    pub kind: u8,
    /// How many frames before this one the newest it's predicted from is. 0 if it's
    /// predicted from none: it's a keyframe, and a decoder can start here.
    pub depth: u8,
    /// Number of data datagrams the frame was split into; 0 in those sent before the rest
    /// of the frame was encoded, which couldn't tell.
    pub count: u16,
    /// Number of recovery datagrams sent after the data; 0 where `count` is.
    pub recovery: u16,
}

impl PacketHeader {
    /// The header at the start of `datagram`, if it's long enough to have one.
    pub fn read(datagram: &[u8]) -> Option<Self> {
        Some(bytemuck::pod_read_unaligned(datagram.get(..HEADER_LEN)?))
    }

    /// Whether it's a video frame's recovery datagram.
    pub const fn is_recovery(&self) -> bool {
        self.count > 0 && self.index >= self.count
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
///
/// A frame goes all at once ([`Packetizer::send`]), or as it's encoded: started with
/// [`Packetizer::start`], what's there of it sent with [`Packetizer::more`] (again as more
/// comes), and the rest with [`Packetizer::finish`] once it's all there.
pub struct Packetizer {
    datagram: Box<[u8; MAX_PACKET]>,
    /// The frame's last data datagram: the rest of the frame and its end mark, zero-padded
    /// to a shard's size for the encoder.
    last: Box<[u8; MAX_PAYLOAD]>,
    encoder: Option<ReedSolomonEncoder>,
    /// The frame being sent: its per-frame fields...
    header: PacketHeader,
    /// ...and how many of its data datagrams went.
    sent: usize,
}

/// The most data datagrams a frame has: indices are 16-bit, those of its recovery
/// datagrams too, after the data's.
const MAX_DATA: usize = u16::MAX as usize;

impl Default for Packetizer {
    fn default() -> Self {
        Self {
            datagram: Box::new([0; MAX_PACKET]),
            last: Box::new([0; MAX_PAYLOAD]),
            encoder: None,
            header: PacketHeader::default(),
            sent: 0,
        }
    }
}

impl Packetizer {
    /// Passes `frame` to `send` as datagrams: the data first, so nothing waits for
    /// the error correction, then `fec`'s recovery datagrams.
    ///
    /// `header` supplies the per-frame fields; `index`, `count` and `recovery` are filled
    /// in here. Returns the number of recovery datagrams.
    pub fn send(
        &mut self,
        frame: &[u8],
        header: PacketHeader,
        fec: Fec,
        send: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<usize> {
        self.start(header);
        self.finish(frame, fec, send)
    }

    /// Starts on a frame, with `header`'s per-frame fields (see [`Packetizer::send`]).
    pub fn start(&mut self, header: PacketHeader) {
        self.header = PacketHeader {
            index: 0,
            count: 0,
            recovery: 0,
            ..header
        };
        self.sent = 0;
    }

    /// Passes the data datagrams that `frame`, the start of the frame, fills, and that
    /// didn't go yet, to `send`. They can't tell how many there will be. What fills none
    /// waits for more, or for [`Packetizer::finish`]: the last always goes then, with the
    /// end mark.
    pub fn more(
        &mut self,
        frame: &[u8],
        mut send: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let full = (frame.len() / MAX_PAYLOAD).min(MAX_DATA - 1);
        while self.sent < full {
            let index = self.sent;
            self.sent += 1;
            let header = PacketHeader {
                index: index as u16,
                ..self.header
            };
            let chunk = &frame[index * MAX_PAYLOAD..][..MAX_PAYLOAD];
            send_datagram(&mut self.datagram, &header, chunk, &mut send)?;
        }
        Ok(())
    }

    /// `frame` is all of the frame (what [`Packetizer::more`] had, and the rest): passes
    /// its data datagrams that didn't go yet to `send`, then `fec`'s recovery datagrams.
    /// Returns the number of recovery datagrams.
    pub fn finish(
        &mut self,
        frame: &[u8],
        fec: Fec,
        mut send: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<usize> {
        let count = data_count(frame.len());
        if count > MAX_DATA {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let recovery = fec.recovery(count);
        let mut header = PacketHeader {
            count: count as u16,
            recovery: recovery as u16,
            ..self.header
        };
        let Self {
            datagram,
            last,
            encoder,
            sent,
            ..
        } = self;
        let (whole, rest) = frame.split_at((count - 1) * MAX_PAYLOAD);
        let last_len = rest.len() + 1;
        last[..rest.len()].copy_from_slice(rest);
        last[rest.len()] = FRAME_END;
        for index in *sent..count - 1 {
            header.index = index as u16;
            let chunk = &whole[index * MAX_PAYLOAD..][..MAX_PAYLOAD];
            send_datagram(datagram, &header, chunk, &mut send)?;
        }
        *sent = count;
        header.index = (count - 1) as u16;
        send_datagram(datagram, &header, &last[..last_len], &mut send)?;
        if recovery == 0 {
            return Ok(0);
        }

        let shard_len = shard_len(count, last_len);
        last[last_len..shard_len].fill(0);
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
        for shard in whole.as_chunks::<MAX_PAYLOAD>().0 {
            encoder.add_original_shard(shard).map_err(fec_error)?;
        }
        encoder
            .add_original_shard(&last[..shard_len])
            .map_err(fec_error)?;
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
    /// The frame's header, with `count` and `recovery`.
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
    /// Its header, from the first of its datagrams that came; `count` and `recovery` once
    /// one told them.
    header: PacketHeader,
    /// Whether to keep what comes, or only count it.
    rebuild: bool,
    /// Its data shards, `MAX_PAYLOAD` bytes apart (the last one zero-padded)...
    data: Vec<u8>,
    /// ...and its recovery shards.
    recovery: Vec<u8>,
    /// Which data datagrams have arrived (as far as any did, while `count` isn't known),
    /// and which recovery datagrams.
    data_arrived: Vec<bool>,
    recovery_arrived: Vec<bool>,
    data_count: usize,
    recovery_count: usize,
    /// How long the last data datagram is, once it came...
    last_len: Option<usize>,
    /// ...and the recovery datagrams, once one did.
    shard_len: Option<usize>,
}

impl Rebuild {
    /// Starts over with another frame: to rebuild it, or only to count its datagrams.
    fn start(&mut self, header: PacketHeader, rebuild: bool) {
        self.header = PacketHeader {
            index: 0,
            count: 0,
            recovery: 0,
            ..header
        };
        self.rebuild = rebuild;
        self.data.clear();
        self.recovery.clear();
        self.data_arrived.clear();
        self.recovery_arrived.clear();
        (self.data_count, self.recovery_count) = (0, 0);
        (self.last_len, self.shard_len) = (None, None);
    }

    /// Its data datagrams, once one of its datagrams told.
    fn count(&self) -> Option<usize> {
        (self.header.count > 0).then_some(usize::from(self.header.count))
    }

    /// The datagrams it was sent as, as far as can be told.
    fn sent(&self) -> usize {
        self.count().map_or(self.data_arrived.len(), |count| {
            count + usize::from(self.header.recovery)
        })
    }

    /// Takes a datagram of it, which [`fits`] already. `None` if it doesn't fit those that
    /// came before, or is one of them again.
    fn take(&mut self, header: &PacketHeader, payload: &[u8]) -> Option<()> {
        let index = usize::from(header.index);
        let told = (header.count > 0).then_some((header.count, header.recovery));
        let known = (self.header.count > 0).then_some((self.header.count, self.header.recovery));
        // Its datagrams all say the same of it, as far as they know: those that couldn't
        // tell `count` were ahead of the last data datagram.
        let fits_the_rest = header.depth == self.header.depth
            && match (told, known) {
                (Some(told), Some(known)) => told == known,
                (Some((count, _)), None) => self.data_arrived.len() < usize::from(count),
                (None, Some((count, _))) => index + 1 < usize::from(count),
                (None, None) => true,
            };
        let count = told.or(known).map(|(count, _)| usize::from(count));
        let recovery_index = count
            .filter(|count| index >= *count)
            .map(|count| index - count);
        let again = match recovery_index {
            Some(i) => self.recovery_arrived.get(i) == Some(&true),
            None => self.data_arrived.get(index) == Some(&true),
        };
        let same_shards =
            recovery_index.is_none() || self.shard_len.is_none_or(|len| len == payload.len());
        if !fits_the_rest || again || !same_shards {
            return None;
        }

        if let (Some((count, recovery)), None) = (told, known) {
            (self.header.count, self.header.recovery) = (count, recovery);
            let (count, recovery) = (usize::from(count), usize::from(recovery));
            self.data_arrived.resize(count, false);
            self.recovery_arrived.resize(recovery, false);
            if self.rebuild {
                self.data.resize(count * MAX_PAYLOAD, 0);
                self.recovery.resize(recovery * MAX_PAYLOAD, 0);
            }
        }
        let (arrived, shards, at) = match recovery_index {
            Some(i) => {
                self.recovery_count += 1;
                self.shard_len = Some(payload.len());
                (&mut self.recovery_arrived, &mut self.recovery, i)
            }
            None => {
                if self.data_arrived.len() <= index {
                    self.data_arrived.resize(index + 1, false);
                    if self.rebuild {
                        self.data.resize((index + 1) * MAX_PAYLOAD, 0);
                    }
                }
                self.data_count += 1;
                if count == Some(index + 1) {
                    self.last_len = Some(payload.len());
                }
                (&mut self.data_arrived, &mut self.data, index)
            }
        };
        arrived[at] = true;
        if self.rebuild {
            shards[at * MAX_PAYLOAD..][..payload.len()].copy_from_slice(payload);
        }
        Some(())
    }

    /// Whether all its data is there, or enough datagrams to rebuild the rest, which it
    /// does then. Returns whether it rebuilt some.
    fn complete(&mut self, decoder: &mut Option<ReedSolomonDecoder>) -> Option<bool> {
        let count = self.count()?;
        if self.data_count == count {
            return Some(false);
        }
        if self.data_count + self.recovery_count < count {
            return None;
        }
        self.restore(decoder)?;
        Some(true)
    }

    /// Restores the missing data shards from the shards that arrived.
    fn restore(&mut self, decoder: &mut Option<ReedSolomonDecoder>) -> Option<()> {
        let (count, recovery) = (self.count()?, usize::from(self.header.recovery));
        // Some recovery datagram came, or there'd be nothing to restore from.
        let shard_len = self.shard_len?;
        let decoder = match decoder {
            Some(decoder) => {
                decoder.reset(count, recovery, shard_len).ok()?;
                decoder
            }
            slot => slot.insert(ReedSolomonDecoder::new(count, recovery, shard_len).ok()?),
        };
        for (index, _) in (self.data_arrived.iter().enumerate()).filter(|(_, arrived)| **arrived) {
            let shard = &self.data[index * MAX_PAYLOAD..][..shard_len];
            decoder.add_original_shard(index, shard).ok()?;
        }
        for (i, _) in (self.recovery_arrived.iter().enumerate()).filter(|(_, arrived)| **arrived) {
            let shard = &self.recovery[i * MAX_PAYLOAD..][..shard_len];
            decoder.add_recovery_shard(i, shard).ok()?;
        }
        let restored = decoder.decode().ok()?;
        for (index, shard) in restored.restored_original_iter() {
            self.data[index * MAX_PAYLOAD..][..shard_len].copy_from_slice(shard);
        }
        Some(())
    }

    /// Whether it can't be rebuilt anymore if its datagrams arrive in the order they were
    /// sent: more are missing before the last one that came than it has recovery datagrams.
    fn is_hopeless(&self) -> bool {
        let Some(count) = self.count() else {
            return false;
        };
        let last = match self.recovery_arrived.iter().rposition(|&arrived| arrived) {
            Some(i) => count + i,
            None => match self.data_arrived.iter().rposition(|&arrived| arrived) {
                Some(index) => index,
                None => return false,
            },
        };
        let missing = last + 1 - (self.data_count + self.recovery_count);
        missing > usize::from(self.header.recovery)
    }

    /// How long the frame is, once it's complete: up to its end mark.
    fn len(&self) -> Option<usize> {
        let start = (self.count()? - 1) * MAX_PAYLOAD;
        let last_len = match self.last_len {
            Some(len) => len,
            // It was rebuilt, with the padding after the end mark.
            None => {
                let padded = self.shard_len.unwrap_or(MAX_PAYLOAD);
                let shard = self.data.get(start..start + padded)?;
                shard.iter().rposition(|&byte| byte != 0)? + 1
            }
        };
        let end = start + last_len.checked_sub(1)?;
        (self.data.get(end) == Some(&FRAME_END)).then_some(end)
    }
}

/// Whether a video datagram is one [`Packetizer`] could have sent, by itself.
fn fits(header: &PacketHeader, len: usize) -> bool {
    let (index, count, recovery) = (
        usize::from(header.index),
        usize::from(header.count),
        usize::from(header.recovery),
    );
    if count == 0 {
        // It went before the rest of the frame was encoded: full, and not the last.
        return recovery == 0 && len == MAX_PAYLOAD && index + 1 < MAX_DATA;
    }
    if count + recovery > MAX_DATA || index >= count + recovery {
        return false;
    }
    match index + 1 {
        next if next < count => len == MAX_PAYLOAD,
        next if next == count => (1..=MAX_PAYLOAD).contains(&len),
        // Recovery, as long as the shards.
        _ if count == 1 => (2..=MAX_PAYLOAD).contains(&len) && len.is_multiple_of(2),
        _ => len == MAX_PAYLOAD,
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
        if header.kind != KIND_VIDEO || !fits(&header, payload.len()) {
            return None;
        }

        let id = header.frame_id;
        let is_over = self.last.is_some_and(|last| !is_newer(id, last));
        let at = match self.frames.iter().position(|f| f.header.frame_id == id) {
            Some(at) => at,
            None => self.start(header, !is_over)?,
        };
        let frame = &mut self.frames[at];
        frame.take(&header, payload)?;
        if is_over {
            return None;
        }
        let recovered = frame.complete(&mut self.decoder)?;
        let len = frame.len()?;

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
        self.sent += frame.sent() as u64 * u64::from(frames);
        self.arrived += (frame.data_count + frame.recovery_count) as u64;
        self.counted = Some(id);
    }

    /// The newest frame that's complete, or was given up.
    pub const fn newest(&self) -> Option<u32> {
        self.settled
    }

    /// Frames that look lost, though they aren't given up yet: those after the last one
    /// returned that aren't complete, while datagrams of a newer one came (theirs went
    /// first, so the rest of theirs is likely lost), and the newest if it can't be rebuilt
    /// from what's still to come. Datagrams that overtook others make this wrong now and
    /// then.
    pub fn doubtful(&self) -> Option<Lost> {
        let (last, newest) = (self.last?, self.frames.back()?);
        let id = newest.header.frame_id;
        let end = match newest.is_hopeless() {
            true => id,
            false => id.wrapping_sub(1),
        };
        let first = last.wrapping_add(1);
        (end == first || is_newer(end, first)).then_some((first, end))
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

    #[test]
    fn frames_look_lost_once_newer_ones_come() {
        let (_, first) = datagrams(0, 3000, 0.0);
        let (_, second) = datagrams(1, 3000, 0.0);
        let (_, third) = datagrams(2, 3000, 0.0);
        let mut reassembler = Reassembler::default();
        for datagram in &first {
            reassembler.push(datagram);
        }
        assert_eq!(reassembler.newest(), Some(0));
        assert_eq!(reassembler.doubtful(), None);
        // Frame 1 without its last datagram: it may still come...
        for datagram in &second[..second.len() - 1] {
            assert!(reassembler.push(datagram).is_none());
        }
        assert_eq!(reassembler.doubtful(), None);
        // ...until frame 2 starts coming, whose datagrams went after it.
        assert!(reassembler.push(&third[0]).is_none());
        assert_eq!(reassembler.doubtful(), Some((1, 1)));
        // It came after all, late: it's complete, and nothing looks lost.
        let late = reassembler
            .push(&second[second.len() - 1])
            .map(|f| f.header.frame_id);
        assert_eq!(late, Some(1));
        assert_eq!(reassembler.doubtful(), None);

        // A frame none of which came looks lost too.
        let (_, fifth) = datagrams(4, 3000, 0.0);
        for datagram in &third[1..] {
            reassembler.push(datagram);
        }
        assert!(reassembler.push(&fifth[0]).is_none());
        assert_eq!(reassembler.doubtful(), Some((3, 3)));
    }

    #[test]
    fn a_frame_looks_lost_once_it_misses_more_than_it_can_rebuild() {
        let mut reassembler = Reassembler::default();
        let (_, first) = datagrams(0, 100, 0.0);
        reassembler.push(&first[0]);
        // Five data datagrams and two recovery datagrams.
        let (_, frame) = datagrams(1, 5 * MAX_PAYLOAD - 10, 0.4);
        assert_eq!(frame.len(), 7);
        // Two missing are as many as can be rebuilt...
        for i in [0, 3, 4] {
            assert!(reassembler.push(&frame[i]).is_none());
        }
        assert_eq!(reassembler.doubtful(), None);
        // ...a third is one too many, before any later frame comes.
        assert!(reassembler.push(&frame[6]).is_none());
        assert_eq!(reassembler.doubtful(), Some((1, 1)));
        // (Those it missed may still come.)
        let complete = reassembler.push(&frame[1]).map(|f| f.header.frame_id);
        assert_eq!(complete, Some(1));
        assert_eq!(reassembler.doubtful(), None);
    }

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
    fn header_is_16_bytes() {
        assert_eq!(HEADER_LEN, 16);
    }

    #[test]
    fn splits_frames_into_datagrams() {
        for len in LENGTHS {
            let (frame, ds) = datagrams(9, len, 0.0);
            assert_eq!(ds.len(), data_count(len));
            assert_eq!(ds.len(), (len + 1).div_ceil(MAX_PAYLOAD));
            let mut rebuilt = Vec::new();
            for (i, d) in ds.iter().enumerate() {
                assert!(d.len() <= MAX_PACKET);
                let h = PacketHeader::read(d).unwrap();
                assert_eq!((h.index as usize, h.count as usize), (i, ds.len()));
                assert_eq!((h.frame_id, h.sent_us, h.recovery), (9, 42, 0));
                assert!(!h.is_recovery());
                rebuilt.extend_from_slice(&d[HEADER_LEN..]);
            }
            assert_eq!(rebuilt.pop(), Some(FRAME_END));
            assert_eq!(rebuilt, frame);
        }
    }

    /// Packetizes a frame as it's encoded: `more` with what's there of it after each of
    /// `steps` bytes, then `finish`.
    fn streamed(frame: &[u8], steps: &[usize], fec: f32) -> Vec<Vec<u8>> {
        let mut packetizer = Packetizer::default();
        let mut out = Vec::new();
        let mut keep = |d: &[u8]| {
            out.push(d.to_vec());
            Ok(())
        };
        packetizer.start(PacketHeader {
            frame_id: 3,
            sent_us: 42,
            depth: 2,
            ..Default::default()
        });
        for &end in steps {
            packetizer.more(&frame[..end], &mut keep).unwrap();
        }
        packetizer
            .finish(frame, Fec::Fixed(fec), &mut keep)
            .unwrap();
        out
    }

    #[test]
    fn frames_go_out_as_they_are_encoded() {
        let frame: Vec<u8> = (0..10 * MAX_PAYLOAD + 7).map(|i| (i * 7) as u8).collect();
        let steps = [
            0,
            100,
            MAX_PAYLOAD,
            MAX_PAYLOAD,
            3 * MAX_PAYLOAD + 1,
            9 * MAX_PAYLOAD,
        ];
        let ds = streamed(&frame, &steps, 0.2);
        let (same, whole) = datagrams(0, frame.len(), 0.2);
        assert_eq!(same, frame);
        // The same datagrams, each once; those that went early can't tell the frame's
        // size.
        assert_eq!(ds.len(), whole.len());
        for (i, (d, w)) in ds.iter().zip(&whole).enumerate() {
            let (h, mut expected) = (
                PacketHeader::read(d).unwrap(),
                PacketHeader::read(w).unwrap(),
            );
            (expected.depth, expected.frame_id) = (2, 3);
            if i < 9 {
                (expected.count, expected.recovery) = (0, 0);
            }
            assert_eq!(h, expected, "{i}");
            assert_eq!(d[HEADER_LEN..], w[HEADER_LEN..], "{i}");
        }
        // They rebuild it in any order, without the early ones too.
        let count = data_count(frame.len());
        let recovery = ds.len() - count;
        let orders: [Vec<usize>; 4] = [
            (0..ds.len()).collect(),
            (0..ds.len()).rev().collect(),
            (recovery..ds.len()).collect(),
            (0..ds.len())
                .filter(|i| !(2..2 + recovery).contains(i))
                .rev()
                .collect(),
        ];
        for order in orders {
            // It's complete with `count` datagrams, rebuilt unless they're all data.
            let rebuilt = order.iter().take(count).any(|&i| i >= count);
            let got = feed(&mut Reassembler::default(), order.iter().map(|&i| &ds[i]));
            assert_eq!(got, [(3, frame.clone(), 0, rebuilt)], "{order:?}");
        }
        // Little frames go out at the end, whatever came before.
        let little = streamed(&frame[..500], &[0, 200, 500], 0.0);
        let only: Vec<_> = little
            .iter()
            .map(|d| PacketHeader::read(d).unwrap().count)
            .collect();
        assert_eq!(only, [1]);
    }

    #[test]
    fn a_rebuilt_frame_ends_where_it_did() {
        // Frames may end in zeros, like the padding of the last shard.
        for len in [1, 2, 5, MAX_PAYLOAD - 1, MAX_PAYLOAD, 3 * MAX_PAYLOAD - 2] {
            let frame: Vec<u8> = (0..len).map(|i| if i + 3 < len { 7 } else { 0 }).collect();
            let mut ds = streamed(&frame, &[], 0.5);
            let count = data_count(len);
            ds.remove(count - 1);
            let got = feed(&mut Reassembler::default(), &ds);
            assert_eq!(got, [(3, frame, 0, true)], "{len}");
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
            assert!(recovery <= len + 2 && recovery <= MAX_PAYLOAD, "{len}");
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
            let count = data_count(len);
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
        // A frame that only looks lost doesn't: it may come whole, overtaken.
        estimate.report(&Report {
            looks_lost: true,
            ..report(None, Some((6, 6)))
        });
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
            looks_lost: true,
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
        let each: [fn(&mut Report); 17] = [
            |_| {},
            |r| r.leaving = true,
            |r| r.keyframe = true,
            |r| r.newest = Some(0),
            |r| r.lost = Some((0, 0)),
            |r| r.looks_lost = true,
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
        let count = data_count(40_000);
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
        let (frame, d) = datagrams(0, 3000, 0.2);
        assert_eq!(d.len(), 4, "3 data datagrams, 1 recovery");
        let truncated = d[0][..HEADER_LEN + 5].to_vec();
        let short_recovery = d[3][..d[3].len() - 1].to_vec();
        // Only full datagrams go before the rest of the frame is encoded.
        let mut early_last = d[2].clone();
        early_last[12..16].fill(0);
        let mut far = d[0].clone();
        far[8..10].copy_from_slice(&7u16.to_le_bytes());
        let junk = [
            &d[0][..10].to_vec(),
            &truncated,
            &short_recovery,
            &early_last,
            &far,
        ];
        assert!(feed(&mut r, junk).is_empty());
        // What doesn't match the frame's other datagrams doesn't count toward it.
        let mut bad_count = d[0].clone();
        bad_count[12] = 4;
        let mut early_past_the_end = d[0].clone();
        early_past_the_end[8..10].copy_from_slice(&2u16.to_le_bytes());
        early_past_the_end[12..16].fill(0);
        let mut other_depth = d[0].clone();
        other_depth[11] = 5;
        let mixed = [&d[1], &bad_count, &early_past_the_end, &other_depth, &d[2]];
        assert!(feed(&mut r, mixed).is_empty());
        assert_eq!(feed(&mut r, [&d[0]]), [(0, frame, 0, false)]);
    }
}
