//! Audio: Opus packets from the sharer, decoded with FFmpeg and played through SDL from
//! a buffer that holds just enough to ride out network jitter.

use crate::*;
use common::proto::*;
use ffmpeg_sys_next::{self as ff, AVSampleFormat};
use sdl2::audio::{AudioCallback, AudioDevice, AudioSpecDesired};
use std::{collections::VecDeque, ffi::c_int, ptr, time::Instant};

/// Samples (per channel) in a millisecond.
const MS: usize = AUDIO_RATE as usize / 1000;

/// The fewest samples the buffer keeps between arrivals: how late a packet can be
/// without a gap. It starts here, grows after gaps and shrinks after a quiet while.
const LEAST_TARGET: usize = 10 * MS;
const FIRST_TARGET: usize = 15 * MS;
const MOST_TARGET: usize = 100 * MS;
/// How much a gap grows the target, and a quiet while shrinks it.
const GROW: usize = 10 * MS;
const SHRINK: usize = 5 * MS;
/// How long the buffer must play without a gap before the target shrinks.
const QUIET: Duration = Duration::from_secs(20);

/// When the buffer's low point stays this far above the target for a second (the
/// sharer's clock runs a little fast, or a burst arrived), the excess is skipped.
const SLACK: usize = 10 * MS;
/// More than this above the target is skipped at once.
const BURST: usize = 200 * MS;
/// Skips crossfade over this many samples, playing fades in over as many when it starts,
/// and its last sample fades out over as many when it stops, so none of them click.
const FADE: usize = 2 * MS;

/// A pause this long between packets means the sharer stopped sending (nothing plays
/// there), not that the network was late: the gap it leaves doesn't grow the target.
const PAUSE: Duration = Duration::from_millis(100);

/// Device buffer, in samples per channel: 5.3 ms.
const DEVICE_BUFFER: u16 = 256;

/// Decoded audio waiting to play, as interleaved stereo samples.
pub struct AudioBuffer {
    samples: VecDeque<f32>,
    /// False while filling up to the target, after starting or a gap.
    playing: bool,
    /// Samples (per channel) still to fade in.
    fade_in: usize,
    /// The samples played last, and how many of the fade out from them are still to come.
    last: [f32; AUDIO_CHANNELS],
    fade_out: usize,
    /// The fill the buffer keeps between arrivals, in samples per channel.
    target: usize,
    /// The least fill seen since `consumed` was last reset.
    low: usize,
    consumed: usize,
    /// The buffer ran dry while playing.
    ran_dry: bool,
    last_push: Option<Instant>,
    /// When the target last changed, or the buffer last ran dry.
    settled: Instant,
    /// Gaps since the stats last took them.
    gaps: u32,
}

impl Default for AudioBuffer {
    fn default() -> Self {
        Self {
            samples: VecDeque::new(),
            playing: false,
            fade_in: 0,
            last: [0.0; AUDIO_CHANNELS],
            fade_out: 0,
            target: FIRST_TARGET,
            low: usize::MAX,
            consumed: 0,
            ran_dry: false,
            last_push: None,
            settled: Instant::now(),
            gaps: 0,
        }
    }
}

impl AudioBuffer {
    fn len(&self) -> usize {
        self.samples.len() / AUDIO_CHANNELS
    }

    /// Adds decoded samples that arrived at `now`.
    pub fn push(&mut self, samples: &[f32], now: Instant) {
        let paused = self.last_push.is_none_or(|t| now - t >= PAUSE);
        self.last_push = Some(now);
        if std::mem::take(&mut self.ran_dry) && !paused {
            self.gaps += 1;
            self.target = (self.target + GROW).min(MOST_TARGET);
            self.settled = now;
        } else if now - self.settled >= QUIET && self.target > LEAST_TARGET {
            self.target = (self.target - SHRINK).max(LEAST_TARGET);
            self.settled = now;
        }
        self.samples.extend(samples);
        if self.len() > self.target + BURST {
            self.skip(self.len() - self.target);
        }
    }

