//! When pictures actually reach the screen, where the system tells: on Wayland, through
//! the compositor's presentation feedback (presentation-time). What comes after the swap
//! is otherwise unseen: the compositor waits for its next frame, composes the window into
//! it (unless it shows the window's own buffer, as it may when it covers the screen), and
//! the screen shows it at its next refresh.

use std::time::Duration;

/// How pictures reached the screen after the swap, since this was last taken.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Presented {
    /// From the swaps to their pictures showing, in all, and how many showed.
    pub after: Duration,
    pub shown: u32,
    /// How many never showed: the next came before the screen was ready for it.
    pub discarded: u32,
    /// Of those shown, how many showed the viewer's own buffer (the compositor didn't
    /// copy it into its own), and how many at a refresh (the others tore in).
    pub zero_copy: u32,
    pub vsync: u32,
}

impl Presented {
    pub fn add(&mut self, other: Self) {
        self.after += other.after;
        self.shown += other.shown;
        self.discarded += other.discarded;
        self.zero_copy += other.zero_copy;
        self.vsync += other.vsync;
    }

    pub const fn is_empty(&self) -> bool {
        self.shown == 0 && self.discarded == 0
    }

    /// From a swap to its picture showing, on average, in milliseconds.
    pub fn after_ms(&self) -> f64 {
        self.after.as_secs_f64() * 1e3 / f64::from(self.shown.max(1))
    }

    /// The share of pictures that never showed.
    pub fn discarded_share(&self) -> f64 {
        f64::from(self.discarded) / f64::from((self.shown + self.discarded).max(1))
    }

    /// The share of those shown that showed the viewer's own buffer.
    pub fn zero_copy_share(&self) -> f64 {
        f64::from(self.zero_copy) / f64::from(self.shown.max(1))
    }

    /// The share of those shown that showed at a refresh.
    pub fn vsync_share(&self) -> f64 {
        f64::from(self.vsync) / f64::from(self.shown.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_are_of_what_they_say() {
        let mut presented = Presented::default();
        assert!(presented.is_empty());
        presented.add(Presented {
            after: Duration::from_millis(6),
            shown: 2,
            discarded: 1,
            zero_copy: 1,
            vsync: 2,
        });
        presented.add(Presented {
            after: Duration::from_millis(2),
            shown: 2,
            discarded: 0,
            zero_copy: 0,
            vsync: 1,
        });
        assert!(!presented.is_empty());
        assert!((presented.after_ms() - 2.0).abs() < 1e-9);
        assert!((presented.discarded_share() - 0.2).abs() < 1e-9);
        assert!((presented.zero_copy_share() - 0.25).abs() < 1e-9);
        assert!((presented.vsync_share() - 0.75).abs() < 1e-9);
        // None shown: nothing to divide by.
        let none = Presented {
            discarded: 3,
            ..Presented::default()
        };
        assert_eq!((none.after_ms(), none.discarded_share()), (0.0, 1.0));
    }
}

#[cfg(target_os = "linux")]
pub use wayland::Presentation;

/// Nowhere else tells yet.
#[cfg(not(target_os = "linux"))]
pub enum Presentation {}

#[cfg(not(target_os = "linux"))]
impl Presentation {
    pub fn new(_window: &sdl2::video::Window) -> Option<Self> {
        None
    }

    pub fn swap(&mut self, _window: &sdl2::video::Window) {
        match *self {}
    }

    pub fn take(&mut self) -> Presented {
        match *self {}
    }
}

#[cfg(target_os = "linux")]
mod wayland {
    use super::Presented;
    use anyhow::{Context as _, Result};
    use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    use sdl2::video::Window;
    use std::{
        ffi::c_void,
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering::Relaxed},
        },
        time::Duration,
    };
    use wayland_client::{
        Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
        backend::{Backend, ObjectId},
        globals::{BindError, GlobalListContents, registry_queue_init},
        protocol::{wl_registry::WlRegistry, wl_surface::WlSurface},
    };
    use wayland_protocols::wp::presentation_time::client::{
        wp_presentation::{self, WpPresentation},
        wp_presentation_feedback::{self, Kind, WpPresentationFeedback},
    };

    /// Asks the compositor when each picture swapped shows, through SDL's connection to it,
    /// on a queue of its own.
    pub struct Presentation {
        queue: EventQueue<State>,
        presentation: WpPresentation,
        /// The window's surface (SDL's).
        surface: WlSurface,
        state: State,
    }

