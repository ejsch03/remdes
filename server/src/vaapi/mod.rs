//! Minimal wrapper around VA-API, the video acceleration API of Intel's and AMD's GPUs
//! (and others with a VA-API driver) on Linux.
//!
//! Encodes HEVC as `nvenc` does: one endless run of predicted frames, at a constant bitrate
//! with a one-frame buffer that may change from any frame to the next, and frames predicted
//! from an older one once viewers lose some. VA-API leaves more of that to the program than
//! NVENC: the stream's headers ([`headers`]), which pictures decoders keep and which each
//! frame is predicted from, and turning the captured RGB into YUV ([`convert`]), which a
//! compute shader does straight into the driver's pictures.

#[allow(
    non_upper_case_globals,
    non_camel_case_types,
    non_snake_case,
    dead_code,
    unused_imports,
    unsafe_op_in_unsafe_fn,
    clippy::all
)]
mod sys;

mod convert;
mod headers;

use crate::encoder::{
    EncoderConfig, Input, LEAST_RISE, SLICES, Source, references::References, references_kept,
};
use crate::screencast::{DmaBuf, Images, Plane};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use common::SECOND;
use convert::Converter;
use glow::HasContext;
use headers::{INIT_QP, SLICE_B, Sequence, Slice};
use std::{
    collections::VecDeque,
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    fs::File,
    mem,
    num::NonZeroU32,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, OnceLock},
    time::Duration,
};

type Display = sys::VADisplay;
type Status = sys::VAStatus;
type Id = sys::VAGenericID;

/// The functions of libva and libva-drm the encoder uses.
struct Lib {
    get_display_drm: unsafe extern "C" fn(c_int) -> Display,
    initialize: unsafe extern "C" fn(Display, *mut c_int, *mut c_int) -> Status,
    terminate: unsafe extern "C" fn(Display) -> Status,
    error_str: unsafe extern "C" fn(Status) -> *const c_char,
    set_info_callback: unsafe extern "C" fn(
        Display,
        sys::VAMessageCallback,
        *mut c_void,
    ) -> sys::VAMessageCallback,
    query_vendor_string: unsafe extern "C" fn(Display) -> *const c_char,
    max_num_entrypoints: unsafe extern "C" fn(Display) -> c_int,
    query_config_entrypoints:
        unsafe extern "C" fn(Display, sys::VAProfile, *mut sys::VAEntrypoint, *mut c_int) -> Status,
    get_config_attributes: unsafe extern "C" fn(
        Display,
        sys::VAProfile,
        sys::VAEntrypoint,
        *mut sys::VAConfigAttrib,
        c_int,
    ) -> Status,
    create_config: unsafe extern "C" fn(
        Display,
        sys::VAProfile,
        sys::VAEntrypoint,
        *mut sys::VAConfigAttrib,
        c_int,
        *mut Id,
    ) -> Status,
    destroy_config: unsafe extern "C" fn(Display, Id) -> Status,
    create_surfaces: unsafe extern "C" fn(
        Display,
        c_uint,
        c_uint,
        c_uint,
        *mut Id,
        c_uint,
        *mut sys::VASurfaceAttrib,
        c_uint,
    ) -> Status,
    destroy_surfaces: unsafe extern "C" fn(Display, *mut Id, c_int) -> Status,
    create_context:
        unsafe extern "C" fn(Display, Id, c_int, c_int, c_int, *mut Id, c_int, *mut Id) -> Status,
    destroy_context: unsafe extern "C" fn(Display, Id) -> Status,
    create_buffer: unsafe extern "C" fn(
        Display,
        Id,
        sys::VABufferType,
        c_uint,
        c_uint,
        *mut c_void,
        *mut Id,
    ) -> Status,
    destroy_buffer: unsafe extern "C" fn(Display, Id) -> Status,
    map_buffer: unsafe extern "C" fn(Display, Id, *mut *mut c_void) -> Status,
    unmap_buffer: unsafe extern "C" fn(Display, Id) -> Status,
    begin_picture: unsafe extern "C" fn(Display, Id, Id) -> Status,
    render_picture: unsafe extern "C" fn(Display, Id, *mut Id, c_int) -> Status,
    end_picture: unsafe extern "C" fn(Display, Id) -> Status,
    sync_surface: unsafe extern "C" fn(Display, Id) -> Status,
    export_surface_handle: unsafe extern "C" fn(Display, Id, u32, u32, *mut c_void) -> Status,
}

/// Reinterprets a symbol's address as the function it is.
///
/// # Safety
/// `F` must be the function's signature.
unsafe fn function<F: Copy>(address: *mut c_void) -> F {
    unsafe { mem::transmute_copy(&address) }
}

impl Lib {
    fn load() -> Result<Self> {
        let open = |name: &CStr| {
            // SAFETY: the libraries are never unloaded.
            let lib = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW) };
            ensure!(
                !lib.is_null(),
                "{} not found (VA-API's libva)",
                name.to_string_lossy()
            );
            Ok(lib)
        };
        let (va, drm) = (open(c"libva.so.2")?, open(c"libva-drm.so.2")?);
        let find = |lib: *mut c_void, name: &CStr| {
            let f = unsafe { libc::dlsym(lib, name.as_ptr()) };
            ensure!(!f.is_null(), "libva lacks {}", name.to_string_lossy());
            Ok(f)
        };
        // SAFETY: each signature matches va.h's.
        unsafe {
            Ok(Self {
                get_display_drm: function(find(drm, c"vaGetDisplayDRM")?),
                initialize: function(find(va, c"vaInitialize")?),
                terminate: function(find(va, c"vaTerminate")?),
                error_str: function(find(va, c"vaErrorStr")?),
                set_info_callback: function(find(va, c"vaSetInfoCallback")?),
                query_vendor_string: function(find(va, c"vaQueryVendorString")?),
                max_num_entrypoints: function(find(va, c"vaMaxNumEntrypoints")?),
                query_config_entrypoints: function(find(va, c"vaQueryConfigEntrypoints")?),
                get_config_attributes: function(find(va, c"vaGetConfigAttributes")?),
                create_config: function(find(va, c"vaCreateConfig")?),
                destroy_config: function(find(va, c"vaDestroyConfig")?),
                create_surfaces: function(find(va, c"vaCreateSurfaces")?),
                destroy_surfaces: function(find(va, c"vaDestroySurfaces")?),
                create_context: function(find(va, c"vaCreateContext")?),
                destroy_context: function(find(va, c"vaDestroyContext")?),
                create_buffer: function(find(va, c"vaCreateBuffer")?),
                destroy_buffer: function(find(va, c"vaDestroyBuffer")?),
                map_buffer: function(find(va, c"vaMapBuffer")?),
                unmap_buffer: function(find(va, c"vaUnmapBuffer")?),
                begin_picture: function(find(va, c"vaBeginPicture")?),
                render_picture: function(find(va, c"vaRenderPicture")?),
                end_picture: function(find(va, c"vaEndPicture")?),
                sync_surface: function(find(va, c"vaSyncSurface")?),
                export_surface_handle: function(find(va, c"vaExportSurfaceHandle")?),
            })
        }
    }

    /// Turns a failed status into an error.
    fn check(&self, status: Status, what: &str) -> Result<()> {
        if status == sys::VA_STATUS_SUCCESS as Status {
            return Ok(());
        }
        let why = unsafe { (self.error_str)(status) };
        let why = (!why.is_null()).then(|| unsafe { CStr::from_ptr(why) }.to_string_lossy());
        bail!("{what} failed: {} ({status:#x})", why.unwrap_or_default())
    }
}

