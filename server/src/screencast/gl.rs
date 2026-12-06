//! A headless OpenGL context on the GPU that encodes, made with EGL. Captured frames land
//! in a texture there, and the encoder reads straight from that texture: NVENC on an NVIDIA
//! GPU, VA-API on others.

use super::scale::{Scaled, Scaler, texture};
use crate::{
    Screen,
    encoder::{Device, Input, Source, picture_size},
    nvenc::NV_ENC_BUFFER_FORMAT_ABGR,
    vaapi,
};
use anyhow::{Context as _, Error, Result, anyhow, bail, ensure};
use glow::{HasContext, PixelUnpackData};
use std::{
    ffi::{CStr, c_char, c_void},
    fs, mem,
    path::{Path, PathBuf},
    ptr::null_mut,
    rc::Rc,
    sync::Arc,
};

type EglDisplay = *mut c_void;
type EglContext = *mut c_void;
type EglConfig = *mut c_void;
type EglDevice = *mut c_void;
pub type EglImage = *mut c_void;
type EglBoolean = u32;
type EglInt = i32;

const EGL_NONE: EglInt = 0x3038;
const EGL_EXTENSIONS: EglInt = 0x3055;
const EGL_RENDERABLE_TYPE: EglInt = 0x3040;
const EGL_OPENGL_BIT: EglInt = 0x0008;
const EGL_SURFACE_TYPE: EglInt = 0x3033;
const EGL_PBUFFER_BIT: EglInt = 0x0001;
const EGL_CONTEXT_MAJOR_VERSION: EglInt = 0x3098;
const EGL_CONTEXT_MINOR_VERSION: EglInt = 0x30FB;
const EGL_CONTEXT_OPENGL_PROFILE_MASK: EglInt = 0x30FD;
const EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT: EglInt = 0x1;
const EGL_OPENGL_API: u32 = 0x30A2;
const EGL_PLATFORM_DEVICE_EXT: u32 = 0x313F;
const EGL_WIDTH: EglInt = 0x3057;
const EGL_HEIGHT: EglInt = 0x3056;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: EglInt = 0x3271;
/// For each plane of a DMA-BUF, EGL's names for its file descriptor, offset and pitch, and
/// for the low and high halves of the layout's modifier.
const EGL_DMA_BUF_PLANES: [[EglInt; 5]; 4] = [
    [0x3272, 0x3273, 0x3274, 0x3443, 0x3444],
    [0x3275, 0x3276, 0x3277, 0x3445, 0x3446],
    [0x3278, 0x3279, 0x327a, 0x3447, 0x3448],
    [0x3440, 0x3441, 0x3442, 0x3449, 0x344a],
];
const EGL_DRM_DEVICE_FILE_EXT: EglInt = 0x3233;
const EGL_DRM_RENDER_NODE_FILE_EXT: EglInt = 0x3377;
/// A DMA-BUF whose layout goes without saying.
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// A picture in GPU memory shared by another process (the compositor, or the VA-API
/// driver), of 1 to 4 bytes a pixel.
pub struct DmaBuf {
    pub fourcc: u32,
    pub modifier: u64,
    pub width: u32,
    pub height: u32,
    /// Where it is: one plane in most layouts. Some have more, which EGL must have too:
    /// Intel's compressed ones (CCS) keep how each part of the picture is compressed in a
    /// second plane.
    pub planes: Vec<Plane>,
}

/// One plane of a DMA-BUF: the file it's in, and where in it.
#[derive(Clone, Copy)]
pub struct Plane {
    pub fd: i32,
    pub offset: u32,
    pub stride: u32,
}

/// Reinterprets a symbol's address as the function pointer type `F`.
unsafe fn function<F: Copy>(address: *mut c_void) -> F {
    assert_eq!(size_of::<F>(), size_of::<*mut c_void>());
    unsafe { mem::transmute_copy(&address) }
}

/// EGL entry points, loaded from libEGL at runtime.
struct Egl {
    get_error: unsafe extern "C" fn() -> EglInt,
    get_proc_address: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    initialize: unsafe extern "C" fn(EglDisplay, *mut EglInt, *mut EglInt) -> EglBoolean,
    terminate: unsafe extern "C" fn(EglDisplay) -> EglBoolean,
    bind_api: unsafe extern "C" fn(u32) -> EglBoolean,
    choose_config: unsafe extern "C" fn(
        EglDisplay,
        *const EglInt,
        *mut EglConfig,
        EglInt,
        *mut EglInt,
    ) -> EglBoolean,
    create_context:
        unsafe extern "C" fn(EglDisplay, EglConfig, EglContext, *const EglInt) -> EglContext,
    destroy_context: unsafe extern "C" fn(EglDisplay, EglContext) -> EglBoolean,
    make_current:
        unsafe extern "C" fn(EglDisplay, *mut c_void, *mut c_void, EglContext) -> EglBoolean,
    query_devices: unsafe extern "C" fn(EglInt, *mut EglDevice, *mut EglInt) -> EglBoolean,
    query_device_string: unsafe extern "C" fn(EglDevice, EglInt) -> *const c_char,
    get_platform_display: unsafe extern "C" fn(u32, *mut c_void, *const EglInt) -> EglDisplay,
    /// For importing DMA-BUFs; capture falls back to shared memory without them.
    dmabuf: Option<DmaBufFunctions>,
}

struct DmaBufFunctions {
    query_modifiers: unsafe extern "C" fn(
        EglDisplay,
        EglInt,
        EglInt,
        *mut u64,
        *mut EglBoolean,
        *mut EglInt,
    ) -> EglBoolean,
    create_image:
        unsafe extern "C" fn(EglDisplay, EglContext, u32, *mut c_void, *const EglInt) -> EglImage,
    destroy_image: unsafe extern "C" fn(EglDisplay, EglImage) -> EglBoolean,
    /// glEGLImageTargetTexture2DOES: makes the bound texture show an EGL image.
    image_target_texture: unsafe extern "C" fn(u32, EglImage),
}

