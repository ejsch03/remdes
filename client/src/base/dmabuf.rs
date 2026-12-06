//! Shows pictures that VA-API decodes (on Intel and AMD GPUs) where they are: their planes are
//! DMA-BUFs, which the window's OpenGL samples as they are (EGL's DMA-BUF import), rather than
//! copies down to system memory and up again. On an Intel UHD 770, those copies took 10 ms
//! per 1440p frame.

use crate::*;
use glow::HasContext;
use std::{
    ffi::{c_int, c_void},
    ptr,
};

type EglDisplay = *mut c_void;
type EglImage = *mut c_void;
type EglInt = i32;

const EGL_NONE: EglInt = 0x3038;
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
const EGL_EXTENSIONS: EglInt = 0x3055;
const EGL_WIDTH: EglInt = 0x3057;
const EGL_HEIGHT: EglInt = 0x3056;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: EglInt = 0x3271;
/// For each of a layer's four planes: its file descriptor, offset, pitch, and the low and
/// high halves of its modifier.
const EGL_PLANES: [[EglInt; 5]; 4] = [
    [0x3272, 0x3273, 0x3274, 0x3443, 0x3444],
    [0x3275, 0x3276, 0x3277, 0x3445, 0x3446],
    [0x3278, 0x3279, 0x327A, 0x3447, 0x3448],
    [0x3440, 0x3441, 0x3442, 0x3449, 0x344A],
];

/// DRM formats for planes of 1, 2 and 4 bytes per pixel, whose channels are their bytes in
/// order, as in textures uploaded from system memory.
const DRM_FORMAT_R8: u32 = u32::from_le_bytes(*b"R8  ");
const DRM_FORMAT_GR88: u32 = u32::from_le_bytes(*b"GR88");
const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
/// No modifier: the layout is the driver's to know.
const DRM_FORMAT_MOD_INVALID: u64 = (1 << 56) - 1;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// `AVDRMFrameDescriptor` (libavutil/hwcontext_drm.h), and its parts.
#[repr(C)]
struct DrmFrame {
    object_count: c_int,
    objects: [DrmObject; 4],
    layer_count: c_int,
    layers: [DrmLayer; 4],
}

#[repr(C)]
struct DrmObject {
    fd: c_int,
    size: usize,
    modifier: u64,
}

#[repr(C)]
struct DrmLayer {
    format: u32,
    plane_count: c_int,
    planes: [DrmPlane; 4],
}

#[repr(C)]
struct DrmPlane {
    object: c_int,
    offset: isize,
    pitch: isize,
}

#[cfg(target_os = "linux")]
const _: () = assert!(size_of::<DrmFrame>() == size_of::<ffmpeg_sys_next::AVDRMFrameDescriptor>());

/// The EGL functions that it takes.
struct Egl {
    get_error: unsafe extern "C" fn() -> EglInt,
    create_image:
        unsafe extern "C" fn(EglDisplay, *mut c_void, u32, *mut c_void, *const EglInt) -> EglImage,
    destroy_image: unsafe extern "C" fn(EglDisplay, EglImage) -> u32,
    /// `glEGLImageTargetTexture2DOES`: makes the bound texture show an image.
    image_target_texture: unsafe extern "C" fn(u32, EglImage),
}

/// Makes the window's textures show pictures' DMA-BUFs.
pub struct Dmabufs {
    egl: Egl,
    display: EglDisplay,
    /// Whether EGL takes the planes' modifiers (how they're tiled or compressed).
    modifiers: bool,
    /// The images the textures show.
    images: Vec<EglImage>,
}

