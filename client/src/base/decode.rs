//! HEVC decoding with FFmpeg's libavcodec, on the GPU when there's a hardware decoder.

use crate::*;
use ffmpeg_sys_next::{self as ff, AVColorRange, AVColorSpace, AVPixelFormat};
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr,
};

/// Hardware decoders tried by `--hwdec auto`, best first, as FFmpeg device type names.
#[cfg(windows)]
const AUTO: &[&str] = &["d3d11va", "dxva2"];
#[cfg(target_os = "macos")]
const AUTO: &[&str] = &["videotoolbox"];
// CUDA first: on NVIDIA, VA-API is a translation layer (nvidia-vaapi-driver) that took
// 5.4 ms per 1080p frame where CUDA took 1.3 ms. Without an NVIDIA GPU it fails at once.
// But VA-API first where Intel's or AMD's GPU draws the window (see `drawn_by`).
#[cfg(not(any(windows, target_os = "macos")))]
const AUTO: &[&str] = &["cuda", "vaapi", "vulkan"];

/// Whether `--hwdec auto` tries VA-API first.
static VAAPI_FIRST: AtomicBool = AtomicBool::new(false);

/// The window is drawn by the OpenGL of `vendor`: decode on the same GPU, so that pictures
/// can stay there.
pub fn drawn_by(vendor: &str) {
    let mesa_hardware = ["Intel", "AMD"].iter().any(|v| vendor.starts_with(v));
    VAAPI_FIRST.store(mesa_hardware, Ordering::Relaxed);
}

/// Turns an FFmpeg return code into an error if it is one.
pub fn check(code: c_int, what: &str) -> Result<()> {
    if code >= 0 {
        return Ok(());
    }
    let mut msg = [0 as c_char; 128];
    unsafe { ff::av_strerror(code, msg.as_mut_ptr(), msg.len()) };
    let msg = unsafe { CStr::from_ptr(msg.as_ptr()) }.to_string_lossy();
    bail!("{what}: {msg}")
}

/// Whether pictures decoded with CUDA, VA-API or D3D11VA stay on the GPU, for the window to
/// take them from there (see [`Interop`], [`Dmabufs`] and, on Windows, `DxInterop`). That
/// stops for good if it can't.
pub static KEEP_ON_GPU: AtomicBool = AtomicBool::new(true);

pub struct Decoder {
    ctx: *mut ff::AVCodecContext,
    packet: *mut ff::AVPacket,
    frame: *mut ff::AVFrame,
    /// The current frame's bitstream, with the zeroed padding FFmpeg requires.
    input: Vec<u8>,
}

// SAFETY: FFmpeg contexts may move between threads; this one is only used through
// `&mut self`.
unsafe impl Send for Decoder {}

