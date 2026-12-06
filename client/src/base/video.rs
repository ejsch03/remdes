//! Draws decoded pictures: their planes are uploaded to textures as they are, and the
//! fragment shader converts YUV to RGB. Where a picture's size is the window's, its pixels
//! show as they are; otherwise the shader scales it, sharply.

use crate::*;
use ffmpeg_sys_next::{self as ff, AVColorRange, AVColorSpace, AVPixelFormat};
use glow::{HasContext, PixelUnpackData};
use std::ffi::CStr;

/// Uniform buffer bindings of the shader's `Conversion` and `Scale` blocks.
const CONVERSION_BINDING: u32 = 3;
const SCALE_BINDING: u32 = 4;

/// The filter reaches this many times as far as usual at most. Pictures shrunk more than
/// that are too small to read anyway.
const MAX_REACH: f32 = 4.0;

/// How a pixel format's planes map to textures and Y, U and V to texture channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Bytes per pixel of each plane (1, 2 or 4), or 0 if the format has no such plane.
    bytes: [i32; 3],
    /// Horizontal and vertical subsampling of each plane, as log2.
    shift: [(u8, u8); 3],
    /// For Y, U and V: the plane holding it, and its byte within the plane's pixels.
    pick: [(usize, usize); 3],
}

impl Layout {
    /// Supports 8-bit YUV formats whose planes can be sampled as textures directly:
    /// planar (YUV420P, YUV444P), semi-planar (NV12, NV24) and packed 4:4:4 (VUYX).
    pub fn of(format: AVPixelFormat) -> Result<Self> {
        let desc =
            unsafe { ff::av_pix_fmt_desc_get(format).as_ref() }.context("unknown pixel format")?;
        let name = unsafe { CStr::from_ptr(desc.name) }.to_string_lossy();
        let unsupported = || anyhow!("can't display {name} pictures");

        let excluded = ff::AV_PIX_FMT_FLAG_BE
            | ff::AV_PIX_FMT_FLAG_PAL
            | ff::AV_PIX_FMT_FLAG_BITSTREAM
            | ff::AV_PIX_FMT_FLAG_HWACCEL
            | ff::AV_PIX_FMT_FLAG_RGB;
        if desc.flags & excluded as u64 != 0 || desc.nb_components < 3 {
            return Err(unsupported());
        }

        let mut layout = Self {
            bytes: [0; 3],
            shift: [(0, 0); 3],
            pick: [(0, 0); 3],
        };
        for (i, c) in desc.comp[..3].iter().enumerate() {
            let (plane, step, offset) = (c.plane as usize, c.step, c.offset);
            let fits = plane < 3 && c.depth == 8 && c.shift == 0 && matches!(step, 1 | 2 | 4);
            if !fits || offset >= step || ![0, step].contains(&layout.bytes[plane]) {
                return Err(unsupported());
            }
            layout.bytes[plane] = step;
            if i > 0 {
                layout.shift[plane] = (desc.log2_chroma_w, desc.log2_chroma_h);
            }
            layout.pick[i] = (plane, offset as usize);
        }
        // Luma can't share a plane with subsampled chroma (packed 4:2:2 such as YUYV).
        if layout.shift[layout.pick[0].0] != (0, 0) {
            return Err(unsupported());
        }
        Ok(layout)
    }

    /// Size of plane `i` for a `width`x`height` picture.
    fn plane_size(&self, i: usize, (width, height): (i32, i32)) -> (i32, i32) {
        let (sw, sh) = self.shift[i];
        (
            (width + (1 << sw) - 1) >> sw,
            (height + (1 << sh) - 1) >> sh,
        )
    }

    /// Where the shader samples U and V: factors and offsets for the picture's texture
    /// coordinates.
    fn chroma(&self, (width, height): (i32, i32)) -> [f32; 4] {
        let plane = self.pick[1].0;
        let (sw, sh) = self.shift[plane];
        let (w, h) = self.plane_size(plane, (width, height));
        // A picture with odd sides has half a chroma sample too many.
        let scale =
            |size: i32, shift: u8, samples: i32| size as f32 / (1 << shift) as f32 / samples as f32;
        // NVENC gives the left one of two pixels three times the right one's weight: what
        // it makes of them belongs a quarter of a pixel left of their middle.
        let offset = if sw == 1 { 0.125 / w as f32 } else { 0.0 };
        [scale(width, sw, w), scale(height, sh, h), offset, 0.0]
    }