/// libva, loaded once.
fn lib() -> Result<&'static Lib> {
    static LIB: OnceLock<Result<Lib, String>> = OnceLock::new();
    LIB.get_or_init(|| Lib::load().map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow!("{e}"))
}

/// What the driver says of encoding one profile; `None` where it says nothing.
#[derive(Clone, Copy, Debug, Default)]
struct Attributes {
    rate_control: Option<u32>,
    packed_headers: Option<u32>,
    max_refs: Option<u32>,
    max_slices: Option<u32>,
    prediction: Option<u32>,
    features: Option<u32>,
    block_sizes: Option<u32>,
    quality_range: Option<u32>,
    max_size: (Option<u32>, Option<u32>),
    tolerance: Option<u32>,
}

/// A profile the GPU encodes, and how.
#[derive(Clone, Copy, Debug)]
struct Entry {
    profile: sys::VAProfile,
    entrypoint: sys::VAEntrypoint,
    attributes: Attributes,
}

/// A GPU, through its VA-API driver.
pub struct Device {
    lib: &'static Lib,
    display: Display,
    /// The render node the display is on; closed after it.
    _node: File,
    path: PathBuf,
    /// The driver's name for itself.
    vendor: String,
    /// What it can encode: Main, then Main 4:4:4.
    entries: [Option<Entry>; 2],
    /// How encoders draw into its pictures; set once OpenGL is on the same GPU.
    images: Option<Images>,
}

// SAFETY: VA-API drivers take calls on one display from any thread; each encoder's own
// calls never overlap (`&mut self`).
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Device {
    /// The GPU of a render node (such as /dev/dri/renderD128), if it can encode HEVC.
    pub fn open(path: &Path) -> Result<Self> {
        let lib = lib()?;
        let node = File::options()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        let display = unsafe { (lib.get_display_drm)(node.as_raw_fd()) };
        ensure!(!display.is_null(), "VA-API can't use {}", path.display());
        let mut device = Self {
            lib,
            display,
            _node: node,
            path: path.to_owned(),
            vendor: String::new(),
            entries: [None, None],
            images: None,
        };
        // libva's chatter on starting goes nowhere; its errors still go to stderr.
        unsafe { (lib.set_info_callback)(display, None, ptr::null_mut()) };
        let (mut major, mut minor) = (0, 0);
        let status = unsafe { (lib.initialize)(display, &mut major, &mut minor) };
        lib.check(status, "vaInitialize")
            .with_context(|| format!("no VA-API driver for {}", path.display()))?;
        let vendor = unsafe { (lib.query_vendor_string)(display) };
        if !vendor.is_null() {
            device.vendor = unsafe { CStr::from_ptr(vendor) }
                .to_string_lossy()
                .trim()
                .into();
        }

        device.entries = [
            device.entry(sys::VAProfile_VAProfileHEVCMain)?,
            device.entry(sys::VAProfile_VAProfileHEVCMain444)?,
        ];
        let name = format!("{} ({})", path.display(), device.vendor);
        let main = device.entries[0].with_context(|| format!("{name} can't encode HEVC"))?;
        let needed = sys::VA_ENC_PACKED_HEADER_SEQUENCE | sys::VA_ENC_PACKED_HEADER_SLICE;
        ensure!(
            main.attributes.packed_headers.unwrap_or(0) & needed == needed,
            "{name} can't take the stream's headers from the encoder; its driver may be too old"
        );
        Ok(device)
    }

    /// How it encodes `profile`, if it does at a constant bitrate.
    fn entry(&self, profile: sys::VAProfile) -> Result<Option<Entry>> {
        let lib = self.lib;
        let most = unsafe { (lib.max_num_entrypoints)(self.display) }.max(1);
        let mut list = vec![0; most as usize];
        let mut count = 0;
        let status = unsafe {
            (lib.query_config_entrypoints)(self.display, profile, list.as_mut_ptr(), &mut count)
        };
        if status == sys::VA_STATUS_ERROR_UNSUPPORTED_PROFILE as Status {
            return Ok(None);
        }
        lib.check(status, "vaQueryConfigEntrypoints")?;
        let list = &list[..(count.max(0) as usize).min(list.len())];
        // Low power where there's both: the fixed-function encoder, faster than the other
        // (which runs partly on the shaders) and as good for this.
        let entrypoints = [
            sys::VAEntrypoint_VAEntrypointEncSliceLP,
            sys::VAEntrypoint_VAEntrypointEncSlice,
        ];
        for entrypoint in entrypoints.into_iter().filter(|e| list.contains(e)) {
            let attributes = self.attributes(profile, entrypoint)?;
            if attributes.rate_control.unwrap_or(0) & sys::VA_RC_CBR != 0 {
                return Ok(Some(Entry {
                    profile,
                    entrypoint,
                    attributes,
                }));
            }
        }
        Ok(None)
    }

    fn attributes(
        &self,
        profile: sys::VAProfile,
        entrypoint: sys::VAEntrypoint,
    ) -> Result<Attributes> {
        use sys::*;
        let types = [
            VAConfigAttribType_VAConfigAttribRateControl,
            VAConfigAttribType_VAConfigAttribEncPackedHeaders,
            VAConfigAttribType_VAConfigAttribEncMaxRefFrames,
            VAConfigAttribType_VAConfigAttribEncMaxSlices,
            VAConfigAttribType_VAConfigAttribPredictionDirection,
            VAConfigAttribType_VAConfigAttribEncHEVCFeatures,
            VAConfigAttribType_VAConfigAttribEncHEVCBlockSizes,
            VAConfigAttribType_VAConfigAttribEncQualityRange,
            VAConfigAttribType_VAConfigAttribMaxPictureWidth,
            VAConfigAttribType_VAConfigAttribMaxPictureHeight,
            VAConfigAttribType_VAConfigAttribFrameSizeToleranceSupport,
        ];
        let mut list = types.map(|type_| VAConfigAttrib { type_, value: 0 });
        let status = unsafe {
            (self.lib.get_config_attributes)(
                self.display,
                profile,
                entrypoint,
                list.as_mut_ptr(),
                list.len() as c_int,
            )
        };
        self.lib.check(status, "vaGetConfigAttributes")?;
        let [a, b, c, d, e, f, g, h, i, j, k] =
            list.map(|a| (a.value != VA_ATTRIB_NOT_SUPPORTED).then_some(a.value));
        Ok(Attributes {
            rate_control: a,
            packed_headers: b,
            max_refs: c,
            max_slices: d,
            prediction: e,
            features: f,
            block_sizes: g,
            quality_range: h,
            max_size: (i, j),
            tolerance: k,
        })
    }

    /// Lets encoders draw into its pictures with OpenGL, which must be on the same GPU.
    pub fn attach(&mut self, images: Images) {
        self.images = Some(images);
    }

    /// Says what it is.
    pub fn describe(&self) -> String {
        let full = if self.entries[1].is_some() {
            ", 4:4:4 too"
        } else {
            ""
        };
        format!("{}: {}{full}", self.path.display(), self.vendor)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe { (self.lib.terminate)(self.display) };
    }
}