impl Egl {
    fn load() -> Result<Self> {
        // SAFETY: libEGL is never unloaded, and each transmute matches the EGL signature.
        unsafe {
            let lib = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW);
            ensure!(!lib.is_null(), "libEGL.so.1 not found");
            let get_proc_address = libc::dlsym(lib, c"eglGetProcAddress".as_ptr());
            ensure!(
                !get_proc_address.is_null(),
                "libEGL lacks eglGetProcAddress"
            );
            let get_proc_address: unsafe extern "C" fn(*const c_char) -> *mut c_void =
                function(get_proc_address);
            // Core functions are exported; extensions come from eglGetProcAddress.
            let find = |name: &CStr| -> Result<*mut c_void> {
                let mut f = libc::dlsym(lib, name.as_ptr());
                if f.is_null() {
                    f = get_proc_address(name.as_ptr());
                }
                ensure!(!f.is_null(), "EGL lacks {}", name.to_string_lossy());
                Ok(f)
            };
            Ok(Self {
                get_error: function(find(c"eglGetError")?),
                get_proc_address,
                initialize: function(find(c"eglInitialize")?),
                terminate: function(find(c"eglTerminate")?),
                bind_api: function(find(c"eglBindAPI")?),
                choose_config: function(find(c"eglChooseConfig")?),
                create_context: function(find(c"eglCreateContext")?),
                destroy_context: function(find(c"eglDestroyContext")?),
                make_current: function(find(c"eglMakeCurrent")?),
                query_devices: function(find(c"eglQueryDevicesEXT")?),
                query_device_string: function(find(c"eglQueryDeviceStringEXT")?),
                get_platform_display: function(find(c"eglGetPlatformDisplayEXT")?),
                dmabuf: (|| {
                    Some(DmaBufFunctions {
                        query_modifiers: function(find(c"eglQueryDmaBufModifiersEXT").ok()?),
                        create_image: function(find(c"eglCreateImageKHR").ok()?),
                        destroy_image: function(find(c"eglDestroyImageKHR").ok()?),
                        image_target_texture: function(find(c"glEGLImageTargetTexture2DOES").ok()?),
                    })
                })(),
            })
        }
    }

    /// Fails with EGL's last error unless `ok`.
    fn check(&self, ok: bool, what: &str) -> Result<()> {
        if !ok {
            bail!("{what} failed (EGL error {:#x})", unsafe {
                (self.get_error)()
            });
        }
        Ok(())
    }

    /// The GPUs EGL can make contexts on.
    fn gpus(&self) -> Result<Vec<EglGpu>> {
        let mut devices = [null_mut(); 16];
        let mut count = 0;
        let ok = unsafe { (self.query_devices)(16, devices.as_mut_ptr(), &mut count) };
        self.check(ok != 0, "eglQueryDevicesEXT")?;
        let string = |device, name| {
            let s = unsafe { (self.query_device_string)(device, name) };
            (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned())
        };
        let gpus = devices[..count.max(0) as usize].iter().map(|&device| {
            let extensions = string(device, EGL_EXTENSIONS).unwrap_or_default();
            let has = |name| extensions.split(' ').any(|e| e == name);
            let node = has("EGL_EXT_device_drm_render_node")
                .then(|| string(device, EGL_DRM_RENDER_NODE_FILE_EXT))
                .flatten()
                .or_else(|| {
                    has("EGL_EXT_device_drm")
                        .then(|| string(device, EGL_DRM_DEVICE_FILE_EXT))
                        .flatten()
                });
            EglGpu {
                device,
                // Recognized by its CUDA interop extension.
                nvidia: has("EGL_NV_device_cuda"),
                node: node.map(PathBuf::from),
            }
        });
        Ok(gpus.collect())
    }
}

/// A GPU EGL can make contexts on.
struct EglGpu {
    device: EglDevice,
    nvidia: bool,
    /// Its DRM node (render node where EGL says).
    node: Option<PathBuf>,
}

/// The hardware behind a DRM node: the same for a GPU's card and render nodes.
fn hardware(node: &Path) -> Option<PathBuf> {
    let name = node.file_name()?.to_str()?;
    fs::canonicalize(format!("/sys/class/drm/{name}/device")).ok()
}

/// The render node of the GPU a DRM node is of.
fn render_node(node: &Path) -> Option<PathBuf> {
    let hardware = hardware(node)?;
    let entries = fs::read_dir(hardware.join("drm")).ok()?;
    entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .find(|name| name.starts_with("renderD"))
        .map(|name| Path::new("/dev/dri").join(name))
}

/// The GPU to encode on, and how: the one `wanted` (a DRM node), or else the first
/// NVIDIA GPU, or else the first that encodes HEVC with VA-API.
fn choose(gpus: &[EglGpu], wanted: Option<&Path>) -> Result<(EglDevice, Option<vaapi::Device>)> {
    if let Some(wanted) = wanted {
        let hardware = hardware(wanted).with_context(|| {
            format!(
                "{} is no GPU (try one of /dev/dri/renderD*)",
                wanted.display()
            )
        })?;
        let gpu = (gpus.iter())
            .find(|gpu| gpu.node.as_deref().and_then(self::hardware) == Some(hardware.clone()))
            .with_context(|| format!("OpenGL (EGL) can't use {}", wanted.display()))?;
        if gpu.nvidia {
            return Ok((gpu.device, None));
        }
        let node = render_node(wanted).unwrap_or_else(|| wanted.to_owned());
        return Ok((gpu.device, Some(vaapi::Device::open(&node)?)));
    }
    if let Some(gpu) = gpus.iter().find(|gpu| gpu.nvidia) {
        return Ok((gpu.device, None));
    }
    let mut reasons = Vec::new();
    for gpu in gpus.iter().filter(|gpu| !gpu.nvidia) {
        let Some(node) = gpu.node.as_deref().and_then(render_node) else {
            continue;
        };
        match vaapi::Device::open(&node) {
            Ok(device) => return Ok((gpu.device, Some(device))),
            Err(e) => reasons.push(format!("{e:#}")),
        }
    }
    let reasons = if reasons.is_empty() {
        String::new()
    } else {
        format!(" ({})", reasons.join("; "))
    };
    Err(anyhow!(
        "no GPU here encodes HEVC: encoding needs NVENC (NVIDIA) or VA-API (Intel, AMD){reasons}"
    ))
}

/// What importing DMA-BUFs as textures takes of EGL, on any thread with a context of the
/// share group current: for the capture's frames, and the VA-API encoder's pictures.
#[derive(Clone, Copy)]
pub struct Images {
    display: EglDisplay,
    get_error: unsafe extern "C" fn() -> EglInt,
    get_proc_address: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    create_image:
        unsafe extern "C" fn(EglDisplay, EglContext, u32, *mut c_void, *const EglInt) -> EglImage,
    destroy_image: unsafe extern "C" fn(EglDisplay, EglImage) -> EglBoolean,
    image_target_texture: unsafe extern "C" fn(u32, EglImage),
}