    /// Fills `out` with interleaved samples to play, or silence while there are none.
    pub fn pull(&mut self, out: &mut [f32]) {
        let wanted = out.len() / AUDIO_CHANNELS;
        if !self.playing && self.len() >= self.target + wanted {
            self.playing = true;
            self.fade_in = FADE;
            self.low = usize::MAX;
            self.consumed = 0;
        }
        if !self.playing || self.len() < wanted {
            let mut left = 0;
            if self.playing {
                // Play what's left and fade out, then wait to fill up again.
                left = self.len();
                for (out, sample) in out.iter_mut().zip(self.samples.drain(..)) {
                    *out = sample;
                }
                if left > 0 {
                    let end = left * AUDIO_CHANNELS;
                    self.last = [out[end - 2], out[end - 1]];
                }
                self.playing = false;
                self.ran_dry = true;
                self.fade_out = FADE;
            }
            for out in &mut out.as_chunks_mut::<AUDIO_CHANNELS>().0[left..] {
                self.fade_out = self.fade_out.saturating_sub(1);
                let gain = self.fade_out as f32 / FADE as f32;
                *out = self.last.map(|s| s * gain);
            }
            return;
        }
        let len = out.len();
        for (out, sample) in out.iter_mut().zip(self.samples.drain(..len)) {
            *out = sample;
        }
        for (i, out) in out
            .as_chunks_mut::<AUDIO_CHANNELS>()
            .0
            .iter_mut()
            .take(self.fade_in)
            .enumerate()
        {
            let gain = (FADE - self.fade_in + i) as f32 / FADE as f32;
            out.iter_mut().for_each(|s| *s *= gain);
        }
        self.fade_in = self.fade_in.saturating_sub(wanted);
        if let [.., left, right] = *out {
            self.last = [left, right];
        }
        self.low = self.low.min(self.len());
        self.consumed += wanted;
        if self.consumed >= AUDIO_RATE as usize {
            if self.low > self.target + SLACK {
                self.skip(self.low - self.target);
            }
            self.low = usize::MAX;
            self.consumed = 0;
        }
    }

    /// Drops `n` samples per channel from the front, fading from the dropped audio into
    /// what follows.
    fn skip(&mut self, n: usize) {
        let fade = FADE.min(self.len().saturating_sub(n));
        for i in 0..fade * AUDIO_CHANNELS {
            let t = (i / AUDIO_CHANNELS) as f32 / fade as f32;
            let (old, new) = (self.samples[i], self.samples[n * AUDIO_CHANNELS + i]);
            self.samples[n * AUDIO_CHANNELS + i] = old * (1.0 - t) + new * t;
        }
        self.samples.drain(..n * AUDIO_CHANNELS);
    }

    /// The target fill in milliseconds, and the gaps since the last call.
    pub fn take_stats(&mut self) -> (f32, u32) {
        (
            self.target as f32 / MS as f32,
            std::mem::take(&mut self.gaps),
        )
    }
}

/// Feeds the sound device from the buffer.
struct Playback(Sound);

impl AudioCallback for Playback {
    type Channel = f32;

    fn callback(&mut self, out: &mut [f32]) {
        self.0.lock().unwrap().pull(out);
    }
}

/// The sound device, playing until dropped.
pub struct Speaker {
    _device: AudioDevice<Playback>,
    pub buffer: Sound,
}

impl Speaker {
    pub fn open(sdl: &sdl2::Sdl) -> Result<Self> {
        let audio = sdl.audio().map_err(Error::msg)?;
        let buffer = Sound::default();
        let spec = AudioSpecDesired {
            freq: Some(AUDIO_RATE as i32),
            channels: Some(AUDIO_CHANNELS as u8),
            samples: Some(DEVICE_BUFFER),
        };
        let playback = Playback(buffer.clone());
        let device = audio
            .open_playback(None, &spec, |_| playback)
            .map_err(Error::msg)?;
        device.resume();
        Ok(Self {
            _device: device,
            buffer,
        })
    }
}

/// Turns audio datagrams into samples in the buffer.
pub struct AudioReceiver {
    decoder: OpusDecoder,
    buffer: Sound,
    /// The packet expected next.
    next: Option<u32>,
    pcm: Vec<f32>,
    /// Packets lost for good, and packets rebuilt from the copy in the next datagram,
    /// since the stats last took them.
    lost: u32,
    rebuilt: u32,
}

impl AudioReceiver {
    pub fn new(buffer: Sound) -> Result<Self> {
        Ok(Self {
            decoder: OpusDecoder::new()?,
            buffer,
            next: None,
            pcm: Vec::new(),
            lost: 0,
            rebuilt: 0,
        })
    }

    /// Whether that's where its samples go.
    pub fn fills(&self, buffer: &Sound) -> bool {
        Arc::ptr_eq(&self.buffer, buffer)
    }

    pub fn receive(&mut self, datagram: &[u8]) {
        let Some(audio) = parse_audio(datagram) else {
            return;
        };
        let Some(next) = self.next else {
            // Only prepares the decoder: what it makes of a packet without the ones before it
            // starts with a click.
            self.next = Some(audio.seq.wrapping_add(1));
            self.decode(audio.packet);
            self.pcm.clear();
            return;
        };
        let ahead = audio.seq.wrapping_sub(next);
        if ahead > u32::MAX / 2 {
            return; // late, or a duplicate
        }
        self.next = Some(audio.seq.wrapping_add(1));
        self.pcm.clear();
        let mut missing = ahead;
        if let Some(previous) = audio.previous.filter(|_| missing > 0) {
            missing -= 1;
            self.rebuilt += 1;
            self.lost += missing;
            self.decode(previous);
        } else {
            self.lost += missing;
        }
        self.decode(audio.packet);
        self.buffer.lock().unwrap().push(&self.pcm, Instant::now());
    }

