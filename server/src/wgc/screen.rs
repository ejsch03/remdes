//! The newest frame of what's captured, as a texture on the GPU.

use super::scale::{Scaled, Scaler, readable};
use crate::Screen;
use crate::encoder::{BufferFormat, Device, Input, Source, picture_size};
use crate::nvenc::{NV_ENC_BUFFER_FORMAT_ABGR, NV_ENC_BUFFER_FORMAT_ARGB};
use anyhow::{Context as _, Result, bail};
use windows::{
    Win32::Graphics::{Direct3D11::*, Dxgi::Common::*},
    core::Interface,
};

/// There's nothing to encode.
const NO_FRAME: &str = "no frame captured yet";

/// Maps a captured texture's format to NVENC's name for the same byte order.
fn buffer_format(format: DXGI_FORMAT) -> Result<BufferFormat> {
    match format {
        DXGI_FORMAT_B8G8R8A8_UNORM => Ok(NV_ENC_BUFFER_FORMAT_ARGB),
        DXGI_FORMAT_R8G8B8A8_UNORM => Ok(NV_ENC_BUFFER_FORMAT_ABGR),
        other => bail!("NVENC can't take captured frames in format {}", other.0),
    }
}

/// A texture of this size, to draw into and to read.
pub fn texture(
    device: &ID3D11Device,
    format: DXGI_FORMAT,
    (width, height): (u32, u32),
    content: Option<&D3D11_SUBRESOURCE_DATA>,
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
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let content = content.map(|content| &raw const *content);
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, content, Some(&mut texture))? };
    texture.context("CreateTexture2D returned no texture")
}

/// What each captured frame is copied into.
struct Picture {
    texture: ID3D11Texture2D,
    read: ID3D11ShaderResourceView,
    format: DXGI_FORMAT,
    /// The size of the frames, which the texture's may exceed (see [`picture_size`]).
    frame: (u32, u32),
    size: (u32, u32),
}

impl Picture {
    /// For frames of this size.
    fn new(device: &ID3D11Device, format: DXGI_FORMAT, frame: (u32, u32)) -> Result<Self> {
        let size = picture_size(frame.0, frame.1);
        // What's beyond the frame is black.
        let black = vec![0u32; (size.0 * size.1) as usize];
        let black = D3D11_SUBRESOURCE_DATA {
            pSysMem: black.as_ptr().cast(),
            SysMemPitch: size.0 * 4,
            SysMemSlicePitch: 0,
        };
        let texture = texture(device, format, size, Some(&black))?;
        Ok(Self {
            read: readable(device, &texture)?,
            texture,
            format,
            frame,
            size,
        })
    }
}

/// The newest frame, on the GPU it's captured on.
pub struct D3dScreen {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    picture: Option<Picture>,
    /// Makes copies of it, once there's a need for them.
    scaler: Option<Scaler>,
}

impl D3dScreen {
    pub const fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Self {
        Self {
            device,
            context,
            picture: None,
            scaler: None,
        }
    }

    /// Whether frames of this size and format go into the texture there is.
    pub fn fits(&self, format: DXGI_FORMAT, frame: (u32, u32)) -> bool {
        (self.picture.as_ref()).is_some_and(|p| (p.format, p.frame) == (format, frame))
    }

    /// Takes a new frame. If it doesn't fit, no encoder may be left that reads the old texture.
    pub fn take(
        &mut self,
        source: &ID3D11Texture2D,
        format: DXGI_FORMAT,
        frame: (u32, u32),
    ) -> Result<()> {
        if !self.fits(format, frame) {
            self.picture = None;
        }
        let picture = match &mut self.picture {
            Some(picture) => picture,
            none => none.insert(Picture::new(&self.device, format, frame)?),
        };
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: frame.0 & !1,
            bottom: frame.1 & !1,
            back: 1,
        };
        unsafe {
            (self.context).CopySubresourceRegion(
                &picture.texture,
                0,
                0,
                0,
                0,
                source,
                0,
                Some(&region),
            );
        }
        Ok(())
    }
}

impl Screen for D3dScreen {
    type Copy = Scaled;

    fn size(&self) -> Option<(u32, u32)> {
        self.picture.as_ref().map(|picture| picture.size)
    }

    fn copy(&mut self, size: (u32, u32)) -> Result<Scaled> {
        let picture = self.picture.as_ref().context(NO_FRAME)?;
        Scaled::new(&self.device, picture.format, picture.size, size)
    }

    fn refresh(&mut self, copy: &Scaled) -> Result<()> {
        let picture = self.picture.as_ref().context(NO_FRAME)?;
        let scaler = match &mut self.scaler {
            Some(scaler) => scaler,
            none => none.insert(Scaler::new(&self.device)?),
        };
        scaler.scale(&self.context, &picture.read, copy);
        Ok(())
    }

    /// D3D11 devices are free-threaded, and the device context is protected (see
    /// `Streamer::new`): any thread may open encoders.
    type Worker = ();

    fn worker(&self) -> Result<()> {
        Ok(())
    }

    fn source(&self, copy: Option<&Scaled>) -> Result<Source> {
        let picture = self.picture.as_ref().context(NO_FRAME)?;
        let (texture, size) = match copy {
            Some(copy) => (copy.texture(), copy.size),
            None => (&picture.texture, picture.size),
        };
        Ok(Source {
            device: Device::DirectX(self.device.as_raw()),
            input: Input::DirectX(texture.as_raw()),
            format: buffer_format(picture.format)?,
            size,
        })
    }
}