// SAFETY: EGL displays and the images on them may be used from any thread.
unsafe impl Send for Images {}
unsafe impl Sync for Images {}

impl Images {
    /// Imports a picture as an image.
    pub fn import(&self, picture: &DmaBuf) -> Result<EglImage> {
        let planes = picture.planes.len();
        ensure!(
            (1..=EGL_DMA_BUF_PLANES.len()).contains(&planes),
            "a DMA-BUF in {planes} planes"
        );
        let mut attribs = vec![
            EGL_WIDTH,
            picture.width as EglInt,
            EGL_HEIGHT,
            picture.height as EglInt,
            EGL_LINUX_DRM_FOURCC_EXT,
            picture.fourcc as EglInt,
        ];
        for (plane, [fd, offset, pitch, low, high]) in picture.planes.iter().zip(EGL_DMA_BUF_PLANES)
        {
            attribs.extend([fd, plane.fd, offset, plane.offset as EglInt]);
            attribs.extend([pitch, plane.stride as EglInt]);
            if picture.modifier != DRM_FORMAT_MOD_INVALID {
                attribs.extend([low, picture.modifier as u32 as EglInt]);
                attribs.extend([high, (picture.modifier >> 32) as u32 as EglInt]);
            }
        }
        attribs.push(EGL_NONE);
        let image = unsafe {
            (self.create_image)(
                self.display,
                null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                null_mut(),
                attribs.as_ptr(),
            )
        };
        if image.is_null() {
            bail!(
                "importing a DMA-BUF failed (EGL error {:#x}; layout {:#x}, {planes} planes)",
                unsafe { (self.get_error)() },
                picture.modifier
            );
        }
        Ok(image)
    }

    /// A texture that shows `image`.
    pub fn texture(&self, gl: &glow::Context, image: EglImage) -> Result<glow::NativeTexture> {
        unsafe {
            let texture = gl.create_texture().map_err(Error::msg)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            (self.image_target_texture)(glow::TEXTURE_2D, image);
            for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, filter, glow::NEAREST as i32);
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
            Ok(texture)
        }
    }

    pub fn destroy(&self, image: EglImage) {
        unsafe { (self.destroy_image)(self.display, image) };
    }

    /// An OpenGL function, for any context of the share group.
    pub fn proc_address(&self, name: &CStr) -> *mut c_void {
        unsafe { (self.get_proc_address)(name.as_ptr()) }
    }
}

/// There's nothing to encode.
const NO_FRAME: &str = "no frame captured yet";

/// An OpenGL context on the GPU that encodes, current on the thread that created it.
pub struct Gpu {
    egl: Egl,
    /// What encoders open on.
    encoder: Device,
    /// The OpenGL version its contexts have.
    version: (EglInt, EglInt),
    display: EglDisplay,
    context: EglContext,
    gl: Rc<glow::Context>,
    /// The latest frame (see [`picture_size`]) and its size.
    frame: Option<(glow::NativeTexture, (u32, u32))>,
    /// Framebuffers for copying imported frames into the frame texture.
    blit: Option<(glow::NativeFramebuffer, glow::NativeFramebuffer)>,
    /// Frames from memory on their way there.
    upload: Option<glow::NativeBuffer>,
    /// Makes copies of it, once there's a need for them.
    scaler: Option<Scaler>,
    /// The DMA-BUFs that frames came in lately.
    imported: Vec<Imported>,
    /// How many frames came in DMA-BUFs.
    imports: u64,
}

/// A DMA-BUF imported once for all the frames that come in it: producers hand out the
/// same few buffers again and again, and importing one takes about as long as copying it.
struct Imported {
    key: BufferKey,
    image: EglImage,
    /// The image as a texture, attached to a framebuffer to copy from.
    texture: glow::NativeTexture,
    framebuffer: glow::NativeFramebuffer,
    /// When a frame last came in it, counted in imports.
    used: u64,
}

/// A buffer imported is forgotten once this many frames came in others: a stream has 64
/// buffers at most, so those it still uses stay.
const FORGET_AFTER: u64 = 64;

/// Which buffer a frame is in, and how it lies there. The buffer is told by its first
/// plane's inode: once it's gone, another may get its file descriptor's number.
#[derive(Clone, PartialEq, Eq)]
struct BufferKey {
    buffer: (u64, u64),
    layout: (u32, u64, u32, u32),
    planes: Vec<(u32, u32)>,
}

impl BufferKey {
    fn of(frame: &DmaBuf) -> Result<Self> {
        let first = frame.planes.first().context("a DMA-BUF without planes")?;
        let mut stat = unsafe { mem::zeroed::<libc::stat>() };
        let ok = unsafe { libc::fstat(first.fd, &mut stat) } == 0;
        ensure!(ok, "a DMA-BUF: {}", std::io::Error::last_os_error());
        let f = frame;
        Ok(Self {
            buffer: (stat.st_dev, stat.st_ino),
            layout: (f.fourcc, f.modifier, f.width, f.height),
            planes: (f.planes.iter()).map(|p| (p.offset, p.stride)).collect(),
        })
    }
}

impl Gpu {
    /// On the GPU `wanted` (a DRM node), or else the first that encodes.
    pub fn new(wanted: Option<&Path>) -> Result<Self> {
        let egl = Egl::load()?;
        let (device, vaapi) = choose(&egl.gpus()?, wanted)?;
        // VA-API's encoder converts to YUV with compute shaders.
        let version = if vaapi.is_some() { (4, 3) } else { (3, 3) };
        unsafe {
            let display = (egl.get_platform_display)(EGL_PLATFORM_DEVICE_EXT, device, &EGL_NONE);
            egl.check(!display.is_null(), "eglGetPlatformDisplayEXT")?;
            let ok = (egl.initialize)(display, null_mut(), null_mut());
            egl.check(ok != 0, "eglInitialize")?;
            egl.check((egl.bind_api)(EGL_OPENGL_API) != 0, "eglBindAPI")?;

            let attribs = [
                EGL_RENDERABLE_TYPE,
                EGL_OPENGL_BIT,
                EGL_SURFACE_TYPE,
                EGL_PBUFFER_BIT,
                EGL_NONE,
            ];
            let (mut config, mut count) = (null_mut(), 0);
            let ok = (egl.choose_config)(display, attribs.as_ptr(), &mut config, 1, &mut count);
            egl.check(ok != 0 && count > 0, "eglChooseConfig")?;

            let attribs = [
                EGL_CONTEXT_MAJOR_VERSION,
                version.0,
                EGL_CONTEXT_MINOR_VERSION,
                version.1,
                EGL_CONTEXT_OPENGL_PROFILE_MASK,
                EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT,
                EGL_NONE,
            ];
            let context = (egl.create_context)(display, config, null_mut(), attribs.as_ptr());
            egl.check(!context.is_null(), "eglCreateContext")?;
            // No surface: everything is drawn into textures.
            let ok = (egl.make_current)(display, null_mut(), null_mut(), context);
            egl.check(ok != 0, "eglMakeCurrent")?;

            let gl = glow::Context::from_loader_function_cstr(|name| {
                (egl.get_proc_address)(name.as_ptr())
            });
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            let mut gpu = Self {
                egl,
                encoder: Device::OpenGl,
                version,
                display,
                context,
                gl: Rc::new(gl),
                frame: None,
                blit: None,
                upload: None,
                scaler: None,
                imported: Vec::new(),
                imports: 0,
            };
            if let Some(mut vaapi) = vaapi {
                let images = gpu.images().context("EGL can't import VA-API's pictures")?;
                vaapi.attach(images);
                println!("Encoding with VA-API on {}", vaapi.describe());
                gpu.encoder = Device::Vaapi(Arc::new(vaapi));
            }
            Ok(gpu)
        }
    }

