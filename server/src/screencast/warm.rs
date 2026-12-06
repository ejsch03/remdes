//! Keeps the GPU busy part of the time, so that it keeps its clocks up: an experiment
//! (`--warm-gpu`). NVIDIA GPUs lower their clocks when lightly loaded, and encoding slows
//! down with them; does a little work of another kind keep them up, and at what cost?

use super::gl::Shared;
use super::scale::texture;
use anyhow::{Context as _, Error, Result, ensure};
use glow::HasContext;
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// The GPU is kept busy for a share of each of these.
const CYCLE: Duration = Duration::from_millis(10);

/// The size of what's drawn, over and over.
const SIZE: (u32, u32) = (512, 512);

/// Batches of draws the GPU has been given and may not have done yet: more than one, so
/// that it always has the next while it's busy (waiting for each leaves it idle in between,
/// and then it may not raise its clocks); few, so it stops soon after its time.
const IN_FLIGHT: usize = 2;

/// About how long a batch should keep the GPU busy, at most. It starts with one draw, and
/// takes more while the GPU is done with them as soon as they're waited for (a fast GPU is
/// done with a draw before the next comes, and would wait in between), fewer past this.
const BATCH_TIME: Duration = Duration::from_millis(1);

/// A batch the GPU was done with by then wasn't enough.
const CAUGHT_UP: Duration = Duration::from_micros(50);

/// Keeps the GPU busy while it lives, in a thread of its own.
pub struct Warm {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Warm {
    /// Keeps the GPU of `shared` busy `percent` of the time.
    pub fn start(shared: Shared, percent: u8) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let busy = CYCLE * u32::from(percent.min(100)) / 100;
        let thread = thread::Builder::new().name("warm-gpu".into()).spawn({
            let stop = stop.clone();
            move || {
                if let Err(e) = keep_busy(&shared, busy, &stop) {
                    eprintln!("Keeping the GPU busy failed: {e:#}");
                }
                shared.release();
            }
        })?;
        println!("Keeping the GPU busy {percent}% of the time (--warm-gpu)");
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Warm {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Draws for `busy` of each [`CYCLE`], until `stop`.
fn keep_busy(shared: &Shared, busy: Duration, stop: &AtomicBool) -> Result<()> {
    shared.make_current()?;
    let gl = shared.gl();
    let program = program(&gl).context("the program that keeps the GPU busy")?;
    let target = texture(&gl, glow::RGBA8, SIZE)?;
    unsafe {
        let vao = gl.create_vertex_array().map_err(Error::msg)?;
        let framebuffer = gl.create_framebuffer().map_err(Error::msg)?;
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(framebuffer));
        gl.framebuffer_texture_2d(
            glow::DRAW_FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(target),
            0,
        );
        let complete =
            gl.check_framebuffer_status(glow::DRAW_FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE;
        ensure!(complete, "can't draw into the texture");
        gl.viewport(0, 0, SIZE.0 as i32, SIZE.1 as i32);
        gl.use_program(Some(program));
        gl.bind_vertex_array(Some(vao));
        let seed = gl.get_uniform_location(program, "uSeed");

        let (mut round, mut batch) = (0u32, 1u32);
        while !stop.load(Ordering::Relaxed) {
            let start = Instant::now();
            let mut pending = VecDeque::new();
            while start.elapsed() < busy {
                for _ in 0..batch {
                    round = round.wrapping_add(1);
                    gl.uniform_1_f32(seed.as_ref(), (round % 1000) as f32);
                    gl.draw_arrays(glow::TRIANGLES, 0, 3);
                }
                pending.push_back(
                    gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0)
                        .map_err(Error::msg)?,
                );
                if pending.len() > IN_FLIGHT {
                    let waiting = Instant::now();
                    wait(&gl, pending.pop_front());
                    match waiting.elapsed() {
                        waited if waited < CAUGHT_UP => batch = (batch * 2).min(1024),
                        waited if waited > BATCH_TIME => batch = (batch / 2).max(1),
                        _ => {}
                    }
                }
            }
            pending.into_iter().for_each(|fence| wait(&gl, Some(fence)));
            thread::sleep(CYCLE.saturating_sub(start.elapsed()));
        }

        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
        gl.delete_framebuffer(framebuffer);
        gl.delete_vertex_array(vao);
        gl.delete_texture(target);
        gl.delete_program(program);
    }
    Ok(())
}

/// Waits until the GPU is done with what came before `fence`.
fn wait(gl: &glow::Context, fence: Option<glow::NativeFence>) {
    // In nanoseconds: longer than anything takes.
    const LIMIT: i32 = 1_000_000_000;
    if let Some(fence) = fence {
        unsafe {
            gl.client_wait_sync(fence, glow::SYNC_FLUSH_COMMANDS_BIT, LIMIT);
            gl.delete_sync(fence);
        }
    }
}

/// Math, for every pixel, that takes a while and comes to nothing much.
const BUSY_FRAG: &str = "#version 330 core
uniform float uSeed;
out vec4 color;
void main() {
    float x = gl_FragCoord.x * 0.0013 + gl_FragCoord.y * 0.0007 + uSeed;
    for (int i = 0; i < 64; i++) {
        x = fract(sin(x) * 43758.5453 + 0.25);
    }
    color = vec4(x);
}
";

fn program(gl: &glow::Context) -> Result<glow::NativeProgram> {
    let sources = [
        (glow::VERTEX_SHADER, include_str!("scale.vert")),
        (glow::FRAGMENT_SHADER, BUSY_FRAG),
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
    use crate::screencast::Gpu;
    use common::SECOND;

    #[test]
    #[ignore = "needs a GPU"]
    fn keeps_the_gpu_busy_and_stops() {
        let gpu = Gpu::new(None).unwrap();
        let shared = gpu.share().unwrap();
        let start = Instant::now();
        let warm = Warm::start(shared, 50).unwrap();
        thread::sleep(2 * SECOND);
        drop(warm);
        // It stops within a cycle, or about.
        assert!(start.elapsed() < 2 * SECOND + 5 * CYCLE);
        drop(gpu);
    }
}
