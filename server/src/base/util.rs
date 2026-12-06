use crate::*;
use std::io;

/// Per-second statistics of the stream, printed to stdout on one line with each
/// viewer's own ([`ViewerStats`]).
pub struct Stats {
    since: Instant,
    frames: u32,
    keyframes: u32,
    bytes: usize,
    /// Losses repaired by invalidating reference frames.
    pub invalidations: u32,
    /// Frames that started going out before they were all encoded, and how long before
    /// they were, in all...
    pub early: u32,
    pub ahead: Duration,
    /// ...and of those, frames that turned out otherwise than what went, and went no
    /// further.
    pub withheld: u32,
    encode_total: Duration,
    encode_max: Duration,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            frames: 0,
            keyframes: 0,
            bytes: 0,
            invalidations: 0,
            early: 0,
            ahead: Duration::ZERO,
            withheld: 0,
            encode_total: Duration::ZERO,
            encode_max: Duration::ZERO,
        }
    }
}

impl Stats {
    /// Counts a frame of `bytes`.
    pub fn record(&mut self, bytes: usize, encode: Duration, keyframe: bool) {
        self.frames += 1;
        self.keyframes += u32::from(keyframe);
        self.bytes += bytes;
        self.encode_total += encode;
        self.encode_max = self.encode_max.max(encode);
    }

    /// Seconds since the last printout, once it's time for the next.
    pub fn due(&self) -> Option<f64> {
        let elapsed = self.since.elapsed();
        (elapsed >= SECOND).then_some(elapsed.as_secs_f64())
    }

    /// Prints the stream's part of the line, then starts over.
    pub fn print(&mut self, name: &str, secs: f64) {
        let frames = f64::from(self.frames.max(1));
        print!(
            "{name}{:5.1} fps  {:6.2} Mbps  {:6.1} KB/frame  encode {:.2} ms avg, {:.2} ms max",
            f64::from(self.frames) / secs,
            self.bytes as f64 * 8.0 / secs / 1e6,
            self.bytes as f64 / frames / 1024.0,
            self.encode_total.as_secs_f64() * 1e3 / frames,
            self.encode_max.as_secs_f64() * 1e3,
        );
        if self.invalidations > 0 {
            print!("  repaired losses {}", self.invalidations);
        }
        if self.keyframes > 0 {
            print!("  keyframes {}", self.keyframes);
        }
        if self.early > 0 {
            print!(
                "  sent while encoding {:.0}%, {:.2} ms ahead",
                100.0 * f64::from(self.early) / frames,
                self.ahead.as_secs_f64() * 1e3 / f64::from(self.early),
            );
        }
        if self.withheld > 0 {
            print!("  withheld {}", self.withheld);
        }
        *self = Self::default();
    }
}

/// Per-second statistics of one viewer's stream.
#[derive(Default)]
pub struct ViewerStats {
    /// Bytes of error correction sent.
    pub fec_bytes: usize,
    /// The packet loss the viewer reports.
    pub loss: f32,
    /// The queueing delay the viewer last reported, in microseconds.
    pub queue_us: u32,
    /// The bitrate congestion control lowered the encoder to for this viewer, if it did.
    pub lowered_bitrate: Option<u32>,
    /// It wasn't sent some of the stream: it doesn't answer.
    pub silent: bool,
    send_errors: u32,
}

impl ViewerStats {
    /// Prints this viewer's part of the line, then starts over.
    pub fn print(&mut self, viewer: &str, secs: f64) {
        if std::mem::take(&mut self.silent) {
            print!("  | {viewer} doesn't answer");
            *self = Self::default();
            return;
        }
        print!(
            "  | {viewer} +{:.2} Mbps FEC",
            self.fec_bytes as f64 * 8.0 / secs / 1e6
        );
        if self.loss > 0.0 {
            print!(", loss {:.2}%", self.loss * 100.0);
        }
        if let Some(bitrate) = self.lowered_bitrate {
            print!(", congested: {:.2} Mbps", f64::from(bitrate) / 1e6);
        }
        if self.queue_us >= 1000 {
            print!(", queue {:.1} ms", f64::from(self.queue_us) / 1e3);
        }
        if self.send_errors > 0 {
            print!(", send errors {}", self.send_errors);
        }
        self.fec_bytes = 0;
        self.send_errors = 0;
    }

    /// Counts a failed send, printing at most one per stats interval.
    pub fn send_error(&mut self, e: &io::Error) {
        if self.send_errors == 0 {
            eprintln!("send: {e}");
        }
        self.send_errors += 1;
    }
}
