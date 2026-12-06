//! Windows capture: Windows Graphics Capture delivers each frame of the window as a D3D11
//! texture, which is copied on the GPU into the texture NVENC reads.
//!
//! It delivers one when the window changes, and nothing else. While it doesn't, a thread of
//! its own sends the picture again when [`Pace`] says so.

mod scale;
mod screen;

use crate::audio::SharedScope;
use crate::encoder::EncoderConfig;
use crate::*;
use screen::D3dScreen;
use std::sync::Condvar;
use windows::{
    Win32::{Foundation::HWND, Graphics::Direct3D11::ID3D11Multithread},
    core::Interface,
};
use windows_capture::{
    capture::{CaptureControl, GraphicsCaptureApiHandler},
    frame::Frame,
    graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl},
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    },
    window::Window,
};

/// Wakes the thread that sends what's due.
#[derive(Default)]
struct Alarm {
    state: Mutex<AlarmState>,
    changed: Condvar,
}

#[derive(Default)]
struct AlarmState {
    rung: bool,
    at: Option<Instant>,
}

impl Alarm {
    fn ring(&self) {
        self.state.lock().unwrap().rung = true;
        self.changed.notify_all();
    }

    /// Takes back rings from before.
    fn reset(&self) {
        self.state.lock().unwrap().rung = false;
    }

    /// Goes off at `at`, if nothing rings it before.
    fn set(&self, at: Option<Instant>) {
        self.state.lock().unwrap().at = at;
    }

    /// Rings if it would only go off after `at`.
    fn no_later_than(&self, at: Option<Instant>) {
        let set = self.state.lock().unwrap().at;
        if at.is_some_and(|at| set.is_none_or(|set| at < set)) {
            self.ring();
        }
    }

    /// Waits until it goes off.
    fn wait(&self) {
        let mut state = self.state.lock().unwrap();
        while !state.rung {
            let Some(at) = state.at else {
                state = self.changed.wait(state).unwrap();
                continue;
            };
            let left = at.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            state = self.changed.wait_timeout(state, left).unwrap().0;
        }
    }
}

/// Settings a capture starts with, handed to [`Streamer::new`].
pub struct Flags {
    encoder: EncoderConfig,
    audience: Arc<Audience>,
    send: SendConfig,
    /// Shortest time between two frames, if Windows doesn't see to that.
    interval: Duration,
    alarm: Arc<Alarm>,
}

/// Encodes each captured frame on the GPU and streams it to everyone watching.
pub struct Streamer {
    // Dropped before the screen, which its encoders read.
    renditions: Renditions<D3dScreen>,
    screen: D3dScreen,
    audience: Arc<Audience>,
    alarm: Arc<Alarm>,
    /// Nothing is sent anymore: the capture stopped, or failed.
    over: bool,
}

impl Streamer {
    /// Takes a captured frame, and sends it if it's time.
    fn frame(&mut self, frame: &Frame) -> Result<()> {
        let size = (frame.width(), frame.height());
        if size.0 < 2 || size.1 < 2 {
            return Ok(());
        }
        // Whenever the window is resized, its new size needs new encoders.
        let format = frame.desc().Format;
        if !self.screen.fits(format, size) {
            self.renditions.release();
        }
        self.screen.take(frame.as_raw_texture(), format, size)?;
        self.renditions.captured();
        self.advance()
    }

    /// Follows viewers coming and going, and sends what's due.
    fn advance(&mut self) -> Result<()> {
        let size = self.screen.size();
        self.renditions.sync(&self.audience, size)?;
        match size {
            Some(_) => (self.renditions).send_due(&self.audience, &mut self.screen),
            None => Ok(()),
        }
    }

    /// When the next frame is due; `None` if that's up to viewers and the window.
    fn due(&self) -> Option<Instant> {
        let captured = !self.over && self.screen.size().is_some();
        self.renditions.due().filter(|_| captured)
    }

    /// Ends everyone's stream.
    fn end(&mut self, why: &str) {
        self.over = true;
        self.audience.fail_all(why);
        self.alarm.ring();
    }
}

impl GraphicsCaptureApiHandler for Streamer {
    type Error = Error;
    type Flags = Flags;