    /// Whether a `width`x`height` frame goes into the frame texture as it is.
    pub fn fits(&self, width: u32, height: u32) -> bool {
        self.size() == Some(picture_size(width, height))
    }

    /// The frame texture for a `width`x`height` frame, recreated when the size changes,
    /// and how much of the frame goes into it. What's beyond the frame is black.
    fn frame_texture(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<(glow::NativeTexture, (i32, i32))> {
        let (size, shown) = (picture_size(width, height), (width & !1, height & !1));
        ensure!(shown.0 > 0 && shown.1 > 0, "empty frame");
        if let Some((texture, current)) = self.frame
            && current != size
        {
            unsafe { self.gl.delete_texture(texture) };
            self.frame = None;
        }
        let texture = match self.frame {
            Some((texture, _)) => texture,
            None => {
                let texture = texture(&self.gl, glow::RGBA8, size)?;
                self.frame = Some((texture, size));
                texture
            }
        };
        if shown != size {
            self.clear(texture)?;
        }
        Ok((texture, (shown.0 as i32, shown.1 as i32)))
    }

    /// The framebuffers to copy from and to.
    fn framebuffers(&mut self) -> Result<(glow::NativeFramebuffer, glow::NativeFramebuffer)> {
        if let Some(fbos) = self.blit {
            return Ok(fbos);
        }
        let new = || unsafe { self.gl.create_framebuffer().map_err(Error::msg) };
        let fbos = (new()?, new()?);
        self.blit = Some(fbos);
        Ok(fbos)
    }

    /// Makes `texture` black.
    fn clear(&mut self, texture: glow::NativeTexture) -> Result<()> {
        let (_, draw) = self.framebuffers()?;
        let gl = &self.gl;
        unsafe {
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(draw));
            gl.framebuffer_texture_2d(
                glow::DRAW_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            gl.clear_color(0.0, 0.0, 0.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
        Ok(())
    }

    /// Waits until the GPU is done with what it was given.
    fn finish(&self) {
        // In nanoseconds: longer than anything takes.
        const LIMIT: i32 = 1_000_000_000;
        unsafe {
            let Some(done) = self.gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0).ok() else {
                return self.gl.finish();
            };
            self.gl
                .client_wait_sync(done, glow::SYNC_FLUSH_COMMANDS_BIT, LIMIT);
            self.gl.delete_sync(done);
        }
    }

    /// Copies a frame from memory into the frame texture. `data` holds `height` rows
    /// `stride` bytes apart, of 4-byte pixels in BGRx order if `bgr`, else RGBx.
    pub fn upload(
        &mut self,
        data: &[u8],
        width: u32,
        height: u32,
        stride: u32,
        bgr: bool,
    ) -> Result<()> {
        let needed = stride as usize * (height as usize).saturating_sub(1) + width as usize * 4;
        ensure!(
            stride as usize >= width as usize * 4
                && stride.is_multiple_of(4)
                && data.len() >= needed,
            "the producer's frames don't fit the format it gave ({width}x{height}, 4 bytes a \
             pixel, {stride} a row, but {} bytes)",
            data.len()
        );
        let (texture, (w, h)) = self.frame_texture(width, height)?;
        let buffer = match self.upload {
            Some(buffer) => buffer,
            None => unsafe { self.gl.create_buffer().map_err(Error::msg)? },
        };
        self.upload = Some(buffer);
        let format = if bgr { glow::BGRA } else { glow::RGBA };
        unsafe {
            let gl = &self.gl;
            // Through a buffer the GPU swaps the bytes; straight from memory the driver
            // does, which takes four times as long.
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, Some(buffer));
            gl.buffer_data_u8_slice(
                glow::PIXEL_UNPACK_BUFFER,
                &data[..needed],
                glow::STREAM_DRAW,
            );
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, (stride / 4) as i32);
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                0,
                w,
                h,
                format,
                glow::UNSIGNED_BYTE,
                PixelUnpackData::BufferOffset(0),
            );
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
        }
        Ok(())
    }

    /// The DMA-BUF layouts (modifiers) of `fourcc` frames this GPU can import, best first.
    /// Empty if it can't import DMA-BUFs at all.
    pub fn dmabuf_modifiers(&self, fourcc: u32) -> Vec<u64> {
        let Some(f) = &self.egl.dmabuf else {
            return Vec::new();
        };
        let fourcc = fourcc as EglInt;
        let mut count = 0;
        let null = null_mut();
        if unsafe { (f.query_modifiers)(self.display, fourcc, 0, null, null_mut(), &mut count) }
            == 0
        {
            return Vec::new();
        }
        let mut modifiers = vec![0; count.max(0) as usize];
        let mut external = vec![0; modifiers.len()];
        let ok = unsafe {
            (f.query_modifiers)(
                self.display,
                fourcc,
                count,
                modifiers.as_mut_ptr(),
                external.as_mut_ptr(),
                &mut count,
            )
        };
        if ok == 0 {
            return Vec::new();
        }
        // "External only" layouts can't be read as an ordinary texture.
        modifiers
            .into_iter()
            .zip(external)
            .take(count.max(0) as usize)
            .filter_map(|(modifier, external)| (external == 0).then_some(modifier))
            .collect()
    }

    /// Copies a frame from a DMA-BUF into the frame texture, entirely on the GPU.
    pub fn import(&mut self, frame: &DmaBuf) -> Result<()> {
        let key = BufferKey::of(frame)?;
        self.imports += 1;
        let i = match self.imported.iter().position(|i| i.key == key) {
            Some(i) => i,
            None => {
                let new = self.import_buffer(frame, key)?;
                self.imported.push(new);
                self.imported.len() - 1
            }
        };
        self.imported[i].used = self.imports;
        let read = self.imported[i].framebuffer;
        let result = self.copy_from(read, frame.width, frame.height);
        // From here on it may be drawn over.
        self.finish();
        let imports = self.imports;
        let old = self
            .imported
            .extract_if(.., |i| i.used + FORGET_AFTER < imports);
        let old: Vec<_> = old.collect();
        old.into_iter().for_each(|i| self.forget(i));
        result
    }

    /// Forgets the DMA-BUFs imported, as they may not come again (the format changed,
    /// or the source).
    pub fn forget_imports(&mut self) {
        mem::take(&mut self.imported)
            .into_iter()
            .for_each(|i| self.forget(i));
    }

    fn forget(&self, imported: Imported) {
        unsafe {
            self.gl.delete_framebuffer(imported.framebuffer);
            self.gl.delete_texture(imported.texture);
            if let Some(f) = &self.egl.dmabuf {
                (f.destroy_image)(self.display, imported.image);
            }
        }
    }

    /// Makes a DMA-BUF a texture, ready to copy from.
    fn import_buffer(&mut self, frame: &DmaBuf, key: BufferKey) -> Result<Imported> {
        let images = self.images().context("this GPU can't import DMA-BUFs")?;
        let image = images.import(frame)?;
        let gl = &self.gl;
        unsafe {
            let texture = match images.texture(gl, image) {
                Ok(texture) => texture,
                Err(e) => {
                    images.destroy(image);
                    return Err(e.context("making a texture"));
                }
            };
            let framebuffer = match gl.create_framebuffer() {
                Ok(framebuffer) => framebuffer,
                Err(e) => {
                    gl.delete_texture(texture);
                    images.destroy(image);
                    bail!("making a framebuffer: {e}");
                }
            };
            let imported = Imported {
                key,
                image,
                texture,
                framebuffer,
                used: 0,
            };
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(imported.framebuffer));
            gl.framebuffer_texture_2d(
                glow::READ_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(imported.texture),
                0,
            );
            let complete =
                gl.check_framebuffer_status(glow::READ_FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE;
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
            if !complete {
                self.forget(imported);
                bail!("can't read the imported frame");
            }
            Ok(imported)
        }
    }

    /// What importing DMA-BUFs takes, if this GPU can.
    pub fn images(&self) -> Option<Images> {
        let f = self.egl.dmabuf.as_ref()?;
        Some(Images {
            display: self.display,
            get_error: self.egl.get_error,
            get_proc_address: self.egl.get_proc_address,
            create_image: f.create_image,
            destroy_image: f.destroy_image,
            image_target_texture: f.image_target_texture,
        })
    }

    /// Blits a frame from `read` into the frame texture (also converting its channel
    /// order).
    fn copy_from(&mut self, read: glow::NativeFramebuffer, width: u32, height: u32) -> Result<()> {
        let (target, (w, h)) = self.frame_texture(width, height)?;
        let (_, draw) = self.framebuffers()?;
        unsafe {
            let gl = &self.gl;
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(read));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(draw));
            gl.framebuffer_texture_2d(
                glow::DRAW_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(target),
                0,
            );
            let complete =
                gl.check_framebuffer_status(glow::DRAW_FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE;
            if complete {
                gl.blit_framebuffer(
                    0,
                    0,
                    w,
                    h,
                    0,
                    0,
                    w,
                    h,
                    glow::COLOR_BUFFER_BIT,
                    glow::NEAREST,
                );
            }
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            ensure!(complete, "can't copy the imported frame");
        }
        Ok(())
    }
}