    struct State {
        /// The clock the compositor tells times in.
        clock: libc::clockid_t,
        presented: Presented,
    }

    /// When a picture was swapped, in nanoseconds on the compositor's clock; 0 until then.
    type Swapped = Arc<AtomicU64>;

    impl Presentation {
        /// For `window`, if it's on Wayland and the compositor tells.
        pub fn new(window: &Window) -> Option<Self> {
            let (Ok(display), Ok(surface)) = (window.display_handle(), window.window_handle())
            else {
                return None;
            };
            let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) =
                (display.as_raw(), surface.as_raw())
            else {
                return None;
            };
            let (display, surface) = (display.display.as_ptr(), surface.surface.as_ptr());
            // SAFETY: both are SDL's, and live as long as the window, which outlives this.
            match unsafe { Self::on(display, surface) } {
                Ok(presentation) => presentation,
                Err(e) => {
                    eprintln!("Can't tell when pictures reach the screen: {e:#}");
                    None
                }
            }
        }

        unsafe fn on(display: *mut c_void, surface: *mut c_void) -> Result<Option<Self>> {
            let conn =
                Connection::from_backend(unsafe { Backend::from_foreign_display(display.cast()) });
            let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
            let presentation = match globals.bind(&queue.handle(), 1..=1, ()) {
                Ok(presentation) => presentation,
                Err(BindError::NotPresent) => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.cast()) }
                .context("the window's surface")?;
            let surface = WlSurface::from_id(&conn, id).context("the window's surface")?;
            let mut state = State {
                clock: libc::CLOCK_MONOTONIC,
                presented: Presented::default(),
            };
            // For its clock.
            queue.roundtrip(&mut state)?;
            Ok(Some(Self {
                queue,
                presentation,
                surface,
                state,
            }))
        }

        /// Swaps `window`'s buffers, and asks when the picture shows.
        pub fn swap(&mut self, window: &Window) {
            let swapped = Swapped::default();
            // Before the swap, which commits the picture it's about.
            self.presentation
                .feedback(&self.surface, &self.queue.handle(), swapped.clone());
            window.gl_swap_window();
            swapped.store(now(self.state.clock).max(1), Relaxed);
        }

        /// How pictures reached the screen since this was last called, as far as the
        /// compositor told yet.
        pub fn take(&mut self) -> Presented {
            if let Err(e) = self.queue.dispatch_pending(&mut self.state) {
                eprintln!("Presentation feedback: {e}");
            }
            std::mem::take(&mut self.state.presented)
        }
    }

    impl Drop for Presentation {
        fn drop(&mut self) {
            self.presentation.destroy();
        }
    }

    /// The time on `clock`, in nanoseconds.
    fn now(clock: libc::clockid_t) -> u64 {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe { libc::clock_gettime(clock, &mut time) };
        time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
    }

    impl Dispatch<WlRegistry, GlobalListContents> for State {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: <WlRegistry as Proxy>::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<WpPresentation, ()> for State {
        fn event(
            state: &mut Self,
            _: &WpPresentation,
            event: wp_presentation::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wp_presentation::Event::ClockId { clk_id } = event {
                state.clock = clk_id as libc::clockid_t;
            }
        }
    }

    impl Dispatch<WpPresentationFeedback, Swapped> for State {
        fn event(
            state: &mut Self,
            _: &WpPresentationFeedback,
            event: wp_presentation_feedback::Event,
            swapped: &Swapped,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let presented = &mut state.presented;
            match event {
                wp_presentation_feedback::Event::Presented {
                    tv_sec_hi,
                    tv_sec_lo,
                    tv_nsec,
                    flags,
                    ..
                } => {
                    let seconds = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                    let shown = seconds * 1_000_000_000 + u64::from(tv_nsec);
                    let swapped = swapped.load(Relaxed);
                    // (It can't show before it's swapped, but when the swap took longer
                    // than the compositor did, its time is after.)
                    if swapped == 0 {
                        return;
                    }
                    presented.after += Duration::from_nanos(shown.saturating_sub(swapped));
                    presented.shown += 1;
                    if let WEnum::Value(flags) = flags {
                        presented.zero_copy += u32::from(flags.contains(Kind::ZeroCopy));
                        presented.vsync += u32::from(flags.contains(Kind::Vsync));
                    }
                }
                wp_presentation_feedback::Event::Discarded => presented.discarded += 1,
                _ => {}
            }
        }
    }
}