    fn new(ctx: windows_capture::capture::Context<Self::Flags>) -> Result<Self, Self::Error> {
        let Flags {
            encoder,
            audience,
            send,
            interval,
            alarm,
        } = ctx.flags;
        // NVENC uses the context too, whichever thread encodes.
        let context: ID3D11Multithread = ctx.device_context.cast()?;
        let _ = unsafe { context.SetMultithreadProtected(true) };
        Ok(Self {
            renditions: Renditions::new(encoder, send, interval),
            screen: D3dScreen::new(ctx.device, ctx.device_context),
            audience,
            alarm,
            over: false,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.over {
            return Ok(());
        }
        // An error stops the capture, which everyone watching shares.
        self.frame(frame)
            .inspect_err(|e| self.end(&format!("{e:#}")))?;
        self.alarm.no_later_than(self.due());
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.end("the window closed");
        Ok(())
    }
}

/// A running capture.
struct Running {
    control: CaptureControl<Streamer, Error>,
    alarm: Arc<Alarm>,
}

impl Running {
    /// Whether it stopped by itself: its window closed, or it failed.
    fn is_over(&self) -> bool {
        self.control.is_finished() || self.control.callback().lock().over
    }

    fn stop(self) -> Result<()> {
        self.control.callback().lock().over = true;
        self.alarm.ring();
        self.control.stop().map_err(|e| anyhow!("{e}"))
    }
}

/// The window's capture, running while anyone watches.
pub struct Capture {
    audience: Arc<Audience>,
    running: Mutex<Option<Running>>,
    /// The running capture's.
    alarm: Arc<Mutex<Option<Arc<Alarm>>>>,
    /// Whose sound goes with the window.
    scope: SharedScope,
}

impl Capture {
    pub fn new(_cfg: &Config) -> Result<Self> {
        let audience = Arc::<Audience>::default();
        let alarm = Arc::<Mutex<Option<Arc<Alarm>>>>::default();
        let current = alarm.clone();
        audience.set_waker(move || {
            if let Some(alarm) = &*current.lock().unwrap() {
                alarm.ring();
            }
        });
        Ok(Self {
            audience,
            running: Mutex::new(None),
            alarm,
            scope: SharedScope::default(),
        })
    }

    /// Whose sound goes with what's shared.
    pub fn scope(&self) -> SharedScope {
        self.scope.clone()
    }

    /// Everyone watching.
    pub fn audience(&self) -> Arc<Audience> {
        self.audience.clone()
    }

    /// Streams to `viewer`, along with everyone else watching; starts capturing the
    /// configured window if nobody was.
    pub fn start(&self, cfg: &Config, viewer: Arc<Viewer>) -> Result<Session<'_>> {
        let mut running = self.running.lock().unwrap();
        if running.as_ref().is_some_and(Running::is_over) {
            let _ = running.take().map(Running::stop);
        }
        let id = self.audience.join(viewer);
        if running.is_none() {
            match self.capture(cfg) {
                std::result::Result::Ok(control) => *running = Some(control),
                Err(e) => {
                    self.audience.leave(id);
                    return Err(e);
                }
            }
        }
        Ok(Session { capture: self, id })
    }

    fn capture(&self, cfg: &Config) -> Result<Running> {
        let target = Window::from_contains_name(cfg.window())?;
        // Options that Windows 10, and 11 before 24H2, don't all have.
        let border = match GraphicsCaptureApi::is_border_settings_supported() {
            std::result::Result::Ok(true) => DrawBorderSettings::WithoutBorder,
            _ => DrawBorderSettings::Default,
        };
        // Without it, Windows captures up to 60 frames per second, and `Pace` leaves some
        // out.
        let (interval, pace, most) =
            match GraphicsCaptureApi::is_minimum_update_interval_supported() {
                std::result::Result::Ok(true) => (
                    MinimumUpdateIntervalSettings::Custom(cfg.tps()),
                    Duration::ZERO,
                    u32::MAX,
                ),
                _ => (MinimumUpdateIntervalSettings::Default, cfg.tps(), 60),
            };
        // NVENC sizes its bitrate budget per frame: tell it the rate frames really come at.
        let mut encoder = cfg.encoder();
        let refresh = (target.monitor().and_then(|m| m.refresh_rate().ok())).filter(|hz| *hz > 1);
        encoder.fps = encoder.fps.min(most).min(refresh.unwrap_or(most)).max(1);
        let alarm = Arc::<Alarm>::default();
        let settings = Settings::new(
            target,
            CursorCaptureSettings::Default,
            border,
            SecondaryWindowSettings::Default,
            interval,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            Flags {
                encoder,
                audience: self.audience.clone(),
                send: cfg.send_config(),
                interval: pace,
                alarm: alarm.clone(),
            },
        );
        let control = Streamer::start_free_threaded(settings)
            .map_err(|e| anyhow!("starting capture: {e}"))?;
        let running = Running { control, alarm };
        if let Err(e) = repeat(&running) {
            let _ = running.stop();
            return Err(e);
        }
        *self.alarm.lock().unwrap() = Some(running.alarm.clone());
        self.scope.set(Some(HWND(target.as_raw_hwnd())));
        Ok(running)
    }
}

/// Starts the thread that sends what's due while the window doesn't change.
fn repeat(running: &Running) -> Result<()> {
    let (streamer, alarm) = (running.control.callback(), running.alarm.clone());
    thread::Builder::new()
        .name("repeat".into())
        .spawn(move || {
            loop {
                alarm.reset();
                {
                    let mut streamer = streamer.lock();
                    if streamer.over {
                        return;
                    }
                    if let Err(e) = streamer.advance() {
                        streamer.end(&format!("{e:#}"));
                        return;
                    }
                    alarm.set(streamer.due());
                }
                alarm.wait();
            }
        })?;
    Ok(())
}

/// One viewer's stream.
pub struct Session<'a> {
    capture: &'a Capture,
    id: u64,
}

impl Session<'_> {
    /// Whether streaming stopped by itself, e.g. because the window closed.
    pub fn is_finished(&self) -> bool {
        let running = self.capture.running.lock().unwrap();
        self.capture.audience.failure(self.id).is_some()
            || running.as_ref().is_none_or(Running::is_over)
    }

    /// Stops streaming to this viewer, and the capture if nobody else watches; returns
    /// why streaming stopped, if it stopped by itself.
    pub fn stop(self) -> Option<String> {
        let failure = self.capture.audience.leave(self.id);
        let mut running = self.capture.running.lock().unwrap();
        let over = running.as_ref().is_none_or(Running::is_over);
        if over || !self.capture.audience.is_watched() {
            self.capture.scope.set(None);
            *self.capture.alarm.lock().unwrap() = None;
            let stopped = running.take().map(Running::stop);
            if let (None, Some(Err(e))) = (&failure, stopped) {
                return Some(format!("capture stopped: {e:#}"));
            }
        }
        failure
    }
}
