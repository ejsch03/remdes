//! The video encoder: NVENC on NVIDIA GPUs, VA-API on others (Intel's and AMD's, on Linux).
//! Both encode HEVC in the same ultra-low-latency way, straight from a texture on the GPU.

pub mod references;

use crate::nvenc;
#[cfg(target_os = "linux")]
use crate::vaapi;
use anyhow::Result;
use std::time::Duration;

pub use nvenc::BufferFormat;
#[cfg(target_os = "linux")]
use std::sync::Arc;

/// Encoder settings a session starts with.
#[derive(Clone, Debug)]
pub struct EncoderConfig {
    /// Target bitrate in bits per second; [`Encoder::set_bitrate`] changes it later.
    pub bitrate: u32,
    /// Nominal frame rate; sizes the rate-control buffer.
    pub fps: u32,
    /// From 1 (fastest) to 7 (best quality): NVENC's presets, or as many of VA-API's
    /// quality levels.
    pub preset: u8,
    /// Encode full-resolution color (HEVC 4:4:4) instead of 4:2:0.
    pub yuv444: bool,
    /// Hand frames over once they're all encoded, never slice by slice (see
    /// [`Out::early`]).
    pub whole_frames: bool,
}

/// Slices per frame, which decoders can work on in parallel; NVENC can hand each over as
/// it's done (see [`Out::early`]).
pub const SLICES: u32 = 4;

/// Where an encoder puts the frame it encodes.
pub trait Out {
    /// The frame, empty to begin with; the encoder adds to it.
    fn frame(&mut self) -> &mut Vec<u8>;

    /// What [`Out::frame`] has is the start of the frame as it will be, which is predicted
    /// from `depth` frames before: it may go out while the rest is encoded. Called again as
    /// more is there.
    fn early(&mut self, depth: u8) {
        let _ = depth;
    }

    /// What [`Out::early`] offered isn't the start of the frame after all (or it's
    /// predicted otherwise): the frame mustn't reach anyone who got some of that.
    fn spoiled(&mut self) {}
}

/// All at once.
impl Out for Vec<u8> {
    fn frame(&mut self) -> &mut Vec<u8> {
        self
    }
}

/// The bitrate rises by at least one part in this many at a time.
pub const LEAST_RISE: u32 = 50;

/// The smallest picture encoded: NVENC takes none much smaller (129x33 on an RTX 3070).
const LEAST_SIZE: (u32, u32) = (192, 128);

/// The size of the picture a `width`x`height` frame is encoded in. 4:2:0 video needs even
/// dimensions, so an odd edge row or column is cropped; small windows get a black border.
pub fn picture_size(width: u32, height: u32) -> (u32, u32) {
    (
        (width & !1).max(LEAST_SIZE.0),
        (height & !1).max(LEAST_SIZE.1),
    )
}

/// Reference frames an encoder keeps when it can be told to stop predicting from some: a
/// loss can be repaired as long as a frame older than it is still among them. As many as
/// HEVC level 5.1 allows for the picture size (more would need level 6, which many
/// decoders lack): 15 up to 1080p, which last 250 ms at 60 fps, down to 5 at 4K.
pub fn references_kept(width: u32, height: u32) -> u32 {
    // Level 5.1's maximum luma picture size, and the DPB sizes of HEVC table A.4.2.
    const MAX_LUMA_PS: u64 = 8_912_896;
    let dpb_size = match u64::from(width) * u64::from(height) {
        size if size <= MAX_LUMA_PS / 4 => 16,
        size if size <= MAX_LUMA_PS / 2 => 12,
        size if size <= MAX_LUMA_PS * 3 / 4 => 8,
        _ => 6,
    };
    // The picture being decoded takes a place too.
    dpb_size - 1
}

/// The GPU, and the graphics API the input frames live in.
#[derive(Clone)]
pub enum Device {
    /// An `ID3D11Device`, for NVENC.
    #[cfg(windows)]
    DirectX(*mut std::ffi::c_void),
    /// The OpenGL context current on the calling thread, for NVENC. Calls may come from
    /// other threads, with other contexts current that share its textures.
    #[cfg(target_os = "linux")]
    OpenGl,
    /// A GPU with a VA-API driver, with the OpenGL contexts as above on it.
    #[cfg(target_os = "linux")]
    Vaapi(Arc<vaapi::Device>),
}

/// The texture an encoder reads each frame from.
#[derive(Clone, Copy)]
pub enum Input {
    /// An `ID3D11Texture2D` on the session's device.
    #[cfg(windows)]
    DirectX(*mut std::ffi::c_void),
    /// A `GL_TEXTURE_2D` in the session's context.
    #[cfg(target_os = "linux")]
    OpenGl(u32),
}

