use crate::*;

/// How long a picture must stay the same before it's sent again: longer than the time
/// between two frames of any video, so those aren't repeated in between.
const STILL_AFTER: Duration = Duration::from_millis(50);

/// A still picture is sent this often at least. A viewer notices the loss of one frame by
/// the next one it gets, so the last of a movement needs followers...
const LEAST_REPEATS: u32 = 3;

/// ...and repeats go on until the picture is good: after a big change, one frame's share
/// of the bitrate only buys a rough one. This is the average QP (0 to 51, less is better)
/// from which repeating adds nothing visible.
const GOOD_QP: u32 = 20;

/// Repeats end this long after the last change, good or not: the picture may be too
/// detailed for the bitrate.
const REFINE_LIMIT: Duration = Duration::from_secs(3);

/// How often a still picture is sent after all that, so a viewer that lost the end of it
/// can tell.
const KEEPALIVE: Duration = Duration::from_millis(500);

/// Frames sent only to repair a still picture follow each other at least this far apart.
const REPAIR_SPACING: Duration = Duration::from_millis(16);

/// Decides when frames go out: new pictures as they come, though not faster than
/// `--tps`, and again while they don't change.
pub struct Pace {
    /// Shortest time between two new pictures.
    interval: Duration,
    /// When the next new picture may go out.
    slot: Option<Instant>,
    /// When the picture was last sent anew (or rebuilt from nothing, for a repair).
    changed: Option<Instant>,
    /// When anything was last sent.
    sent: Option<Instant>,
    repeats: u32,
    good: bool,
}

/// What a frame was sent for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The picture changed.
    Changed,
    /// Viewers had lost some of it, or just came.
    Repaired,
    /// It stayed the same.
    Repeated,
}

impl Pace {
    pub const fn new(interval: Duration) -> Self {
        Self {
            interval,
            slot: None,
            changed: None,
            sent: None,
            repeats: 0,
            good: false,
        }
    }

    /// Counts a frame sent at `now`, encoded at `qp`.
    pub fn sent(&mut self, now: Instant, why: Why, qp: u32) {
        match why {
            // Slots follow each other at `interval`, so a frame that comes a little early
            // only shifts that frame; after a pause the schedule restarts.
            Why::Changed => {
                let next = self.slot.unwrap_or(now) + self.interval;
                self.slot = Some(if next < now {
                    now + self.interval
                } else {
                    next
                });
                self.changed = Some(now);
                self.repeats = 0;
            }
            // The picture starts over, and has been still already.
            Why::Repaired => {
                self.changed = Some(now);
                self.repeats = 1;
            }
            Why::Repeated => self.repeats += 1,
        }
        self.sent = Some(now);
        self.good = qp <= GOOD_QP;
    }