    /// Whether Y, U and V share a plane, whose channels are read as if in that order.
    fn is_packed(&self) -> bool {
        self.pick[1].0 == self.pick[0].0
    }

    /// Which of plane `i`'s channels are read as red, green and blue: Y must be first in
    /// its plane.
    fn swizzle(&self, i: usize) -> [usize; 3] {
        match i == self.pick[0].0 && self.is_packed() {
            true => self.pick.map(|(_, channel)| channel),
            false => [0, 1, 2],
        }
    }

    /// One-hot vectors selecting U and V from the channels of their textures.
    fn picks(&self) -> [[f32; 4]; 2] {
        [1, 2].map(|i| {
            let mut v = [0.0; 4];
            v[if self.is_packed() { i } else { self.pick[i].1 }] = 1.0;
            v
        })
    }
}

/// GL internal format and pixel format for a plane with `bytes` bytes per pixel.
fn gl_format(bytes: i32) -> (u32, u32) {
    match bytes {
        1 => (glow::R8, glow::RED),
        2 => (glow::RG8, glow::RG),
        _ => (glow::RGBA8, glow::RGBA),
    }
}

/// The matrix taking (Y, U, V, 1), as sampled from 8-bit textures, to RGB.
/// Column-major, as GLSL expects.
pub fn yuv_to_rgb(space: AVColorSpace, range: AVColorRange, height: i32) -> [f32; 16] {
    use AVColorSpace::*;
    let (kr, kb) = match space {
        AVCOL_SPC_BT709 => (0.2126, 0.0722),
        AVCOL_SPC_BT470BG | AVCOL_SPC_SMPTE170M => (0.299, 0.114),
        AVCOL_SPC_FCC => (0.30, 0.11),
        AVCOL_SPC_SMPTE240M => (0.212, 0.087),
        AVCOL_SPC_BT2020_NCL | AVCOL_SPC_BT2020_CL => (0.2627, 0.0593),
        // Unlabeled video is conventionally BT.709 when HD and BT.601 otherwise.
        _ if height >= 720 => (0.2126, 0.0722),
        _ => (0.299, 0.114),
    };
    let kg = 1.0 - kr - kb;

    // Limited range puts Y in 16..=235 and U, V in 16..=240 (of 255).
    let (y_scale, y_offset, c_scale) = match range {
        AVColorRange::AVCOL_RANGE_JPEG => (1.0, 0.0, 1.0),
        _ => (255.0 / 219.0, 16.0 / 255.0, 255.0 / 224.0),
    };
    let c_offset = 128.0 / 255.0;

    // Contribution of Y, U and V to (R, G, B), then the constant term.
    let y = [y_scale; 3];
    let u = [
        0.0,
        -2.0 * kb * (1.0 - kb) / kg * c_scale,
        2.0 * (1.0 - kb) * c_scale,
    ];
    let v = [
        2.0 * (1.0 - kr) * c_scale,
        -2.0 * kr * (1.0 - kr) / kg * c_scale,
        0.0,
    ];
    let k: [f64; 3] = std::array::from_fn(|c| -y_offset * y[c] - c_offset * (u[c] + v[c]));

    [
        y[0], y[1], y[2], 0.0, //
        u[0], u[1], u[2], 0.0, //
        v[0], v[1], v[2], 0.0, //
        k[0], k[1], k[2], 1.0,
    ]
    .map(|x| x as f32)
}

/// A picture is shown in its own size, pixel by pixel, if it's at most this much larger or
/// smaller than what fills the window.
const SNAP: i32 = 2;

/// The largest rectangle with the video's aspect ratio, centered in the window:
/// `[x, y, width, height]`.
pub fn letterbox((ww, wh): (i32, i32), (vw, vh): (i32, i32)) -> [i32; 4] {
    if vw <= 0 || vh <= 0 {
        return [0, 0, ww, wh];
    }
    let (ww64, wh64, vw64, vh64) = (ww as i64, wh as i64, vw as i64, vh as i64);
    let (w, h) = if ww64 * vh64 <= wh64 * vw64 {
        (ww, (ww64 * vh64 / vw64) as i32)
    } else {
        ((wh64 * vw64 / vh64) as i32, wh)
    };
    let (w, h) = match (w - vw).abs() <= SNAP && (h - vh).abs() <= SNAP {
        true => (vw, vh),
        false => (w, h),
    };
    [(ww - w) / 2, (wh - h) / 2, w, h]
}

/// The shader's `Scale` block (std140).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct Scale {
    size: [f32; 2],
    reach: [f32; 2],
    taps: i32,
    padding: [i32; 3],
}