/// What an encoder reads, and must let go of (see [`Encoder::rest`]) before it's gone.
#[derive(Clone)]
pub struct Source {
    /// The GPU it's on.
    pub device: Device,
    pub input: Input,
    /// Its bytes' order, as NVENC calls it. (VA-API reads OpenGL textures, which are RGBA.)
    pub format: BufferFormat,
    pub size: (u32, u32),
}

// SAFETY: D3D11 devices and their textures may be used from any thread, and encoders are
// opened elsewhere only while what they read is kept (see `Renditions`).
#[cfg(windows)]
unsafe impl Send for Source {}

/// One encoding session of an HEVC stream.
pub enum Encoder {
    Nvenc(nvenc::Encoder),
    #[cfg(target_os = "linux")]
    Vaapi(Box<vaapi::Encoder>),
}

/// Calls the same on whichever encoder it is.
macro_rules! either {
    ($encoder:expr, $e:ident => $call:expr) => {
        match $encoder {
            Encoder::Nvenc($e) => $call,
            #[cfg(target_os = "linux")]
            Encoder::Vaapi($e) => $call,
        }
    };
}

impl Encoder {
    /// Opens a session on the source's GPU. That may take long (about 160 ms with NVENC on
    /// Linux), and so may closing it: see [`Encoder::reuse`].
    pub fn new(source: &Source, cfg: &EncoderConfig) -> Result<Self> {
        match &source.device {
            #[cfg(target_os = "linux")]
            Device::Vaapi(_) => Ok(Self::Vaapi(Box::new(vaapi::Encoder::new(source, cfg)?))),
            #[allow(unreachable_patterns)]
            _ => Ok(Self::Nvenc(nvenc::Encoder::new(source, cfg)?)),
        }
    }

    /// How large pictures may be, in all.
    pub fn room(&self) -> u64 {
        either!(self, e => e.room())
    }

    /// Whether [`Encoder::reuse`] will do for this.
    pub fn fits(&self, source: &Source, cfg: &EncoderConfig) -> bool {
        match (self, &source.device) {
            #[cfg(target_os = "linux")]
            (Self::Vaapi(e), Device::Vaapi(device)) => e.fits(device, cfg),
            #[cfg(target_os = "linux")]
            (Self::Vaapi(_), _) | (_, Device::Vaapi(_)) => false,
            (Self::Nvenc(e), _) => e.fits(source, cfg),
        }
    }

    /// Lets go of what it reads, until it's reused.
    pub fn rest(&mut self) -> Result<()> {
        either!(self, e => e.rest())
    }

    /// Lets go of the picture the last frame was encoded from: call it once that frame was
    /// sent, before the picture is drawn into again (see `nvenc::Encoder::release`).
    pub fn release(&mut self) -> Result<()> {
        match self {
            Self::Nvenc(e) => e.release(),
            // (It converts the texture into pictures of its own first.)
            #[cfg(target_os = "linux")]
            Self::Vaapi(_) => Ok(()),
        }
    }

    /// Encodes something else from now on (on the same device), starting with a keyframe.
    pub fn reuse(&mut self, source: &Source, cfg: &EncoderConfig) -> Result<()> {
        either!(self, e => e.reuse(source, cfg))
    }

    /// The time each frame's share of the bitrate is meant for.
    pub fn frame_time(&self) -> Duration {
        either!(self, e => e.frame_time())
    }

    /// The average QP of the last frame: 0 (perfect) to 51.
    pub fn qp(&self) -> u32 {
        either!(self, e => e.qp())
    }

    /// Changes the bitrate from the next frame on, without a keyframe. Keeps the old one
    /// if the GPU can't. `max` is the most it will ever be.
    pub fn set_bitrate(&mut self, bitrate: u32, max: u32) {
        either!(self, e => e.set_bitrate(bitrate, max))
    }

    /// Makes the next frame a keyframe (for a viewer that joins or loses sync).
    pub fn request_keyframe(&mut self) {
        either!(self, e => e.request_keyframe())
    }

    /// Stops predicting from frames `first..=last`, which viewers lost, and from what was
    /// built on them; the next frame is predicted from an older one. Returns whether that
    /// repairs the stream, or it takes a keyframe.
    pub fn invalidate(&mut self, first: u32, last: u32) -> Result<bool> {
        either!(self, e => e.invalidate(first, last))
    }

    /// Encodes the texture's current contents into `out`, as frame `id` (the id the
    /// viewer will know it by). Then [`Encoder::release`].
    ///
    /// Returns how many frames back it's predicted from (0 makes it a keyframe), see
    /// [`PacketHeader::depth`](common::proto::PacketHeader::depth), or `None` if the
    /// encoder produced no output.
    pub fn encode(&mut self, out: &mut impl Out, id: u32) -> Result<Option<u8>> {
        match self {
            Self::Nvenc(e) => e.encode(out, id),
            #[cfg(target_os = "linux")]
            Self::Vaapi(e) => e.encode(out.frame(), id),
        }
    }
}
