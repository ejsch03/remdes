//! Takes the pictures that D3D11VA decodes on Windows to the textures they're drawn from
//! without leaving the GPU (WGL_NV_DX_interop2), rather than down to system memory and up
//! again. Decoded pictures are slices of an NV12 texture array, which OpenGL can't read:
//! Direct3D copies the slice out and splits it into a texture for Y and one for U and V,
//! which OpenGL shares. The first picture shown that way is checked against the same one
//! through system memory, and pictures keep going that way unless they're the same.

use crate::*;
use ffmpeg_sys_next as ff;
use glow::{HasContext, PixelPackData};
use std::{
    ffi::{CStr, c_char, c_void},
    io,
    ptr::{null, null_mut},
    slice,
};
use windows::{
    Win32::{
        Graphics::{
            Direct3D::{
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D11_SRV_DIMENSION_TEXTURE2D, ID3DBlob,
            },
            Direct3D11::*,
            Dxgi::Common::*,
        },
        System::LibraryLoader::{GetProcAddress, LoadLibraryW},
    },
    core::{HRESULT, Interface, PCSTR, s, w},
};

type Handle = *mut c_void;

/// `AVD3D11VADeviceContext` (from hwcontext_d3d11va.h, which this build's FFmpeg bindings
/// leave out).
#[repr(C)]
struct DeviceContext {
    device: *mut c_void,
    context: *mut c_void,
    _video_device: *mut c_void,
    _video_context: *mut c_void,
    lock: Option<unsafe extern "C" fn(*mut c_void)>,
    unlock: Option<unsafe extern "C" fn(*mut c_void)>,
    lock_ctx: *mut c_void,
}

/// OpenGL only reads what Direct3D writes.
const WGL_ACCESS_READ_ONLY_NV: u32 = 0;

/// WGL_NV_DX_interop2's functions, and glDeleteTextures, to let go of textures without a
/// `glow::Context`.
struct Wgl {
    open_device: unsafe extern "system" fn(*mut c_void) -> Handle,
    close_device: unsafe extern "system" fn(Handle) -> i32,
    register: unsafe extern "system" fn(Handle, *mut c_void, u32, u32, u32) -> Handle,
    unregister: unsafe extern "system" fn(Handle, Handle) -> i32,
    lock: unsafe extern "system" fn(Handle, i32, *mut Handle) -> i32,
    unlock: unsafe extern "system" fn(Handle, i32, *mut Handle) -> i32,
    delete_textures: unsafe extern "system" fn(i32, *const u32),
}

/// A function of the window's OpenGL, which must be current.
///
/// # Safety
/// `F` must be its type.
unsafe fn gl_function<F: Copy>(name: &CStr) -> Result<F> {
    const { assert!(size_of::<F>() == size_of::<*mut c_void>()) };
    // SAFETY: a name, with a current context.
    let found = unsafe { sdl2::sys::SDL_GL_GetProcAddress(name.as_ptr()) };
    // (Some drivers return small numbers for functions they don't have.)
    let address = found as usize;
    ensure!(
        address > 3 && address != usize::MAX,
        "the window's OpenGL has no {name:?}"
    );
    // SAFETY: the caller's.
    Ok(unsafe { std::mem::transmute_copy(&found) })
}

impl Wgl {
    /// From the window's OpenGL context, which must be current.
    fn load() -> Result<Self> {
        ensure!(
            wgl_extensions()?
                .split_ascii_whitespace()
                .any(|e| e == "WGL_NV_DX_interop2"),
            "the window's OpenGL can't share Direct3D's textures (no WGL_NV_DX_interop2)"
        );
        // SAFETY: the fields have the types of the functions named.
        unsafe {
            Ok(Self {
                open_device: gl_function(c"wglDXOpenDeviceNV")?,
                close_device: gl_function(c"wglDXCloseDeviceNV")?,
                register: gl_function(c"wglDXRegisterObjectNV")?,
                unregister: gl_function(c"wglDXUnregisterObjectNV")?,
                lock: gl_function(c"wglDXLockObjectsNV")?,
                unlock: gl_function(c"wglDXUnlockObjectsNV")?,
                delete_textures: gl_function(c"glDeleteTextures")?,
            })
        }
    }
}

