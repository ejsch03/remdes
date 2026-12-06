//! The producer's pointer, from the cursor metadata in its buffers (when the portal gave the
//! cursor as metadata rather than drawn into the pictures): where it is, and its shape.
//! Read on PipeWire's data thread, sent to viewers from the capture thread (see
//! `common::cursor`).

use common::cursor::Shape;
use pipewire::spa::sys::{
    SPA_META_Cursor, SPA_VIDEO_FORMAT_ABGR, SPA_VIDEO_FORMAT_ARGB, SPA_VIDEO_FORMAT_BGRA,
    SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_RGBA, SPA_VIDEO_FORMAT_RGBx, spa_buffer, spa_meta,
    spa_meta_bitmap, spa_meta_cursor,
};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    slice,
    sync::{Arc, Mutex},
};

/// The cursor metadata to ask producers for: room for shapes up to this many pixels across
/// and down (they're shrunk for viewers anyway).
pub const fn meta_size(side: i32) -> i32 {
    (size_of::<spa_meta_cursor>() + size_of::<spa_meta_bitmap>()) as i32 + side * side * 4
}

/// What the producer said of its pointer last.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    /// Where its hot spot is on the picture, in its pixels; `None` while it's hidden.
    pub at: Option<(i32, i32)>,
    /// Its shape, numbered (from 1): shrunk to fit, not premultiplied.
    pub shape: Option<(u32, Arc<Shape>)>,
    /// Tells a new shape from the same one sent again.
    key: u64,
}

/// The producer's pointer, shared by the data thread that reads it and the capture thread.
/// Shapes are numbered on from one source to the next, so viewers never take a new one for
/// one they have.
#[derive(Default)]
pub struct Pointer(Mutex<(Option<Seen>, u32)>);

impl Pointer {
    /// What the producer said of its pointer last; `None` if it never said (its cursor is in
    /// the pictures, say).
    pub fn seen(&self) -> Option<Seen> {
        self.0.lock().unwrap().0.clone()
    }

    /// Forgets it, for another source.
    pub fn reset(&self) {
        self.0.lock().unwrap().0 = None;
    }

    /// Reads a buffer's cursor metadata, if it has any; returns whether that changed
    /// anything.
    ///
    /// # Safety
    /// It must be a buffer of a stream that the caller has taken from it.
    pub unsafe fn read(&self, buffer: *const spa_buffer) -> bool {
        // SAFETY: PipeWire's buffers hold as many metas as they say, each with as many bytes.
        let bytes = unsafe {
            let Some(buffer) = buffer.as_ref().filter(|b| !b.metas.is_null()) else {
                return false;
            };
            let metas = slice::from_raw_parts(buffer.metas, buffer.n_metas as usize);
            let cursor = metas.iter().find(|meta: &&spa_meta| {
                meta.type_ == SPA_META_Cursor
                    && !meta.data.is_null()
                    && meta.size as usize >= size_of::<spa_meta_cursor>()
            });
            let Some(meta) = cursor else {
                return false;
            };
            slice::from_raw_parts(meta.data.cast::<u8>(), meta.size as usize)
        };
        let mut pointer = self.0.lock().unwrap();
        let (seen, numbered) = &mut *pointer;
        let seen = seen.get_or_insert_with(Seen::default);
        let before = seen.clone();
        read_meta(seen, numbered, bytes);
        *seen != before
    }
}