impl Dmabufs {
    /// For the window's OpenGL context, which is current: it must be EGL's, and able to
    /// import DMA-BUFs.
    #[cfg(not(any(windows, target_os = "macos")))]
    pub fn new() -> Result<Self> {
        use std::ffi::{CStr, c_char};

        /// The function `name`.
        ///
        /// # Safety
        /// `F` must be its type.
        unsafe fn find<F: Copy>(library: *mut c_void, name: &CStr) -> Result<F> {
            const { assert!(size_of::<F>() == size_of::<*mut c_void>()) };
            type GetProcAddress = unsafe extern "C" fn(*const c_char) -> *mut c_void;
            // SAFETY: a library handle, and names.
            let found = unsafe {
                let mut found = libc::dlsym(library, name.as_ptr());
                let get = libc::dlsym(library, c"eglGetProcAddress".as_ptr());
                if found.is_null() && !get.is_null() {
                    // Extensions' functions come from here.
                    let get = std::mem::transmute::<*mut c_void, GetProcAddress>(get);
                    found = get(name.as_ptr());
                }
                found
            };
            ensure!(!found.is_null(), "EGL has no {name:?}");
            // SAFETY: the caller's.
            Ok(unsafe { std::mem::transmute_copy(&found) })
        }
        // SAFETY: a library that's meant to be loaded this way.
        let library = unsafe { libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW) };
        ensure!(!library.is_null(), "no EGL");
        // SAFETY: these are the functions' types.
        let (current_display, query_string, egl) = unsafe {
            let current_display: unsafe extern "C" fn() -> EglDisplay =
                find(library, c"eglGetCurrentDisplay")?;
            let query_string: unsafe extern "C" fn(EglDisplay, EglInt) -> *const c_char =
                find(library, c"eglQueryString")?;
            let egl = Egl {
                get_error: find(library, c"eglGetError")?,
                create_image: find(library, c"eglCreateImageKHR")?,
                destroy_image: find(library, c"eglDestroyImageKHR")?,
                image_target_texture: find(library, c"glEGLImageTargetTexture2DOES")?,
            };
            (current_display, query_string, egl)
        };
        // SAFETY: plain calls; the string is EGL's, and lives as long as the display.
        let (display, extensions) = unsafe {
            let display = current_display();
            ensure!(!display.is_null(), "the window's OpenGL isn't EGL's");
            let extensions = query_string(display, EGL_EXTENSIONS);
            ensure!(!extensions.is_null(), "EGL names no extensions");
            (display, CStr::from_ptr(extensions).to_string_lossy())
        };
        let has = |name: &str| extensions.split_whitespace().any(|e| e == name);
        ensure!(
            has("EGL_EXT_image_dma_buf_import"),
            "EGL can't import DMA-BUFs"
        );
        Ok(Self {
            egl,
            display,
            modifiers: has("EGL_EXT_image_dma_buf_import_modifiers"),
            images: Vec::new(),
        })
    }

    /// Pictures go through system memory there.
    #[cfg(any(windows, target_os = "macos"))]
    pub fn new() -> Result<Self> {
        bail!("this viewer shows VA-API's pictures where they are on Linux only")
    }

    /// Makes `textures` show the planes of a picture exported as DMA-BUFs: for each texture,
    /// its plane's bytes per pixel and size. The OpenGL context must be current.
    pub fn show(
        &mut self,
        gl: &glow::Context,
        picture: &Picture,
        textures: &[(glow::NativeTexture, i32, (i32, i32))],
    ) -> Result<()> {
        let frame = picture.dmabufs().context("not a picture of DMA-BUFs")?;
        // SAFETY: what `Picture::dmabufs` gives, which lives as long as the picture.
        let frame = unsafe { &*frame.cast::<DrmFrame>() };
        // One layer per plane, as FFmpeg exports VA-API's pictures.
        let layers = usize::try_from(frame.layer_count).unwrap_or(0);
        ensure!(
            layers == textures.len() && layers <= frame.layers.len(),
            "the picture has {layers} layers, for {} planes",
            textures.len()
        );
        let mut images = Vec::new();
        let imported = (frame.layers.iter().zip(textures)).try_for_each(|(layer, texture)| {
            images.push(self.import(frame, layer, texture)?);
            Ok(())
        });
        if let Err(e) = imported {
            self.destroy(images);
            return Err(e);
        }
        // SAFETY: the textures are the context's, and the images live until the textures
        // show others. (Errors from before are cleared first.)
        unsafe {
            for _ in 0..8 {
                if gl.get_error() == glow::NO_ERROR {
                    break;
                }
            }
            for ((texture, ..), &image) in textures.iter().zip(&images) {
                gl.bind_texture(glow::TEXTURE_2D, Some(*texture));
                (self.egl.image_target_texture)(glow::TEXTURE_2D, image);
            }
        }
        let old = std::mem::replace(&mut self.images, images);
        self.destroy(old);
        // SAFETY: a plain call.
        match unsafe { gl.get_error() } {
            glow::NO_ERROR => Ok(()),
            e => bail!("OpenGL can't sample the picture's planes (error {e:#x})"),
        }
    }

    /// An image of one layer: `texture`'s plane.
    fn import(
        &self,
        frame: &DrmFrame,
        layer: &DrmLayer,
        &(_, bytes, (width, height)): &(glow::NativeTexture, i32, (i32, i32)),
    ) -> Result<EglImage> {
        let format = match bytes {
            1 => DRM_FORMAT_R8,
            2 => DRM_FORMAT_GR88,
            _ => DRM_FORMAT_ABGR8888,
        };
        let mut attributes = vec![
            EGL_WIDTH,
            width,
            EGL_HEIGHT,
            height,
            EGL_LINUX_DRM_FOURCC_EXT,
            format as EglInt,
        ];
        let planes = usize::try_from(layer.plane_count).unwrap_or(0);
        ensure!((1..=4).contains(&planes), "a layer has {planes} planes");
        let planes = layer.planes[..planes].iter().zip(&EGL_PLANES);
        for (plane, &[fd, offset, pitch, low, high]) in planes {
            let objects = usize::try_from(frame.object_count).unwrap_or(0);
            let object = (usize::try_from(plane.object).ok())
                .filter(|&o| o < objects.min(frame.objects.len()))
                .map(|o| &frame.objects[o])
                .context("a plane is in no buffer")?;
            attributes.extend([
                fd,
                object.fd,
                offset,
                plane.offset.try_into()?,
                pitch,
                plane.pitch.try_into()?,
            ]);
            match object.modifier {
                DRM_FORMAT_MOD_INVALID => {}
                modifier if self.modifiers => attributes.extend([
                    low,
                    modifier as u32 as EglInt,
                    high,
                    (modifier >> 32) as u32 as EglInt,
                ]),
                DRM_FORMAT_MOD_LINEAR => {}
                _ => bail!("EGL doesn't take the planes' tiling"),
            }
        }
        attributes.push(EGL_NONE);
        // SAFETY: the attributes end with EGL_NONE; EGL takes its own references to the
        // buffers.
        let image = unsafe {
            (self.egl.create_image)(
                self.display,
                ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                ptr::null_mut(),
                attributes.as_ptr(),
            )
        };
        if image.is_null() {
            // SAFETY: a plain call.
            let error = unsafe { (self.egl.get_error)() };
            bail!("EGL can't import the picture's planes (error {error:#x})");
        }
        Ok(image)
    }

    /// Lets go of the images, once the textures have storage of their own again (or are
    /// no longer drawn).
    pub fn release(&mut self) {
        let images = std::mem::take(&mut self.images);
        self.destroy(images);
    }

    fn destroy(&self, images: Vec<EglImage>) {
        for image in images {
            // SAFETY: made by `import`, and not destroyed since. Textures that showed it
            // keep what they need.
            unsafe { (self.egl.destroy_image)(self.display, image) };
        }
    }
}

impl Drop for Dmabufs {
    fn drop(&mut self) {
        self.release();
    }
}
