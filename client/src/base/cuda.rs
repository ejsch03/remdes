//! Copies pictures that NVIDIA's decoder leaves on the GPU straight into the textures they're
//! drawn from (CUDA's OpenGL interop), rather than down to system memory and up again: that
//! took 1.5 ms per 1440p frame at full clocks, and 3.3 ms per 4K one.

use crate::*;
use ffmpeg_sys_next as ff;
use std::{
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    ptr,
};

type Status = c_int;
type CuContext = *mut c_void;
type Resource = *mut c_void;
type Array = *mut c_void;

/// `AVCUDADeviceContext`: what FFmpeg's CUDA device holds.
#[repr(C)]
struct DeviceContext {
    context: CuContext,
    _stream: *mut c_void,
    _internal: *mut c_void,
}

/// `CUDA_MEMCPY2D`.
#[repr(C)]
struct Copy2D {
    src_x_in_bytes: usize,
    src_y: usize,
    src_memory_type: c_uint,
    src_host: *const c_void,
    src_device: u64,
    src_array: Array,
    src_pitch: usize,
    dst_x_in_bytes: usize,
    dst_y: usize,
    dst_memory_type: c_uint,
    dst_host: *mut c_void,
    dst_device: u64,
    dst_array: Array,
    dst_pitch: usize,
    width_in_bytes: usize,
    height: usize,
}

const DEVICE_MEMORY: c_uint = 2;
const ARRAY_MEMORY: c_uint = 3;
/// CUDA only writes to the textures, all of what it copies.
const WRITE_DISCARD: c_uint = 2;

/// A plane of a picture on the GPU, to copy into a texture.
pub struct GpuPlane {
    pub address: u64,
    /// The distance between rows.
    pub pitch: usize,
    /// The bytes and rows to copy.
    pub bytes: usize,
    pub rows: usize,
}

/// The CUDA driver's functions that it takes.
struct Driver {
    name_error: unsafe extern "C" fn(Status, *mut *const c_char) -> Status,
    push: unsafe extern "C" fn(CuContext) -> Status,
    pop: unsafe extern "C" fn(*mut CuContext) -> Status,
    register: unsafe extern "C" fn(*mut Resource, c_uint, c_uint, c_uint) -> Status,
    unregister: unsafe extern "C" fn(Resource) -> Status,
    map: unsafe extern "C" fn(c_uint, *mut Resource, *mut c_void) -> Status,
    unmap: unsafe extern "C" fn(c_uint, *mut Resource, *mut c_void) -> Status,
    array: unsafe extern "C" fn(*mut Array, Resource, c_uint, c_uint) -> Status,
    copy: unsafe extern "C" fn(*const Copy2D) -> Status,
}

impl Driver {
    /// FFmpeg has loaded it already, to decode.
    #[cfg(not(any(windows, target_os = "macos")))]
    fn load() -> Result<Self> {
        /// The function `name` of `library`.
        ///
        /// # Safety
        /// `F` must be its type.
        unsafe fn find<F: Copy>(library: *mut c_void, name: &CStr) -> Result<F> {
            const { assert!(size_of::<F>() == size_of::<*mut c_void>()) };
            // SAFETY: a library handle, and a name.
            let found = unsafe { libc::dlsym(library, name.as_ptr()) };
            ensure!(!found.is_null(), "the CUDA driver has no {name:?}");
            // SAFETY: the caller's.
            Ok(unsafe { std::mem::transmute_copy(&found) })
        }
        // SAFETY: a library that's meant to be loaded this way.
        let library = unsafe { libc::dlopen(c"libcuda.so.1".as_ptr(), libc::RTLD_NOW) };
        ensure!(!library.is_null(), "no CUDA driver");
        // SAFETY: the fields have the types of the functions named, in every version of the
        // driver since CUDA 6.
        unsafe {
            Ok(Self {
                name_error: find(library, c"cuGetErrorName")?,
                push: find(library, c"cuCtxPushCurrent_v2")?,
                pop: find(library, c"cuCtxPopCurrent_v2")?,
                register: find(library, c"cuGraphicsGLRegisterImage")?,
                unregister: find(library, c"cuGraphicsUnregisterResource")?,
                map: find(library, c"cuGraphicsMapResources")?,
                unmap: find(library, c"cuGraphicsUnmapResources")?,
                array: find(library, c"cuGraphicsSubResourceGetMappedArray")?,
                copy: find(library, c"cuMemcpy2D_v2")?,
            })
        }
    }

    /// Pictures go through system memory there.
    #[cfg(any(windows, target_os = "macos"))]
    fn load() -> Result<Self> {
        bail!("this viewer takes CUDA's pictures from the GPU on Linux only")
    }

    /// Turns what a CUDA function returned into an error, if it's one.
    fn check(&self, status: Status, what: &str) -> Result<()> {
        if status == 0 {
            return Ok(());
        }
        let mut name = ptr::null();
        // SAFETY: it points `name` at a static string, or leaves it.
        unsafe { (self.name_error)(status, &mut name) };
        if name.is_null() {
            bail!("{what}: CUDA error {status}");
        }
        // SAFETY: as above.
        let name = unsafe { CStr::from_ptr(name) }.to_string_lossy();
        bail!("{what}: {name}")
    }

    /// Runs `f` with `context` current, as it must be for all of this.
    fn within<T>(&self, context: CuContext, f: impl FnOnce() -> Result<T>) -> Result<T> {
        // SAFETY: the caller keeps the context.
        let pushed = unsafe { (self.push)(context) };
        self.check(pushed, "using the decoder's CUDA context")?;
        let result = f();
        let mut popped = ptr::null_mut();
        // SAFETY: pushed above.
        unsafe { (self.pop)(&mut popped) };
        result
    }