/// The WGL extensions of the window's OpenGL context, which must be current.
fn wgl_extensions() -> Result<String> {
    type CurrentDc = unsafe extern "system" fn() -> *mut c_void;
    type Extensions = unsafe extern "system" fn(*mut c_void) -> *const c_char;
    // SAFETY: opengl32.dll is loaded already (for the window), and stays; the types are
    // the functions'.
    unsafe {
        let opengl = LoadLibraryW(w!("opengl32.dll"))
            .map_err(|e| anyhow!("opengl32.dll not found ({e})"))?;
        let current_dc = GetProcAddress(opengl, s!("wglGetCurrentDC"))
            .context("opengl32.dll lacks wglGetCurrentDC")?;
        let current_dc: CurrentDc = std::mem::transmute(current_dc);
        let extensions: Extensions = gl_function(c"wglGetExtensionsStringARB")?;
        let list = extensions(current_dc());
        ensure!(!list.is_null(), "no WGL extensions");
        Ok(CStr::from_ptr(list).to_string_lossy().into_owned())
    }
}

/// Textures that Direct3D copies pictures into and OpenGL draws from, for one D3D11 device.
pub struct DxInterop {
    wgl: Wgl,
    /// FFmpeg's D3D11 device, kept as long as this is.
    device: *mut ff::AVBufferRef,
    hwctx: *const DeviceContext,
    d3d: ID3D11Device,
    context: ID3D11DeviceContext,
    vertices: ID3D11VertexShader,
    pixels: ID3D11PixelShader,
    /// Draws triangles either way round.
    rasterizer: ID3D11RasterizerState,
    /// The device, as OpenGL knows it.
    shared: Handle,
    planes: Option<Planes>,
    /// Whether OpenGL may read the textures (and Direct3D may not write them).
    locked: bool,
    /// Whether a picture shown was found to be the same as through system memory.
    checked: bool,
}

/// What pictures of one size go through.
struct Planes {
    /// The size of the decoder's textures, and of the pictures.
    pool: (u32, u32),
    size: (i32, i32),
    /// A copy of the picture, and its planes as textures to read.
    copy: ID3D11Texture2D,
    read: [ID3D11ShaderResourceView; 2],
    /// Y, and U and V, as drawn by Direct3D (in the first channels of RGBA textures:
    /// every driver shares that format)...
    targets: [ID3D11Texture2D; 2],
    drawn: [ID3D11RenderTargetView; 2],
    /// ...and read by OpenGL, once registered.
    textures: [glow::NativeTexture; 2],
    objects: [Handle; 2],
}

impl DxInterop {
    /// For pictures from the D3D11 device that `picture` is on. The window's OpenGL context
    /// must be current.
    pub fn new(picture: &Picture) -> Result<Self> {
        let device = picture.d3d11_device().context("not a D3D11 picture")?;
        let wgl = Wgl::load()?;
        // SAFETY: a D3D11 device's context is an `AVD3D11VADeviceContext`, which lives as
        // long as the device (the picture's now, the reference taken below later).
        unsafe {
            let hwctx = (*(*device).data.cast::<ff::AVHWDeviceContext>())
                .hwctx
                .cast::<DeviceContext>();
            let d3d = ID3D11Device::from_raw_borrowed(&(*hwctx).device)
                .context("FFmpeg's D3D11 device has no device")?
                .clone();
            let context = ID3D11DeviceContext::from_raw_borrowed(&(*hwctx).context)
                .context("FFmpeg's D3D11 device has no context")?
                .clone();
            let (mut vertices, mut pixels) = (None, None);
            let code = compile(s!("cover"), s!("vs_5_0"))?;
            d3d.CreateVertexShader(bytes(&code), None, Some(&mut vertices))?;
            let code = compile(s!("copy"), s!("ps_5_0"))?;
            d3d.CreatePixelShader(bytes(&code), None, Some(&mut pixels))?;
            let vertices = vertices.context("CreateVertexShader returned nothing")?;
            let pixels = pixels.context("CreatePixelShader returned nothing")?;
            let desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            let mut rasterizer = None;
            d3d.CreateRasterizerState(&desc, Some(&mut rasterizer))?;
            let rasterizer = rasterizer.context("CreateRasterizerState returned nothing")?;

            let shared = (wgl.open_device)(d3d.as_raw());
            ensure!(
                !shared.is_null(),
                "OpenGL can't share the decoder's D3D11 device: {}",
                io::Error::last_os_error()
            );
            let device = ff::av_buffer_ref(device);
            if device.is_null() {
                (wgl.close_device)(shared);
                bail!("out of memory");
            }
            Ok(Self {
                wgl,
                device,
                hwctx,
                d3d,
                context,
                vertices,
                pixels,
                rasterizer,
                shared,
                planes: None,
                locked: false,
                checked: false,
            })
        }
    }