/// Another OpenGL context on the same GPU, sharing the first one's textures: for another
/// thread to work on them.
pub struct Shared {
    make_current:
        unsafe extern "C" fn(EglDisplay, *mut c_void, *mut c_void, EglContext) -> EglBoolean,
    get_proc_address: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    destroy_context: unsafe extern "C" fn(EglDisplay, EglContext) -> EglBoolean,
    get_error: unsafe extern "C" fn() -> EglInt,
    display: EglDisplay,
    context: EglContext,
}

// SAFETY: EGL contexts may be made current on any thread (on one at a time).
unsafe impl Send for Shared {}

impl Shared {
    /// Makes it current on the calling thread.
    pub fn make_current(&self) -> Result<()> {
        let ok = unsafe { (self.make_current)(self.display, null_mut(), null_mut(), self.context) };
        ensure!(ok != 0, "eglMakeCurrent failed (EGL error {:#x})", unsafe {
            (self.get_error)()
        });
        Ok(())
    }

    /// Makes no context current on the calling thread.
    pub fn release(&self) {
        unsafe { (self.make_current)(self.display, null_mut(), null_mut(), null_mut()) };
    }

    /// OpenGL's functions, for the thread it's current on.
    pub fn gl(&self) -> glow::Context {
        unsafe {
            glow::Context::from_loader_function_cstr(|name| (self.get_proc_address)(name.as_ptr()))
        }
    }
}

impl crate::Worker for Shared {
    fn enter(&self) -> Result<()> {
        self.make_current()
    }

    fn leave(&self) {
        self.release();
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        unsafe { (self.destroy_context)(self.display, self.context) };
    }
}

impl Gpu {
    /// Another context that shares this one's textures. It must be gone before this is.
    pub fn share(&self) -> Result<Shared> {
        let attribs = [
            EGL_RENDERABLE_TYPE,
            EGL_OPENGL_BIT,
            EGL_SURFACE_TYPE,
            EGL_PBUFFER_BIT,
            EGL_NONE,
        ];
        let egl = &self.egl;
        unsafe {
            let (mut config, mut count) = (null_mut(), 0);
            let ok =
                (egl.choose_config)(self.display, attribs.as_ptr(), &mut config, 1, &mut count);
            egl.check(ok != 0 && count > 0, "eglChooseConfig")?;
            let attribs = [
                EGL_CONTEXT_MAJOR_VERSION,
                self.version.0,
                EGL_CONTEXT_MINOR_VERSION,
                self.version.1,
                EGL_CONTEXT_OPENGL_PROFILE_MASK,
                EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT,
                EGL_NONE,
            ];
            let context =
                (egl.create_context)(self.display, config, self.context, attribs.as_ptr());
            egl.check(!context.is_null(), "eglCreateContext")?;
            Ok(Shared {
                make_current: egl.make_current,
                get_proc_address: egl.get_proc_address,
                destroy_context: egl.destroy_context,
                get_error: egl.get_error,
                display: self.display,
                context,
            })
        }
    }
}