    /// Copies `plane` into the texture of `resource`, which is mapped.
    fn copy_plane(&self, resource: Resource, plane: &GpuPlane) -> Result<()> {
        let mut array = ptr::null_mut();
        // SAFETY: mapped, and its texture has one level.
        let found = unsafe { (self.array)(&mut array, resource, 0, 0) };
        self.check(found, "finding a texture's memory")?;
        let copy = Copy2D {
            src_x_in_bytes: 0,
            src_y: 0,
            src_memory_type: DEVICE_MEMORY,
            src_host: ptr::null(),
            src_device: plane.address,
            src_array: ptr::null_mut(),
            src_pitch: plane.pitch,
            dst_x_in_bytes: 0,
            dst_y: 0,
            dst_memory_type: ARRAY_MEMORY,
            dst_host: ptr::null_mut(),
            dst_device: 0,
            dst_array: array,
            dst_pitch: 0,
            width_in_bytes: plane.bytes,
            height: plane.rows,
        };
        // SAFETY: the plane and the texture both have that many bytes and rows. The copy is
        // queued on the stream FFmpeg decodes on too, so the frame isn't decoded into again
        // before it's done.
        self.check(unsafe { (self.copy)(&copy) }, "copying a plane")
    }
}

/// Textures that CUDA writes pictures into, for one CUDA device.
pub struct Interop {
    driver: Driver,
    /// FFmpeg's CUDA device, kept as long as this is: textures are registered with it.
    device: *mut ff::AVBufferRef,
    context: CuContext,
    /// The textures' registrations, in the order of the planes.
    resources: Vec<Resource>,
}

impl Interop {
    /// For pictures from the CUDA device that `picture` is on.
    pub fn new(picture: &Picture) -> Result<Self> {
        let device = picture.cuda_device().context("not a CUDA picture")?;
        let driver = Driver::load()?;
        // SAFETY: a CUDA device's context is an `AVCUDADeviceContext`, which lives as long
        // as the reference taken here.
        unsafe {
            let device = ff::av_buffer_ref(device);
            ensure!(!device.is_null(), "out of memory");
            let hwctx = (*(*device).data.cast::<ff::AVHWDeviceContext>()).hwctx;
            Ok(Self {
                driver,
                device,
                context: (*hwctx.cast::<DeviceContext>()).context,
                resources: Vec::new(),
            })
        }
    }

    /// Whether `picture` is on this device.
    pub fn serves(&self, picture: &Picture) -> bool {
        // SAFETY: both are references to devices, which keep their data.
        let same = |device: *mut ff::AVBufferRef| unsafe { (*device).data == (*self.device).data };
        picture.cuda_device().is_some_and(same)
    }

    /// Whether it writes into textures already.
    pub fn is_registered(&self) -> bool {
        !self.resources.is_empty()
    }

    /// Writes into these textures from now on, in the order of the planes. The OpenGL
    /// context they're in must be current.
    pub fn register(&mut self, textures: &[glow::NativeTexture]) -> Result<()> {
        self.unregister();
        let (driver, resources) = (&self.driver, &mut self.resources);
        let registered = driver.within(self.context, || {
            for texture in textures {
                let mut resource = ptr::null_mut();
                // SAFETY: a texture of the current OpenGL context, with storage of a format
                // CUDA takes (R8, RG8 or RGBA8).
                let status = unsafe {
                    (driver.register)(
                        &mut resource,
                        texture.0.get(),
                        glow::TEXTURE_2D,
                        WRITE_DISCARD,
                    )
                };
                driver.check(status, "registering a texture")?;
                resources.push(resource);
            }
            Ok(())
        });
        if registered.is_err() {
            self.unregister();
        }
        registered
    }

    /// Lets go of the textures, as it must before they get new storage or are deleted.
    pub fn unregister(&mut self) {
        let resources = std::mem::take(&mut self.resources);
        if resources.is_empty() {
            return;
        }
        let driver = &self.driver;
        let _ = driver.within(self.context, || {
            for resource in resources {
                // SAFETY: registered by `register`, and not since unregistered.
                unsafe { (driver.unregister)(resource) };
            }
            Ok(())
        });
    }

    /// Copies the picture's planes into the textures. OpenGL draws from them only once
    /// that's done, and CUDA copies only once what OpenGL drew before is.
    pub fn copy(&mut self, planes: &[GpuPlane]) -> Result<()> {
        ensure!(
            planes.len() == self.resources.len(),
            "planes and textures don't match"
        );
        let (driver, resources) = (&self.driver, &mut self.resources);
        let (count, all) = (resources.len() as c_uint, resources.as_mut_ptr());
        driver.within(self.context, || {
            // SAFETY: registered, and not mapped.
            let mapped = unsafe { (driver.map)(count, all, ptr::null_mut()) };
            driver.check(mapped, "mapping the textures")?;
            let copied = (resources.iter().zip(planes))
                .try_for_each(|(&resource, plane)| driver.copy_plane(resource, plane));
            // SAFETY: mapped above.
            let unmapped = unsafe { (driver.unmap)(count, all, ptr::null_mut()) };
            copied.and(driver.check(unmapped, "unmapping the textures"))
        })
    }
}

impl Drop for Interop {
    fn drop(&mut self) {
        self.unregister();
        // SAFETY: taken in `new`.
        unsafe { ff::av_buffer_unref(&mut self.device) };
    }
}