/// Follows what cursor metadata says; `numbered` is the last number a shape got.
fn read_meta(seen: &mut Seen, numbered: &mut u32, bytes: &[u8]) {
    let cursor: spa_meta_cursor = read_at(bytes, 0).expect("checked by the caller");
    // Mutter and OBS take an id of 0 for a pointer that isn't on the picture.
    if cursor.id == 0 {
        seen.at = None;
        return;
    }
    seen.at = Some((cursor.position.x, cursor.position.y));
    let offset = cursor.bitmap_offset as usize;
    if offset < size_of::<spa_meta_cursor>() {
        return; // The same shape as before.
    }
    let Some(bitmap) = read_at::<spa_meta_bitmap>(bytes, offset) else {
        return;
    };
    let (width, height) = (bitmap.size.width as usize, bitmap.size.height as usize);
    let shape = if bitmap.format == 0 {
        return; // No new shape either.
    } else if bitmap.offset == 0 || width == 0 || height == 0 {
        // An invisible pointer (one an app hid, say).
        Some((1, 1, 0, 0, vec![0; 4]))
    } else {
        let stride = bitmap.stride.unsigned_abs() as usize;
        let start = offset + bitmap.offset as usize;
        let fits = width <= 1024
            && height <= 1024
            && stride >= width * 4
            && start + stride * (height - 1) + width * 4 <= bytes.len();
        let rgba =
            fits.then(|| straight_rgba(bitmap.format, &bytes[start..], width, height, stride));
        let hot = |at: i32, side: usize| at.clamp(0, side as i32 - 1) as usize;
        let hot = (hot(cursor.hotspot.x, width), hot(cursor.hotspot.y, height));
        rgba.flatten()
            .map(|rgba| (width, height, hot.0, hot.1, rgba))
    };
    let Some((width, height, hot_x, hot_y, rgba)) = shape else {
        return;
    };
    let mut hasher = DefaultHasher::new();
    (width, height, hot_x, hot_y, &rgba).hash(&mut hasher);
    let key = hasher.finish();
    if seen.shape.is_some() && key == seen.key {
        return;
    }
    *numbered = match numbered.wrapping_add(1) {
        0 => 1,
        n => n,
    };
    let number = *numbered;
    let shape = Shape {
        width: width as u16,
        height: height as u16,
        hot_x: hot_x as u16,
        hot_y: hot_y as u16,
        scale: 1,
        rgba,
    };
    seen.shape = Some((number, Arc::new(shape.fitted())));
    seen.key = key;
}

/// A `T` at `offset` in `bytes`, if it fits.
fn read_at<T: Copy>(bytes: &[u8], offset: usize) -> Option<T> {
    let end = offset.checked_add(size_of::<T>())?;
    let bytes = bytes.get(offset..end)?;
    // SAFETY: there are enough bytes, and these C structs are plain integers.
    Some(unsafe { bytes.as_ptr().cast::<T>().read_unaligned() })
}

