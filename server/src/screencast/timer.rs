//! Wakes the capture thread's loop at a given time, to well under a millisecond.

use anyhow::{Result, ensure};
use std::{
    io, mem,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    ptr::null_mut,
    time::{Duration, Instant},
};

/// A file descriptor that's readable from a given time on.
pub struct Timer(OwnedFd);

impl Timer {
    pub fn new() -> Result<Self> {
        let flags = libc::TFD_CLOEXEC | libc::TFD_NONBLOCK;
        let fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, flags) };
        ensure!(fd >= 0, "creating a timer: {}", io::Error::last_os_error());
        // SAFETY: it's open, and nothing else owns it.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub fn fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    /// Makes it readable at `at` (at once if that's past), or not at all.
    pub fn set(&self, at: Option<Instant>) {
        let wait = at.map_or(Duration::ZERO, |at| {
            // Zero would turn it off.
            at.saturating_duration_since(Instant::now())
                .max(Duration::from_nanos(1))
        });
        // SAFETY: all zeroes is a valid value, and the descriptor is a timer.
        unsafe {
            let mut spec: libc::itimerspec = mem::zeroed();
            spec.it_value.tv_sec = wait.as_secs() as _;
            spec.it_value.tv_nsec = wait.subsec_nanos() as _;
            libc::timerfd_settime(self.fd(), 0, &spec, null_mut());
        }
    }

    /// Makes it unreadable again.
    pub fn clear(&self) {
        let mut expirations = 0u64;
        // SAFETY: the buffer is as long as it says.
        unsafe { libc::read(self.fd(), (&raw mut expirations).cast(), 8) };
    }
}
