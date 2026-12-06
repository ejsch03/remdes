//! Takes frames as they come, on PipeWire's data thread. The capture thread may be busy
//! for longer than a frame lasts, and producers shouldn't notice: they have only a few
//! buffers, and get one back with each frame they send. One that runs out of them can't
//! send the next frame, so it may never get one back.

use super::pointer::Pointer;
use anyhow::{Result, ensure};
use pipewire::{
    spa::buffer::{ChunkFlags, Data},
    stream::Stream,
    sys::pw_buffer,
};
use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    ptr::NonNull,
    slice,
    sync::{Arc, Mutex},
};

/// Buffers that suffice: the capture thread copies from one while the next frame waits
/// in another, a third is on its way back, and the producer draws into the fourth.
pub const BUFFERS: i32 = 4;

/// A buffer with a frame in it.
struct Full(NonNull<pw_buffer>);

// SAFETY: the stream's buffers stay where they are until it says it removes them, and
// either thread may use one while it has it.
unsafe impl Send for Full {}

/// A stream's newest frame, until the capture thread gets to it.
pub struct Inbox {
    /// Whoever gives buffers back holds this: only one thread may at a time.
    newest: Mutex<Option<Full>>,
    bell: Arc<Bell>,
    /// Follows the cursor metadata in every buffer.
    pointer: Arc<Pointer>,
}

impl Inbox {
    /// Rings `bell` when a frame comes, or the pointer changes (which `pointer` follows).
    pub fn new(bell: Arc<Bell>, pointer: Arc<Pointer>) -> Self {
        Self {
            newest: Mutex::default(),
            bell,
            pointer,
        }
    }

    /// Takes what came through `stream`, on the data thread. Only the newest picture
    /// matters; older ones go straight back to the producer. Some buffers carry none
    /// (e.g. only metadata changed).
    pub fn receive(&self, stream: &Stream) {
        let mut newest = self.newest.lock().unwrap();
        let mut pointed = false;
        // SAFETY: the buffers are this stream's, and go back to it once.
        unsafe {
            while let Some(buffer) = NonNull::new(stream.dequeue_raw_buffer()) {
                pointed |= self.pointer.read(buffer.as_ref().buffer);
                let done = match has_picture(buffer) {
                    true => newest.replace(Full(buffer)).map(|old| old.0),
                    false => Some(buffer),
                };
                if let Some(done) = done {
                    stream.queue_raw_buffer(done.as_ptr());
                }
            }
        }
        if newest.is_some() || pointed {
            self.bell.ring();
        }
    }

    /// The newest frame, if there's one that hasn't been taken. It must be the `stream`
    /// that the frames came through.
    pub fn take<'a>(&'a self, stream: &'a Stream) -> Option<Frame<'a>> {
        let buffer = self.newest.lock().unwrap().take()?.0;
        Some(Frame {
            inbox: self,
            stream,
            buffer,
        })
    }

    /// The stream is about to remove a buffer.
    pub fn forget(&self, buffer: *mut pw_buffer) {
        let mut newest = self.newest.lock().unwrap();
        if newest.as_ref().is_some_and(|b| b.0.as_ptr() == buffer) {
            *newest = None;
        }
    }
}

/// A frame from the producer, which gets its buffer back when this is dropped.
pub struct Frame<'a> {
    inbox: &'a Inbox,
    stream: &'a Stream,
    buffer: NonNull<pw_buffer>,
}

impl Frame<'_> {
    /// Where the picture is: its planes, of which most layouts have one.
    pub fn datas(&mut self) -> &mut [Data] {
        // SAFETY: nobody else has the buffer.
        unsafe { datas(self.buffer) }
    }
}

impl Drop for Frame<'_> {
    fn drop(&mut self) {
        let _alone = self.inbox.newest.lock().unwrap();
        // SAFETY: it's one of this stream's buffers, taken from it once.
        unsafe { self.stream.queue_raw_buffer(self.buffer.as_ptr()) };
    }
}

/// The parts of a buffer.
///
/// # Safety
/// It must be a stream's buffer that the caller has taken from it.
unsafe fn datas<'a>(buffer: NonNull<pw_buffer>) -> &'a mut [Data] {
    // SAFETY: PipeWire's buffers hold as many as they say, and `Data` is one of them.
    unsafe {
        let buffer = buffer.as_ref().buffer;
        match buffer.as_ref() {
            Some(b) if b.n_datas > 0 && !b.datas.is_null() => {
                slice::from_raw_parts_mut(b.datas.cast(), b.n_datas as usize)
            }
            _ => &mut [],
        }
    }
}

/// Whether there's a picture in it. The same must hold as for [`datas`].
unsafe fn has_picture(buffer: NonNull<pw_buffer>) -> bool {
    unsafe { datas(buffer) }.first().is_some_and(|data| {
        data.chunk().size() > 0 && !data.chunk().flags().contains(ChunkFlags::CORRUPTED)
    })
}

/// Wakes the capture thread's loop from another thread.
pub struct Bell(OwnedFd);

impl Bell {
    pub fn new() -> Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        ensure!(fd >= 0, "creating an event: {}", io::Error::last_os_error());
        // SAFETY: it's open, and nothing else owns it.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Readable once it has rung.
    pub fn fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    fn ring(&self) {
        let one = 1u64;
        // SAFETY: the buffer is as long as it says.
        unsafe { libc::write(self.fd(), (&raw const one).cast(), 8) };
    }

    /// Makes it unreadable until it rings again.
    pub fn clear(&self) {
        let mut rings = 0u64;
        // SAFETY: the buffer is as long as it says.
        unsafe { libc::read(self.fd(), (&raw mut rings).cast(), 8) };
    }
}