/// A premultiplied bitmap in `format`, as straight RGBA, row after row; `None` for formats
/// it doesn't know.
#[allow(non_upper_case_globals)] // SPA's names
fn straight_rgba(
    format: u32,
    bytes: &[u8],
    width: usize,
    height: usize,
    stride: usize,
) -> Option<Vec<u8>> {
    // Where red, green, blue and alpha are in a pixel (alpha: none, for 4).
    let order: [usize; 4] = match format {
        SPA_VIDEO_FORMAT_RGBA => [0, 1, 2, 3],
        SPA_VIDEO_FORMAT_BGRA => [2, 1, 0, 3],
        SPA_VIDEO_FORMAT_ARGB => [1, 2, 3, 0],
        SPA_VIDEO_FORMAT_ABGR => [3, 2, 1, 0],
        SPA_VIDEO_FORMAT_RGBx => [0, 1, 2, 4],
        SPA_VIDEO_FORMAT_BGRx => [2, 1, 0, 4],
        _ => return None,
    };
    let mut rgba = Vec::with_capacity(width * height * 4);
    for row in 0..height {
        for pixel in bytes[row * stride..][..width * 4].as_chunks::<4>().0 {
            let alpha = pixel.get(order[3]).copied().unwrap_or(255);
            for &at in &order[..3] {
                let premultiplied = u32::from(pixel[at]);
                let straight = match alpha {
                    0 => 0,
                    255 => premultiplied,
                    a => ((premultiplied * 255 + u32::from(a) / 2) / u32::from(a)).min(255),
                };
                rgba.push(straight as u8);
            }
            rgba.push(alpha);
        }
    }
    Some(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pipewire::spa::sys::{spa_point, spa_rectangle};

    /// Cursor metadata as a producer writes it: with a `width` x `height` RGBA bitmap of
    /// `pixel` if given.
    fn meta(id: u32, at: (i32, i32), bitmap: Option<(u32, u32, [u8; 4])>) -> Vec<u8> {
        let size = meta_size(8) as usize;
        let mut bytes = vec![0; size];
        let cursor = spa_meta_cursor {
            id,
            flags: 0,
            position: spa_point { x: at.0, y: at.1 },
            hotspot: spa_point { x: 1, y: 2 },
            bitmap_offset: if bitmap.is_some() {
                size_of::<spa_meta_cursor>() as u32
            } else {
                0
            },
        };
        let put = |bytes: &mut Vec<u8>, offset: usize, raw: &[u8]| {
            bytes[offset..offset + raw.len()].copy_from_slice(raw);
        };
        // SAFETY: plain C structs, read as their bytes.
        let raw = |p: *const u8, n| unsafe { slice::from_raw_parts(p, n) }.to_vec();
        put(
            &mut bytes,
            0,
            &raw((&raw const cursor).cast(), size_of::<spa_meta_cursor>()),
        );
        if let Some((width, height, pixel)) = bitmap {
            let header = spa_meta_bitmap {
                format: SPA_VIDEO_FORMAT_RGBA,
                size: spa_rectangle { width, height },
                stride: width as i32 * 4,
                offset: size_of::<spa_meta_bitmap>() as u32,
            };
            let at = size_of::<spa_meta_cursor>();
            put(
                &mut bytes,
                at,
                &raw((&raw const header).cast(), size_of::<spa_meta_bitmap>()),
            );
            let pixels = pixel.repeat((width * height) as usize);
            put(&mut bytes, at + size_of::<spa_meta_bitmap>(), &pixels);
        }
        bytes
    }

    #[test]
    fn shapes_are_numbered_once_each() {
        let (mut seen, mut numbered) = (Seen::default(), 0);
        read_meta(
            &mut seen,
            &mut numbered,
            &meta(1, (10, 20), Some((4, 4, [100, 50, 0, 200]))),
        );
        assert_eq!(seen.at, Some((10, 20)));
        let (number, shape) = seen.shape.clone().unwrap();
        assert_eq!(
            (number, shape.width, shape.hot_x, shape.hot_y),
            (1, 4, 1, 2)
        );
        // Premultiplied colors come out straight.
        assert_eq!(shape.rgba[..4], [128, 64, 0, 200]);
        // Moving, with no bitmap or the same one again, keeps the number.
        read_meta(&mut seen, &mut numbered, &meta(1, (11, 20), None));
        read_meta(
            &mut seen,
            &mut numbered,
            &meta(1, (12, 20), Some((4, 4, [100, 50, 0, 200]))),
        );
        assert_eq!(
            (seen.at, seen.shape.as_ref().unwrap().0),
            (Some((12, 20)), 1)
        );
        read_meta(
            &mut seen,
            &mut numbered,
            &meta(1, (12, 20), Some((2, 2, [0, 0, 0, 255]))),
        );
        assert_eq!(seen.shape.as_ref().unwrap().0, 2);
        // Id 0: it left the picture, but keeps its shape for when it's back.
        read_meta(&mut seen, &mut numbered, &meta(0, (0, 0), None));
        assert_eq!((seen.at, seen.shape.as_ref().unwrap().0), (None, 2));
    }

    #[test]
    fn nonsense_bitmaps_are_ignored() {
        let (mut seen, mut numbered) = (Seen::default(), 0);
        let mut bytes = meta(1, (5, 5), Some((8, 8, [1, 2, 3, 4])));
        // Larger than the metadata holds.
        let at = size_of::<spa_meta_cursor>() + 4;
        bytes[at..at + 4].copy_from_slice(&100u32.to_ne_bytes());
        read_meta(&mut seen, &mut numbered, &bytes);
        assert_eq!((seen.at, seen.shape.is_none()), (Some((5, 5)), true));
    }

    #[test]
    fn a_hidden_shape_is_one_transparent_pixel() {
        let (mut seen, mut numbered) = (Seen::default(), 0);
        read_meta(
            &mut seen,
            &mut numbered,
            &meta(1, (5, 5), Some((0, 0, [0; 4]))),
        );
        let shape = seen.shape.unwrap().1;
        assert_eq!(
            (shape.width, shape.height, shape.rgba.clone()),
            (1, 1, vec![0; 4])
        );
    }
}