impl Decoder {
    /// `hwdec` is "auto", "none" or an FFmpeg device type name such as "vaapi".
    pub fn new(hwdec: &str) -> Result<Self> {
        unsafe {
            // Lost frames make FFmpeg log every missing reference; the stats count them instead.
            ff::av_log_set_level(ff::AV_LOG_FATAL);
            let codec = ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_HEVC);
            ensure!(!codec.is_null(), "this FFmpeg build has no HEVC decoder");

            let mut dec = Self {
                ctx: ff::avcodec_alloc_context3(codec),
                packet: ff::av_packet_alloc(),
                frame: ff::av_frame_alloc(),
                input: Vec::new(),
            };
            ensure!(
                !dec.ctx.is_null() && !dec.packet.is_null() && !dec.frame.is_null(),
                "out of memory"
            );

            // Output each frame as soon as it's decoded. Frame threading would hold back
            // one frame per thread; slice threading only speeds up software decoding.
            let ctx = &mut *dec.ctx;
            ctx.thread_type = ff::FF_THREAD_SLICE;
            ctx.thread_count = 0;
            ctx.flags |= ff::AV_CODEC_FLAG_LOW_DELAY as c_int;
            // Keep decoding when a reference frame was lost. Otherwise FFmpeg rejects
            // every frame after a loss until the next keyframe, and the sharer repairs
            // losses without one if it can.
            ctx.flags |= ff::AV_CODEC_FLAG_OUTPUT_CORRUPT as c_int;

            let candidates = match hwdec {
                "auto" if VAAPI_FIRST.load(Ordering::Relaxed) => {
                    let mut auto = AUTO.to_vec();
                    auto.sort_by_key(|&name| name != "vaapi");
                    auto
                }
                "auto" => AUTO.to_vec(),
                "none" => vec![],
                name => vec![name],
            };
            let mut device = None;
            for name in candidates {
                match dec.use_device(codec, name) {
                    std::result::Result::Ok(()) => {
                        device = Some(name);
                        break;
                    }
                    Err(e) if hwdec == "auto" => log::info!("{e:#}"),
                    Err(e) => return Err(e),
                }
            }

            check(
                ff::avcodec_open2(dec.ctx, codec, ptr::null_mut()),
                "opening the HEVC decoder",
            )?;
            match device {
                Some(name) => println!("Decoding on the GPU ({name})"),
                None => println!("Decoding on the CPU"),
            }
            Ok(dec)
        }
    }

    /// Sets up decoding on the hardware device `name`.
    unsafe fn use_device(&mut self, codec: *const ff::AVCodec, name: &str) -> Result<()> {
        unsafe {
            let kind = ff::av_hwdevice_find_type_by_name(CString::new(name)?.as_ptr());
            ensure!(
                kind != ff::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE,
                "unknown hardware decoder {name:?}"
            );
            // The pixel format the decoder outputs when it decodes on this device.
            let format = (0..)
                .map_while(|i| ff::avcodec_get_hw_config(codec, i).as_ref())
                .find(|c| {
                    c.device_type == kind
                        && c.methods & ff::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as c_int != 0
                })
                .with_context(|| format!("FFmpeg can't decode HEVC with {name}"))?
                .pix_fmt;

            let mut device = ptr::null_mut();
            let created =
                ff::av_hwdevice_ctx_create(&mut device, kind, ptr::null(), ptr::null_mut(), 0);
            check(created, &format!("{name} is unavailable"))?;

            let ctx = &mut *self.ctx;
            ctx.hw_device_ctx = device; // freed with the context
            if [
                ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                ff::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
            ]
            .contains(&kind)
            {
                // It has a fixed number of pictures to decode into, and the window keeps
                // one, with the next one waiting.
                ctx.extra_hw_frames = 2;
            }
            ctx.opaque = format as isize as *mut c_void; // for `get_format`
            ctx.get_format = Some(get_format);
            Ok(())
        }
    }

    /// Forgets everything decoded, for a keyframe to start from. Without this, FFmpeg
    /// rejects it if the last one before it was lost: frames after that one had it make
    /// up the missing one, and two can't have the same number.
    pub fn restart(&mut self) {
        unsafe { ff::avcodec_flush_buffers(self.ctx) };
    }

    /// Decodes one frame of the stream. It's kept to predict others from, but there's no
    /// picture of it unless it's to be shown.
    pub fn decode(&mut self, data: &[u8], show: bool) -> Result<Decoded> {
        // The bitstream reader may read a little past the end; that must be zeroes.
        self.input.clear();
        self.input.extend_from_slice(data);
        self.input
            .resize(data.len() + ff::AV_INPUT_BUFFER_PADDING_SIZE as usize, 0);

        unsafe {
            let packet = &mut *self.packet;
            (packet.data, packet.size) = (self.input.as_mut_ptr(), data.len().try_into()?);
            // Not reference-counted, so FFmpeg copies what it keeps.
            let sent = ff::avcodec_send_packet(self.ctx, self.packet);
            (packet.data, packet.size) = (ptr::null_mut(), 0);
            check(sent, "decoding")?;

            let mut decoded = Decoded::Nothing;
            loop {
                match ff::avcodec_receive_frame(self.ctx, self.frame) {
                    0 if show => decoded = Decoded::Picture(self.take_frame()?),
                    0 => {
                        ff::av_frame_unref(self.frame);
                        decoded = Decoded::Hidden;
                    }
                    e if e == ff::AVERROR(ff::EAGAIN as c_int) || e == ff::AVERROR_EOF => {
                        return Ok(decoded);
                    }
                    e => check(e, "decoding")?,
                }
            }
        }
    }

    /// Moves the decoded frame into a [`Picture`], downloading it from the GPU unless the
    /// window can take it from there.
    unsafe fn take_frame(&mut self) -> Result<Picture> {
        unsafe {
            let picture = Picture(ff::av_frame_alloc(), None);
            ensure!(!picture.0.is_null(), "out of memory");
            ff::av_frame_move_ref(picture.0, self.frame);
            let keep = KEEP_ON_GPU.load(Ordering::Relaxed);
            // (Direct3D's pictures go to the window only as NV12, not 4:4:4.)
            let nv12 = || {
                picture
                    .format()
                    .is_ok_and(|f| f == AVPixelFormat::AV_PIX_FMT_NV12)
            };
            match picture.gpu() {
                None => Ok(picture),
                Some(Gpu::Vaapi) if keep => Ok(picture.with_export()),
                Some(Gpu::Cuda) if keep => Ok(picture),
                Some(Gpu::D3d11) if keep && nv12() => Ok(picture),
                Some(_) => picture.download(),
            }
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            ff::av_frame_free(&mut self.frame);
            ff::av_packet_free(&mut self.packet);
            ff::avcodec_free_context(&mut self.ctx);
        }
    }
}