impl Screen for Gpu {
    type Copy = Scaled;

    /// The frame texture's.
    fn size(&self) -> Option<(u32, u32)> {
        self.frame.map(|(_, size)| size)
    }

    fn copy(&mut self, size: (u32, u32)) -> Result<Scaled> {
        Scaled::new(&self.gl, self.size().context(NO_FRAME)?, size)
    }

    fn refresh(&mut self, copy: &Scaled) -> Result<()> {
        let (frame, size) = self.frame.context(NO_FRAME)?;
        let scaler = match &mut self.scaler {
            Some(scaler) => scaler,
            none => none.insert(Scaler::new(&self.gl)?),
        };
        scaler.scale(frame, size, copy)
    }

    type Worker = Shared;

    fn worker(&self) -> Result<Shared> {
        self.share()
    }

    fn source(&self, copy: Option<&Scaled>) -> Result<Source> {
        let (texture, size) = match copy {
            Some(copy) => (copy.texture, copy.size),
            None => self.frame.context(NO_FRAME)?,
        };
        Ok(Source {
            device: self.encoder.clone(),
            input: Input::OpenGl(texture.0.get()),
            // The textures are RGBA8: bytes R, G, B, A, which NVENC calls ABGR.
            format: NV_ENC_BUFFER_FORMAT_ABGR,
            size,
        })
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        self.scaler = None;
        self.forget_imports();
        unsafe {
            if let Some((texture, _)) = self.frame.take() {
                self.gl.delete_texture(texture);
            }
            if let Some((read, draw)) = self.blit.take() {
                self.gl.delete_framebuffer(read);
                self.gl.delete_framebuffer(draw);
            }
            if let Some(buffer) = self.upload.take() {
                self.gl.delete_buffer(buffer);
            }
            (self.egl.make_current)(self.display, null_mut(), null_mut(), null_mut());
            (self.egl.destroy_context)(self.display, self.context);
            (self.egl.terminate)(self.display);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::EncoderConfig;
    use crate::nvenc::Encoder;
    use std::time::Instant;

    /// Encoders are opened and closed on another thread (see `Renditions`), and encode on
    /// the capture thread. Writes what it encodes to `REMDES_TEST_OUT`, if that's set: the
    /// frames' shades must change from one to the next.
    #[test]
    #[ignore = "needs an NVIDIA GPU"]
    fn sessions_opened_elsewhere_encode_here() {
        let (w, h) = (640u32, 360u32);
        let mut gpu = Gpu::new(None).unwrap();
        let frame = |shade: u8| -> Vec<u8> {
            let mut px = vec![0u8; (w * h * 4) as usize];
            for (i, p) in px.chunks_mut(4).enumerate() {
                let x = (i as u32 % w) as u8;
                p.copy_from_slice(&[x.wrapping_add(shade), shade, 255 - x, 255]);
            }
            px
        };
        gpu.upload(&frame(0), w, h, w * 4, false).unwrap();
        gpu.finish();
        let source = gpu.source(None).unwrap();
        let shared = gpu.share().unwrap();
        let cfg = EncoderConfig {
            bitrate: 5_000_000,
            fps: 60,
            preset: 1,
            yuv444: false,
            whole_frames: false,
        };
        let start = Instant::now();
        let (encoder, shared) = std::thread::spawn(move || {
            shared.make_current().unwrap();
            let encoder = Encoder::new(&source, &cfg);
            shared.release();
            (encoder, shared)
        })
        .join()
        .unwrap();
        let mut encoder = encoder.unwrap();
        eprintln!("opened elsewhere in {:?}", start.elapsed());
        let mut out = Vec::new();
        let mut stream = Vec::new();
        for id in 0..30u32 {
            gpu.upload(&frame((id * 8) as u8), w, h, w * 4, false)
                .unwrap();
            let t = Instant::now();
            let depth = encoder.encode(&mut out, id).unwrap();
            encoder.release().unwrap();
            eprintln!(
                "frame {id}: depth {depth:?}, {} bytes, {:?}",
                out.len(),
                t.elapsed()
            );
            stream.extend_from_slice(&out);
        }
        if let Some(path) = std::env::var_os("REMDES_TEST_OUT") {
            std::fs::write(path, &stream).unwrap();
        }
        let start = Instant::now();
        let shared = std::thread::spawn(move || {
            shared.make_current().unwrap();
            drop(encoder);
            shared.release();
            shared
        })
        .join()
        .unwrap();
        eprintln!("closed elsewhere in {:?}", start.elapsed());
        drop(shared);
    }

    /// A picture that changes all over from one frame to the next, as most do somewhere:
    /// colors that slide, a square that moves, and thin lines like text.
    fn moving(t: u32, (w, h): (u32, u32)) -> Vec<u8> {
        let mut px = vec![0u8; (w * h * 4) as usize];
        let square = ((t * 7) % (w - 96), (t * 3) % (h - 96));
        for (i, p) in px.chunks_mut(4).enumerate() {
            let (x, y) = (i as u32 % w, i as u32 / w);
            let mut rgb = [
                ((x + 4 * t) / 3 % 256) as u8,
                ((y + 2 * t) / 2 % 256) as u8,
                (((x + y) / 4 + t) % 256) as u8,
            ];
            let inside = |(sx, sy): (u32, u32)| x >= sx && x < sx + 96 && y >= sy && y < sy + 96;
            if inside(square) {
                rgb = [240, 240, 240];
            }
            if y % 16 < 2 && (x + 3 * t) % 40 < 30 {
                rgb = [16, 16, 16];
            }
            p.copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
        px
    }

    /// How close a decoded picture is to the one encoded (both RGBA), in dB: the PSNR of their
    /// red, green and blue.
    fn psnr(decoded: &[u8], encoded: &[u8]) -> f64 {
        let mut sum = 0u64;
        let (decoded, encoded) = (decoded.as_chunks::<4>().0, encoded.as_chunks::<4>().0);
        for (a, b) in decoded.iter().zip(encoded) {
            for c in 0..3 {
                sum += u64::from(a[c].abs_diff(b[c])).pow(2);
            }
        }
        let mse = sum as f64 / (encoded.len() * 3) as f64;
        if mse == 0.0 {
            99.0
        } else {
            10.0 * (255.0f64.powi(2) / mse).log10()
        }
    }

    fn average(values: &[f64]) -> f64 {
        values.iter().sum::<f64>() / values.len() as f64
    }

    /// Runs FFmpeg, if there is one, with `args` (split at spaces; they read stdin and write
    /// stdout), fed what `feed` writes. Hands `each` what it writes in pieces of `piece` bytes (the last
    /// may be shorter), and returns what it complained of.
    fn ffmpeg(
        args: &str,
        feed: impl FnOnce(&mut dyn std::io::Write) + Send,
        piece: usize,
        mut each: impl FnMut(&[u8]),
    ) -> Option<String> {
        use std::io::Read;
        use std::process::{Command, Stdio};
        let mut child = Command::new("ffmpeg")
            .args(["-hide_banner", "-v", "error"])
            .args(args.split(' '))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        let mut stdin = child.stdin.take()?;
        let mut stdout = child.stdout.take()?;
        let mut stderr = child.stderr.take()?;
        let complaints = std::thread::scope(|scope| {
            // (Fed until it quits, if it quits early: its complaints say why.)
            scope.spawn(move || feed(&mut stdin));
            let complaints = scope.spawn(move || {
                let mut text = String::new();
                stderr.read_to_string(&mut text).ok();
                text
            });
            let (mut buffer, mut chunk) = (Vec::new(), vec![0; 1 << 16]);
            loop {
                let read = stdout.read(&mut chunk).unwrap_or(0);
                buffer.extend_from_slice(&chunk[..read]);
                while buffer.len() >= piece || (read == 0 && !buffer.is_empty()) {
                    let end = piece.min(buffer.len());
                    each(&buffer[..end]);
                    buffer.drain(..end);
                }
                if read == 0 {
                    break;
                }
            }
            complaints.join().unwrap()
        });
        child.wait().ok()?;
        Some(complaints)
    }

    /// What a viewer sees of `stream`, decoded by FFmpeg (if there is one): how close each
    /// picture is to `moving` for each of `ids`, in dB. Fails if FFmpeg finds the stream
    /// broken anywhere.
    fn seen(stream: &[u8], ids: &[u32], size: (u32, u32)) -> Option<Vec<f64>> {
        let mut psnrs = Vec::new();
        let complaints = ffmpeg(
            "-f hevc -i - -f rawvideo -pix_fmt rgba -",
            |stdin| drop(stdin.write_all(stream)),
            (size.0 * size.1 * 4) as usize,
            |picture| {
                psnrs.push(
                    ids.get(psnrs.len())
                        .map(|&id| psnr(picture, &moving(id, size))),
                )
            },
        )?;
        assert!(
            complaints.is_empty(),
            "FFmpeg finds the stream broken:\n{complaints}"
        );
        assert_eq!(
            psnrs.len(),
            ids.len(),
            "FFmpeg decoded another number of pictures"
        );
        Some(psnrs.into_iter().flatten().collect())
    }

    /// What FFmpeg's own VA-API encoder (if there is one) makes of frames 0 to `count` on
    /// `node`, as the sharer encodes them: at a constant bitrate with a one-frame buffer, no
    /// other keyframe than the first, and the same quality level. How close each picture
    /// is, in dB.
    fn baseline(
        node: &str,
        cfg: &EncoderConfig,
        level: Option<u32>,
        count: u32,
    ) -> Option<Vec<f64>> {
        let size = (1280u32, 720u32);
        let (bitrate, fps) = (cfg.bitrate, cfg.fps);
        let level = level.map_or(String::new(), |level| {
            format!(" -compression_level {level}")
        });
        let args = format!(
            "-vaapi_device {node} -f rawvideo -pix_fmt rgba -s {}x{} -r {fps} -i - \
             -vf format=nv12,hwupload -c:v hevc_vaapi -rc_mode CBR -b:v {bitrate} \
             -maxrate {bitrate} -bufsize {} -bf 0 -g 100000{level} -f hevc -",
            size.0,
            size.1,
            bitrate / fps,
        );
        let mut stream = Vec::new();
        let complaints = ffmpeg(
            &args,
            |stdin| {
                for id in 0..count {
                    if stdin.write_all(&moving(id, size)).is_err() {
                        break;
                    }
                }
            },
            1 << 16,
            |bytes| stream.extend_from_slice(bytes),
        )?;
        if stream.is_empty() {
            eprintln!("FFmpeg can't encode with VA-API here: {complaints}");
            return None;
        }
        seen(&stream, &(0..count).collect::<Vec<_>>(), size)
    }

    /// Encodes with VA-API as a sharer would, through losses, a bitrate change, a keyframe
    /// and a new size. With FFmpeg there, decodes what a viewer would get, and checks that
    /// it's whole and as close to the pictures as FFmpeg's own encoder gets on the same GPU.
    /// Writes what a viewer could decode to `REMDES_TEST_OUT`.hevc, and the pictures it
    /// should show to `REMDES_TEST_OUT`.rgba, if that's set; with the second size in
    /// `REMDES_TEST_OUT`-2.*. `REMDES_TEST_YUV444` encodes 4:4:4.
    #[test]
    #[ignore = "needs a GPU with VA-API: REMDES_TEST_GPU, else /dev/dri/renderD128"]
    fn vaapi_streams_survive_losses() {
        let node = std::env::var("REMDES_TEST_GPU").unwrap_or("/dev/dri/renderD128".into());
        let out = std::env::var("REMDES_TEST_OUT").ok();
        let size = (1280u32, 720u32);
        let mut gpu = Gpu::new(Some(Path::new(&node))).unwrap();
        assert!(
            matches!(gpu.encoder, Device::Vaapi(_)),
            "{node} is NVIDIA's"
        );
        gpu.upload(&moving(0, size), size.0, size.1, size.0 * 4, false)
            .unwrap();
        let source = gpu.source(None).unwrap();
        let shared = gpu.share().unwrap();
        let cfg = EncoderConfig {
            bitrate: 8_000_000,
            fps: 60,
            preset: 1,
            yuv444: std::env::var_os("REMDES_TEST_YUV444").is_some(),
            whole_frames: false,
        };
        let start = Instant::now();
        let (encoder, shared) = std::thread::spawn({
            let cfg = cfg.clone();
            move || {
                shared.make_current().unwrap();
                let encoder = crate::encoder::Encoder::new(&source, &cfg);
                shared.release();
                (encoder, shared)
            }
        })
        .join()
        .unwrap();
        let mut encoder = encoder.unwrap();
        eprintln!("opened elsewhere in {:?}", start.elapsed());
        let crate::encoder::Encoder::Vaapi(vaapi) = &encoder else {
            panic!("not VA-API's encoder");
        };
        let level = vaapi.quality_level().map(|(level, _)| level);

        // What a viewer gets: the frames it can decode, and the pictures they show.
        let (mut stream, mut ids) = (Vec::new(), Vec::new());
        let mut out_frame = Vec::new();
        let mut sizes = Vec::new();
        for id in 0..120u32 {
            gpu.upload(&moving(id, size), size.0, size.1, size.0 * 4, false)
                .unwrap();
            match id {
                40 => encoder.set_bitrate(cfg.bitrate / 4, cfg.bitrate),
                80 => encoder.set_bitrate(cfg.bitrate, cfg.bitrate),
                // Lost on the way: 55 to 57, reported now. 58 and 59, predicted from them,
                // are of no use either.
                60 => assert!(encoder.invalidate(55, 57).unwrap()),
                100 => encoder.request_keyframe(),
                _ => {}
            }
            let t = Instant::now();
            let depth = encoder.encode(&mut out_frame, id).unwrap().unwrap();
            let took = t.elapsed();
            encoder.release().unwrap();
            let expected = match id {
                0 | 100 => 0,
                60 => 6,
                _ => 1,
            };
            assert_eq!(depth, expected, "frame {id}");
            sizes.push(out_frame.len());
            if id % 10 == 0 || (55..=61).contains(&id) {
                eprintln!(
                    "frame {id}: depth {depth}, {} bytes, QP {}, {took:?}",
                    out_frame.len(),
                    encoder.qp()
                );
            }
            if !(55..=59).contains(&id) {
                stream.extend_from_slice(&out_frame);
                ids.push(id);
            }
        }
        let bytes = |range: std::ops::Range<usize>| {
            sizes[range.clone()].iter().sum::<usize>() / range.len()
        };
        let (full, quarter) = (bytes(20..40), bytes(50..55));
        eprintln!("bytes a frame: {full} at 8 Mbps, {quarter} at 2 Mbps");
        assert!(quarter < full * 2 / 3, "the bitrate didn't drop");
        if let Some(out) = &out {
            std::fs::write(format!("{out}.hevc"), &stream).unwrap();
            let pictures: Vec<u8> = ids.iter().flat_map(|&id| moving(id, size)).collect();
            std::fs::write(format!("{out}.rgba"), &pictures).unwrap();
        }
        // Broken streams came out at 5 to 8 dB; at 2 Mbps, this picture settles near 19.
        const WORST: f64 = 15.0;
        match seen(&stream, &ids, size) {
            None => eprintln!("FFmpeg isn't here: what a viewer sees goes unchecked"),
            Some(psnrs) => {
                let of = |frames: std::ops::Range<u32>| {
                    let all: Vec<f64> = (ids.iter().zip(&psnrs))
                        .filter(|(id, _)| frames.contains(id))
                        .map(|(_, &psnr)| psnr)
                        .collect();
                    average(&all)
                };
                let (worst, at) = (psnrs.iter().zip(&ids))
                    .map(|(&psnr, &id)| (psnr, id))
                    .fold((f64::MAX, 0), |a, b| if b.0 < a.0 { b } else { a });
                eprintln!(
                    "PSNR: {:.1} dB at 8 Mbps (frames 20 to 39), {:.1} at 2 Mbps (40 to 79), \
                     {:.1} back at 8 (80 to 99), {:.1} from a keyframe (100 to 119); the worst \
                     {worst:.1} (frame {at})",
                    of(20..40),
                    of(40..80),
                    of(80..100),
                    of(100..120)
                );
                assert!(
                    worst > WORST,
                    "frame {at} is {worst:.1} dB from what was encoded"
                );
                // 4:4:4 has no baseline: FFmpeg's encoder would take other pictures.
                if let Some(base) = (!cfg.yuv444)
                    .then(|| baseline(&node, &cfg, level, 40))
                    .flatten()
                {
                    let (ours, theirs) = (of(20..40), average(&base[20..40]));
                    eprintln!("FFmpeg's encoder: {theirs:.1} dB at 8 Mbps (frames 20 to 39)");
                    assert!(
                        ours > theirs - 1.5,
                        "{ours:.1} dB at 8 Mbps, where FFmpeg's encoder gets {theirs:.1}"
                    );
                }
            }
        }

        // Another size, as when a viewer wants less: the same session, a new sequence. Not
        // whole 16x16 blocks either way, and cropped.
        let other = (1000u32, 562u32);
        gpu.upload(&moving(0, other), other.0, other.1, other.0 * 4, false)
            .unwrap();
        let source = gpu.source(None).unwrap();
        assert!(encoder.fits(&source, &cfg));
        encoder.rest().unwrap();
        let t = Instant::now();
        encoder.reuse(&source, &cfg).unwrap();
        eprintln!("reused for {other:?} in {:?}", t.elapsed());
        let mut stream = Vec::new();
        for id in 0..20u32 {
            gpu.upload(&moving(id, other), other.0, other.1, other.0 * 4, false)
                .unwrap();
            let depth = encoder.encode(&mut out_frame, 1000 + id).unwrap().unwrap();
            encoder.release().unwrap();
            assert_eq!(depth, u8::from(id > 0));
            stream.extend_from_slice(&out_frame);
        }
        if let Some(out) = &out {
            std::fs::write(format!("{out}-2.hevc"), &stream).unwrap();
            let pictures: Vec<u8> = (0..20).flat_map(|id| moving(id, other)).collect();
            std::fs::write(format!("{out}-2.rgba"), &pictures).unwrap();
        }
        if let Some(psnrs) = seen(&stream, &(0..20).collect::<Vec<_>>(), other) {
            let worst = psnrs.iter().copied().fold(f64::MAX, f64::min);
            eprintln!(
                "PSNR at {other:?}: {:.1} dB, the worst {worst:.1}",
                average(&psnrs)
            );
            assert!(
                worst > WORST,
                "a picture at {other:?} is {worst:.1} dB from what was encoded"
            );
        }

        let start = Instant::now();
        let shared = std::thread::spawn(move || {
            shared.make_current().unwrap();
            drop(encoder);
            shared.release();
            shared
        })
        .join()
        .unwrap();
        eprintln!("closed elsewhere in {:?}", start.elapsed());
        drop(shared);
    }
}
