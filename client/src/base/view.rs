//! The window: full screen, or in the size that shows the stream's pixels as they are.

use crate::*;
use sdl2::{
    rect::Rect,
    video::{FullscreenType, WindowPos},
};

/// Streams smaller than this don't make the window as small: there must be room for the
/// controls.
const LEAST_SIZE: (u32, u32) = (640, 360);

/// Wayland doesn't let windows choose their place, or know about panels: they may take this
/// many percent of the display.
const WAYLAND_SHARE: u32 = 85;

/// What a window's border takes at the top and at each other side, if that's unknown.
const BORDERS: (u16, u16) = (40, 8);

pub struct View {
    pub window: Window,
    /// The size it has by itself. Any other is the user's choice.
    size: (u32, u32),
}

impl View {
    pub fn new(window: Window) -> Self {
        let size = window.size();
        Self { window, size }
    }

    pub fn is_full_screen(&self) -> bool {
        self.window.fullscreen_state() != FullscreenType::Off
    }

    pub fn set_full_screen(&mut self, on: bool) {
        if on == self.is_full_screen() {
            return;
        }
        let state = match on {
            true => FullscreenType::Desktop,
            false => FullscreenType::Off,
        };
        if let Err(e) = self.window.set_fullscreen(state) {
            eprintln!("Full screen: {e}");
        }
    }

    /// Gives the window the size of a picture, if it fits on the display. Not if the user
    /// chose another.
    pub fn fit(&mut self, (width, height): (i32, i32)) {
        let window = &self.window;
        let chosen = window.size() != self.size
            || self.is_full_screen()
            || window.is_maximized()
            || window.is_minimized();
        let Some(bounds) = self.bounds().filter(|_| !chosen) else {
            return;
        };
        let ratio = pixel_ratio(window);
        let units = |pixels: i32| (pixels as f32 / ratio).round() as u32;
        let size = (units(width), units(height));
        let room = self.room(bounds);
        let fits = size.0 <= room.0 && size.1 <= room.1;
        if !fits || size.0 < LEAST_SIZE.0 || size.1 < LEAST_SIZE.1 || size == self.size {
            return;
        }
        // Around the same middle, as far as the display allows.
        let (old, at) = (self.size, window.position());
        let borders = borders(window);
        if self.window.set_size(size.0, size.1).is_err() {
            return;
        }
        self.size = size;
        let start = |at: i32, old: u32, new: u32, first: i32, last: i32| {
            (at + (old as i32 - new as i32) / 2).min(last).max(first)
        };
        let right = bounds.right() - i32::from(borders.1) - size.0 as i32;
        let bottom = bounds.bottom() - i32::from(borders.1) - size.1 as i32;
        let left = bounds.left() + i32::from(borders.1);
        let top = bounds.top() + i32::from(borders.0);
        let x = start(at.0, old.0, size.0, left, right);
        let y = start(at.1, old.1, size.1, top, bottom);
        (self.window).set_position(WindowPos::Positioned(x), WindowPos::Positioned(y));
    }

    /// The display, without what's always on top of windows, if that's known.
    fn bounds(&self) -> Option<Rect> {
        let display = self.window.display_index().ok()?;
        let video = self.window.subsystem();
        video.display_usable_bounds(display).ok()
    }

    /// The largest size there's room for.
    fn room(&self, bounds: Rect) -> (u32, u32) {
        let (width, height) = bounds.size();
        if self.window.subsystem().current_video_driver() == "wayland" {
            return (width * WAYLAND_SHARE / 100, height * WAYLAND_SHARE / 100);
        }
        let (top, side) = borders(&self.window);
        (
            width.saturating_sub(2 * u32::from(side)),
            height.saturating_sub(u32::from(top + side)),
        )
    }
}

/// What the window's border takes at the top and at each other side.
fn borders(window: &Window) -> (u16, u16) {
    match window.border_size() {
        std::result::Result::Ok((top, left, bottom, right)) => (top, left.max(bottom).max(right)),
        Err(_) => BORDERS,
    }
}

/// Pixels per window coordinate.
pub fn pixel_ratio(window: &Window) -> f32 {
    match (window.size().0, window.drawable_size().0) {
        (0, _) | (_, 0) => 1.0,
        (width, pixels) => pixels as f32 / width as f32,
    }
}

/// How many times as large as usual everything is shown on the window's display.
pub fn display_scale(window: &Window) -> f32 {
    let ratio = pixel_ratio(window);
    if ratio > 1.0 {
        return ratio;
    }
    // Window coordinates may be pixels all the same.
    let display = window.display_index().ok();
    let dpi = display.and_then(|display| window.subsystem().display_dpi(display).ok());
    dpi.map_or(1.0, |(_, dpi, _)| (dpi / 96.0).clamp(1.0, 4.0))
}