/// Picks the hardware format chosen in [`Decoder::use_device`], or decodes in software
/// when the GPU can't decode this stream (many can't do 4:4:4).
unsafe extern "C" fn get_format(
    ctx: *mut ff::AVCodecContext,
    formats: *const AVPixelFormat,
) -> AVPixelFormat {
    unsafe {
        let wanted = (*ctx).opaque as isize as i32;
        let mut software = AVPixelFormat::AV_PIX_FMT_NONE;
        let mut format = formats;
        while *format != AVPixelFormat::AV_PIX_FMT_NONE {
            if *format as i32 == wanted {
                return *format;
            }
            let hardware = ff::av_pix_fmt_desc_get(*format)
                .as_ref()
                .is_none_or(|d| d.flags & ff::AV_PIX_FMT_FLAG_HWACCEL as u64 != 0);
            if !hardware && software == AVPixelFormat::AV_PIX_FMT_NONE {
                software = *format;
            }
            format = format.add(1);
        }
        eprintln!("The GPU can't decode this stream; decoding on the CPU");
        software
    }
}

/// What came of a frame.
pub enum Decoded {
    Picture(Picture),
    /// There's one, but it isn't to be shown.
    Hidden,
    Nothing,
}

/// Where a picture on the GPU is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gpu {
    Cuda,
    Vaapi,
    D3d11,
    Other,
}

/// A decoded picture: in system memory, or on the GPU (see [`Picture::gpu`]); with its
/// planes as DMA-BUFs if the decoding thread exported them (see [`Picture::exported`]).
pub struct Picture(*mut ff::AVFrame, Option<Box<Picture>>);

// SAFETY: the frame's buffers are reference-counted and never written to once decoded.
unsafe impl Send for Picture {}

impl Drop for Picture {
    fn drop(&mut self) {
        unsafe { ff::av_frame_free(&mut self.0) }
    }
}

impl Picture {
    fn frame(&self) -> &ff::AVFrame {
        unsafe { &*self.0 }
    }

    pub fn size(&self) -> (i32, i32) {
        (self.frame().width, self.frame().height)
    }

    /// The frames context of a picture on the GPU.
    fn frames(&self) -> Option<&ff::AVHWFramesContext> {
        let frames = self.frame().hw_frames_ctx;
        // SAFETY: a frames context holds an `AVHWFramesContext`, kept as long as the frame.
        (!frames.is_null()).then(|| unsafe { &*(*frames).data.cast::<ff::AVHWFramesContext>() })
    }

    /// Where it is, if it's on the GPU.
    pub fn gpu(&self) -> Option<Gpu> {
        self.frames()?;
        Some(match self.frame().format {
            f if f == AVPixelFormat::AV_PIX_FMT_CUDA as c_int => Gpu::Cuda,
            f if f == AVPixelFormat::AV_PIX_FMT_VAAPI as c_int => Gpu::Vaapi,
            f if f == AVPixelFormat::AV_PIX_FMT_D3D11 as c_int => Gpu::D3d11,
            _ => Gpu::Other,
        })
    }

    /// The CUDA device that a picture on the GPU is on.
    pub fn cuda_device(&self) -> Option<*mut ff::AVBufferRef> {
        let frames = self.frames()?;
        (self.gpu() == Some(Gpu::Cuda)).then_some(frames.device_ref)
    }

    /// The D3D11 device that a picture on the GPU is on.
    #[cfg(windows)]
    pub fn d3d11_device(&self) -> Option<*mut ff::AVBufferRef> {
        let frames = self.frames()?;
        (self.gpu() == Some(Gpu::D3d11)).then_some(frames.device_ref)
    }

