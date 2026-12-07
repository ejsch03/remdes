//! Minimal wrapper around NVENC, the hardware video encoder on NVIDIA GPUs.
//!
//! Encodes HEVC in an ultra-low-latency configuration, reading frames straight from a
//! GPU texture (D3D11 on Windows, OpenGL on Linux) so pixels never leave the GPU.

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

use anyhow::{Result, anyhow, bail};
use common::SECOND;
use std::{
    ffi::{CStr, c_void},
    mem, ptr,
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

use crate::encoder::{
    Device, EncoderConfig, Input, LEAST_RISE, Out, SLICES, Source, references::References,
    references_kept,
};
#[cfg(windows)]
use windows::{
    Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW},
    core::{s, w},
};

#[cfg(windows)]
pub use sys::NV_ENC_BUFFER_FORMAT_ARGB;
pub use sys::{NV_ENC_BUFFER_FORMAT as BufferFormat, NV_ENC_BUFFER_FORMAT_ABGR};

/// Sessions have room for pictures up to the next multiple of this size, so that a window
/// that grows doesn't take another one each time.
const ROOM: u32 = 128;

/// How often NVENC is asked for more of a frame, while it's encoding the rest.
const POLL_EVERY: Duration = Duration::from_micros(100);

/// What `NV_ENC_LOCK_BITSTREAM::hwEncodeStatus` says of a frame that's all encoded. The
/// header doesn't say; NVIDIA's examples on their forum go by it. On an RTX 3070 (driver
/// 620) it's 0 until the frame starts, 1 while it's encoded and 2 once it's done; the lock
/// that sees 2 gets the whole frame, and a lock after that gets nothing.
const ENCODED: u32 = 2;

/// Frames whose slices weren't seen to be done in time, one after another, or frames
/// whose start went out but turned out otherwise: after this many, frames go out whole.
const GIVE_UP: u32 = 3;

// The `*_VER` macros from nvEncodeAPI.h (bindgen can't expand function-like macros).
const fn struct_ver(ver: u32) -> u32 {
    sys::NVENCAPI_VERSION | (ver << 16) | (0x7 << 28)
}
const FUNCTION_LIST_VER: u32 = struct_ver(2);
const OPEN_SESSION_VER: u32 = struct_ver(1);
const CAPS_PARAM_VER: u32 = struct_ver(1);
const CONFIG_VER: u32 = struct_ver(8) | (1 << 31);
const PRESET_CONFIG_VER: u32 = struct_ver(4) | (1 << 31);
const INITIALIZE_PARAMS_VER: u32 = struct_ver(6) | (1 << 31);
const REGISTER_RESOURCE_VER: u32 = struct_ver(4);
const MAP_INPUT_RESOURCE_VER: u32 = struct_ver(4);
const CREATE_BITSTREAM_BUFFER_VER: u32 = struct_ver(1);
const PIC_PARAMS_VER: u32 = struct_ver(6) | (1 << 31);
const LOCK_BITSTREAM_VER: u32 = struct_ver(1) | (1 << 31);
const RECONFIGURE_PARAMS_VER: u32 = struct_ver(1) | (1 << 31);

const fn guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> sys::GUID {
    sys::GUID {
        Data1: data1,
        Data2: data2,
        Data3: data3,
        Data4: data4,
    }
}

fn same_guid(a: &sys::GUID, b: &sys::GUID) -> bool {
    (a.Data1, a.Data2, a.Data3, a.Data4) == (b.Data1, b.Data2, b.Data3, b.Data4)
}