// DRM's names for the layouts of pictures' planes.
const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*code)
}
const DRM_FORMAT_R8: u32 = fourcc(b"R8  ");
const DRM_FORMAT_GR88: u32 = fourcc(b"GR88");
const DRM_FORMAT_XBGR8888: u32 = fourcc(b"XB24");
const DRM_FORMAT_XYUV8888: u32 = fourcc(b"XYUV");
const DRM_FORMAT_AYUV: u32 = fourcc(b"AYUV");

/// Pictures decoders keep at most. Intel's driver (iHD 26.3) leaves slices out of pictures
/// predicted with 15 or 14 kept, but not with 8.
const MOST_KEPT: u32 = 8;

/// Long before the picture order count outgrows its 32 bits, a keyframe starts it again.
const POC_LIMIT: i32 = 1 << 30;

/// The intra period drivers are told: there's no other keyframe than those asked for.
const INTRA_PERIOD: u32 = u16::MAX as u32;

/// A picture decoders keep to predict from.
#[derive(Clone, Copy)]
struct Kept {
    /// The frame's.
    id: u32,
    poc: i32,
    /// Where it is as decoders will see it.
    surface: Id,
}

/// What depends on the picture's size.
struct Session {
    context: Id,
    /// What the converter writes and the encoder reads.
    input: Id,
    /// Pictures as decoders see them: those kept, and the one being encoded.
    recon: Vec<Id>,
    /// Those of `recon` not kept.
    free: Vec<Id>,
    /// The pictures decoders keep, oldest first.
    kept: VecDeque<Kept>,
    /// Where the stream goes.
    coded: Id,
    /// `input`'s planes, as OpenGL textures.
    images: Vec<*mut c_void>,
    textures: Vec<glow::NativeTexture>,
}

impl Session {
    fn new(
        device: &Device,
        images: &Images,
        gl: &glow::Context,
        config: Id,
        seq: &Sequence,
    ) -> Result<Self> {
        let mut session = Self {
            context: sys::VA_INVALID_ID,
            input: sys::VA_INVALID_SURFACE,
            recon: Vec::new(),
            free: Vec::new(),
            kept: VecDeque::new(),
            coded: sys::VA_INVALID_ID,
            images: Vec::new(),
            textures: Vec::new(),
        };
        match session.make(device, images, gl, config, seq) {
            Ok(()) => Ok(session),
            Err(e) => {
                session.close(device, images, gl);
                Err(e)
            }
        }
    }

    fn make(
        &mut self,
        device: &Device,
        images: &Images,
        gl: &glow::Context,
        config: Id,
        seq: &Sequence,
    ) -> Result<()> {
        let (lib, display) = (device.lib, device.display);
        let usage = sys::VA_SURFACE_ATTRIB_USAGE_HINT_ENCODER;
        self.input = surfaces(
            device,
            seq,
            usage | sys::VA_SURFACE_ATTRIB_USAGE_HINT_EXPORT,
            1,
        )?[0];
        self.recon = surfaces(device, seq, usage, seq.dpb_size)?;
        self.free = self.recon.clone();
        let (width, height) = (seq.coded.0 as c_int, seq.coded.1 as c_int);
        let status = unsafe {
            (lib.create_context)(
                display,
                config,
                width,
                height,
                sys::VA_PROGRESSIVE as c_int,
                self.recon.as_mut_ptr(),
                self.recon.len() as c_int,
                &mut self.context,
            )
        };
        lib.check(status, "vaCreateContext")?;
        // As large as the picture, which no frame comes near.
        let size = width as c_uint * height as c_uint * 3 + (1 << 16);
        let status = unsafe {
            (lib.create_buffer)(
                display,
                self.context,
                sys::VABufferType_VAEncCodedBufferType,
                size,
                1,
                ptr::null_mut(),
                &mut self.coded,
            )
        };
        lib.check(status, "vaCreateBuffer")?;
        self.planes(device, images, gl, seq)
    }