impl Scale {
    /// Shows pictures of size `from` in size `to`.
    fn new(from: (i32, i32), to: (i32, i32)) -> Self {
        let reach = |from: i32, to: i32| (from as f32 / to.max(1) as f32).clamp(1.0, MAX_REACH);
        let reach = [reach(from.0, to.0), reach(from.1, to.1)];
        // Without the outermost texels where they weigh next to nothing.
        let taps = 2 * (2.0 * reach[0].max(reach[1]) - 0.2).ceil() as i32;
        Self {
            size: [from.0 as f32, from.1 as f32],
            reach,
            taps: if from == to { 0 } else { taps },
            padding: [0; 3],
        }
    }
}

/// The picture as drawn, kept to be drawn again as it is rather than scaled again: when
/// it's drawn more than once (the sharer's pointer moves over a still screen, the window's
/// controls change, the window is exposed again).
#[derive(Default)]
struct Kept {
    /// A framebuffer, its texture and their size.
    target: Option<(glow::NativeFramebuffer, glow::NativeTexture, (i32, i32))>,
    /// Whether it holds the picture as it's drawn now.
    holds: bool,
    /// The size the picture is drawn in, how many times it was drawn in it, and whether
    /// the one before was drawn more than once (so that this one likely will be too).
    size: (i32, i32),
    draws: u32,
    again: bool,
    /// The framebuffer couldn't be made: pictures are always scaled.
    failed: bool,
}

impl Kept {
    /// Another picture comes.
    fn replace(&mut self) {
        self.again = self.draws > 1;
        (self.draws, self.holds) = (0, false);
    }

    /// The picture is drawn in `size`: what's kept is of no use in another.
    fn draw_in(&mut self, size: (i32, i32)) {
        if size != self.size {
            self.size = size;
            (self.draws, self.again, self.holds) = (0, false, false);
        }
    }

    /// The framebuffer to draw the picture in (of the size it's drawn in), if it's worth
    /// keeping: drawn again, and scaled (else drawing it costs no more than copying it).
    unsafe fn target(
        &mut self,
        gl: &glow::Context,
        scaled: bool,
    ) -> Option<glow::NativeFramebuffer> {
        // (A framebuffer of no size can't be complete: there's nothing to keep then.)
        let empty = self.size.0 <= 0 || self.size.1 <= 0;
        if !scaled || empty || self.failed || (self.draws == 0 && !self.again) {
            return None;
        }
        unsafe {
            let (framebuffer, texture) = match self.target.take() {
                Some((framebuffer, texture, size)) if size == self.size => {
                    self.target = Some((framebuffer, texture, size));
                    return Some(framebuffer);
                }
                Some((framebuffer, texture, _)) => (framebuffer, texture),
                None => match Self::make(gl) {
                    Some(made) => made,
                    None => {
                        self.failed = true;
                        return None;
                    }
                },
            };
            self.target = Some((framebuffer, texture, self.size));
            let (width, height) = self.size;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                width,
                height,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                PixelUnpackData::Slice(None),
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            let complete = gl.check_framebuffer_status(glow::FRAMEBUFFER);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            if complete != glow::FRAMEBUFFER_COMPLETE {
                log::info!(
                    "Pictures are scaled each time they're drawn: can't keep them ({complete:#x})"
                );
                self.delete(gl);
                self.failed = true;
                return None;
            }
            Some(framebuffer)
        }
    }

    /// A framebuffer that draws into a texture of its own.
    unsafe fn make(gl: &glow::Context) -> Option<(glow::NativeFramebuffer, glow::NativeTexture)> {
        unsafe {
            let (framebuffer, texture) = (gl.create_framebuffer(), gl.create_texture());
            let (framebuffer, texture) = match (framebuffer, texture) {
                (std::result::Result::Ok(framebuffer), std::result::Result::Ok(texture)) => {
                    (framebuffer, texture)
                }
                (framebuffer, texture) => {
                    if let std::result::Result::Ok(framebuffer) = framebuffer {
                        gl.delete_framebuffer(framebuffer);
                    }
                    if let std::result::Result::Ok(texture) = texture {
                        gl.delete_texture(texture);
                    }
                    return None;
                }
            };
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            for param in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::NEAREST as i32);
            }
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            Some((framebuffer, texture))
        }
    }

    /// Copies what's kept into the window's framebuffer, where the picture goes.
    unsafe fn copy(&self, gl: &glow::Context, [x, y, width, height]: [i32; 4]) {
        let Some((framebuffer, ..)) = self.target else {
            return;
        };
        unsafe {
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(framebuffer));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
            gl.blit_framebuffer(
                0,
                0,
                width,
                height,
                x,
                y,
                x + width,
                y + height,
                glow::COLOR_BUFFER_BIT,
                glow::NEAREST,
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
    }

    unsafe fn delete(&mut self, gl: &glow::Context) {
        if let Some((framebuffer, texture, _)) = self.target.take() {
            unsafe {
                gl.delete_framebuffer(framebuffer);
                gl.delete_texture(texture);
            }
        }
        self.holds = false;
    }
}