const CODEC_HEVC: sys::GUID = guid(
    0x790cdc88,
    0x4522,
    0x4d7b,
    [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
);
const PROFILE_HEVC_MAIN: sys::GUID = guid(
    0xb514c39a,
    0xb55b,
    0x40fa,
    [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
);
const PROFILE_HEVC_FREXT: sys::GUID = guid(
    0x51ec32b5,
    0x1b4c,
    0x453c,
    [0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41],
);

/// P1 (fastest) through P7 (best quality).
const PRESETS: [sys::GUID; 7] = [
    guid(
        0xfc0a8d3e,
        0x45f8,
        0x4cf8,
        [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
    ),
    guid(
        0xf581cfb8,
        0x88d6,
        0x4381,
        [0x93, 0xf0, 0xdf, 0x13, 0xf9, 0xc2, 0x7d, 0xab],
    ),
    guid(
        0x36850110,
        0x3a07,
        0x441f,
        [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6],
    ),
    guid(
        0x90a7b826,
        0xdf06,
        0x4862,
        [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
    ),
    guid(
        0x21c6e6b4,
        0x297a,
        0x4cba,
        [0x99, 0x8f, 0xb6, 0xcb, 0xde, 0x72, 0xad, 0xe3],
    ),
    guid(
        0x8e75c279,
        0x6299,
        0x4ab6,
        [0x83, 0x02, 0x0b, 0x21, 0x5a, 0x33, 0x5c, 0xf5],
    ),
    guid(
        0x84848c12,
        0x6f71,
        0x4c13,
        [0x93, 0x1b, 0x53, 0xe2, 0x83, 0xf5, 0x79, 0x74],
    ),
];

fn status_name(status: sys::NVENCSTATUS) -> String {
    const NAMES: [&str; 27] = [
        "SUCCESS",
        "ERR_NO_ENCODE_DEVICE",
        "ERR_UNSUPPORTED_DEVICE",
        "ERR_INVALID_ENCODERDEVICE",
        "ERR_INVALID_DEVICE",
        "ERR_DEVICE_NOT_EXIST",
        "ERR_INVALID_PTR",
        "ERR_INVALID_EVENT",
        "ERR_INVALID_PARAM",
        "ERR_INVALID_CALL",
        "ERR_OUT_OF_MEMORY",
        "ERR_ENCODER_NOT_INITIALIZED",
        "ERR_UNSUPPORTED_PARAM",
        "ERR_LOCK_BUSY",
        "ERR_NOT_ENOUGH_BUFFER",
        "ERR_INVALID_VERSION",
        "ERR_MAP_FAILED",
        "ERR_NEED_MORE_INPUT",
        "ERR_ENCODER_BUSY",
        "ERR_EVENT_NOT_REGISTERD",
        "ERR_GENERIC",
        "ERR_INCOMPATIBLE_CLIENT_KEY",
        "ERR_UNIMPLEMENTED",
        "ERR_RESOURCE_REGISTER_FAILED",
        "ERR_RESOURCE_NOT_REGISTERED",
        "ERR_RESOURCE_NOT_MAPPED",
        "ERR_NEED_MORE_OUTPUT",
    ];
    match NAMES.get(status as usize) {
        Some(name) => format!("NV_ENC_{name}"),
        None => format!("NVENC status {status}"),
    }
}

/// The driver's NVENC entry points.
struct Api(sys::NV_ENCODE_API_FUNCTION_LIST);

// SAFETY: the table only holds function pointers into the driver. Sessions created
// through it are never used from two threads at once (see `Encoder`).
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

/// Loads the driver's library once and returns its function table.
fn api() -> Result<&'static sys::NV_ENCODE_API_FUNCTION_LIST> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    match API.get_or_init(|| load().map_err(|e| format!("{e:#}"))) {
        Ok(api) => Ok(&api.0),
        Err(e) => Err(anyhow!("{e}")),
    }
}

/// The driver library's two exported entry points.
#[cfg(windows)]
unsafe fn entry_points() -> Result<(*const c_void, *const c_void)> {
    unsafe {
        let lib = LoadLibraryW(w!("nvEncodeAPI64.dll")).map_err(|e| {
            anyhow!("NVENC unavailable ({e}); an NVIDIA GPU and driver are required")
        })?;
        let get_max = GetProcAddress(lib, s!("NvEncodeAPIGetMaxSupportedVersion"))
            .ok_or_else(|| anyhow!("nvEncodeAPI64.dll lacks NvEncodeAPIGetMaxSupportedVersion"))?;
        let create = GetProcAddress(lib, s!("NvEncodeAPICreateInstance"))
            .ok_or_else(|| anyhow!("nvEncodeAPI64.dll lacks NvEncodeAPICreateInstance"))?;
        Ok((get_max as *const c_void, create as *const c_void))
    }
}

/// The driver library's two exported entry points.
#[cfg(target_os = "linux")]
unsafe fn entry_points() -> Result<(*const c_void, *const c_void)> {
    unsafe {
        let lib = libc::dlopen(c"libnvidia-encode.so.1".as_ptr(), libc::RTLD_NOW);
        if lib.is_null() {
            bail!(
                "NVENC unavailable (no libnvidia-encode.so.1); an NVIDIA GPU and driver are required"
            );
        }
        let get_max = libc::dlsym(lib, c"NvEncodeAPIGetMaxSupportedVersion".as_ptr());
        let create = libc::dlsym(lib, c"NvEncodeAPICreateInstance".as_ptr());
        if get_max.is_null() || create.is_null() {
            bail!("libnvidia-encode.so.1 lacks the NVENC entry points");
        }
        Ok((get_max.cast_const(), create.cast_const()))
    }
}

fn load() -> Result<Api> {
    type GetMaxSupportedVersion = unsafe extern "C" fn(*mut u32) -> sys::NVENCSTATUS;
    type CreateInstance =
        unsafe extern "C" fn(*mut sys::NV_ENCODE_API_FUNCTION_LIST) -> sys::NVENCSTATUS;

    // SAFETY: the library is never unloaded, so the function pointers stay valid; the
    // transmutes match the signatures declared in nvEncodeAPI.h.
    unsafe {
        let (get_max, create) = entry_points()?;
        let get_max: GetMaxSupportedVersion = mem::transmute(get_max);
        let create: CreateInstance = mem::transmute(create);

        let mut max = 0;
        if get_max(&mut max) != sys::NV_ENC_SUCCESS {
            bail!("NvEncodeAPIGetMaxSupportedVersion failed");
        }
        let (major, minor) = (sys::NVENCAPI_MAJOR_VERSION, sys::NVENCAPI_MINOR_VERSION);
        if max < (major << 4 | minor) {
            bail!(
                "the NVIDIA driver supports NVENC API {}.{} but {major}.{minor} is required; update the driver",
                max >> 4,
                max & 0xf
            );
        }

        let mut list: sys::NV_ENCODE_API_FUNCTION_LIST = mem::zeroed();
        list.version = FUNCTION_LIST_VER;
        let status = create(&mut list);
        if status != sys::NV_ENC_SUCCESS {
            bail!("NvEncodeAPICreateInstance failed: {}", status_name(status));
        }
        Ok(Api(list))
    }
}

/// One NVENC session encoding an HEVC stream.
pub struct Encoder {
    api: &'static sys::NV_ENCODE_API_FUNCTION_LIST,
    session: *mut c_void,
    registered: sys::NV_ENC_REGISTERED_PTR,
    /// The input the last frame was encoded from, still mapped (see [`Encoder::release`]).
    mapped: sys::NV_ENC_INPUT_PTR,
    bitstream: sys::NV_ENC_OUTPUT_PTR,
    width: u32,
    height: u32,
    /// The largest picture there's room for.
    most: (u32, u32),
    frame_idx: u32,
    force_keyframe: bool,
    /// The frames later ones may be predicted from.
    references: References,
    /// The average QP of the last frame: 0 (perfect) to 51.
    qp: u32,
    /// The configuration the session runs with; boxed, as NVENC is handed its address.
    config: Box<sys::NV_ENC_CONFIG>,
    preset: u8,
    yuv444: bool,
    fps: u32,
    bitrate: u32,
    /// Whether the GPU can change the bitrate without restarting the stream.
    dynamic_bitrate: bool,
    /// Whether the GPU can change the size without another session.
    dynamic_size: bool,
    /// Whether the session writes out each slice once it's done, to be handed over early
    /// (see [`Out::early`]).
    subframe: bool,
    /// Where slices start, which NVENC writes into: it insists on room for one per 16x16
    /// block.
    slice_offsets: Vec<u32>,
    /// Slices in a frame, as the last one told: frames aren't handed over early until one
    /// has.
    slices: u32,
    /// Frames in a row whose slices weren't seen to be done in time, and frames whose
    /// start went out but turned out otherwise (see [`GIVE_UP`]).
    late: u32,
    spoiled: u32,
}

// SAFETY: an NVENC session can be driven from any thread as long as calls don't overlap,
// which `&mut self` on every method guarantees. An OpenGL session takes whichever context is
// current, as long as it shares the textures: one opened on another thread, with a context
// shared with the capture's, encodes on the capture thread.
unsafe impl Send for Encoder {}

impl Encoder {
    /// Opens a session. That takes long (about 160 ms on Linux, with an RTX 3070), and so
    /// does closing it: see [`Encoder::reuse`].
    pub fn new(source: &Source, cfg: &EncoderConfig) -> Result<Self> {
        let api = api()?;
        let (width, height) = source.size;

        let mut params: sys::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS = unsafe { mem::zeroed() };
        params.version = OPEN_SESSION_VER;
        (params.deviceType, params.device) = match source.device {
            #[cfg(windows)]
            Device::DirectX(device) => (sys::NV_ENC_DEVICE_TYPE_DIRECTX, device),
            #[cfg(target_os = "linux")]
            Device::OpenGl => (sys::NV_ENC_DEVICE_TYPE_OPENGL, ptr::null_mut()),
            #[cfg(target_os = "linux")]
            Device::Vaapi(_) => bail!("NVENC can't encode on a VA-API device"),
        };
        params.apiVersion = sys::NVENCAPI_VERSION;

        let mut session = ptr::null_mut();
        let status = unsafe { (api.nvEncOpenEncodeSessionEx.unwrap())(&mut params, &mut session) };

        // Built before checking `status`: NVENC requires destroying even a session
        // that failed to open, which `Drop` takes care of.
        let mut enc = Self {
            api,
            session,
            registered: ptr::null_mut(),
            mapped: ptr::null_mut(),
            bitstream: ptr::null_mut(),
            width,
            height,
            most: (width, height),
            frame_idx: 0,
            force_keyframe: false,
            references: References::new(0),
            qp: 51,
            config: Box::new(unsafe { mem::zeroed() }),
            preset: cfg.preset.clamp(1, 7),
            yuv444: cfg.yuv444,
            fps: cfg.fps.max(1),
            bitrate: cfg.bitrate,
            dynamic_bitrate: false,
            dynamic_size: false,
            subframe: !cfg.whole_frames,
            slice_offsets: Vec::new(),
            slices: 0,
            late: 0,
            spoiled: 0,
        };
        match status {
            sys::NV_ENC_SUCCESS => {}
            sys::NV_ENC_ERR_NO_ENCODE_DEVICE
            | sys::NV_ENC_ERR_UNSUPPORTED_DEVICE
            | sys::NV_ENC_ERR_INVALID_DEVICE => bail!(
                "the GPU the screen is captured on has no NVENC ({}); \
                 connect the display to the NVIDIA GPU",
                status_name(status)
            ),
            _ => bail!("opening an NVENC session failed: {}", status_name(status)),
        }

        enc.check_support(cfg)?;
        enc.initialize(cfg)?;
        enc.create_bitstream()?;
        enc.register(source)?;
        enc.introduce();
        Ok(enc)
    }

    /// Says what it encodes.
    fn introduce(&self) {
        println!(
            "NVENC HEVC {}x{} @ {} fps, {:.1} Mbps, P{}, {}{}{}",
            self.width,
            self.height,
            self.fps,
            f64::from(self.bitrate) / 1e6,
            self.preset,
            if self.yuv444 { "4:4:4" } else { "4:2:0" },
            if self.references.kept() > 0 {
                ", reference invalidation"
            } else {
                ""
            },
            if self.subframe {
                ", slices sent as they're done"
            } else {
                ""
            },
        );
    }

    /// How large pictures may be, in all.
    pub fn room(&self) -> u64 {
        u64::from(self.most.0) * u64::from(self.most.1)
    }

    /// Whether [`Encoder::reuse`] will do for this.
    pub fn fits(&self, source: &Source, cfg: &EncoderConfig) -> bool {
        let (width, height) = source.size;
        self.dynamic_size
            && self.dynamic_bitrate
            && (self.yuv444, self.preset) == (cfg.yuv444, cfg.preset)
            && width <= self.most.0
            && height <= self.most.1
    }

    /// Unmaps the input the last frame was encoded from. The texture mustn't be drawn into
    /// (or read by OpenGL) before this: call it once the frame was sent.
    ///
    /// [`Encoder::encode`] leaves that to the caller because unmapping takes long for
    /// nothing the frame needs: 0.2 ms at full clocks, 0.4-0.5 ms at idle ones, and while a
    /// game keeps the GPU busy, as long as one of its frames (30 ms with one at 30 fps),
    /// as it waits its turn on the GPU. Sent first, the frame doesn't wait for it.
    pub fn release(&mut self) -> Result<()> {
        let mapped = mem::replace(&mut self.mapped, ptr::null_mut());
        if mapped.is_null() {
            return Ok(());
        }
        let status = unsafe { (self.api.nvEncUnmapInputResource.unwrap())(self.session, mapped) };
        self.check(status, "nvEncUnmapInputResource")
    }

    /// Lets go of what it reads, until it's reused.
    pub fn rest(&mut self) -> Result<()> {
        self.release()?;
        let registered = mem::replace(&mut self.registered, ptr::null_mut());
        if registered.is_null() {
            return Ok(());
        }
        let status =
            unsafe { (self.api.nvEncUnregisterResource.unwrap())(self.session, registered) };
        self.check(status, "nvEncUnregisterResource")
    }

    /// Encodes something else from now on (on the same device), starting with a keyframe.
    pub fn reuse(&mut self, source: &Source, cfg: &EncoderConfig) -> Result<()> {
        self.rest()?;
        (self.width, self.height) = source.size;
        (self.fps, self.bitrate) = (cfg.fps.max(1), cfg.bitrate);
        set_rate(&mut self.config.rcParams, self.bitrate, self.fps);
        self.reconfigure(true)?;
        self.register(source)?;
        self.references = References::new(self.references.kept());
        self.qp = 51;
        self.slices = 0;
        self.request_keyframe();
        self.introduce();
        Ok(())
    }

    /// Changes the session to what its fields say; or rather, starts it again.
    fn reconfigure(&mut self, restart: bool) -> Result<()> {
        let mut params: sys::NV_ENC_RECONFIGURE_PARAMS = unsafe { mem::zeroed() };
        params.version = RECONFIGURE_PARAMS_VER;
        params.reInitEncodeParams = self.initialize_params();
        params.set_resetEncoder(restart.into());
        params.set_forceIDR(restart.into());
        let status =
            unsafe { (self.api.nvEncReconfigureEncoder.unwrap())(self.session, &mut params) };
        self.check(status, "nvEncReconfigureEncoder")
    }

    /// The time each frame's share of the bitrate is meant for.
    pub fn frame_time(&self) -> Duration {
        SECOND / self.fps
    }

    /// The average QP of the last frame: 0 (perfect) to 51.
    pub fn qp(&self) -> u32 {
        self.qp
    }

    /// Changes the bitrate from the next frame on, without a keyframe. Keeps the old one
    /// if the GPU can't. `max` is the most it will ever be.
    pub fn set_bitrate(&mut self, bitrate: u32, max: u32) {
        // Each change has a cost; it rises in many small steps.
        let small = bitrate > self.bitrate
            && bitrate < max
            && bitrate - self.bitrate < self.bitrate / LEAST_RISE;
        if bitrate == self.bitrate || small || !self.dynamic_bitrate {
            return;
        }
        set_rate(&mut self.config.rcParams, bitrate, self.fps);
        match self.reconfigure(false) {
            std::result::Result::Ok(()) => self.bitrate = bitrate,
            Err(e) => {
                eprintln!(
                    "NVENC: {e:#}; keeping the bitrate at {:.1} Mbps",
                    f64::from(self.bitrate) / 1e6
                );
                self.dynamic_bitrate = false;
            }
        }
    }

    /// Makes the next frame a keyframe (for a viewer that joins or loses sync).
    pub fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    /// Stops NVENC predicting from frames `first..=last`, which viewers lost, and from
    /// what was built on them; the next frame is predicted from an older one. Returns
    /// whether that repairs the stream, or it takes a keyframe.
    pub fn invalidate(&mut self, first: u32, last: u32) -> Result<bool> {
        let Some(damaged) = self.references.lose(first, last) else {
            return Ok(false);
        };
        for id in damaged {
            let status =
                unsafe { (self.api.nvEncInvalidateRefFrames.unwrap())(self.session, id.into()) };
            self.check(status, "nvEncInvalidateRefFrames")?;
        }
        Ok(true)
    }

    /// Registers the texture every frame is read from.
    fn register(&mut self, source: &Source) -> Result<()> {
        // NVENC reads the OpenGL description through a pointer; keep it alive.
        #[cfg(target_os = "linux")]
        let mut gl_texture: sys::NV_ENC_INPUT_RESOURCE_OPENGL_TEX = unsafe { mem::zeroed() };

        let mut register: sys::NV_ENC_REGISTER_RESOURCE = unsafe { mem::zeroed() };
        register.version = REGISTER_RESOURCE_VER;
        (register.resourceType, register.resourceToRegister) = match source.input {
            #[cfg(windows)]
            Input::DirectX(texture) => (sys::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX, texture),
            #[cfg(target_os = "linux")]
            Input::OpenGl(texture) => {
                gl_texture.texture = texture;
                gl_texture.target = 0x0DE1; // GL_TEXTURE_2D
                let texture = (&raw mut gl_texture).cast();
                (sys::NV_ENC_INPUT_RESOURCE_TYPE_OPENGL_TEX, texture)
            }
        };
        register.width = self.width;
        register.height = self.height;
        register.bufferFormat = source.format;
        register.bufferUsage = sys::NV_ENC_INPUT_IMAGE;
        let status =
            unsafe { (self.api.nvEncRegisterResource.unwrap())(self.session, &mut register) };
        self.check(status, "nvEncRegisterResource")?;
        self.registered = register.registeredResource;
        Ok(())
    }

    /// Encodes the registered texture's current contents into `out`, as frame `id`
    /// (the id the viewer will know it by). The texture stays mapped until
    /// [`Encoder::release`]. Where the GPU can, `out` gets each slice as it's done (see
    /// [`Out::early`]).
    ///
    /// Returns how many frames back it's predicted from (0 makes it a keyframe), see
    /// [`PacketHeader::depth`](common::proto::PacketHeader::depth), or `None` if NVENC
    /// produced no output.
    pub fn encode(&mut self, out: &mut impl Out, id: u32) -> Result<Option<u8>> {
        if self.registered.is_null() {
            bail!("no input texture registered");
        }
        self.release()?;
        let mut map: sys::NV_ENC_MAP_INPUT_RESOURCE = unsafe { mem::zeroed() };
        map.version = MAP_INPUT_RESOURCE_VER;
        map.registeredResource = self.registered;
        let status = unsafe { (self.api.nvEncMapInputResource.unwrap())(self.session, &mut map) };
        self.check(status, "nvEncMapInputResource")?;
        self.mapped = map.mappedResource;

        // What it's predicted from, unless NVENC makes it a keyframe by itself.
        let expected = match self.force_keyframe {
            true => 0,
            false => self.references.depth(id),
        };
        let result = self.encode_mapped(&map, out, id, expected);
        self.frame_idx = self.frame_idx.wrapping_add(1);
        if result.is_err() {
            let _ = self.release();
        }
        let Some((keyframe, early)) = result? else {
            return Ok(None);
        };
        let depth = match keyframe {
            true => 0,
            false => self.references.depth(id),
        };
        if early && depth != expected {
            self.spoil(out);
        }
        self.references.encoded(id, keyframe);
        Ok(Some(depth))
    }

    /// Returns whether the frame is a keyframe, and whether `out` got some of it early
    /// (predicted from `depth` frames before).
    fn encode_mapped(
        &mut self,
        map: &sys::NV_ENC_MAP_INPUT_RESOURCE,
        out: &mut impl Out,
        id: u32,
        depth: u8,
    ) -> Result<Option<(bool, bool)>> {
        let mut pic: sys::NV_ENC_PIC_PARAMS = unsafe { mem::zeroed() };
        pic.version = PIC_PARAMS_VER;
        pic.inputWidth = self.width;
        pic.inputHeight = self.height;
        pic.inputPitch = self.width;
        pic.inputBuffer = map.mappedResource;
        pic.bufferFmt = map.mappedBufferFmt;
        pic.outputBitstream = self.bitstream;
        pic.pictureStruct = sys::NV_ENC_PIC_STRUCT_FRAME;
        pic.frameIdx = self.frame_idx;
        // What `nvEncInvalidateRefFrames` names frames by.
        pic.inputTimeStamp = id.into();
        if mem::take(&mut self.force_keyframe) {
            pic.encodePicFlags = sys::NV_ENC_PIC_FLAG_FORCEIDR | sys::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
        }

        let status = unsafe { (self.api.nvEncEncodePicture.unwrap())(self.session, &mut pic) };
        if status == sys::NV_ENC_ERR_NEED_MORE_INPUT {
            return Ok(None);
        }
        self.check(status, "nvEncEncodePicture")?;
        out.frame().clear();
        let (early, done) = match self.polls() {
            true => self.hand_over(out, depth)?,
            false => (false, None),
        };
        let (keyframe, changed) = match done {
            Some(done) => done,
            // Synchronous mode: this blocks until the frame is encoded.
            None => {
                let mut lock = self.lock_params();
                let status =
                    unsafe { (self.api.nvEncLockBitstream.unwrap())(self.session, &mut lock) };
                self.check(status, "nvEncLockBitstream")?;
                let done = self.take(&lock, out.frame(), early);
                let status = unsafe {
                    (self.api.nvEncUnlockBitstream.unwrap())(self.session, self.bitstream)
                };
                self.check(status, "nvEncUnlockBitstream")?;
                done
            }
        };
        if changed {
            self.spoil(out);
        }
        Ok(Some((keyframe, early)))
    }

    /// Puts the frame `lock` has, all of it encoded, into `frame`, which has what went
    /// early, if anything did: however much did, the frame is what this says. Returns
    /// whether it's a keyframe, and whether what went early turned out otherwise.
    fn take(
        &mut self,
        lock: &sys::NV_ENC_LOCK_BITSTREAM,
        frame: &mut Vec<u8>,
        early: bool,
    ) -> (bool, bool) {
        let data = match lock.bitstreamBufferPtr.is_null() {
            true => &[][..],
            // SAFETY: NVENC guarantees the pointer and size until the buffer is unlocked.
            false => unsafe {
                std::slice::from_raw_parts(
                    lock.bitstreamBufferPtr as *const u8,
                    lock.bitstreamSizeInBytes as usize,
                )
            },
        };
        let changed = early && !data.starts_with(frame);
        frame.clear();
        frame.extend_from_slice(data);
        self.qp = lock.frameAvgQP;
        if self.subframe && lock.numSlices > 0 {
            self.slices = lock.numSlices;
        }
        let keyframe = matches!(
            lock.pictureType,
            sys::NV_ENC_PIC_TYPE_IDR | sys::NV_ENC_PIC_TYPE_I
        );
        (keyframe, changed)
    }

    /// What locks the output, with room for where slices start if NVENC reports that.
    fn lock_params(&mut self) -> sys::NV_ENC_LOCK_BITSTREAM {
        let mut lock: sys::NV_ENC_LOCK_BITSTREAM = unsafe { mem::zeroed() };
        lock.version = LOCK_BITSTREAM_VER;
        lock.outputBitstream = self.bitstream;
        if self.subframe {
            lock.sliceOffsets = self.slice_offsets.as_mut_ptr();
        }
        lock
    }

    /// Whether to hand frames over slice by slice: once a frame told how many slices
    /// there are, unless that didn't work out.
    fn polls(&self) -> bool {
        self.subframe && self.slices > 0 && self.late < GIVE_UP && self.spoiled < GIVE_UP
    }

    /// Hands `out` what's done of the frame being encoded, as more is, until all of it
    /// is or that takes too long; it's predicted from `depth` frames before. Returns
    /// whether `out` got any, and what [`Encoder::take`] says of the frame if it got done
    /// meanwhile: NVENC hands a finished frame over once, so it's not to be locked again.
    fn hand_over(&mut self, out: &mut impl Out, depth: u8) -> Result<(bool, Option<(bool, bool)>)> {
        let deadline = Instant::now() + self.frame_time() * 2;
        let mut early = false;
        loop {
            let mut lock = self.lock_params();
            lock.set_doNotWait(1);
            let status = unsafe { (self.api.nvEncLockBitstream.unwrap())(self.session, &mut lock) };
            let mut done = None;
            match status {
                sys::NV_ENC_SUCCESS => {
                    let mut more = false;
                    if lock.hwEncodeStatus == ENCODED {
                        done = Some(self.take(&lock, out.frame(), early));
                    } else {
                        // It grows a slice at a time (`numSlices` stays 0 until the end, on
                        // an RTX 3070 at least).
                        let len = lock.bitstreamSizeInBytes as usize;
                        let frame = out.frame();
                        more = len > frame.len() && !lock.bitstreamBufferPtr.is_null();
                        if more {
                            // SAFETY: as in `take`.
                            let data = unsafe {
                                std::slice::from_raw_parts(
                                    lock.bitstreamBufferPtr as *const u8,
                                    len,
                                )
                            };
                            frame.extend_from_slice(&data[frame.len()..]);
                        }
                    }
                    let status = unsafe {
                        (self.api.nvEncUnlockBitstream.unwrap())(self.session, self.bitstream)
                    };
                    self.check(status, "nvEncUnlockBitstream")?;
                    if more {
                        out.early(depth);
                        early = true;
                    }
                }
                sys::NV_ENC_ERR_LOCK_BUSY => {}
                status => {
                    eprintln!(
                        "NVENC: looking at a frame while it's encoded failed ({}); frames go \
                         out whole from now on",
                        status_name(status)
                    );
                    self.spoiled = GIVE_UP;
                    return Ok((early, None));
                }
            }
            if done.is_some() {
                self.late = 0;
                return Ok((early, done));
            }
            if Instant::now() >= deadline {
                self.late += 1;
                if self.late == GIVE_UP {
                    eprintln!(
                        "NVENC doesn't tell when a frame's slices are done; frames go out \
                         whole from now on"
                    );
                }
                return Ok((early, None));
            }
            thread::sleep(POLL_EVERY);
        }
    }

    /// What `out` got early isn't what the frame turned out to be.
    fn spoil(&mut self, out: &mut impl Out) {
        out.spoiled();
        self.spoiled += 1;
        if self.spoiled == GIVE_UP {
            eprintln!(
                "NVENC: what it said of frames while they were encoded turned out otherwise \
                 {GIVE_UP} times; frames go out whole from now on"
            );
        }
    }

    fn check_support(&mut self, cfg: &EncoderConfig) -> Result<()> {
        let mut count = 0;
        let status =
            unsafe { (self.api.nvEncGetEncodeGUIDCount.unwrap())(self.session, &mut count) };
        self.check(status, "nvEncGetEncodeGUIDCount")?;
        let mut guids = vec![guid(0, 0, 0, [0; 8]); count as usize];
        let status = unsafe {
            (self.api.nvEncGetEncodeGUIDs.unwrap())(
                self.session,
                guids.as_mut_ptr(),
                count,
                &mut count,
            )
        };
        self.check(status, "nvEncGetEncodeGUIDs")?;
        if !guids
            .iter()
            .take(count as usize)
            .any(|g| same_guid(g, &CODEC_HEVC))
        {
            bail!("this GPU's NVENC can't encode HEVC");
        }

        let (w, h) = (self.width as i32, self.height as i32);
        let (max_w, max_h) = (
            self.cap(sys::NV_ENC_CAPS_WIDTH_MAX),
            self.cap(sys::NV_ENC_CAPS_HEIGHT_MAX),
        );
        if w > max_w || h > max_h {
            bail!("{w}x{h} exceeds NVENC's HEVC limit of {max_w}x{max_h}");
        }
        if cfg.yuv444 && self.cap(sys::NV_ENC_CAPS_SUPPORT_YUV444_ENCODE) == 0 {
            bail!("this GPU can't encode HEVC 4:4:4; run without --yuv444");
        }
        self.dynamic_bitrate = self.cap(sys::NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE) != 0;
        self.dynamic_size = self.cap(sys::NV_ENC_CAPS_SUPPORT_DYN_RES_CHANGE) != 0;
        if self.dynamic_size {
            let room = |side: u32, most: i32| side.next_multiple_of(ROOM).min(most as u32);
            self.most = (room(self.width, max_w), room(self.height, max_h));
        }
        if self.cap(sys::NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION) != 0 {
            self.references = References::new(references_kept(self.most.0, self.most.1));
        }
        self.subframe &= self.cap(sys::NV_ENC_CAPS_SUPPORT_SUBFRAME_READBACK) != 0;
        if self.subframe {
            let blocks = self.most.0.div_ceil(16) * self.most.1.div_ceil(16);
            self.slice_offsets = vec![0; blocks as usize];
        }
        Ok(())
    }

    fn initialize(&mut self, cfg: &EncoderConfig) -> Result<()> {
        let mut preset_config: sys::NV_ENC_PRESET_CONFIG = unsafe { mem::zeroed() };
        preset_config.version = PRESET_CONFIG_VER;
        preset_config.presetCfg.version = CONFIG_VER;
        let status = unsafe {
            (self.api.nvEncGetEncodePresetConfigEx.unwrap())(
                self.session,
                CODEC_HEVC,
                PRESETS[usize::from(self.preset - 1)],
                sys::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                &mut preset_config,
            )
        };
        self.check(status, "nvEncGetEncodePresetConfigEx")?;
        *self.config = preset_config.presetCfg;
        tune(&mut self.config, cfg, self.references.kept());

        let mut params = self.initialize_params();
        let mut status =
            unsafe { (self.api.nvEncInitializeEncoder.unwrap())(self.session, &mut params) };
        if status != sys::NV_ENC_SUCCESS && self.subframe {
            eprintln!(
                "NVENC won't hand over slices as they're done ({}); frames go out whole",
                status_name(status)
            );
            self.subframe = false;
            let mut params = self.initialize_params();
            status =
                unsafe { (self.api.nvEncInitializeEncoder.unwrap())(self.session, &mut params) };
        }
        self.check(status, "nvEncInitializeEncoder")
    }

    /// The session's parameters, pointing at [`Encoder::config`].
    fn initialize_params(&mut self) -> sys::NV_ENC_INITIALIZE_PARAMS {
        let mut params: sys::NV_ENC_INITIALIZE_PARAMS = unsafe { mem::zeroed() };
        params.version = INITIALIZE_PARAMS_VER;
        params.encodeGUID = CODEC_HEVC;
        params.presetGUID = PRESETS[usize::from(self.preset - 1)];
        params.tuningInfo = sys::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
        params.encodeWidth = self.width;
        params.encodeHeight = self.height;
        params.darWidth = self.width;
        params.darHeight = self.height;
        (params.maxEncodeWidth, params.maxEncodeHeight) = self.most;
        params.frameRateNum = self.fps;
        params.frameRateDen = 1;
        params.enableEncodeAsync = 0;
        params.enablePTD = 1;
        // Both only work in synchronous mode.
        params.set_enableSubFrameWrite(self.subframe.into());
        params.set_reportSliceOffsets(self.subframe.into());
        params.encodeConfig = &mut *self.config;
        params
    }

    fn create_bitstream(&mut self) -> Result<()> {
        let mut bitstream: sys::NV_ENC_CREATE_BITSTREAM_BUFFER = unsafe { mem::zeroed() };
        bitstream.version = CREATE_BITSTREAM_BUFFER_VER;
        let status =
            unsafe { (self.api.nvEncCreateBitstreamBuffer.unwrap())(self.session, &mut bitstream) };
        self.check(status, "nvEncCreateBitstreamBuffer")?;
        self.bitstream = bitstream.bitstreamBuffer;
        Ok(())
    }

    fn cap(&self, cap: sys::NV_ENC_CAPS) -> i32 {
        let mut param: sys::NV_ENC_CAPS_PARAM = unsafe { mem::zeroed() };
        param.version = CAPS_PARAM_VER;
        param.capsToQuery = cap;
        let mut value = 0;
        let status = unsafe {
            (self.api.nvEncGetEncodeCaps.unwrap())(self.session, CODEC_HEVC, &mut param, &mut value)
        };
        if status == sys::NV_ENC_SUCCESS {
            value
        } else {
            0
        }
    }

    /// Turns a failed status into an error, with the driver's explanation if it has one.
    fn check(&self, status: sys::NVENCSTATUS, what: &str) -> Result<()> {
        if status == sys::NV_ENC_SUCCESS {
            return Ok(());
        }
        let detail = match self.api.nvEncGetLastErrorString {
            Some(last_error) => unsafe { last_error(self.session) },
            None => ptr::null(),
        };
        // SAFETY: NVENC returns a NUL-terminated string that lives as long as the session.
        let detail =
            (!detail.is_null()).then(|| unsafe { CStr::from_ptr(detail) }.to_string_lossy());
        match detail {
            Some(detail) if !detail.is_empty() => {
                bail!("{what} failed: {} ({detail})", status_name(status))
            }
            _ => bail!("{what} failed: {}", status_name(status)),
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: each handle is released once, and before the session that owns it.
        unsafe {
            if !self.bitstream.is_null() {
                (self.api.nvEncDestroyBitstreamBuffer.unwrap())(self.session, self.bitstream);
            }
            if !self.mapped.is_null() {
                (self.api.nvEncUnmapInputResource.unwrap())(self.session, self.mapped);
            }
            if !self.registered.is_null() {
                (self.api.nvEncUnregisterResource.unwrap())(self.session, self.registered);
            }
            if !self.session.is_null() {
                (self.api.nvEncDestroyEncoder.unwrap())(self.session);
            }
        }
    }
}

/// Constant bitrate with a one-frame buffer: no frame takes longer than one frame
/// interval to send, so frames never queue up behind each other.
fn set_rate(rc: &mut sys::NV_ENC_RC_PARAMS, bitrate: u32, fps: u32) {
    let vbv = bitrate / fps.max(1);
    rc.averageBitRate = bitrate;
    rc.maxBitRate = bitrate;
    rc.vbvBufferSize = vbv;
    rc.vbvInitialDelay = vbv;
}

/// Applies the low-latency settings on top of NVENC's preset defaults.
fn tune(config: &mut sys::NV_ENC_CONFIG, cfg: &EncoderConfig, references_kept: u32) {
    config.profileGUID = if cfg.yuv444 {
        PROFILE_HEVC_FREXT
    } else {
        PROFILE_HEVC_MAIN
    };
    // One endless run of P-frames: no periodic keyframes, no B-frame reordering delay.
    config.gopLength = sys::NVENC_INFINITE_GOPLENGTH;
    config.frameIntervalP = 1;

    let rc = &mut config.rcParams;
    rc.rateControlMode = sys::NV_ENC_PARAMS_RC_CBR;
    set_rate(rc, cfg.bitrate, cfg.fps);
    rc.multiPass = sys::NV_ENC_MULTI_PASS_DISABLED;
    rc.set_enableLookahead(0);
    rc.set_zeroReorderDelay(1);

    // SAFETY: the HEVC member of the union is the one an HEVC session reads.
    let hevc = unsafe { &mut config.encodeCodecConfig.hevcConfig };
    hevc.idrPeriod = sys::NVENC_INFINITE_GOPLENGTH;
    hevc.set_chromaFormatIDC(if cfg.yuv444 { 3 } else { 1 });
    // Parameter sets travel with every keyframe, so any keyframe is a valid start.
    hevc.set_repeatSPSPPS(1);
    hevc.sliceMode = 3;
    hevc.sliceModeData = SLICES;
    if references_kept > 0 {
        // Keep older frames around to predict from after the newer ones are lost.
        hevc.maxNumRefFramesInDPB = references_kept;
    }

    // Tells the decoder how to turn YUV back into the captured RGB. NVENC converts RGB
    // input itself, with BT.601 limited-range coefficients (measured on an RTX 3070, and
    // what FFmpeg's NVENC wrapper signals for RGB input); the API can't choose others.
    let vui = &mut hevc.hevcVUIParameters;
    vui.videoSignalTypePresentFlag = 1;
    vui.videoFormat = sys::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
    vui.videoFullRangeFlag = 0;
    vui.colourDescriptionPresentFlag = 1;
    vui.colourPrimaries = sys::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
    vui.transferCharacteristics = sys::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SRGB;
    vui.colourMatrix = sys::NV_ENC_VUI_MATRIX_COEFFS_BT470BG;
}
