//! Copies of the frame in other sizes, for viewers who want less than what's captured.

use super::screen::texture;
use anyhow::{Context as _, Result, anyhow, bail};
use std::{ffi::c_void, ptr::null, slice};
use windows::{
    Win32::{
        Graphics::{
            Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob},
            Direct3D11::*,
            Dxgi::Common::*,
        },
        System::LibraryLoader::{GetProcAddress, LoadLibraryW},
    },
    core::{HRESULT, PCSTR, s, w},
};

/// A smaller copy of a picture.
pub struct Scaled {
    /// Only narrower so far: the first of two steps. (Not clipped to what can be shown.)
    narrower: Target,
    copy: Target,
    /// The size of the picture, and of the copy.
    from: (u32, u32),
    pub size: (u32, u32),
}

impl Scaled {
    /// Of a picture of size `from`.
    pub fn new(
        device: &ID3D11Device,
        format: DXGI_FORMAT,
        from: (u32, u32),
        size: (u32, u32),
    ) -> Result<Self> {
        Ok(Self {
            narrower: Target::new(device, DXGI_FORMAT_R16G16B16A16_FLOAT, (size.0, from.1))?,
            copy: Target::new(device, format, size)?,
            from,
            size,
        })
    }

    pub const fn texture(&self) -> &ID3D11Texture2D {
        &self.copy.texture
    }
}

/// A texture that's drawn into, and read.
struct Target {
    texture: ID3D11Texture2D,
    drawn: ID3D11RenderTargetView,
    read: ID3D11ShaderResourceView,
}

impl Target {
    fn new(device: &ID3D11Device, format: DXGI_FORMAT, size: (u32, u32)) -> Result<Self> {
        let texture = texture(device, format, size, None)?;
        let mut drawn = None;
        unsafe { device.CreateRenderTargetView(&texture, None, Some(&mut drawn))? };
        Ok(Self {
            drawn: drawn.context("CreateRenderTargetView returned nothing")?,
            read: readable(device, &texture)?,
            texture,
        })
    }
}

/// For shaders to read the texture by.
pub fn readable(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
) -> Result<ID3D11ShaderResourceView> {
    let mut view = None;
    unsafe { device.CreateShaderResourceView(texture, None, Some(&mut view))? };
    view.context("CreateShaderResourceView returned nothing")
}

/// What the shader is told, as it declares it.
#[repr(C)]
struct Step {
    axis: i32,
    scale: f32,
    taps: i32,
    last: i32,
}

/// Scales pictures down, and keeps them sharp.
pub struct Scaler {
    vertices: ID3D11VertexShader,
    pixels: ID3D11PixelShader,
    step: ID3D11Buffer,
}

impl Scaler {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let (mut vertices, mut pixels, mut step) = (None, None, None);
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<Step>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        unsafe {
            let code = compile(s!("cover"), s!("vs_5_0"))?;
            device.CreateVertexShader(bytes(&code), None, Some(&mut vertices))?;
            let code = compile(s!("resize"), s!("ps_5_0"))?;
            device.CreatePixelShader(bytes(&code), None, Some(&mut pixels))?;
            device.CreateBuffer(&desc, None, Some(&mut step))?;
        }
        Ok(Self {
            vertices: vertices.context("CreateVertexShader returned nothing")?,
            pixels: pixels.context("CreatePixelShader returned nothing")?,
            step: step.context("CreateBuffer returned nothing")?,
        })
    }

    /// Makes `copy` a copy of `picture`.
    pub fn scale(
        &self,
        ctx: &ID3D11DeviceContext,
        picture: &ID3D11ShaderResourceView,
        copy: &Scaled,
    ) {
        let (from, to) = (copy.from, copy.size);
        unsafe {
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vertices, None);
            ctx.PSSetShader(&self.pixels, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.step.clone())]));
            self.draw(ctx, 0, (picture, from.0), (&copy.narrower, (to.0, from.1)));
            self.draw(ctx, 1, (&copy.narrower.read, from.1), (&copy.copy, to));
            // The textures are for others to use again.
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
        }
    }

    /// Scales a picture, which has this length along an axis, to a target of this size.
    unsafe fn draw(
        &self,
        ctx: &ID3D11DeviceContext,
        axis: usize,
        (picture, length): (&ID3D11ShaderResourceView, u32),
        (target, size): (&Target, (u32, u32)),
    ) {
        let to = [size.0, size.1][axis];
        let step = Step {
            axis: axis as i32,
            scale: length as f32 / to as f32,
            taps: taps(length, to),
            last: length as i32 - 1,
        };
        let viewport = D3D11_VIEWPORT {
            Width: size.0 as f32,
            Height: size.1 as f32,
            MaxDepth: 1.0,
            ..Default::default()
        };
        unsafe {
            ctx.UpdateSubresource(&self.step, 0, None, (&raw const step).cast(), 0, 0);
            // First what's drawn into, which may not be read at the same time.
            ctx.OMSetRenderTargets(Some(&[Some(target.drawn.clone())]), None);
            ctx.PSSetShaderResources(0, Some(&[Some(picture.clone())]));
            ctx.RSSetViewports(Some(&[viewport]));
            ctx.Draw(3, 0);
        }
    }
}

/// How many texels each pixel is made of, for `from` of them along an axis scaled to `to`
/// pixels: the filter reaches two pixels either way.
fn taps(from: u32, to: u32) -> i32 {
    2 * (2 * from).div_ceil(to) as i32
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
    const SOURCE: &str = include_str!("scale.hlsl");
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
            s!("scale.hlsl"),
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