/// What the textures and the conversion uniforms are currently set up for.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Setup {
    format: AVPixelFormat,
    size: (i32, i32),
    colors: (AVColorSpace, AVColorRange),
}

pub struct Video {
    program: glow::NativeProgram,
    vao: glow::NativeVertexArray,
    vbo: glow::NativeBuffer,
    /// The `Conversion` and `Scale` blocks.
    conversion: glow::NativeBuffer,
    scale: glow::NativeBuffer,
    textures: [glow::NativeTexture; 3],
    setup: Option<(Setup, Layout)>,
    /// What the `Scale` block holds.
    scaled: Option<Scale>,
    window: (i32, i32),
    viewport: [i32; 4],
    /// Copies CUDA's pictures into the textures, there.
    interop: Option<Interop>,
    /// Makes the textures show VA-API's pictures where they are, if the window's OpenGL can.
    dmabufs: Result<Dmabufs>,
    /// Copies D3D11VA's pictures into textures of its own, there, which are drawn instead.
    #[cfg(windows)]
    dx: Option<DxInterop>,
    /// The picture the textures show, or were last copied from on the GPU: its frame isn't
    /// decoded into again while they do.
    held: Option<Picture>,
    /// The picture as drawn, if it's drawn again.
    kept: Kept,
}

impl Video {
    /// `program` draws the picture (shaders/video.*).
    pub fn new(gl: &glow::Context, program: glow::NativeProgram) -> Result<Self> {
        unsafe {
            // Full-window quad: (pos.xy, texcoord.xy)
            let vertices: [f32; 16] = [
                -1.0, -1.0, 0.0, 0.0, // bottom-left
                1.0, -1.0, 1.0, 0.0, // bottom-right
                -1.0, 1.0, 0.0, 1.0, // top-left
                1.0, 1.0, 1.0, 1.0, // top-right
            ];
            let vao = gl.create_vertex_array().map_err(Error::msg)?;
            gl.bind_vertex_array(Some(vao));
            let vbo = gl.create_buffer().map_err(Error::msg)?;
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            gl.buffer_data_u8_slice(
                glow::ARRAY_BUFFER,
                bytemuck::cast_slice(&vertices),
                glow::STATIC_DRAW,
            );
            let stride = (4 * size_of::<f32>()) as i32;
            gl.enable_vertex_attrib_array(0); // aPos
            gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, stride, 0);
            gl.enable_vertex_attrib_array(1); // aTexCoord
            gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, stride, 2 * 4);

            let conversion = gl.create_buffer().map_err(Error::msg)?;
            let scale = gl.create_buffer().map_err(Error::msg)?;

            let mut textures: [Option<glow::NativeTexture>; 3] = [None; 3];
            for t in &mut textures {
                let tex = gl.create_texture().map_err(Error::msg)?;
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                for (param, value) in [
                    (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                    (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                    (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                    (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                ] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, param, value as i32);
                }
                *t = Some(tex);
            }

            Ok(Self {
                program,
                vao,
                vbo,
                conversion,
                scale,
                textures: textures.map(Option::unwrap),
                setup: None,
                scaled: None,
                window: (0, 0),
                viewport: [0; 4],
                interop: None,
                dmabufs: Dmabufs::new()
                    .inspect_err(|e| log::info!("VA-API's pictures can't stay on the GPU: {e:#}")),
                #[cfg(windows)]
                dx: None,
                held: None,
                kept: Kept::default(),
            })
        }
    }

    /// Forgets the last picture: black until the next one. Lets go of the decoder's GPU.
    pub fn forget(&mut self) {
        self.setup = None;
        self.kept.replace();
        self.let_go();
        self.update_viewport();
    }

    /// Lets go of the last picture, if it's on the GPU, and of the decoder's GPU.
    fn let_go(&mut self) {
        if let std::result::Result::Ok(dmabufs) = &mut self.dmabufs {
            dmabufs.release();
        }
        self.held = None;
        self.interop = None;
        #[cfg(windows)]
        {
            self.dx = None;
        }
    }