    /// The texture array that a D3D11 picture is in, and its slice.
    #[cfg(windows)]
    pub fn d3d11_texture(&self) -> Option<(*mut c_void, u32)> {
        let frame = self.frame();
        let index = frame.data[1] as usize as u32;
        (self.gpu() == Some(Gpu::D3d11)).then_some((frame.data[0].cast(), index))
    }

    /// A VA-API picture's planes as DMA-BUFs, once it's decoded: a picture whose data is an
    /// `AVDRMFrameDescriptor` (see [`Picture::dmabufs`]).
    pub fn export(&self) -> Result<Picture> {
        unsafe {
            let exported = Picture(ff::av_frame_alloc(), None);
            ensure!(!exported.0.is_null(), "out of memory");
            (*exported.0).format = AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int;
            let flags = ff::AV_HWFRAME_MAP_READ as c_int;
            check(
                ff::av_hwframe_map(exported.0, self.0, flags),
                "exporting the picture's planes",
            )?;
            Ok(exported)
        }
    }

    /// Exports its planes now, for the window to take, if it can (else the window tries,
    /// and says why it can't). Exporting waits until the picture is decoded: this way the
    /// decoding thread does, not the window's (2.5 ms a 1080p frame on a Comet Lake laptop).
    fn with_export(mut self) -> Self {
        self.1 = self.export().ok().map(Box::new);
        self
    }

    /// Its planes as DMA-BUFs, if the decoding thread exported them (see [`Picture::export`]).
    pub fn exported(&self) -> Option<&Picture> {
        self.1.as_deref()
    }

    /// What [`Picture::export`] made: its `AVDRMFrameDescriptor`.
    pub fn dmabufs(&self) -> Option<*const c_void> {
        let frame = self.frame();
        let exported = frame.format == AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int;
        (exported && !frame.data[0].is_null()).then_some(frame.data[0].cast())
    }

    /// Plane `i` of a picture on the GPU, of `rows` rows of `bytes` each.
    pub fn gpu_plane(&self, i: usize, rows: i32, bytes: i32) -> GpuPlane {
        let frame = self.frame();
        GpuPlane {
            address: frame.data[i] as u64,
            pitch: frame.linesize[i].max(0) as usize,
            bytes: bytes.max(0) as usize,
            rows: rows.max(0) as usize,
        }
    }

    /// A copy in system memory of a picture on the GPU.
    pub fn download(&self) -> Result<Picture> {
        unsafe {
            let picture = Picture(ff::av_frame_alloc(), None);
            ensure!(!picture.0.is_null(), "out of memory");
            let downloaded = ff::av_hwframe_transfer_data(picture.0, self.0, 0);
            check(downloaded, "downloading the frame from the GPU")?;
            ff::av_frame_copy_props(picture.0, self.0);
            Ok(picture)
        }
    }

    /// The format of its planes (on the GPU too).
    pub fn format(&self) -> Result<AVPixelFormat> {
        let format = match self.frames() {
            Some(frames) => frames.sw_format as c_int,
            None => self.frame().format,
        };
        ensure!(
            (0..AVPixelFormat::AV_PIX_FMT_NB as c_int).contains(&format),
            "invalid pixel format {format}"
        );
        // SAFETY: in range, and FFmpeg pixel formats are numbered without gaps.
        Ok(unsafe { std::mem::transmute::<c_int, AVPixelFormat>(format) })
    }

    pub fn colors(&self) -> (AVColorSpace, AVColorRange) {
        (self.frame().colorspace, self.frame().color_range)
    }

    /// Plane `i` of a picture in system memory, `rows` rows of `row_bytes` each, and the
    /// distance between rows.
    pub fn plane(&self, i: usize, rows: i32, row_bytes: i32) -> Result<(&[u8], i32)> {
        let (data, stride) = (self.frame().data[i], self.frame().linesize[i]);
        ensure!(self.frames().is_none(), "the picture is on the GPU");
        ensure!(
            !data.is_null() && rows > 0 && stride >= row_bytes,
            "unexpected frame layout"
        );
        let len = (stride * (rows - 1) + row_bytes) as usize;
        Ok((unsafe { std::slice::from_raw_parts(data, len) }, stride))
    }
}
