//! The sharer's cursor, sent apart from the picture: where it is, and what it looks like.
//! The viewer draws it over the picture, or, while it controls the sharer, gives its own
//! pointer that shape: then the pointer moves without waiting for the network.
//!
//! Each packet says where the cursor is and which shape it has (a number), and may carry a
//! piece of the shape. The sharer sends the pieces when the shape changes, and again while
//! the viewer's reports say it hasn't got them all ([`crate::proto::Report::cursor`]).

use crate::proto::{HEADER_LEN, KIND_CURSOR, MAX_PACKET, MAX_PAYLOAD, PacketHeader, is_newer};
use bytemuck::{Pod, Zeroable};

/// Shapes are this many pixels wide and high at most; the sharer shrinks larger ones.
pub const MAX_SIDE: u16 = 128;

/// What the cursor looks like.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shape {
    /// Its size in pixels.
    pub width: u16,
    pub height: u16,
    /// Its hot spot (where it points), in its pixels.
    pub hot_x: u16,
    pub hot_y: u16,
    /// How many of the picture's pixels each of its pixels covers, across and down.
    pub scale: u16,
    /// RGBA, not premultiplied, row after row.
    pub rgba: Vec<u8>,
}

impl Shape {
    /// Shrinks it by halves until it fits [`MAX_SIDE`], averaging what it shrinks.
    pub fn fitted(mut self) -> Self {
        while self.width > MAX_SIDE || self.height > MAX_SIDE {
            let (width, height) = (self.width.div_ceil(2), self.height.div_ceil(2));
            let mut rgba = vec![0; usize::from(width) * usize::from(height) * 4];
            for y in 0..usize::from(height) {
                for x in 0..usize::from(width) {
                    let mut sum = [0u32; 4];
                    let mut weight = 0;
                    for (sx, sy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                        let (sx, sy) = (2 * x + sx, 2 * y + sy);
                        if sx < usize::from(self.width) && sy < usize::from(self.height) {
                            let at = (sy * usize::from(self.width) + sx) * 4;
                            let alpha = u32::from(self.rgba[at + 3]);
                            for c in 0..3 {
                                sum[c] += u32::from(self.rgba[at + c]) * alpha;
                            }
                            sum[3] += alpha;
                            weight += 1;
                        }
                    }
                    let at = (y * usize::from(width) + x) * 4;
                    for c in 0..3 {
                        rgba[at + c] = sum[c].checked_div(sum[3]).unwrap_or(0) as u8;
                    }
                    rgba[at + 3] = (sum[3] / weight) as u8;
                }
            }
            self = Self {
                width,
                height,
                hot_x: self.hot_x / 2,
                hot_y: self.hot_y / 2,
                scale: self.scale.saturating_mul(2),
                rgba,
            };
        }
        self
    }

    /// How many pieces it takes.
    pub fn pieces(&self) -> usize {
        self.rgba.len().div_ceil(PIECE).max(1)
    }
}

/// Where the cursor is, on a picture of this size, and which shape it has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Place {
    /// Its hot spot, in the picture's pixels.
    pub x: u16,
    pub y: u16,
    /// The picture's size.
    pub width: u16,
    pub height: u16,
    /// Its number; 0 if there's no cursor on the picture.
    pub shape: u32,
}

impl Place {
    /// Where it is on the picture, from 0 to 1 across and down; `None` if it isn't there.
    pub fn fraction(&self) -> Option<(f32, f32)> {
        let shown = self.shape != 0 && self.width > 0 && self.height > 0;
        shown.then(|| {
            (
                f32::from(self.x) / f32::from(self.width),
                f32::from(self.y) / f32::from(self.height),
            )
        })
    }
}

/// A cursor packet's payload, after the header (whose `frame_id` is the shape's number).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
struct Wire {
    x: u16,
    y: u16,
    picture_width: u16,
    picture_height: u16,
    width: u16,
    height: u16,
    hot_x: u16,
    hot_y: u16,
    scale: u16,
    /// This packet's piece of the shape, counting from 1 (0: none), and how many there are.
    piece: u16,
    pieces: u16,
    unused: u16,
}

/// Bytes of a shape a packet carries, at most.
const PIECE: usize = MAX_PAYLOAD - size_of::<Wire>();

