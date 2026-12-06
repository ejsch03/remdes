//! Keeps track of the frames the encoder may predict from, to tell what a lost frame damages.

use common::proto::is_newer;
use std::collections::VecDeque;

/// Frames remembered. Losses are reported within a round trip or two; one older than
/// this takes a keyframe.
const REMEMBERED: usize = 512;

/// The frames since the last keyframe, and which of them are still predicted from.
pub struct References {
    /// How many frames back the encoder keeps frames to predict from; 0 if it can't be told to
    /// stop predicting from some.
    kept: u32,
    keyframe: Option<u32>,
    /// Ids, oldest first, and whether later frames may be predicted from them.
    frames: VecDeque<(u32, bool)>,
}

impl References {
    pub const fn new(kept: u32) -> Self {
        Self {
            kept,
            keyframe: None,
            frames: VecDeque::new(),
        }
    }

    pub const fn kept(&self) -> u32 {
        self.kept
    }

    /// How many frames before `id` the newest one it's predicted from is; 0 if there's
    /// none.
    pub fn depth(&self, id: u32) -> u8 {
        let newest = self.frames.iter().rev().find(|(_, usable)| *usable);
        newest.map_or(0, |(newest, _)| {
            u8::try_from(id.wrapping_sub(*newest)).unwrap_or(u8::MAX)
        })
    }

    /// Frame `id` was encoded.
    pub fn encoded(&mut self, id: u32, keyframe: bool) {
        if keyframe {
            // Nothing before it is predicted from anymore.
            self.frames.clear();
            self.keyframe = Some(id);
        } else if self.frames.len() == REMEMBERED {
            self.frames.pop_front();
        }
        self.frames.push_back((id, true));
    }

    /// Viewers lost frames `first..=last`. Returns the ids that must not be predicted from
    /// anymore to keep the next frame clear of them, or `None` if it takes a keyframe.
    pub fn lose(&mut self, first: u32, last: u32) -> Option<Vec<u32>> {
        let (Some(keyframe), Some((oldest, _)), Some((newest, _))) =
            (self.keyframe, self.frames.front(), self.frames.back())
        else {
            return None; // nothing was encoded yet, and the first will be one
        };
        let (oldest, newest) = (*oldest, *newest);
        if is_newer(last, newest) || is_newer(first, last) {
            return None; // these were never encoded
        }
        if is_newer(keyframe, last) {
            return Some(Vec::new()); // the last keyframe repaired that
        }
        if is_newer(oldest, first) && oldest != keyframe {
            return None; // too long ago to know
        }
        let lost = |id: u32| !is_newer(first, id) && !is_newer(id, last);
        let Some(start) = self.frames.iter().position(|&(id, ok)| ok && lost(id)) else {
            return Some(Vec::new()); // repaired already
        };
        // What came after the first one lost was predicted from it, or from one that was.
        let base = (self.frames.range(..start).rev()).find(|(_, usable)| *usable)?;
        if newest.wrapping_sub(base.0) >= self.kept {
            return None; // the encoder let go of it
        }
        let damaged = self.frames.iter_mut().skip(start);
        Some(
            damaged
                .filter(|(_, usable)| *usable)
                .map(|(id, usable)| {
                    *usable = false;
                    *id
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// After a keyframe and frames up to `newest`.
    fn references(keyframe: u32, newest: u32) -> References {
        let mut r = References::new(8);
        r.encoded(keyframe, true);
        let mut id = keyframe;
        while id != newest {
            id = id.wrapping_add(1);
            assert_eq!(r.depth(id), 1);
            r.encoded(id, false);
        }
        r
    }

    #[test]
    fn a_loss_takes_what_was_built_on_it() {
        let mut r = references(0, 13);
        assert_eq!(r.lose(10, 11), Some(vec![10, 11, 12, 13]));
        // The next one is predicted from 9, and those after it from it.
        assert_eq!(r.depth(14), 5);
        r.encoded(14, false);
        assert_eq!(r.depth(15), 1);
        r.encoded(15, false);
        // Reported by someone else, it's repaired already...
        assert_eq!(r.lose(11, 12), Some(vec![]));
        assert_eq!(r.depth(16), 1);
        // ...unless they lost the repair too: back to 9.
        assert_eq!(r.lose(12, 14), Some(vec![14, 15]));
        assert_eq!(r.depth(16), 7);
        r.encoded(16, false);
        // That's the last time: soon 9 won't be kept anymore.
        assert_eq!(r.lose(16, 16), Some(vec![16]));
        assert_eq!(r.depth(17), 8);
        r.encoded(17, false);
        assert_eq!(r.lose(17, 17), None);
    }

    #[test]
    fn only_kept_frames_help() {
        let mut r = references(0, 20);
        // 13 to 20 are. One before the first lost must be.
        assert_eq!(r.lose(13, 13), None);
        assert_eq!(r.lose(14, 14).map(|ids| ids.len()), Some(7));
        assert_eq!(references(0, 3).lose(0, 0), None, "the keyframe itself");
        assert_eq!(References::new(8).lose(1, 2), None);
        let mut unsupported = References::new(0);
        unsupported.encoded(0, true);
        unsupported.encoded(1, false);
        assert_eq!(unsupported.depth(2), 1);
        assert_eq!(unsupported.lose(1, 1), None);
    }

    #[test]
    fn a_keyframe_repairs_everything_before_it() {
        let mut r = references(0, 9);
        r.encoded(10, true);
        r.encoded(11, false);
        assert_eq!(r.lose(5, 9), Some(vec![]));
        assert_eq!(r.depth(12), 1);
        assert_eq!(r.lose(9, 10), None, "the keyframe was lost with them");
        assert_eq!(r.lose(9, 12), None, "not encoded yet");
        assert_eq!(r.lose(11, 5), None);
    }

    #[test]
    fn ids_wrap_around() {
        let mut r = references(u32::MAX - 4, 2);
        assert_eq!(r.lose(u32::MAX, 0), Some(vec![u32::MAX, 0, 1, 2]));
        assert_eq!(r.depth(3), 5);
    }

    #[test]
    fn long_ago_takes_a_keyframe() {
        let mut r = references(0, 2000);
        assert_eq!(r.frames.len(), REMEMBERED);
        assert_eq!(r.lose(100, 101), None);
        assert_eq!(r.lose(100, 2000), None);
    }
}