    /// Makes the input's planes textures, to draw into.
    fn planes(
        &mut self,
        device: &Device,
        images: &Images,
        gl: &glow::Context,
        seq: &Sequence,
    ) -> Result<()> {
        let mut desc: sys::VADRMPRIMESurfaceDescriptor = unsafe { mem::zeroed() };
        let status = unsafe {
            (device.lib.export_surface_handle)(
                device.display,
                self.input,
                sys::VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
                sys::VA_EXPORT_SURFACE_WRITE_ONLY | sys::VA_EXPORT_SURFACE_SEPARATE_LAYERS,
                (&raw mut desc).cast(),
            )
        };
        device.lib.check(status, "vaExportSurfaceHandle")?;
        // Ours to close; EGL keeps what it needs of them.
        let objects = &desc.objects[..(desc.num_objects as usize).min(desc.objects.len())];
        let _fds: Vec<OwnedFd> = objects
            .iter()
            .map(|o| unsafe { OwnedFd::from_raw_fd(o.fd) })
            .collect();
        let half = (seq.coded.0.div_ceil(2), seq.coded.1.div_ceil(2));
        // The layout of each plane, as the driver gives it and as OpenGL sees it.
        let expected: &[(&[u32], u32, (u32, u32))] = if seq.yuv444 {
            // Cr, Cb, Y and X in each pixel's bytes: red, green and blue to OpenGL.
            &[(
                &[DRM_FORMAT_XYUV8888, DRM_FORMAT_AYUV],
                DRM_FORMAT_XBGR8888,
                seq.coded,
            )]
        } else {
            &[
                (&[DRM_FORMAT_R8], DRM_FORMAT_R8, seq.coded),
                (&[DRM_FORMAT_GR88], DRM_FORMAT_GR88, half),
            ]
        };
        let layers = &desc.layers[..(desc.num_layers as usize).min(desc.layers.len())];
        ensure!(
            layers.len() == expected.len(),
            "the driver's pictures have {} layers, not {}",
            layers.len(),
            expected.len()
        );
        for (layer, &(given, fourcc, (width, height))) in layers.iter().zip(expected) {
            ensure!(
                given.contains(&layer.drm_format) && layer.num_planes == 1,
                "the driver's pictures are laid out unexpectedly ({:#x} in {} planes)",
                layer.drm_format,
                layer.num_planes
            );
            let object = objects
                .get(layer.object_index[0] as usize)
                .context("the driver's picture lacks a plane")?;
            let image = images.import(&DmaBuf {
                fourcc,
                modifier: object.drm_format_modifier,
                width,
                height,
                planes: vec![Plane {
                    fd: object.fd,
                    offset: layer.offset[0],
                    stride: layer.pitch[0],
                }],
            })?;
            self.images.push(image);
            self.textures.push(images.texture(gl, image)?);
        }
        Ok(())
    }

    /// Lets go of every picture decoders keep, before a keyframe.
    fn forget(&mut self) {
        self.free
            .extend(self.kept.drain(..).map(|kept| kept.surface));
    }

    /// Lets go of everything, in a context of the share group the textures are in.
    fn close(self, device: &Device, images: &Images, gl: &glow::Context) {
        let (lib, display) = (device.lib, device.display);
        unsafe {
            for texture in self.textures {
                gl.delete_texture(texture);
            }
            for image in self.images {
                images.destroy(image);
            }
            if self.coded != sys::VA_INVALID_ID {
                (lib.destroy_buffer)(display, self.coded);
            }
            if self.context != sys::VA_INVALID_ID {
                (lib.destroy_context)(display, self.context);
            }
            let mut all = self.recon;
            if self.input != sys::VA_INVALID_SURFACE {
                all.push(self.input);
            }
            if !all.is_empty() {
                (lib.destroy_surfaces)(display, all.as_mut_ptr(), all.len() as c_int);
            }
        }
    }
}

/// `count` pictures of the sequence's size and chroma.
fn surfaces(device: &Device, seq: &Sequence, usage: u32, count: u32) -> Result<Vec<Id>> {
    let (format, fourcc) = if seq.yuv444 {
        (sys::VA_RT_FORMAT_YUV444, sys::VA_FOURCC_XYUV)
    } else {
        (sys::VA_RT_FORMAT_YUV420, sys::VA_FOURCC_NV12)
    };
    let integer = |type_, value: u32| sys::VASurfaceAttrib {
        type_,
        flags: sys::VA_SURFACE_ATTRIB_SETTABLE,
        value: sys::VAGenericValue {
            type_: sys::VAGenericValueType_VAGenericValueTypeInteger,
            value: sys::_VAGenericValue__bindgen_ty_1 { i: value as i32 },
        },
    };
    let mut attributes = [
        integer(sys::VASurfaceAttribType_VASurfaceAttribPixelFormat, fourcc),
        integer(sys::VASurfaceAttribType_VASurfaceAttribUsageHint, usage),
    ];
    let mut ids = vec![sys::VA_INVALID_SURFACE; count as usize];
    let status = unsafe {
        (device.lib.create_surfaces)(
            device.display,
            format,
            seq.coded.0,
            seq.coded.1,
            ids.as_mut_ptr(),
            count,
            attributes.as_mut_ptr(),
            attributes.len() as c_uint,
        )
    };
    device.lib.check(status, "vaCreateSurfaces")?;
    Ok(ids)
}

/// One VA-API session encoding an HEVC stream.
pub struct Encoder {
    device: Arc<Device>,
    images: Images,
    entry: Entry,
    /// Calls OpenGL in whichever context of the share group is current.
    gl: glow::Context,
    converter: Converter,
    config: Id,
    /// The pictures, for the current size.
    session: Option<Session>,
    seq: Sequence,
    /// The texture read, and its size: the picture's.
    texture: Option<glow::NativeTexture>,
    size: (u32, u32),
    /// The next picture's order count.
    poc: i32,
    references: References,
    force_keyframe: bool,
    /// The bitrate changed since the last frame.
    rate_changed: bool,
    /// The average QP of the last frame: 0 (perfect) to 51.
    qp: u32,
    preset: u8,
    fps: u32,
    bitrate: u32,
}