/// A packet that says where the cursor is, sent at `sent_us`; with `piece` (from 0) of its
/// `shape`, if given.
pub fn cursor_packet<'a>(
    buf: &'a mut [u8; MAX_PACKET],
    sent_us: u32,
    place: Place,
    piece: Option<(&Shape, usize)>,
) -> &'a [u8] {
    let header = PacketHeader {
        sent_us,
        frame_id: place.shape,
        kind: KIND_CURSOR,
        ..Default::default()
    };
    let mut wire = Wire {
        x: place.x,
        y: place.y,
        picture_width: place.width,
        picture_height: place.height,
        ..Default::default()
    };
    let mut bytes: &[u8] = &[];
    if let Some((shape, i)) = piece.filter(|(shape, i)| *i < shape.pieces()) {
        (wire.width, wire.height) = (shape.width, shape.height);
        (wire.hot_x, wire.hot_y, wire.scale) = (shape.hot_x, shape.hot_y, shape.scale);
        wire.piece = i as u16 + 1;
        wire.pieces = shape.pieces() as u16;
        let start = (i * PIECE).min(shape.rgba.len());
        bytes = &shape.rgba[start..(start + PIECE).min(shape.rgba.len())];
    }
    let wire_end = HEADER_LEN + size_of::<Wire>();
    buf[..HEADER_LEN].copy_from_slice(bytemuck::bytes_of(&header));
    buf[HEADER_LEN..wire_end].copy_from_slice(bytemuck::bytes_of(&wire));
    buf[wire_end..wire_end + bytes.len()].copy_from_slice(bytes);
    &buf[..wire_end + bytes.len()]
}

/// The viewer's side: where the cursor is, and its shape once all of it came.
#[derive(Debug, Default)]
pub struct CursorReceiver {
    place: Option<Place>,
    /// When the sharer sent what `place` says.
    sent_us: u32,
    /// The newest shape that's complete, and its number.
    shape: Option<(u32, Shape)>,
    /// The one coming in.
    partial: Option<Partial>,
}

#[derive(Debug)]
struct Partial {
    number: u32,
    shape: Shape,
    have: Vec<bool>,
    left: usize,
}

/// What a cursor packet changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changed {
    pub place: bool,
    pub shape: bool,
}

impl CursorReceiver {
    /// Takes a cursor packet; says what it changed.
    pub fn receive(&mut self, packet: &[u8]) -> Changed {
        let mut changed = Changed::default();
        let Some(header) = PacketHeader::read(packet) else {
            return changed;
        };
        let rest = &packet[HEADER_LEN.min(packet.len())..];
        let Some((wire, bytes)) = rest.split_at_checked(size_of::<Wire>()) else {
            return changed;
        };
        let Ok(wire) = bytemuck::try_pod_read_unaligned::<Wire>(wire) else {
            return changed;
        };
        let place = Place {
            x: wire.x,
            y: wire.y,
            width: wire.picture_width,
            height: wire.picture_height,
            shape: header.frame_id,
        };
        // Packets may come out of order: the newest place counts.
        if self.place.is_none() || !is_newer(self.sent_us, header.sent_us) {
            changed.place = self.place != Some(place);
            (self.place, self.sent_us) = (Some(place), header.sent_us);
        }
        if wire.piece > 0 && header.frame_id != 0 {
            changed.shape = self.piece(header.frame_id, &wire, bytes);
        }
        changed
    }

    /// Takes a piece of shape `number`; whether that completed it.
    fn piece(&mut self, number: u32, wire: &Wire, bytes: &[u8]) -> bool {
        if self.shape.as_ref().is_some_and(|(n, _)| *n == number) {
            return false;
        }
        let len = usize::from(wire.width) * usize::from(wire.height) * 4;
        let pieces = len.div_ceil(PIECE).max(1);
        let sane = wire.width > 0
            && wire.height > 0
            && wire.width <= MAX_SIDE
            && wire.height <= MAX_SIDE
            && usize::from(wire.pieces) == pieces
            && wire.piece as usize <= pieces;
        if !sane {
            return false;
        }
        let i = usize::from(wire.piece) - 1;
        let start = i * PIECE;
        let expected = PIECE.min(len - start);
        if bytes.len() != expected {
            return false;
        }
        let fresh = |partial: &Partial| {
            partial.number == number
                && (partial.shape.width, partial.shape.height) == (wire.width, wire.height)
        };
        if !self.partial.as_ref().is_some_and(fresh) {
            self.partial = Some(Partial {
                number,
                shape: Shape {
                    width: wire.width,
                    height: wire.height,
                    hot_x: wire.hot_x,
                    hot_y: wire.hot_y,
                    scale: wire.scale.max(1),
                    rgba: vec![0; len],
                },
                have: vec![false; pieces],
                left: pieces,
            });
        }
        let Some(partial) = &mut self.partial else {
            return false;
        };
        if !std::mem::replace(&mut partial.have[i], true) {
            partial.shape.rgba[start..start + expected].copy_from_slice(bytes);
            partial.left -= 1;
        }
        if partial.left > 0 {
            return false;
        }
        let done = self
            .partial
            .take()
            .map(|partial| (partial.number, partial.shape));
        self.shape = done;
        true
    }

    /// Where the cursor is, once the sharer said.
    pub fn place(&self) -> Option<Place> {
        self.place
    }

    /// The shape the cursor has now, if all of it came.
    pub fn shape(&self) -> Option<&Shape> {
        let place = self.place?;
        let (number, shape) = self.shape.as_ref()?;
        (*number == place.shape).then_some(shape)
    }

