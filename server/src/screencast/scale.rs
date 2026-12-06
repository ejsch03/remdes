//! Copies of the frame in other sizes, for viewers who want less than what's captured.

use anyhow::{Context as _, Error, Result, ensure};
use glow::HasContext;
use std::rc::Rc;

/// A smaller copy of a picture.
pub struct Scaled {
    gl: Rc<glow::Context>,
    /// Only narrower so far: the first of two steps. (Not clipped to what can be shown.)
    narrower: glow::NativeTexture,
    pub texture: glow::NativeTexture,
    pub size: (u32, u32),
}

impl Scaled {
    /// Of a picture of size `from`.
    pub fn new(gl: &Rc<glow::Context>, from: (u32, u32), size: (u32, u32)) -> Result<Self> {
        let narrower = texture(gl, glow::RGBA16F, (size.0, from.1))?;
        match texture(gl, glow::RGBA8, size) {
            Ok(texture) => Ok(Self {
                gl: gl.clone(),
                narrower,
                texture,
                size,
            }),
            Err(e) => {
                unsafe { gl.delete_texture(narrower) };
                Err(e)
            }
        }
    }
}

impl Drop for Scaled {
    fn drop(&mut self) {
        unsafe {
            self.gl.delete_texture(self.narrower);
            self.gl.delete_texture(self.texture);
        }
    }
}

/// A texture of this size, for drawing into and reading texel by texel.
pub fn texture(gl: &glow::Context, format: u32, size: (u32, u32)) -> Result<glow::NativeTexture> {
    let (width, height) = (size.0 as i32, size.1 as i32);
    unsafe {
        let texture = gl.create_texture().map_err(Error::msg)?;
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.tex_storage_2d(glow::TEXTURE_2D, 1, format, width, height);
        for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, filter, glow::NEAREST as i32);
        }
        Ok(texture)
    }
}

/// Scales pictures down, and keeps them sharp.
pub struct Scaler {
    gl: Rc<glow::Context>,
    program: glow::NativeProgram,
    /// Without any attributes, yet there must be one.
    vao: glow::NativeVertexArray,
    framebuffer: glow::NativeFramebuffer,
    axis: Option<glow::NativeUniformLocation>,
    step: Option<glow::NativeUniformLocation>,
    taps: Option<glow::NativeUniformLocation>,
}

impl Scaler {
    pub fn new(gl: &Rc<glow::Context>) -> Result<Self> {
        let program = program(gl).context("the program that scales pictures")?;
        unsafe {
            Ok(Self {
                gl: gl.clone(),
                program,
                vao: gl.create_vertex_array().map_err(Error::msg)?,
                framebuffer: gl.create_framebuffer().map_err(Error::msg)?,
                axis: gl.get_uniform_location(program, "uAxis"),
                step: gl.get_uniform_location(program, "uStep"),
                taps: gl.get_uniform_location(program, "uTaps"),
            })
        }
    }

    /// Makes `copy` a copy of `picture`, which has the size `from`.
    pub fn scale(
        &self,
        picture: glow::NativeTexture,
        from: (u32, u32),
        copy: &Scaled,
    ) -> Result<()> {
        let gl = &self.gl;
        unsafe {
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.framebuffer));
        }
        let (width, height) = copy.size;
        let across = self.step(0, picture, from.0, copy.narrower, (width, from.1));
        let down = across
            .and_then(|()| self.step(1, copy.narrower, from.1, copy.texture, (width, height)));
        unsafe { gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None) };
        down
    }

    /// Scales `picture`, which has this `length` along an axis, to `size`.
    fn step(
        &self,
        axis: usize,
        picture: glow::NativeTexture,
        length: u32,
        target: glow::NativeTexture,
        size: (u32, u32),
    ) -> Result<()> {
        let to = [size.0, size.1][axis];
        let step = length as f32 / to as f32;
        let gl = &self.gl;
        unsafe {
            gl.framebuffer_texture_2d(
                glow::DRAW_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(target),
                0,
            );
            let complete =
                gl.check_framebuffer_status(glow::DRAW_FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE;
            ensure!(complete, "can't draw into a copy of the picture");
            gl.viewport(0, 0, size.0 as i32, size.1 as i32);
            gl.bind_texture(glow::TEXTURE_2D, Some(picture));
            gl.uniform_1_i32(self.axis.as_ref(), axis as i32);
            gl.uniform_1_f32(self.step.as_ref(), step);
            gl.uniform_1_i32(self.taps.as_ref(), taps(length, to));
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
        Ok(())
    }
}

impl Drop for Scaler {
    fn drop(&mut self) {
        unsafe {
            self.gl.delete_program(self.program);
            self.gl.delete_vertex_array(self.vao);
            self.gl.delete_framebuffer(self.framebuffer);
        }
    }
}

/// How many texels each pixel is made of, for `from` of them along an axis scaled to `to`
/// pixels: the filter reaches two pixels either way.
fn taps(from: u32, to: u32) -> i32 {
    2 * (2 * from).div_ceil(to) as i32
}

fn program(gl: &glow::Context) -> Result<glow::NativeProgram> {
    let sources = [
        (glow::VERTEX_SHADER, include_str!("scale.vert")),
        (glow::FRAGMENT_SHADER, include_str!("scale.frag")),
    ];
    unsafe {
        let program = gl.create_program().map_err(Error::msg)?;
        for (kind, source) in sources {
            let shader = gl.create_shader(kind).map_err(Error::msg)?;
            gl.shader_source(shader, source);
            gl.compile_shader(shader);
            let compiled = gl.get_shader_compile_status(shader);
            ensure!(compiled, "{}", gl.get_shader_info_log(shader));
            gl.attach_shader(program, shader);
            // It goes with the program.
            gl.delete_shader(shader);
        }
        gl.link_program(program);
        let linked = gl.get_program_link_status(program);
        ensure!(linked, "{}", gl.get_program_info_log(program));
        Ok(program)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_texels_count() {
        // One to one, only the nearest has any weight, but the filter doesn't know.
        assert_eq!(taps(1080, 1080), 4);
        assert_eq!(taps(1440, 1080), 6);
        assert_eq!(taps(2160, 1080), 8);
        assert_eq!(taps(2160, 720), 12);
        assert_eq!(taps(2160, 719), 14);
    }
}