    /// Whether `picture` is on this device.
    pub fn serves(&self, picture: &Picture) -> bool {
        // SAFETY: both are references to devices, which keep their data.
        let same = |device: *mut ff::AVBufferRef| unsafe { (*device).data == (*self.device).data };
        picture.d3d11_device().is_some_and(same)
    }

    /// The textures of Y, and of U and V, while they show a picture.
    pub fn textures(&self) -> Option<[glow::NativeTexture; 2]> {
        let planes = self.planes.as_ref().filter(|_| self.locked)?;
        Some(planes.textures)
    }

    /// Copies a picture into the textures, for OpenGL to draw from until the next one. The
    /// window's OpenGL context must be current.
    pub fn show(&mut self, gl: &glow::Context, picture: &Picture) -> Result<()> {
        let (source, index) = picture.d3d11_texture().context("not a D3D11 picture")?;
        // SAFETY: FFmpeg's D3D11 pictures are in a texture array, which outlives them.
        let source = unsafe { ID3D11Texture2D::from_raw_borrowed(&source) }
            .context("a D3D11 picture without a texture")?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut desc) };
        ensure!(
            desc.Format == DXGI_FORMAT_NV12,
            "the decoder's pictures aren't NV12 ({})",
            desc.Format.0
        );
        ensure!(
            index < desc.ArraySize,
            "a picture beyond the decoder's textures"
        );
        let (pool, size) = ((desc.Width, desc.Height), picture.size());
        if self
            .planes
            .as_ref()
            .is_none_or(|p| (p.pool, p.size) != (pool, size))
        {
            self.let_go();
            self.make_planes(gl, pool, size)?;
        }
        let planes = self.planes.as_ref().context("no textures")?;
        let objects = planes.objects.as_ptr().cast_mut();
        if self.locked {
            // Direct3D may write them again.
            self.locked = false;
            let unlocked = unsafe { (self.wgl.unlock)(self.shared, 2, objects) };
            ensure!(
                unlocked != 0,
                "wglDXUnlockObjectsNV failed: {}",
                io::Error::last_os_error()
            );
        }
        self.draw(planes, source, index * desc.MipLevels.max(1), size);
        let locked = unsafe { (self.wgl.lock)(self.shared, 2, objects) };
        ensure!(
            locked != 0,
            "wglDXLockObjectsNV failed: {}",
            io::Error::last_os_error()
        );
        self.locked = true;
        if !self.checked {
            self.check(gl, picture)?;
            self.checked = true;
        }
        Ok(())
    }

    /// Makes what pictures of `size` go through, with the decoder's textures of size `pool`.
    fn make_planes(
        &mut self,
        gl: &glow::Context,
        pool: (u32, u32),
        size: (i32, i32),
    ) -> Result<()> {
        let (width, height) = (size.0 as u32, size.1 as u32);
        ensure!(
            size.0 > 0 && size.1 > 0 && width <= pool.0 && height <= pool.1,
            "a picture larger than the decoder's textures"
        );
        let d3d = &self.d3d;
        let copy = texture(d3d, DXGI_FORMAT_NV12, pool, D3D11_BIND_SHADER_RESOURCE.0)?;
        let view = |format| {
            let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: format,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let mut view = None;
            unsafe { d3d.CreateShaderResourceView(&copy, Some(&desc), Some(&mut view))? };
            view.context("CreateShaderResourceView returned nothing")
        };
        // NV12's planes, seen apart.
        let read = [view(DXGI_FORMAT_R8_UNORM)?, view(DXGI_FORMAT_R8G8_UNORM)?];
        let both = D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0;
        let chroma = (width.div_ceil(2), height.div_ceil(2));
        let targets = [
            texture(d3d, DXGI_FORMAT_R8G8B8A8_UNORM, (width, height), both)?,
            texture(d3d, DXGI_FORMAT_R8G8B8A8_UNORM, chroma, both)?,
        ];
        let drawn = |texture: &ID3D11Texture2D| {
            let mut view = None;
            unsafe { d3d.CreateRenderTargetView(texture, None, Some(&mut view))? };
            view.context("CreateRenderTargetView returned nothing")
        };
        let drawn = [drawn(&targets[0])?, drawn(&targets[1])?];
        let textures = unsafe {
            let first = gl.create_texture().map_err(Error::msg)?;
            let second = gl.create_texture().map_err(Error::msg);
            let second = second.inspect_err(|_| gl.delete_texture(first))?;
            [first, second]
        };
        for texture in textures {
            unsafe {
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                for (param, value) in [
                    (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                    (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                    (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                    (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                ] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, param, value as i32);
                }
                gl.bind_texture(glow::TEXTURE_2D, None);
            }
        }
        let planes = self.planes.insert(Planes {
            pool,
            size,
            copy,
            read,
            targets,
            drawn,
            textures,
            objects: [null_mut(); 2],
        });
        for i in 0..2 {
            // SAFETY: a texture of the device, and a texture name of the current context
            // that has never been bound to anything else.
            let object = unsafe {
                (self.wgl.register)(
                    self.shared,
                    planes.targets[i].as_raw(),
                    planes.textures[i].0.get(),
                    glow::TEXTURE_2D,
                    WGL_ACCESS_READ_ONLY_NV,
                )
            };
            ensure!(
                !object.is_null(),
                "wglDXRegisterObjectNV failed: {}",
                io::Error::last_os_error()
            );
            planes.objects[i] = object;
        }
        Ok(())
    }

    /// Copies slice `index` of `source`, a picture of `size`, into the textures.
    fn draw(&self, planes: &Planes, source: &ID3D11Texture2D, index: u32, size: (i32, i32)) {
        let (width, height) = (size.0 as u32, size.1 as u32);
        let sizes = [(width, height), (width.div_ceil(2), height.div_ceil(2))];
        // SAFETY: it lives as long as the device, which this holds.
        let hwctx = unsafe { &*self.hwctx };
        let ctx = &self.context;
        unsafe {
            // The decoder uses the device's context too, on its own thread.
            if let Some(lock) = hwctx.lock {
                lock(hwctx.lock_ctx);
            }
            ctx.CopySubresourceRegion(&planes.copy, 0, 0, 0, 0, source, index, None);
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.RSSetState(&self.rasterizer);
            ctx.VSSetShader(&self.vertices, None);
            ctx.PSSetShader(&self.pixels, None);
            for (i, (width, height)) in sizes.into_iter().enumerate() {
                let viewport = D3D11_VIEWPORT {
                    Width: width as f32,
                    Height: height as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                };
                // First what's drawn into, which may not be read at the same time.
                ctx.OMSetRenderTargets(Some(&[Some(planes.drawn[i].clone())]), None);
                ctx.PSSetShaderResources(0, Some(&[Some(planes.read[i].clone())]));
                ctx.RSSetViewports(Some(&[viewport]));
                ctx.Draw(3, 0);
            }
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
            ctx.Flush();
            if let Some(unlock) = hwctx.unlock {
                unlock(hwctx.lock_ctx);
            }
        }
    }

    /// Compares the textures with the picture's planes in system memory, which they must
    /// be byte for byte. The textures are locked for OpenGL.
    fn check(&self, gl: &glow::Context, picture: &Picture) -> Result<()> {
        let planes = self.planes.as_ref().context("no textures")?;
        let downloaded = picture.download()?;
        let (width, height) = planes.size;
        let sizes = [(width, height), ((width + 1) / 2, (height + 1) / 2)];
        for (i, (width, height)) in sizes.into_iter().enumerate() {
            let bytes = i as i32 + 1;
            let row = (width * bytes) as usize;
            let mut read = vec![0; row * height as usize];
            let format = [glow::RED, glow::RG][i];
            unsafe {
                gl.bind_texture(glow::TEXTURE_2D, Some(planes.textures[i]));
                gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
                gl.get_tex_image(
                    glow::TEXTURE_2D,
                    0,
                    format,
                    glow::UNSIGNED_BYTE,
                    PixelPackData::Slice(Some(&mut read)),
                );
                gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
                gl.bind_texture(glow::TEXTURE_2D, None);
            }
            let (data, stride) = downloaded.plane(i, height, width * bytes)?;
            let stride = stride as usize;
            let same = (read.chunks(row).enumerate())
                .all(|(y, got)| data.get(y * stride..y * stride + row) == Some(got));
            ensure!(same, "a picture's plane {i} came out different on the GPU");
        }
        Ok(())
    }

    /// Lets go of the textures.
    fn let_go(&mut self) {
        let Some(planes) = self.planes.take() else {
            return;
        };
        let mut objects = planes.objects;
        // SAFETY: registered with this device, and locked if `locked`; the textures are
        // the current OpenGL context's.
        unsafe {
            if self.locked {
                (self.wgl.unlock)(self.shared, 2, objects.as_mut_ptr());
                self.locked = false;
            }
            for object in objects.into_iter().filter(|o| !o.is_null()) {
                (self.wgl.unregister)(self.shared, object);
            }
            let names = planes.textures.map(|t| t.0.get());
            (self.wgl.delete_textures)(2, names.as_ptr());
        }
    }
}

impl Drop for DxInterop {
    fn drop(&mut self) {
        self.let_go();
        // SAFETY: opened and taken in `new`.
        unsafe {
            (self.wgl.close_device)(self.shared);
            ff::av_buffer_unref(&mut self.device);
        }
    }
}

/// A texture of this size, bound as `bind` says.
fn texture(
    device: &ID3D11Device,
    format: DXGI_FORMAT,
    (width, height): (u32, u32),
    bind: i32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture.context("CreateTexture2D returned no texture")
}

/// What a blob holds.
fn bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: it's valid as long as the blob is.
    unsafe { slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}

/// `D3DCompile`, see d3dcompiler.h.
type Compile = unsafe extern "system" fn(
    source: *const c_void,
    size: usize,
    name: PCSTR,
    defines: *const c_void,
    include: *const c_void,
    entry: PCSTR,
    target: PCSTR,
    flags: u32,
    effect_flags: u32,
    code: *mut Option<ID3DBlob>,
    errors: *mut Option<ID3DBlob>,
) -> HRESULT;

/// Compiles one of the shaders, with the compiler that comes with Windows.
fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    const SOURCE: &str = include_str!("../../shaders/planes.hlsl");
    let (mut code, mut errors) = (None, None);
    // SAFETY: the library is never unloaded, and the type is the function's.
    let status = unsafe {
        let library = LoadLibraryW(w!("d3dcompiler_47.dll"))
            .map_err(|e| anyhow!("d3dcompiler_47.dll not found ({e})"))?;
        let compile = GetProcAddress(library, s!("D3DCompile"))
            .context("d3dcompiler_47.dll lacks D3DCompile")?;
        let compile: Compile = std::mem::transmute(compile);
        compile(
            SOURCE.as_ptr().cast(),
            SOURCE.len(),
            s!("planes.hlsl"),
            null(),
            null(),
            entry,
            target,
            0,
            0,
            &mut code,
            &mut errors,
        )
    };
    match (status.is_ok(), code) {
        (true, Some(code)) => Ok(code),
        _ => {
            let errors = errors.map(|errors| String::from_utf8_lossy(bytes(&errors)).into_owned());
            bail!(
                "compiling a shader failed: {}",
                errors.unwrap_or_else(|| status.message())
            )
        }
    }
}