// SAFETY: sessions take calls from any thread as long as they don't overlap, which
// `&mut self` on every method guarantees. Its OpenGL objects belong to a share group, used
// through whichever of its contexts is current: one opened on another thread, with a context
// shared with the capture's, encodes on the capture thread (as with NVENC).
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(source: &Source, cfg: &EncoderConfig) -> Result<Self> {
        let crate::encoder::Device::Vaapi(device) = &source.device else {
            bail!("VA-API encodes on VA-API devices only");
        };
        let images = device.images.context("no OpenGL on the VA-API device")?;
        let entry = device.entries[usize::from(cfg.yuv444)].with_context(|| {
            if cfg.yuv444 {
                "this GPU can't encode HEVC 4:4:4; run without --yuv444"
            } else {
                "this GPU can't encode HEVC"
            }
        })?;
        // SAFETY: the share group's functions, wherever they're called.
        let gl = unsafe {
            glow::Context::from_loader_function_cstr(|name| images.proc_address(name).cast())
        };
        let converter = Converter::new(&gl, cfg.yuv444)?;

        let (lib, display) = (device.lib, device.display);
        let format = if cfg.yuv444 {
            sys::VA_RT_FORMAT_YUV444
        } else {
            sys::VA_RT_FORMAT_YUV420
        };
        let packed = sys::VA_ENC_PACKED_HEADER_SEQUENCE | sys::VA_ENC_PACKED_HEADER_SLICE;
        let mut attributes = [
            (sys::VAConfigAttribType_VAConfigAttribRTFormat, format),
            (
                sys::VAConfigAttribType_VAConfigAttribRateControl,
                sys::VA_RC_CBR,
            ),
            (
                sys::VAConfigAttribType_VAConfigAttribEncPackedHeaders,
                packed,
            ),
        ]
        .map(|(type_, value)| sys::VAConfigAttrib { type_, value });
        let mut config = sys::VA_INVALID_ID;
        let status = unsafe {
            (lib.create_config)(
                display,
                entry.profile,
                entry.entrypoint,
                attributes.as_mut_ptr(),
                attributes.len() as c_int,
                &mut config,
            )
        };
        if let Err(e) = lib.check(status, "vaCreateConfig") {
            converter.delete(&gl);
            return Err(e);
        }

        let mut encoder = Self {
            device: device.clone(),
            images,
            entry,
            gl,
            converter,
            config,
            session: None,
            seq: sequence(&entry, cfg.yuv444, source.size),
            texture: None,
            size: source.size,
            poc: 0,
            references: References::new(0),
            force_keyframe: true,
            rate_changed: false,
            qp: 51,
            preset: cfg.preset.clamp(1, 7),
            fps: cfg.fps.max(1),
            bitrate: cfg.bitrate,
        };
        encoder.reuse(source, cfg)?;
        // The capture's context uses what this one made: it must be there first.
        unsafe { encoder.gl.finish() };
        Ok(encoder)
    }

    /// Says what it encodes.
    fn introduce(&self) {
        let (width, height) = self.size;
        let quality = match self.quality_level() {
            Some((level, range)) => format!(", quality {level} of {range}"),
            None => String::new(),
        };
        println!(
            "VA-API HEVC {width}x{height} @ {} fps, {:.1} Mbps{quality}, {}, reference invalidation",
            self.fps,
            f64::from(self.bitrate) / 1e6,
            if self.seq.yuv444 { "4:4:4" } else { "4:2:0" },
        );
    }

    /// How large pictures may be, in all.
    pub fn room(&self) -> u64 {
        u64::from(self.seq.coded.0) * u64::from(self.seq.coded.1)
    }

    /// Whether [`Encoder::reuse`] will do for this: pictures of any size will.
    pub fn fits(&self, device: &Arc<Device>, cfg: &EncoderConfig) -> bool {
        Arc::ptr_eq(&self.device, device)
            && (self.seq.yuv444, self.preset) == (cfg.yuv444, cfg.preset.clamp(1, 7))
    }

    /// Lets go of what it reads, until it's reused.
    pub fn rest(&mut self) -> Result<()> {
        self.texture = None;
        Ok(())
    }

    /// Encodes something else from now on (on the same device), starting with a keyframe.
    pub fn reuse(&mut self, source: &Source, cfg: &EncoderConfig) -> Result<()> {
        self.rest()?;
        let Input::OpenGl(texture) = source.input;
        let texture = NonZeroU32::new(texture).context("no texture")?;
        let seq = sequence(&self.entry, self.seq.yuv444, source.size);
        let (most_width, most_height) = self.entry.attributes.max_size;
        ensure!(
            seq.coded.0 <= most_width.unwrap_or(u32::MAX)
                && seq.coded.1 <= most_height.unwrap_or(u32::MAX),
            "{}x{} exceeds what this GPU encodes",
            source.size.0,
            source.size.1
        );
        if self.session.is_none()
            || seq.coded != self.seq.coded
            || seq.dpb_size != self.seq.dpb_size
        {
            if let Some(session) = self.session.take() {
                session.close(&self.device, &self.images, &self.gl);
            }
            self.session = Some(Session::new(
                &self.device,
                &self.images,
                &self.gl,
                self.config,
                &seq,
            )?);
        }
        self.references = References::new(seq.dpb_size - 1);
        self.seq = seq;
        self.size = source.size;
        self.texture = Some(glow::NativeTexture(texture));
        (self.fps, self.bitrate) = (cfg.fps.max(1), cfg.bitrate);
        self.qp = 51;
        self.request_keyframe();
        self.introduce();
        Ok(())
    }

    /// The time each frame's share of the bitrate is meant for.
    pub fn frame_time(&self) -> Duration {
        SECOND / self.fps
    }

    /// The average QP of the last frame: 0 (perfect) to 51.
    pub fn qp(&self) -> u32 {
        self.qp
    }

    /// Changes the bitrate from the next frame on, without a keyframe. `max` is the most it
    /// will ever be.
    pub fn set_bitrate(&mut self, bitrate: u32, max: u32) {
        // Each change has a cost; it rises in many small steps.
        let small = bitrate > self.bitrate
            && bitrate < max
            && bitrate - self.bitrate < self.bitrate / LEAST_RISE;
        if bitrate != self.bitrate && !small {
            self.bitrate = bitrate;
            self.rate_changed = true;
        }
    }

    /// Makes the next frame a keyframe (for a viewer that joins or loses sync).
    pub fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    /// Stops predicting from frames `first..=last`, which viewers lost, and from what was
    /// built on them: decoders let go of them, and the next frame is predicted from an older
    /// one. Returns whether that repairs the stream, or it takes a keyframe.
    pub fn invalidate(&mut self, first: u32, last: u32) -> Result<bool> {
        let Some(damaged) = self.references.lose(first, last) else {
            return Ok(false);
        };
        if let Some(Session { kept, free, .. }) = &mut self.session {
            kept.retain(|picture| {
                let lost = damaged.contains(&picture.id);
                if lost {
                    free.push(picture.surface);
                }
                !lost
            });
        }
        Ok(true)
    }

    /// Encodes the texture's current contents into `out`, as frame `id` (the id the viewer
    /// will know it by).
    ///
    /// Returns how many frames back it's predicted from (0 makes it a keyframe), see
    /// [`PacketHeader::depth`](common::proto::PacketHeader::depth).
    pub fn encode(&mut self, out: &mut Vec<u8>, id: u32) -> Result<Option<u8>> {
        let mut session = self.session.take().context("no session")?;
        let result = self.encode_in(&mut session, out, id);
        self.session = Some(session);
        result.map(Some)
    }

    fn encode_in(&mut self, session: &mut Session, out: &mut Vec<u8>, id: u32) -> Result<u8> {
        let texture = self.texture.context("no input texture")?;
        let (size, coded) = (self.size, self.seq.coded);
        self.converter
            .convert(&self.gl, texture, size, &session.textures, coded)?;

        let keyframe =
            mem::take(&mut self.force_keyframe) || session.kept.is_empty() || self.poc >= POC_LIMIT;
        if keyframe {
            session.forget();
            self.poc = 0;
        }
        let reference = session.kept.back().copied();
        let recon = session
            .free
            .pop()
            .context("no picture left to encode into")?;
        if let Err(e) = self.render(session, reference, recon) {
            session.free.push(recon);
            self.force_keyframe = true;
            return Err(e);
        }
        self.rate_changed = false;
        if let Err(e) = self.read(session, out) {
            session.free.push(recon);
            self.force_keyframe = true;
            return Err(e);
        }

        // Decoders keep it, and let go of the oldest once there are too many.
        session.kept.push_back(Kept {
            id,
            poc: self.poc,
            surface: recon,
        });
        while session.kept.len() >= self.seq.dpb_size as usize {
            let oldest = session.kept.pop_front().unwrap();
            session.free.push(oldest.surface);
        }
        self.poc += 1;
        self.references.encoded(id, keyframe);
        Ok(reference.map_or(0, |reference| {
            u8::try_from(id.wrapping_sub(reference.id)).unwrap_or(u8::MAX)
        }))
    }

    /// Hands the driver the next picture (predicted from `reference`, if there's one) to
    /// encode into `recon`.
    fn render(&self, session: &Session, reference: Option<Kept>, recon: Id) -> Result<()> {
        let mut buffers = Vec::new();
        let result = self.parameters(session, reference, recon, &mut buffers);
        let lib = self.device.lib;
        let display = self.device.display;
        let result = result.and_then(|()| unsafe {
            let status = (lib.begin_picture)(display, session.context, session.input);
            lib.check(status, "vaBeginPicture")?;
            let status = (lib.render_picture)(
                display,
                session.context,
                buffers.as_mut_ptr(),
                buffers.len() as c_int,
            );
            // A picture begun must end, even with nothing in it.
            let end = (lib.end_picture)(display, session.context);
            lib.check(status, "vaRenderPicture")?;
            lib.check(end, "vaEndPicture")
        });
        for buffer in buffers {
            unsafe { (lib.destroy_buffer)(display, buffer) };
        }
        result
    }

    /// The parameters of the next picture, in the order drivers expect them.
    fn parameters(
        &self,
        session: &Session,
        reference: Option<Kept>,
        recon: Id,
        buffers: &mut Vec<Id>,
    ) -> Result<()> {
        use sys::*;
        let keyframe = reference.is_none();
        if keyframe {
            let seq = self.sequence_parameters();
            buffers.push(self.buffer(
                session,
                VABufferType_VAEncSequenceParameterBufferType,
                &seq,
            )?);
        }
        if keyframe || self.rate_changed {
            self.rate_parameters(session, keyframe, buffers)?;
        }
        let picture = self.picture_parameters(session, reference, recon);
        buffers.push(self.buffer(
            session,
            VABufferType_VAEncPictureParameterBufferType,
            &picture,
        )?);
        if keyframe {
            let headers = self.seq.parameter_sets();
            self.packed(
                session,
                VAEncPackedHeaderType_VAEncPackedHeaderSequence,
                &headers,
                buffers,
            )?;
        }

        // The pictures decoders keep, newest first, and the one this is predicted from.
        let kept: Vec<(i32, bool)> = (session.kept.iter().rev())
            .map(|k| (k.poc, Some(k.id) == reference.map(|r| r.id)))
            .collect();
        let rows = self.seq.ctbs().1;
        let slices = self.slices(rows);
        for i in 0..slices {
            let (first, next) = (i * rows / slices, (i + 1) * rows / slices);
            let across = self.seq.ctbs().0;
            let slice = Slice {
                idr: keyframe,
                address: first * across,
                poc: self.poc,
                kept: &kept,
                qp_delta: 0,
            };
            let header = slice.header(&self.seq);
            self.packed(
                session,
                VAEncPackedHeaderType_VAEncPackedHeaderSlice,
                &header,
                buffers,
            )?;
            let params =
                self.slice_parameters(&slice, (next - first) * across, i + 1 == slices, &picture);
            buffers.push(self.buffer(
                session,
                VABufferType_VAEncSliceParameterBufferType,
                &params,
            )?);
        }
        Ok(())
    }

    /// How many slices a picture of `rows` coding tree blocks gets.
    fn slices(&self, rows: u32) -> u32 {
        let most = self.entry.attributes.max_slices.unwrap_or(1).max(1);
        SLICES.min(most).min(rows).max(1)
    }

    fn sequence_parameters(&self) -> sys::VAEncSequenceParameterBufferHEVC {
        let seq = &self.seq;
        let mut p: sys::VAEncSequenceParameterBufferHEVC = unsafe { mem::zeroed() };
        p.general_profile_idc = seq.profile_idc();
        p.general_level_idc = seq.level_idc;
        p.intra_period = INTRA_PERIOD;
        p.intra_idr_period = INTRA_PERIOD;
        p.ip_period = 1;
        p.bits_per_second = self.bitrate;
        p.pic_width_in_luma_samples = seq.coded.0 as u16;
        p.pic_height_in_luma_samples = seq.coded.1 as u16;
        let bits = unsafe { &mut p.seq_fields.bits };
        bits.set_chroma_format_idc(if seq.yuv444 { 3 } else { 1 });
        bits.set_strong_intra_smoothing_enabled_flag(seq.strong_intra_smoothing.into());
        bits.set_amp_enabled_flag(seq.amp.into());
        bits.set_sample_adaptive_offset_enabled_flag(seq.sao.into());
        bits.set_low_delay_seq(1);
        p.log2_min_luma_coding_block_size_minus3 = (seq.min_cb - 3) as u8;
        p.log2_diff_max_min_luma_coding_block_size = (seq.ctb - seq.min_cb) as u8;
        p.log2_min_transform_block_size_minus2 = (seq.min_tb - 2) as u8;
        p.log2_diff_max_min_transform_block_size = (seq.max_tb - seq.min_tb) as u8;
        p.max_transform_hierarchy_depth_inter = seq.depth_inter as u8;
        p.max_transform_hierarchy_depth_intra = seq.depth_intra as u8;
        p
    }

    /// Constant bitrate with a one-frame buffer, as NVENC's: no frame takes longer than
    /// one frame interval to send, so frames never queue up behind each other.
    fn rate_parameters(
        &self,
        session: &Session,
        keyframe: bool,
        buffers: &mut Vec<Id>,
    ) -> Result<()> {
        use sys::*;
        let frame = self.bitrate / self.fps;
        let mut rc: VAEncMiscParameterRateControl = unsafe { mem::zeroed() };
        rc.bits_per_second = self.bitrate;
        rc.target_percentage = 100;
        rc.window_size = (1000 / self.fps).max(1);
        let flags = unsafe { &mut rc.rc_flags.bits };
        flags.set_disable_frame_skip(1);
        // Pictures that don't change take next to nothing, rather than filler.
        flags.set_disable_bit_stuffing(1);
        if self.entry.attributes.tolerance.unwrap_or(0) != 0 {
            flags.set_frame_tolerance_mode(2); // low delay
        }
        let mut hrd: VAEncMiscParameterHRD = unsafe { mem::zeroed() };
        hrd.buffer_size = frame;
        hrd.initial_buffer_fullness = frame;
        buffers.push(self.misc(
            session,
            VAEncMiscParameterType_VAEncMiscParameterTypeRateControl,
            &rc,
        )?);
        buffers.push(self.misc(
            session,
            VAEncMiscParameterType_VAEncMiscParameterTypeHRD,
            &hrd,
        )?);
        if keyframe {
            let mut rate: VAEncMiscParameterFrameRate = unsafe { mem::zeroed() };
            rate.framerate = self.fps | 1 << 16;
            buffers.push(self.misc(
                session,
                VAEncMiscParameterType_VAEncMiscParameterTypeFrameRate,
                &rate,
            )?);
            if let Some((level, _)) = self.quality_level() {
                let mut quality: VAEncMiscParameterBufferQualityLevel = unsafe { mem::zeroed() };
                quality.quality_level = level;
                buffers.push(self.misc(
                    session,
                    VAEncMiscParameterType_VAEncMiscParameterTypeQualityLevel,
                    &quality,
                )?);
            }
        }
        Ok(())
    }

    /// The driver's quality level for the preset, and how many there are: 1 is the best, so
    /// preset 1 (the fastest) gets the last.
    pub fn quality_level(&self) -> Option<(u32, u32)> {
        let range = self.entry.attributes.quality_range.filter(|&r| r > 1)?;
        Some((range - u32::from(self.preset - 1) * (range - 1) / 6, range))
    }

    fn picture_parameters(
        &self,
        session: &Session,
        reference: Option<Kept>,
        recon: Id,
    ) -> sys::VAEncPictureParameterBufferHEVC {
        use sys::*;
        let seq = &self.seq;
        let keyframe = reference.is_none();
        let mut p: VAEncPictureParameterBufferHEVC = unsafe { mem::zeroed() };
        p.decoded_curr_pic = picture(recon, self.poc, 0);
        // All the pictures decoders keep, as the driver may tell them in its own headers.
        p.reference_frames = [picture(VA_INVALID_SURFACE, 0, VA_PICTURE_HEVC_INVALID); 15];
        for (slot, kept) in p.reference_frames.iter_mut().zip(session.kept.iter().rev()) {
            let used = Some(kept.id) == reference.map(|r| r.id);
            let flags = if used {
                VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE
            } else {
                0
            };
            *slot = picture(kept.surface, kept.poc, flags);
        }
        p.coded_buf = session.coded;
        p.collocated_ref_pic_index = 0xff;
        p.pic_init_qp = INIT_QP as u8;
        if seq.cu_qp_delta {
            p.diff_cu_qp_delta_depth = seq.diff_cu_qp_delta_depth() as u8;
        }
        p.nal_unit_type = if keyframe {
            headers::IDR_W_RADL
        } else {
            headers::TRAIL_R
        };
        let bits = unsafe { &mut p.pic_fields.bits };
        bits.set_idr_pic_flag(keyframe.into());
        bits.set_coding_type(if keyframe { 1 } else { 2 });
        bits.set_reference_pic_flag(1);
        bits.set_transform_skip_enabled_flag(seq.transform_skip.into());
        bits.set_cu_qp_delta_enabled_flag(seq.cu_qp_delta.into());
        bits.set_pps_loop_filter_across_slices_enabled_flag(1);
        p
    }

    fn slice_parameters(
        &self,
        slice: &Slice,
        blocks: u32,
        last: bool,
        picture: &sys::VAEncPictureParameterBufferHEVC,
    ) -> sys::VAEncSliceParameterBufferHEVC {
        use sys::*;
        let mut p: VAEncSliceParameterBufferHEVC = unsafe { mem::zeroed() };
        let slice_type = slice.slice_type(&self.seq);
        p.slice_segment_address = slice.address;
        p.num_ctu_in_slice = blocks;
        p.slice_type = slice_type as u8;
        let none = picture_none();
        p.ref_pic_list0 = [none; 15];
        p.ref_pic_list1 = [none; 15];
        let used = picture
            .reference_frames
            .iter()
            .find(|r| r.flags & VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE != 0);
        if let Some(&reference) = used {
            p.ref_pic_list0[0] = reference;
            if slice_type == SLICE_B {
                // A predicted picture coded as B: both lists are the same.
                p.ref_pic_list1[0] = reference;
            }
        }
        p.max_num_merge_cand = 5;
        p.slice_qp_delta = slice.qp_delta as i8;
        let bits = unsafe { &mut p.slice_fields.bits };
        bits.set_last_slice_of_pic_flag(last.into());
        bits.set_slice_sao_luma_flag(self.seq.sao.into());
        bits.set_slice_sao_chroma_flag(self.seq.sao.into());
        bits.set_slice_loop_filter_across_slices_enabled_flag(1);
        bits.set_collocated_from_l0_flag(1);
        p
    }

    /// A parameter buffer holding `value`.
    fn buffer<T>(&self, session: &Session, kind: sys::VABufferType, value: &T) -> Result<Id> {
        let bytes = unsafe {
            std::slice::from_raw_parts((value as *const T).cast::<u8>(), mem::size_of::<T>())
        };
        self.bytes(session, kind, bytes)
    }

    fn bytes(&self, session: &Session, kind: sys::VABufferType, bytes: &[u8]) -> Result<Id> {
        let mut id = sys::VA_INVALID_ID;
        let status = unsafe {
            (self.device.lib.create_buffer)(
                self.device.display,
                session.context,
                kind,
                bytes.len() as c_uint,
                1,
                bytes.as_ptr().cast_mut().cast(),
                &mut id,
            )
        };
        self.device.lib.check(status, "vaCreateBuffer")?;
        Ok(id)
    }

    /// A miscellaneous parameter buffer: its type, then `value`.
    fn misc<T>(
        &self,
        session: &Session,
        kind: sys::VAEncMiscParameterType,
        value: &T,
    ) -> Result<Id> {
        let mut bytes = kind.to_ne_bytes().to_vec();
        bytes.extend_from_slice(unsafe {
            std::slice::from_raw_parts((value as *const T).cast::<u8>(), mem::size_of::<T>())
        });
        self.bytes(
            session,
            sys::VABufferType_VAEncMiscParameterBufferType,
            &bytes,
        )
    }

    /// Headers the driver puts in the stream as they are.
    fn packed(
        &self,
        session: &Session,
        kind: sys::VAEncPackedHeaderType,
        header: &[u8],
        buffers: &mut Vec<Id>,
    ) -> Result<()> {
        let mut params: sys::VAEncPackedHeaderParameterBuffer = unsafe { mem::zeroed() };
        params.type_ = kind;
        params.bit_length = header.len() as u32 * 8;
        params.has_emulation_bytes = 1;
        buffers.push(self.buffer(
            session,
            sys::VABufferType_VAEncPackedHeaderParameterBufferType,
            &params,
        )?);
        buffers.push(self.bytes(
            session,
            sys::VABufferType_VAEncPackedHeaderDataBufferType,
            header,
        )?);
        Ok(())
    }

    /// Waits for the frame, and copies it into `out`.
    fn read(&mut self, session: &Session, out: &mut Vec<u8>) -> Result<()> {
        let (lib, display) = (self.device.lib, self.device.display);
        let status = unsafe { (lib.sync_surface)(display, session.input) };
        lib.check(status, "vaSyncSurface")?;
        let mut segment = ptr::null_mut();
        let status = unsafe { (lib.map_buffer)(display, session.coded, &mut segment) };
        lib.check(status, "vaMapBuffer")?;
        out.clear();
        let mut qp = None;
        while !segment.is_null() {
            // SAFETY: the driver's list of segments, valid until the buffer is unmapped.
            let s = unsafe { &*segment.cast::<sys::VACodedBufferSegment>() };
            if !s.buf.is_null() {
                out.extend_from_slice(unsafe {
                    std::slice::from_raw_parts(s.buf.cast::<u8>(), s.size as usize)
                });
            }
            qp = qp.or(Some(
                s.status & sys::VA_CODED_BUF_STATUS_PICTURE_AVE_QP_MASK,
            ));
            segment = s.next;
        }
        unsafe { (lib.unmap_buffer)(display, session.coded) };
        // Intel's driver pads frames to the constant bitrate with zeros after the last NAL
        // unit, which decoders skip anyway.
        let end = out.iter().rposition(|&byte| byte != 0).map_or(0, |i| i + 1);
        out.truncate(end);
        if let Some(qp) = qp.filter(|&qp| qp > 0) {
            self.qp = qp;
        }
        ensure!(!out.is_empty(), "the driver encoded nothing");
        Ok(())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.close(&self.device, &self.images, &self.gl);
        }
        self.converter.delete(&self.gl);
        unsafe { (self.device.lib.destroy_config)(self.device.display, self.config) };
    }
}