    fn decode(&mut self, packet: &[u8]) {
        if let Err(e) = self.decoder.decode(packet, &mut self.pcm) {
            eprintln!("{e:#}");
        }
    }

    /// Packets lost and rebuilt since the last call.
    pub fn take_losses(&mut self) -> (u32, u32) {
        (
            std::mem::take(&mut self.lost),
            std::mem::take(&mut self.rebuilt),
        )
    }

    /// The buffer's target fill in milliseconds, and its gaps since the last call.
    pub fn buffer(&self) -> (f32, u32) {
        self.buffer.lock().unwrap().take_stats()
    }
}

/// FFmpeg's Opus decoder.
struct OpusDecoder {
    ctx: *mut ff::AVCodecContext,
    packet: *mut ff::AVPacket,
    frame: *mut ff::AVFrame,
    input: Vec<u8>,
}

// SAFETY: only used through `&mut self`.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    fn new() -> Result<Self> {
        unsafe {
            let codec = ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_OPUS);
            ensure!(!codec.is_null(), "this FFmpeg build has no Opus decoder");
            let dec = Self {
                ctx: ff::avcodec_alloc_context3(codec),
                packet: ff::av_packet_alloc(),
                frame: ff::av_frame_alloc(),
                input: Vec::new(),
            };
            ensure!(
                !dec.ctx.is_null() && !dec.packet.is_null() && !dec.frame.is_null(),
                "out of memory"
            );
            let ctx = &mut *dec.ctx;
            ctx.sample_rate = AUDIO_RATE as c_int;
            ff::av_channel_layout_default(&mut ctx.ch_layout, AUDIO_CHANNELS as c_int);
            // An Ogg Opus header (RFC 7845): stereo, no pre-skip, 48 kHz, no gain.
            let mut head = b"OpusHead\x01\x02\0\0".to_vec();
            head.extend_from_slice(&AUDIO_RATE.to_le_bytes());
            head.extend_from_slice(&[0, 0, 0]);
            let size = head.len() + ff::AV_INPUT_BUFFER_PADDING_SIZE as usize;
            ctx.extradata = ff::av_mallocz(size).cast();
            ensure!(!ctx.extradata.is_null(), "out of memory");
            ptr::copy_nonoverlapping(head.as_ptr(), ctx.extradata, head.len());
            ctx.extradata_size = head.len() as c_int;
            check(
                ff::avcodec_open2(dec.ctx, codec, ptr::null_mut()),
                "opening the Opus decoder",
            )?;
            Ok(dec)
        }
    }

    /// Decodes a packet and appends its samples to `pcm`, interleaved.
    fn decode(&mut self, data: &[u8], pcm: &mut Vec<f32>) -> Result<()> {
        self.input.clear();
        self.input.extend_from_slice(data);
        self.input
            .resize(data.len() + ff::AV_INPUT_BUFFER_PADDING_SIZE as usize, 0);
        unsafe {
            let packet = &mut *self.packet;
            (packet.data, packet.size) = (self.input.as_mut_ptr(), data.len().try_into()?);
            let sent = ff::avcodec_send_packet(self.ctx, self.packet);
            (packet.data, packet.size) = (ptr::null_mut(), 0);
            check(sent, "decoding audio")?;
            loop {
                match ff::avcodec_receive_frame(self.ctx, self.frame) {
                    0 => {
                        interleave(&*self.frame, pcm)?;
                        ff::av_frame_unref(self.frame);
                    }
                    e if e == ff::AVERROR(ff::EAGAIN as c_int) || e == ff::AVERROR_EOF => {
                        return Ok(());
                    }
                    e => check(e, "decoding audio")?,
                }
            }
        }
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        unsafe {
            ff::av_frame_free(&mut self.frame);
            ff::av_packet_free(&mut self.packet);
            ff::avcodec_free_context(&mut self.ctx);
        }
    }
}

