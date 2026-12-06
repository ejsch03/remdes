use crate::*;
use std::time::Instant;

/// Decoding times, recorded by the decoding thread: how many, in all, and the longest.
/// Under one lock, so that each frame counts with its time in the same second.
#[derive(Default)]
pub struct DecodeTimes(Mutex<(u32, Duration, Duration)>);

impl DecodeTimes {
    pub fn record(&self, time: Duration) {
        let mut times = self.0.lock().unwrap();
        times.0 += 1;
        times.1 += time;
        times.2 = times.2.max(time);
    }

    /// Frames decoded, and their total and longest decoding times in microseconds, since
    /// the last call.
    fn take(&self) -> (u32, u64, u64) {
        let (count, total, max) = std::mem::take(&mut *self.0.lock().unwrap());
        (count, total.as_micros() as u64, max.as_micros() as u64)
    }
}

/// How the stream went over a second, for the options panel.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Summary {
    /// Frames that came a second.
    pub fps: f64,
    /// Pictures shown a second.
    pub shown_fps: f64,
    /// How long pictures take from coming to the sharer to being shown, about.
    pub latency: Option<Latency>,
    /// How they reached the screen after that, where the system tells.
    pub presented: Option<Presented>,
    pub mbps: f64,
    /// How long decoding a frame took on average, in milliseconds.
    pub decode_ms: f64,
    /// The longest that datagrams waited in the network's queues, in milliseconds.
    pub queue_ms: f64,
    /// Packet loss, as a fraction.
    pub loss: f64,
}

/// Per-second stream statistics, printed to stdout.
pub struct Stats {
    since: Instant,
    received: u32,
    bytes: usize,
    decode: Arc<DecodeTimes>,
    lost: u32,
    /// Frames dropped because the decoder was behind.
    dropped: u32,
    /// Frames rebuilt by error correction.
    recovered: u32,
    keyframe_requests: u32,
    /// Packet loss measured over the last report interval.
    packet_loss: f32,
    /// The longest queueing delay measured, in microseconds.
    queue_us: u32,
    /// Audio packets lost for good, and rebuilt from their copies.
    audio_lost: u32,
    audio_rebuilt: u32,
    /// The audio buffer's target fill in milliseconds, if audio plays.
    audio_buffer: Option<f32>,
    /// Times the audio buffer ran dry.
    audio_gaps: u32,
    /// Counts pictures drawn, and takes the summary.
    shared: Arc<Shared>,
}

impl Stats {
    pub fn new(shared: Arc<Shared>, decode: Arc<DecodeTimes>) -> Self {
        Self {
            since: Instant::now(),
            received: 0,
            bytes: 0,
            decode,
            lost: 0,
            dropped: 0,
            recovered: 0,
            keyframe_requests: 0,
            packet_loss: 0.0,
            queue_us: 0,
            audio_lost: 0,
            audio_rebuilt: 0,
            audio_buffer: None,
            audio_gaps: 0,
            shared,
        }
    }

    pub fn received(&mut self, bytes: usize, lost: u32, recovered: bool) {
        self.received += 1;
        self.bytes += bytes;
        self.lost += lost;
        self.recovered += u32::from(recovered);
        self.print_every_second();
    }

    pub fn dropped(&mut self) {
        self.dropped += 1;
    }

    pub fn packet_loss(&mut self, loss: f32) {
        self.packet_loss = self.packet_loss.max(loss);
    }

    pub fn queue(&mut self, queue_us: u32) {
        self.queue_us = self.queue_us.max(queue_us);
    }

    pub fn audio(&mut self, (lost, rebuilt): (u32, u32), (buffer, gaps): (f32, u32)) {
        self.audio_lost += lost;
        self.audio_rebuilt += rebuilt;
        self.audio_buffer = Some(buffer);
        self.audio_gaps += gaps;
    }

    pub fn keyframes_requested(&mut self, requested: bool) {
        self.keyframe_requests += u32::from(requested);
    }

    fn print_every_second(&mut self) {
        let elapsed = self.since.elapsed();
        if elapsed < SECOND {
            return;
        }
        let secs = elapsed.as_secs_f64();
        let shown = self.shared.shown.swap(0, Ordering::Relaxed);
        let (decoded, decode_us, decode_max_us) = self.decode.take();
        let summary = Summary {
            fps: f64::from(self.received) / secs,
            shown_fps: f64::from(shown) / secs,
            latency: self.shared.take_latency(),
            presented: self.shared.take_presented(),
            mbps: self.bytes as f64 * 8.0 / secs / 1e6,
            decode_ms: decode_us as f64 / 1e3 / f64::from(decoded.max(1)),
            queue_ms: f64::from(self.queue_us) / 1e3,
            loss: self.packet_loss.into(),
        };
        self.shared.summarize(summary);
        print!(
            "{:5.1} fps  {:5.1} shown  {:6.2} Mbps",
            summary.fps, summary.shown_fps, summary.mbps,
        );
        if let Some(latency) = summary.latency {
            print!(
                "  latency {:.1} ms (sharer {:.1}, network {:.1}, viewer {:.1})",
                latency.total_ms(),
                latency.sharer_ms,
                latency.network_ms,
                latency.viewer_ms,
            );
        }
        if let Some(presented) = summary.presented {
            print!(
                "  on screen {:.1} ms after the swap ({:.0}% never, zero-copy {:.0}%, vsync {:.0}%)",
                presented.after_ms(),
                presented.discarded_share() * 100.0,
                presented.zero_copy_share() * 100.0,
                presented.vsync_share() * 100.0,
            );
        }
        if decoded > 0 {
            print!(
                "  decode {:.2} ms avg, {:.2} ms max",
                summary.decode_ms,
                decode_max_us as f64 / 1e3,
            );
        }
        if self.queue_us >= 1000 {
            print!("  queue {:.1} ms", f64::from(self.queue_us) / 1e3);
        }
        if self.packet_loss > 0.0 {
            print!("  packet loss {:.2}%", self.packet_loss * 100.0);
        }
        if self.recovered > 0 {
            print!("  rebuilt frames {}", self.recovered);
        }
        if self.lost > 0 {
            print!("  lost frames {}", self.lost);
        }
        if self.dropped > 0 {
            print!("  dropped frames {} (decoder behind)", self.dropped);
        }
        if self.keyframe_requests > 0 {
            print!("  keyframe requests {}", self.keyframe_requests);
        }
        if let Some(buffer) = self.audio_buffer {
            print!("  audio buffer {buffer:.0} ms");
            if self.audio_rebuilt > 0 {
                print!(", rebuilt {}", self.audio_rebuilt);
            }
            if self.audio_lost > 0 {
                print!(", lost {}", self.audio_lost);
            }
            if self.audio_gaps > 0 {
                print!(", gaps {}", self.audio_gaps);
            }
        }
        println!();
        *self = Self::new(self.shared.clone(), self.decode.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoding_times_add_up_and_start_over() {
        let times = DecodeTimes::default();
        times.record(Duration::from_micros(1500));
        times.record(Duration::from_micros(500));
        assert_eq!(times.take(), (2, 2000, 1500));
        assert_eq!(times.take(), (0, 0, 0));
    }
}