    /// The window has this drawable size now.
    pub fn resize(&mut self, (width, height): (u32, u32)) {
        let window = (width as i32, height as i32);
        if window != self.window {
            self.window = window;
            self.update_viewport();
        }
    }

    /// The last picture's size, and whether its color has all of it.
    pub fn shows(&self) -> Option<((i32, i32), bool)> {
        self.setup.map(|(setup, layout)| {
            let full_color = layout.shift[layout.pick[1].0] == (0, 0);
            (setup.size, full_color)
        })
    }

    fn update_viewport(&mut self) {
        let size = self.setup.map_or((0, 0), |(s, _)| s.size);
        self.viewport = letterbox(self.window, size);
    }

    /// Puts a picture's planes into the textures, to be shown by [`Video::draw`]: from the
    /// GPU itself if it's there.
    pub fn upload(&mut self, gl: &glow::Context, picture: Picture) -> Result<()> {
        self.kept.replace();
        let setup = Setup {
            format: picture.format()?,
            size: picture.size(),
            colors: picture.colors(),
        };
        let layout = match self.setup {
            Some((old, layout)) if old == setup => layout,
            Some((old, layout)) if (old.format, old.size) == (setup.format, setup.size) => {
                self.set_conversion(gl, setup, layout);
                layout
            }
            _ => {
                let layout = Layout::of(setup.format)?;
                self.allocate(gl, setup.size, layout);
                self.set_conversion(gl, setup, layout);
                layout
            }
        };
        let resized = self.setup.is_none_or(|(old, _)| old.size != setup.size);
        self.setup = Some((setup, layout));
        if resized {
            self.update_viewport();
        }

        let picture = match picture.gpu() {
            None => picture,
            Some(gpu) if KEEP_ON_GPU.load(Ordering::Relaxed) => {
                match self.show_on_gpu(gl, &picture, gpu, layout, setup.size) {
                    // Direct3D copies it before it's decoded into again.
                    std::result::Result::Ok(()) if gpu == Gpu::D3d11 => return Ok(()),
                    std::result::Result::Ok(()) => {
                        self.held = Some(picture);
                        return Ok(());
                    }
                    Err(e) => {
                        eprintln!("Pictures go to the window through system memory: {e:#}");
                        KEEP_ON_GPU.store(false, Ordering::Relaxed);
                        // The textures may show images: storage of their own again.
                        self.allocate(gl, setup.size, layout);
                        self.let_go();
                        picture.download()?
                    }
                }
            }
            // (One decoded before that.)
            Some(_) => picture.download()?,
        };
        self.held = None;
        // Drawn from the textures again.
        #[cfg(windows)]
        {
            self.dx = None;
        }
        unsafe {
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            for (i, &bytes) in layout.bytes.iter().enumerate().filter(|(_, b)| **b > 0) {
                let (width, height) = layout.plane_size(i, setup.size);
                let (data, stride) = picture.plane(i, height, width * bytes)?;
                let (_, format) = gl_format(bytes);
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, stride / bytes);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.textures[i]));
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    width,
                    height,
                    format,
                    glow::UNSIGNED_BYTE,
                    PixelUnpackData::Slice(Some(data)),
                );
            }
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
        }
        Ok(())
    }

    /// Gets a picture on the GPU into the textures, without it leaving the GPU.
    fn show_on_gpu(
        &mut self,
        gl: &glow::Context,
        picture: &Picture,
        gpu: Gpu,
        layout: Layout,
        size: (i32, i32),
    ) -> Result<()> {
        match gpu {
            // The textures are written when the GPU gets to it.
            Gpu::Cuda => self.copy_on_gpu(picture, layout, size),
            Gpu::Vaapi => {
                let dmabufs = self.dmabufs.as_mut().map_err(|e| anyhow!("{e:#}"))?;
                let own;
                let exported = match picture.exported() {
                    Some(exported) => exported,
                    None => {
                        own = picture.export()?;
                        &own
                    }
                };
                let plane = |i| {
                    (
                        self.textures[i],
                        layout.bytes[i],
                        layout.plane_size(i, size),
                    )
                };
                let planes: Vec<_> = (0..3).filter(|&i| layout.bytes[i] > 0).map(plane).collect();
                dmabufs.show(gl, exported, &planes)
            }
            #[cfg(windows)]
            Gpu::D3d11 => {
                let dx = match &mut self.dx {
                    Some(dx) if dx.serves(picture) => dx,
                    other => {
                        *other = None;
                        other.insert(DxInterop::new(picture)?)
                    }
                };
                dx.show(gl, picture)
            }
            #[cfg(not(windows))]
            Gpu::D3d11 => bail!("D3D11 pictures are Windows'"),
            Gpu::Other => bail!("pictures on this GPU stay there"),
        }
    }

    /// The texture that plane `i` is drawn from.
    fn texture(&self, i: usize) -> glow::NativeTexture {
        #[cfg(windows)]
        if let Some(textures) = self.dx.as_ref().and_then(DxInterop::textures)
            && let Some(&texture) = textures.get(i)
        {
            return texture;
        }
        self.textures[i]
    }

    /// Copies a picture on the GPU into the textures, there.
    fn copy_on_gpu(&mut self, picture: &Picture, layout: Layout, size: (i32, i32)) -> Result<()> {
        let interop = match &mut self.interop {
            Some(interop) if interop.serves(picture) => interop,
            other => {
                // (The old one lets go of its textures first.)
                *other = None;
                other.insert(Interop::new(picture)?)
            }
        };
        let planes: Vec<usize> = (0..3).filter(|&i| layout.bytes[i] > 0).collect();
        if !interop.is_registered() {
            let textures: Vec<_> = planes.iter().map(|&i| self.textures[i]).collect();
            interop.register(&textures)?;
        }
        let copies: Vec<_> = (planes.iter())
            .map(|&i| {
                let (width, height) = layout.plane_size(i, size);
                picture.gpu_plane(i, height, width * layout.bytes[i])
            })
            .collect();
        interop.copy(&copies)
    }

    /// (Re)creates the textures' storage for pictures of `size`.
    fn allocate(&mut self, gl: &glow::Context, size: (i32, i32), layout: Layout) {
        // CUDA lets go of them before they change.
        if let Some(interop) = &mut self.interop {
            interop.unregister();
        }
        for (i, &bytes) in layout.bytes.iter().enumerate().filter(|(_, b)| **b > 0) {
            let (width, height) = layout.plane_size(i, size);
            let (internal, format) = gl_format(bytes);
            unsafe {
                gl.bind_texture(glow::TEXTURE_2D, Some(self.textures[i]));
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    internal as i32,
                    width,
                    height,
                    0,
                    format,
                    glow::UNSIGNED_BYTE,
                    PixelUnpackData::Slice(None),
                );
                let channels = [glow::RED, glow::GREEN, glow::BLUE];
                let swizzles = [
                    glow::TEXTURE_SWIZZLE_R,
                    glow::TEXTURE_SWIZZLE_G,
                    glow::TEXTURE_SWIZZLE_B,
                ];
                for (swizzle, channel) in swizzles.iter().zip(layout.swizzle(i)) {
                    let channel = channels[channel] as i32;
                    gl.tex_parameter_i32(glow::TEXTURE_2D, *swizzle, channel);
                }
            }
        }
        // They show no images now.
        if let std::result::Result::Ok(dmabufs) = &mut self.dmabufs {
            dmabufs.release();
        }
    }

    /// Fills the shader's `Conversion` block (std140: a mat4, then three vec4).
    fn set_conversion(&self, gl: &glow::Context, setup: Setup, layout: Layout) {
        let (space, range) = setup.colors;
        let mut block = [0.0f32; 28];
        block[..16].copy_from_slice(&yuv_to_rgb(space, range, setup.size.1));
        block[16..24].copy_from_slice(layout.picks().as_flattened());
        block[24..].copy_from_slice(&layout.chroma(setup.size));
        unsafe {
            gl.bind_buffer(glow::UNIFORM_BUFFER, Some(self.conversion));
            gl.buffer_data_u8_slice(
                glow::UNIFORM_BUFFER,
                bytemuck::cast_slice(&block),
                glow::DYNAMIC_DRAW,
            );
        }
    }

    /// Draws the last uploaded picture, letterboxed; black until there is one.
    pub fn draw(&mut self, gl: &glow::Context) {
        unsafe {
            // The window's controls draw with the same context, and change its state.
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            gl.clear_color(0.0, 0.0, 0.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            let Some((Setup { size, .. }, layout)) = self.setup else {
                return;
            };
            let [x, y, w, h] = self.viewport;
            self.kept.draw_in((w, h));
            if self.kept.holds {
                self.kept.copy(gl, self.viewport);
                self.kept.draws += 1;
                return;
            }
            let scale = Scale::new(size, (w, h));
            if self.scaled != Some(scale) {
                self.scaled = Some(scale);
                gl.bind_buffer(glow::UNIFORM_BUFFER, Some(self.scale));
                gl.buffer_data_u8_slice(
                    glow::UNIFORM_BUFFER,
                    bytemuck::bytes_of(&scale),
                    glow::DYNAMIC_DRAW,
                );
            }
            let kept = self.kept.target(gl, scale.taps > 0);
            match kept {
                Some(framebuffer) => {
                    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
                    gl.viewport(0, 0, w, h);
                }
                None => gl.viewport(x, y, w, h),
            }
            gl.use_program(Some(self.program));
            for (binding, buffer) in [
                (CONVERSION_BINDING, self.conversion),
                (SCALE_BINDING, self.scale),
            ] {
                gl.bind_buffer_base(glow::UNIFORM_BUFFER, binding, Some(buffer));
            }
            // Texture unit 0 samples Y, 1 samples U, 2 samples V.
            for (unit, (plane, _)) in layout.pick.iter().enumerate() {
                gl.active_texture(glow::TEXTURE0 + unit as u32);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.texture(*plane)));
            }
            gl.bind_vertex_array(Some(self.vao));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            if kept.is_some() {
                self.kept.copy(gl, self.viewport);
                self.kept.holds = true;
            }
            self.kept.draws += 1;
        }
    }

    pub fn delete(&mut self, gl: &glow::Context) {
        self.let_go();
        unsafe {
            self.kept.delete(gl);
            for tex in self.textures {
                gl.delete_texture(tex);
            }
            gl.delete_buffer(self.conversion);
            gl.delete_buffer(self.scale);
            gl.delete_buffer(self.vbo);
            gl.delete_vertex_array(self.vao);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AVColorRange::*;
    use AVColorSpace::*;
    use AVPixelFormat::*;

    /// Applies a column-major 4x4 matrix to 8-bit (Y, U, V).
    fn convert(m: [f32; 16], yuv: [u8; 3]) -> [f32; 3] {
        let v = [yuv[0], yuv[1], yuv[2]].map(|x| f32::from(x) / 255.0);
        std::array::from_fn(|r| m[r] * v[0] + m[4 + r] * v[1] + m[8 + r] * v[2] + m[12 + r])
    }

    fn assert_rgb(got: [f32; 3], want: [f32; 3]) {
        let close = got.iter().zip(want).all(|(g, w)| (g - w).abs() < 0.02);
        assert!(close, "got {got:?}, want {want:?}");
    }

    #[test]
    fn bt601_limited_matches_nvenc_output() {
        // What NVENC produced for these RGB inputs on an RTX 3070.
        let m = yuv_to_rgb(AVCOL_SPC_BT470BG, AVCOL_RANGE_MPEG, 1080);
        assert_rgb(convert(m, [235, 128, 128]), [1.0, 1.0, 1.0]);
        assert_rgb(convert(m, [16, 128, 128]), [0.0, 0.0, 0.0]);
        assert_rgb(convert(m, [81, 90, 239]), [1.0, 0.0, 0.0]);
        assert_rgb(convert(m, [99, 180, 98]), [0.2, 0.4, 0.8]); // #3366cc
    }

    #[test]
    fn bt709_full_range() {
        let m = yuv_to_rgb(AVCOL_SPC_BT709, AVCOL_RANGE_JPEG, 1080);
        assert_rgb(convert(m, [255, 128, 128]), [1.0, 1.0, 1.0]);
        assert_rgb(convert(m, [0, 128, 128]), [0.0, 0.0, 0.0]);
        assert_rgb(convert(m, [54, 99, 255]), [1.0, 0.0, 0.0]);
    }

    #[test]
    fn unlabeled_video_guesses_by_size() {
        let hd = yuv_to_rgb(AVCOL_SPC_UNSPECIFIED, AVCOL_RANGE_UNSPECIFIED, 1080);
        let sd = yuv_to_rgb(AVCOL_SPC_UNSPECIFIED, AVCOL_RANGE_UNSPECIFIED, 480);
        assert_eq!(hd, yuv_to_rgb(AVCOL_SPC_BT709, AVCOL_RANGE_MPEG, 1080));
        assert_eq!(sd, yuv_to_rgb(AVCOL_SPC_SMPTE170M, AVCOL_RANGE_MPEG, 480));
    }

    #[test]
    fn layouts() {
        let nv12 = Layout::of(AV_PIX_FMT_NV12).unwrap();
        assert_eq!(nv12.bytes, [1, 2, 0]);
        assert_eq!(nv12.pick, [(0, 0), (1, 0), (1, 1)]);
        assert_eq!(nv12.plane_size(1, (1921, 1080)), (961, 540));

        let yuv444 = Layout::of(AV_PIX_FMT_YUV444P).unwrap();
        assert_eq!(yuv444.bytes, [1, 1, 1]);
        assert_eq!(yuv444.plane_size(2, (1920, 1080)), (1920, 1080));

        let vuyx = Layout::of(AV_PIX_FMT_VUYX).unwrap();
        assert_eq!(vuyx.bytes, [4, 0, 0]);
        assert_eq!(vuyx.pick, [(0, 2), (0, 1), (0, 0)]);
        // Read as if it were YUV.
        assert_eq!(vuyx.swizzle(0), [2, 1, 0]);
        let [u, v] = vuyx.picks();
        assert_eq!((u, v), ([0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]));
        // The others are as they are: U and V, in this order, or one of them.
        assert_eq!(nv12.swizzle(0), [0, 1, 2]);
        assert_eq!(nv12.swizzle(1), [0, 1, 2]);
        assert_eq!(nv12.picks()[1], [0.0, 1.0, 0.0, 0.0]);
        assert_eq!(yuv444.picks()[1], [1.0, 0.0, 0.0, 0.0]);

        for format in [
            AV_PIX_FMT_YUYV422,
            AV_PIX_FMT_RGB24,
            AV_PIX_FMT_P010LE,
            AV_PIX_FMT_CUDA,
        ] {
            assert!(Layout::of(format).is_err(), "{format:?}");
        }
    }

    #[test]
    fn scales() {
        // In its own size, pixels are texels.
        assert_eq!(Scale::new((1920, 1080), (1920, 1080)).taps, 0);
        // Enlarged, a pixel takes in the 4x4 texels around it.
        let scale = Scale::new((1920, 1080), (2560, 1440));
        assert_eq!((scale.size, scale.reach), ([1920.0, 1080.0], [1.0, 1.0]));
        assert_eq!(scale.taps, 4);
        // Shrunk, more of them, up to a limit.
        assert_eq!(Scale::new((2560, 1440), (2437, 1371)).taps, 4);
        assert_eq!(Scale::new((2560, 1440), (1920, 1080)).taps, 6);
        let scale = Scale::new((2560, 1440), (1280, 144));
        assert_eq!((scale.reach, scale.taps), ([2.0, 4.0], 16));
        // Nothing to see, but no division by zero either.
        assert_eq!(Scale::new((1920, 1080), (0, 0)).reach, [4.0, 4.0]);
    }

    #[test]
    fn chroma_is_where_nvenc_puts_it() {
        // Full resolution: where the luma is.
        let yuv444 = Layout::of(AV_PIX_FMT_YUV444P).unwrap();
        assert_eq!(yuv444.chroma((1921, 1080)), [1.0, 1.0, 0.0, 0.0]);

        // A quarter of a pixel (of 1920) further right in the texture.
        let nv12 = Layout::of(AV_PIX_FMT_NV12).unwrap();
        assert_eq!(nv12.chroma((1920, 1080)), [1.0, 1.0, 0.25 / 1920.0, 0.0]);
        // The middle of the 961st sample is as far as 1921 pixels go.
        let [x, ..] = nv12.chroma((1921, 1080));
        assert_eq!(x, 960.5 / 961.0);
    }

    #[test]
    fn letterboxes() {
        assert_eq!(letterbox((1920, 1080), (1280, 720)), [0, 0, 1920, 1080]);
        assert_eq!(letterbox((1000, 1000), (1920, 1080)), [0, 219, 1000, 562]);
        assert_eq!(letterbox((1000, 500), (1000, 1000)), [250, 0, 500, 500]);
    }

    #[test]
    fn pictures_almost_as_large_show_pixel_by_pixel() {
        assert_eq!(letterbox((1921, 1081), (1920, 1080)), [0, 0, 1920, 1080]);
        assert_eq!(letterbox((1922, 1082), (1920, 1080)), [1, 1, 1920, 1080]);
        // A pixel or two of it may be cut off.
        assert_eq!(letterbox((1918, 1080), (1920, 1080)), [-1, 0, 1920, 1080]);
        // More than that, and it's scaled.
        assert_eq!(letterbox((1916, 1080), (1920, 1080)), [0, 1, 1916, 1077]);
        assert_eq!(letterbox((1926, 1084), (1920, 1080)), [0, 0, 1926, 1083]);
    }
}