fn picture(surface: Id, poc: i32, flags: u32) -> sys::VAPictureHEVC {
    sys::VAPictureHEVC {
        picture_id: surface,
        pic_order_cnt: poc,
        flags,
        va_reserved: [0; 4],
    }
}

fn picture_none() -> sys::VAPictureHEVC {
    picture(sys::VA_INVALID_SURFACE, 0, sys::VA_PICTURE_HEVC_INVALID)
}

/// The sequence a picture of `size` is encoded in, as far as the driver allows.
fn sequence(entry: &Entry, yuv444: bool, size: (u32, u32)) -> Sequence {
    let attributes = &entry.attributes;
    // Drivers that don't say (iHD 26.3 for Comet Lake's encoder, VAEntrypointEncSlice) code
    // blocks as Intel's first HEVC encoder (Skylake's) does, which FFmpeg assumes too:
    // coding blocks of 8x8 to 32x32 and transforms of 4x4 to 32x32, in pictures of whole
    // 16x16 blocks (it fails on others). The headers must say the same, or decoders read the
    // pictures wrong: with 16x16 as the smallest coding block, every picture came out as
    // noise.
    let (mut min_cb, mut ctb, mut min_tb, mut max_tb, mut depth_inter, mut depth_intra) =
        (3, 5, 2, 5, 3, 3);
    let mut block = 16;
    if let Some(value) = attributes.block_sizes {
        let b = unsafe { sys::VAConfigAttribValEncHEVCBlockSizes { value }.bits };
        ctb = b.log2_max_coding_tree_block_size_minus3() + 3;
        min_cb = b.log2_min_luma_coding_block_size_minus3() + 3;
        min_tb = b.log2_min_luma_transform_block_size_minus2() + 2;
        max_tb = b.log2_max_luma_transform_block_size_minus2() + 2;
        depth_inter = b.max_max_transform_hierarchy_depth_inter();
        depth_intra = b.max_max_transform_hierarchy_depth_intra();
        block = 1 << min_cb;
    }
    let (mut amp, mut sao, mut strong_intra_smoothing, mut transform_skip, mut cu_qp_delta) =
        (true, false, false, false, true);
    if let Some(value) = attributes.features {
        // 0: unsupported, 1: supported, 2: required.
        let f = unsafe { sys::VAConfigAttribValEncHEVCFeatures { value }.bits };
        amp = f.amp() != 0;
        sao = f.sao() != 0;
        strong_intra_smoothing = f.strong_intra_smoothing() != 0;
        transform_skip = f.transform_skip() != 0;
        cu_qp_delta = f.cu_qp_delta() != 0;
    }
    let coded = (
        size.0.next_multiple_of(block),
        size.1.next_multiple_of(block),
    );
    // Level 5.1 holds pictures up to 8,912,896 pixels; 6.1, four times that.
    let area = u64::from(coded.0) * u64::from(coded.1);
    let level_idc = if area <= 8_912_896 { 153 } else { 183 };
    let prediction = attributes.prediction.unwrap_or(0);
    let low_delay_b = prediction & sys::VA_PREDICTION_DIRECTION_BI_NOT_EMPTY != 0
        && attributes.max_refs.unwrap_or(0) >> 16 > 0;
    Sequence {
        yuv444,
        size,
        coded,
        level_idc,
        dpb_size: (references_kept(coded.0, coded.1) + 1).min(MOST_KEPT + 1),
        min_cb,
        ctb,
        min_tb,
        max_tb,
        depth_inter,
        depth_intra,
        amp,
        sao,
        strong_intra_smoothing,
        transform_skip,
        cu_qp_delta,
        low_delay_b,
    }
}