    /// When the next frame is due if no new picture comes: `now` at the earliest.
    ///
    /// A new picture may be `waiting` for its slot, and viewers for a `repair` (from the
    /// given time on). `frame` is the time a frame's share of the bitrate is meant for.
    pub fn due(
        &self,
        now: Instant,
        waiting: bool,
        repair: Option<Instant>,
        frame: Duration,
    ) -> Instant {
        let (Some(sent), Some(changed)) = (self.sent, self.changed) else {
            return now;
        };
        let refining = !self.good && sent - changed < REFINE_LIMIT;
        let due = if waiting {
            self.slot.unwrap_or(now)
        } else if self.repeats == 0 {
            changed + STILL_AFTER
        } else if self.repeats < LEAST_REPEATS || refining {
            sent + frame.max(self.interval)
        } else {
            sent + KEEPALIVE
        };
        let due = match repair {
            Some(repair) => due.min(repair.max(sent + REPAIR_SPACING)),
            None => due,
        };
        due.max(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    /// The frame rate is 125 fps, and `--tps` allows as much.
    const FRAME: Duration = Duration::from_millis(8);

    /// Sends what's due until `end`, at `qp(repeat)`; returns when, in ms after `start`.
    fn run(pace: &mut Pace, start: Instant, end: Duration, qp: impl Fn(u32) -> u32) -> Vec<u128> {
        let (mut times, mut now) = (Vec::new(), start);
        loop {
            now = pace.due(now, false, None, FRAME);
            if now >= start + end {
                return times;
            }
            times.push((now - start).as_millis());
            pace.sent(now, Why::Repeated, qp(times.len() as u32));
        }
    }

    #[test]
    fn the_first_frame_is_due_at_once() {
        let (pace, now) = (Pace::new(FRAME), Instant::now());
        assert_eq!(pace.due(now, true, Some(now + SECOND), FRAME), now);
        assert_eq!(pace.due(now, false, None, FRAME), now);
    }

    #[test]
    fn a_still_picture_is_repeated_until_good() {
        let (mut pace, start) = (Pace::new(FRAME), Instant::now());
        pace.sent(start, Why::Changed, 45);
        // Good from the tenth repeat on; then only now and then.
        let times = run(
            &mut pace,
            start,
            1300 * MS,
            |n| if n < 10 { 40 } else { 18 },
        );
        let refined: Vec<u128> = (0..10).map(|i| 50 + 8 * i).collect();
        assert_eq!(times[..10], refined);
        assert_eq!(times[10..], [622, 1122]);
    }

    #[test]
    fn a_good_picture_is_repeated_a_little() {
        let (mut pace, start) = (Pace::new(FRAME), Instant::now());
        pace.sent(start, Why::Changed, 15);
        assert_eq!(run(&mut pace, start, 600 * MS, |_| 12), [50, 58, 66, 566]);
    }

    #[test]
    fn refining_ends_even_if_never_good() {
        let (mut pace, start) = (Pace::new(FRAME), Instant::now());
        pace.sent(start, Why::Changed, 51);
        let times = run(&mut pace, start, 5000 * MS, |_| 51);
        let last = times.windows(2).find(|w| w[1] - w[0] > 8).unwrap()[0];
        assert!((2990..3020).contains(&last), "{last}");
    }

    #[test]
    fn video_is_not_repeated() {
        let (mut pace, start) = (Pace::new(FRAME), Instant::now());
        // 24 fps.
        for i in 0..10 {
            let now = start + i * 1000 * MS / 24;
            assert!(i == 0 || pace.due(now - MS, false, None, FRAME) > now);
            assert!(pace.due(now, true, None, FRAME) <= now);
            pace.sent(now, Why::Changed, 40);
        }
    }

    #[test]
    fn new_pictures_keep_to_the_rate() {
        let (mut pace, start) = (Pace::new(FRAME), Instant::now());
        pace.sent(start, Why::Changed, 20);
        // Waiting for its slot, not for anything longer.
        let slot = start + 8 * MS;
        assert_eq!(pace.due(start + 7 * MS, true, None, FRAME), slot);
        assert_eq!(pace.due(start + 9 * MS, true, None, FRAME), start + 9 * MS);
        // Repeats take no slot: a new picture needn't wait for them.
        pace.sent(start + 50 * MS, Why::Repeated, 20);
        let now = start + 51 * MS;
        assert_eq!(pace.due(now, true, None, FRAME), now);
        // A frame a bit late doesn't shift the schedule; a pause restarts it.
        let mut pace = Pace::new(FRAME);
        pace.sent(start, Why::Changed, 20);
        pace.sent(start + 10 * MS, Why::Changed, 20);
        let due = |pace: &Pace, ms| pace.due(start + ms * MS, true, None, FRAME) - start;
        assert_eq!(due(&pace, 11), 16 * MS);
        pace.sent(start + 1000 * MS, Why::Changed, 20);
        assert_eq!(due(&pace, 1001), 1008 * MS);
    }

    #[test]
    fn repairs_go_out_soon() {
        let (mut pace, start) = (Pace::new(FRAME), Instant::now());
        pace.sent(start, Why::Changed, 15);
        run(&mut pace, start, 3000 * MS, |_| 15);
        let asked = pace.sent.unwrap() + 100 * MS;
        assert_eq!(pace.due(asked, false, Some(asked), FRAME), asked);
        // It starts the picture over: that needs refining again.
        pace.sent(asked, Why::Repaired, 45);
        assert_eq!(pace.due(asked, false, None, FRAME), asked + FRAME);
        pace.sent(asked + FRAME, Why::Repeated, 10);
        pace.sent(asked + 2 * FRAME, Why::Repeated, 10);
        // Asked again right away, it's not sent faster than this.
        let again = asked + 2 * FRAME + MS;
        let due = pace.due(again, false, Some(again), FRAME);
        assert_eq!(due, asked + 2 * FRAME + REPAIR_SPACING);
        // Nor before it may.
        let later = again + 60 * MS;
        assert_eq!(pace.due(again, false, Some(later), FRAME), later);
    }
}