/// Appends a decoded frame's samples to `pcm` as interleaved stereo.
unsafe fn interleave(frame: &ff::AVFrame, pcm: &mut Vec<f32>) -> Result<()> {
    let (samples, channels) = (
        frame.nb_samples as usize,
        frame.ch_layout.nb_channels as usize,
    );
    ensure!(channels == AUDIO_CHANNELS, "{channels}-channel audio");
    unsafe {
        if frame.format == AVSampleFormat::AV_SAMPLE_FMT_FLTP as c_int {
            let left = std::slice::from_raw_parts(frame.data[0].cast::<f32>(), samples);
            let right = std::slice::from_raw_parts(frame.data[1].cast::<f32>(), samples);
            pcm.extend(left.iter().zip(right).flat_map(|(l, r)| [*l, *r]));
        } else if frame.format == AVSampleFormat::AV_SAMPLE_FMT_FLT as c_int {
            let data = frame.data[0].cast::<f32>();
            pcm.extend_from_slice(std::slice::from_raw_parts(data, samples * channels));
        } else {
            bail!("unexpected audio sample format {}", frame.format);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pushes a 10 ms packet and pulls device buffers until the next is due.
    fn step(buffer: &mut AudioBuffer, now: &mut Instant, late: Duration) -> usize {
        *now += Duration::from_millis(10) + late;
        buffer.push(&[0.5; AUDIO_FRAME * AUDIO_CHANNELS], *now);
        let mut out = [0.0; 480 * AUDIO_CHANNELS];
        buffer.pull(&mut out);
        out.iter().filter(|s| **s == 0.0).count()
    }

    #[test]
    fn fills_to_the_target_then_plays_steadily() {
        let (mut buffer, mut now) = (AudioBuffer::default(), Instant::now());
        let silent: Vec<_> = (0..10)
            .map(|_| step(&mut buffer, &mut now, Duration::ZERO))
            .collect();
        // Silence while filling (15 ms target plus one pull), then sound only.
        assert!(silent[0] > 0 && silent[1] > 0);
        assert!(silent[3..].iter().all(|s| *s == 0), "{silent:?}");
        assert_eq!(buffer.take_stats(), (15.0, 0));
    }

    #[test]
    fn a_late_packet_grows_the_target_but_a_pause_does_not() {
        let (mut buffer, mut now) = (AudioBuffer::default(), Instant::now());
        for _ in 0..10 {
            step(&mut buffer, &mut now, Duration::ZERO);
        }
        // Two pulls without a packet run it dry; the late packet then counts a gap.
        let mut out = [0.0; 480 * AUDIO_CHANNELS];
        buffer.pull(&mut out);
        buffer.pull(&mut out);
        buffer.pull(&mut out);
        step(&mut buffer, &mut now, Duration::from_millis(30));
        assert_eq!(buffer.take_stats(), (25.0, 1));

        // Running dry because the sharer paused costs nothing.
        for _ in 0..10 {
            step(&mut buffer, &mut now, Duration::ZERO);
        }
        for _ in 0..10 {
            buffer.pull(&mut out);
        }
        step(&mut buffer, &mut now, Duration::from_secs(1));
        assert_eq!(buffer.take_stats(), (25.0, 0));
    }

    #[test]
    fn running_dry_fades_out() {
        // Whether the last pull runs dry in its middle, at its start, or near its end (with
        // the fade going on in the next).
        for left in [240, 0, 450, 1] {
            let (mut buffer, now) = (AudioBuffer::default(), Instant::now());
            buffer.push(&[0.5; 3 * 480 * AUDIO_CHANNELS], now);
            buffer.push(&vec![0.5; left * AUDIO_CHANNELS], now);
            let mut played = Vec::new();
            for _ in 0..6 {
                let mut out = [1.0; 480 * AUDIO_CHANNELS];
                buffer.pull(&mut out);
                played.extend(out);
            }
            let played: Vec<_> = played.iter().step_by(AUDIO_CHANNELS).copied().collect();
            let end = 3 * 480 + left;
            assert!(played[FADE..end].iter().all(|s| *s == 0.5), "{left}");
            assert!(played[end..].is_sorted_by(|a, b| a >= b), "{left}");
            assert!(
                played.windows(2).all(|w| (w[0] - w[1]).abs() < 0.01),
                "{left}"
            );
            assert!(played[end + FADE..].iter().all(|s| *s == 0.0), "{left}");
        }
    }

    #[test]
    fn excess_is_skipped() {
        let (mut buffer, mut now) = (AudioBuffer::default(), Instant::now());
        // A burst: 100 ms arrives at once.
        for _ in 0..10 {
            buffer.push(&[0.5; AUDIO_FRAME * AUDIO_CHANNELS], now);
        }
        for _ in 0..200 {
            step(&mut buffer, &mut now, Duration::ZERO);
        }
        // Back to about the target (15 ms), plus the packet that just arrived.
        assert!(buffer.len() <= 15 * MS + AUDIO_FRAME, "{}", buffer.len());
    }
}