    /// The number of the newest shape that's complete (0 if none), for reports.
    pub fn complete(&self) -> u32 {
        self.shape.as_ref().map_or(0, |(number, _)| *number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrow(side: u16) -> Shape {
        let mut rgba = Vec::new();
        for y in 0..side {
            for x in 0..side {
                let alpha = if x <= y { 255 } else { 0 };
                rgba.extend_from_slice(&[(x * 2) as u8, (y * 2) as u8, 7, alpha]);
            }
        }
        Shape {
            width: side,
            height: side,
            hot_x: 1,
            hot_y: 2,
            scale: 1,
            rgba,
        }
    }

    fn place(shape: u32) -> Place {
        Place {
            x: 640,
            y: 360,
            width: 2560,
            height: 1440,
            shape,
        }
    }

    #[test]
    fn shapes_arrive_in_pieces_in_any_order() {
        let shape = arrow(64);
        assert_eq!(shape.pieces(), 15);
        let mut receiver = CursorReceiver::default();
        let mut buf = [0; MAX_PACKET];
        let order: Vec<usize> = (0..shape.pieces()).rev().collect();
        for (n, &i) in order.iter().enumerate() {
            let packet = cursor_packet(&mut buf, 10 + n as u32, place(3), Some((&shape, i)));
            assert!(packet.len() <= MAX_PACKET);
            let changed = receiver.receive(packet);
            assert_eq!(changed.place, n == 0);
            assert_eq!(changed.shape, n == order.len() - 1, "{n}");
            assert_eq!(receiver.complete(), if changed.shape { 3 } else { 0 });
        }
        assert_eq!(receiver.shape(), Some(&shape));
        assert_eq!(receiver.place(), Some(place(3)));
        assert_eq!(receiver.place().unwrap().fraction(), Some((0.25, 0.25)));
        // Pieces of it again change nothing.
        let packet = cursor_packet(&mut buf, 99, place(3), Some((&shape, 0)));
        assert_eq!(receiver.receive(packet), Changed::default());
    }

    #[test]
    fn the_newest_place_counts() {
        let mut receiver = CursorReceiver::default();
        let mut buf = [0; MAX_PACKET];
        let moved = Place { x: 10, ..place(1) };
        assert!(
            receiver
                .receive(cursor_packet(&mut buf, 20, moved, None))
                .place
        );
        assert!(
            !receiver
                .receive(cursor_packet(&mut buf, 19, place(1), None))
                .place
        );
        assert_eq!(receiver.place(), Some(moved));
        // Its shape isn't known yet; nor is there one when it leaves the picture.
        assert_eq!(receiver.shape(), None);
        assert!(
            receiver
                .receive(cursor_packet(&mut buf, 21, place(0), None))
                .place
        );
        assert_eq!(receiver.place().unwrap().fraction(), None);
    }

    #[test]
    fn a_new_shape_replaces_the_old_once_complete() {
        let (first, second) = (arrow(8), arrow(100));
        let mut receiver = CursorReceiver::default();
        let mut buf = [0; MAX_PACKET];
        receiver.receive(cursor_packet(&mut buf, 1, place(1), Some((&first, 0))));
        assert_eq!(receiver.shape(), Some(&first));
        // The cursor has the new shape before all of it came.
        receiver.receive(cursor_packet(&mut buf, 2, place(2), Some((&second, 0))));
        assert_eq!((receiver.shape(), receiver.complete()), (None, 1));
        for i in 1..second.pieces() {
            receiver.receive(cursor_packet(&mut buf, 2, place(2), Some((&second, i))));
        }
        assert_eq!((receiver.shape(), receiver.complete()), (Some(&second), 2));
    }

    #[test]
    fn nonsense_is_ignored() {
        let shape = arrow(16);
        let mut receiver = CursorReceiver::default();
        let mut buf = [0; MAX_PACKET];
        let packet = cursor_packet(&mut buf, 1, place(1), Some((&shape, 0))).to_vec();
        for len in 0..packet.len() - 1 {
            receiver.receive(&packet[..len]);
        }
        assert_eq!(receiver.shape(), None);
        let mut huge = packet.clone();
        huge[HEADER_LEN + 8..HEADER_LEN + 10].copy_from_slice(&1000u16.to_le_bytes());
        receiver.receive(&huge);
        assert_eq!(receiver.complete(), 0);
        receiver.receive(&packet);
        assert_eq!(receiver.shape(), Some(&shape));
    }

    #[test]
    fn large_shapes_are_shrunk() {
        let shape = arrow(300).fitted();
        assert_eq!((shape.width, shape.height, shape.scale), (75, 75, 4));
        assert_eq!((shape.hot_x, shape.hot_y), (0, 0));
        assert_eq!(shape.rgba.len(), 75 * 75 * 4);
        let small = arrow(32);
        assert_eq!(small.clone().fitted(), small);
    }
}
