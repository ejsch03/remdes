//! Turns the captured RGB picture into the YUV one VA-API encodes, with a compute shader
//! that writes straight into the driver's picture. It converts as NVENC does (which the
//! viewer expects of every stream): BT.601 coefficients in limited range and, for 4:2:0,
//! chroma of two pixels side by side weighted 3 to 1 towards the left one.

use anyhow::{Context as _, Error, Result, bail};
use glow::HasContext;

const SHADER: &str = r"
layout(local_size_x = 8, local_size_y = 8) in;

uniform sampler2D uRgb;
// The picture's last texel: those beyond it, up to whole coding blocks, repeat its edges.
uniform ivec2 uLast;

#ifdef FULL
// The bytes of each pixel are Cr, Cb, Y, X.
layout(rgba8, binding = 0) writeonly uniform image2D uPixels;
#else
layout(r8, binding = 0) writeonly uniform image2D uLuma;
layout(rg8, binding = 1) writeonly uniform image2D uChroma;
#endif

const vec3 KY = vec3(0.299, 0.587, 0.114);

float luma(vec3 c) {
    return (16.0 + 219.0 * dot(c, KY)) / 255.0;
}

// (Cb, Cr)
vec2 chroma(vec3 c) {
    float y = dot(c, KY);
    return (128.0 + 224.0 * vec2((c.b - y) / 1.772, (c.r - y) / 1.402)) / 255.0;
}

vec3 rgb(ivec2 p) {
    return texelFetch(uRgb, min(p, uLast), 0).rgb;
}

void main() {
    ivec2 p = ivec2(gl_GlobalInvocationID.xy);
#ifdef FULL
    vec3 c = rgb(p);
    imageStore(uPixels, p, vec4(chroma(c).yx, luma(c), 1.0));
#else
    ivec2 q = 2 * p;
    vec3 a = rgb(q), b = rgb(q + ivec2(1, 0));
    vec3 c = rgb(q + ivec2(0, 1)), d = rgb(q + ivec2(1, 1));
    imageStore(uLuma, q, vec4(luma(a)));
    imageStore(uLuma, q + ivec2(1, 0), vec4(luma(b)));
    imageStore(uLuma, q + ivec2(0, 1), vec4(luma(c)));
    imageStore(uLuma, q + ivec2(1, 1), vec4(luma(d)));
    imageStore(uChroma, p, vec4(chroma(0.375 * (a + c) + 0.125 * (b + d)), 0.0, 1.0));
#endif
}
";

/// Workgroups are this many invocations square.
const GROUP: u32 = 8;

/// The program, shared by the contexts that share textures.
pub struct Converter {
    program: glow::NativeProgram,
    rgb: Option<glow::NativeUniformLocation>,
    last: Option<glow::NativeUniformLocation>,
    yuv444: bool,
}

impl Converter {
    pub fn new(gl: &glow::Context, yuv444: bool) -> Result<Self> {
        let version = gl.version();
        if (version.major, version.minor) < (4, 3)
            && !gl.supported_extensions().contains("GL_ARB_compute_shader")
        {
            bail!(
                "OpenGL {}.{} has no compute shaders, which VA-API encoding needs",
                version.major,
                version.minor
            );
        }
        let define = if yuv444 { "#define FULL\n" } else { "" };
        let source = format!("#version 430\n{define}{SHADER}");
        unsafe {
            let shader = gl.create_shader(glow::COMPUTE_SHADER).map_err(Error::msg)?;
            gl.shader_source(shader, &source);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                let log = gl.get_shader_info_log(shader);
                gl.delete_shader(shader);
                bail!("compiling the shader that converts to YUV: {log}");
            }
            let program = gl.create_program().map_err(Error::msg)?;
            gl.attach_shader(program, shader);
            gl.link_program(program);
            gl.delete_shader(shader);
            if !gl.get_program_link_status(program) {
                let log = gl.get_program_info_log(program);
                gl.delete_program(program);
                bail!("linking the shader that converts to YUV: {log}");
            }
            Ok(Self {
                rgb: gl.get_uniform_location(program, "uRgb"),
                last: gl.get_uniform_location(program, "uLast"),
                program,
                yuv444,
            })
        }
    }

    /// Converts `rgb`, a `size` RGBA texture, into `planes` (Y and UV, or one of
    /// all three), which are `coded` in size; waits until that's done.
    pub fn convert(
        &self,
        gl: &glow::Context,
        rgb: glow::NativeTexture,
        size: (u32, u32),
        planes: &[glow::NativeTexture],
        coded: (u32, u32),
    ) -> Result<()> {
        let formats: &[u32] = if self.yuv444 {
            &[glow::RGBA8]
        } else {
            &[glow::R8, glow::RG8]
        };
        if planes.len() != formats.len() {
            bail!(
                "{} planes to convert into, not {}",
                planes.len(),
                formats.len()
            );
        }
        // Each invocation writes a pixel, or two by two of them for 4:2:0.
        let per = if self.yuv444 { 1 } else { 2 };
        let groups = |side: u32| side.div_ceil(per).div_ceil(GROUP);
        unsafe {
            gl.use_program(Some(self.program));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(rgb));
            gl.uniform_1_i32(self.rgb.as_ref(), 0);
            gl.uniform_2_i32(self.last.as_ref(), size.0 as i32 - 1, size.1 as i32 - 1);
            for (unit, (&plane, &format)) in planes.iter().zip(formats).enumerate() {
                let unit = unit as u32;
                gl.bind_image_texture(unit, Some(plane), 0, false, 0, glow::WRITE_ONLY, format);
            }
            gl.dispatch_compute(groups(coded.0), groups(coded.1), 1);
            for unit in 0..planes.len() as u32 {
                gl.bind_image_texture(unit, None, 0, false, 0, glow::WRITE_ONLY, glow::R8);
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.use_program(None);
        }
        finish(gl).context("converting to YUV")
    }

    /// Deletes the program, in any context that shares it.
    pub fn delete(&self, gl: &glow::Context) {
        unsafe { gl.delete_program(self.program) };
    }
}

/// Waits until the GPU is done with what it was given, for VA-API to read it.
fn finish(gl: &glow::Context) -> Result<()> {
    // In nanoseconds: longer than anything takes.
    const LIMIT: i32 = 1_000_000_000;
    unsafe {
        let done = gl
            .fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0)
            .map_err(Error::msg)?;
        let status = gl.client_wait_sync(done, glow::SYNC_FLUSH_COMMANDS_BIT, LIMIT);
        gl.delete_sync(done);
        match status {
            glow::ALREADY_SIGNALED | glow::CONDITION_SATISFIED => Ok(()),
            glow::TIMEOUT_EXPIRED => bail!("the GPU took over a second"),
            _ => bail!("glClientWaitSync failed ({:#x})", gl.get_error()),
        }
    }
}
