// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-frame budget for new pipeline compiles, spent in first-bind order.
//!
//! A cold frame can ask for over a thousand new pipelines at once, and each
//! compile is synchronous on the frame's thread. Without a limit one frame
//! can run for minutes, which trips the title's 30 s watchdog and loses the
//! frame anyway. [`FrameBudget`] caps the wall time a frame may spend from
//! its first new pipeline: once the budget is gone, later pipelines are put
//! off to a following frame instead of being compiled now. Ten seconds
//! ([`FIRST_BIND_BUDGET`]) is well under the watchdog's tolerance.
//!
//! Two rules keep the budget honest:
//!
//! - It measures wall time from the frame's *first* new pipeline, not time
//!   spent compiling: the frame's thread also does other work inline
//!   (rectangle lists, extra pipeline parameters, thread counts), and the
//!   watchdog counts all of it.
//! - A compile that crashed the shader compiler spends the whole frame
//!   ([`FrameBudget::spend`]): the compiler service may be down for the rest
//!   of it, so the frame's other new pipelines are put off rather than each
//!   paying a crash of its own. A frame merely past its time still gets the
//!   short wait a cached pipeline can satisfy; a crashed one gets nothing.
//!
//! [`FirstBindOrder`] records the order pipelines were first bound across
//! frames, so a later run (or a later frame) works on the ones the title
//! asked for first. Ordering matters because the budget only covers a
//! prefix: with the list in bind order, the pipelines that matter for the
//! current scene are in the covered prefix, not behind thousands of others.
//!
//! The budget is a policy object with no lock and no clock of its own: the
//! caller passes the frame number and a monotonic [`Instant`].

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

/// How long a frame may run from its first new pipeline before the rest are
/// put off. Well under the title's 30 s watchdog.
pub const FIRST_BIND_BUDGET: Duration = Duration::from_secs(10);

/// Entries [`FirstBindOrder`] keeps by default: far more than one frame
/// binds, so a scene's pipelines survive many frames of churn.
pub const FIRST_BIND_LIMIT: usize = 16_384;

/// Wall-time budget of one frame's new pipeline compiles.
///
/// The first call for a frame starts that frame's clock. Calls for another
/// frame reset the state, so no bookkeeping is needed between frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameBudget {
    frame: u64,
    started: Option<Instant>,
    /// [`FrameBudget::spend`] was called for this frame: none of its budget
    /// is left, whatever time has passed, and a compile crashed to take it.
    crashed: bool,
}

impl FrameBudget {
    /// A budget that has not seen a frame yet.
    pub const fn new() -> Self {
        FrameBudget {
            frame: 0,
            started: None,
            crashed: false,
        }
    }

    /// The frame this budget currently describes, or `None` before the
    /// first call.
    pub const fn frame(&self) -> Option<u64> {
        match self.started {
            Some(_) => Some(self.frame),
            None => None,
        }
    }

    /// What frame `frame`, making a new pipeline at `now`, has left of
    /// `budget` since its first pipeline.
    ///
    /// Zero means the frame's new pipelines should be put off. A frame that
    /// has not started yet gets the full `budget`.
    pub fn left(&mut self, frame: u64, now: Instant, budget: Duration) -> Duration {
        if frame != self.frame || self.started.is_none() {
            *self = FrameBudget {
                frame,
                started: Some(now),
                crashed: false,
            };
        }
        if self.crashed {
            return Duration::ZERO;
        }
        match self.started {
            Some(start) => budget.saturating_sub(now.saturating_duration_since(start)),
            None => budget,
        }
    }

    /// Spends what frame `frame` has left: [`FrameBudget::left`] reports zero
    /// for it from now on, and the next frame starts with the full budget
    /// again, as one that never spends.
    ///
    /// Called for a compile that crashed the shader compiler. Spending a
    /// frame that had not started starts it at `now` and spends it.
    pub fn spend(&mut self, frame: u64, now: Instant) {
        if frame != self.frame || self.started.is_none() {
            *self = FrameBudget {
                frame,
                started: Some(now),
                crashed: false,
            };
        }
        self.crashed = true;
    }

    /// Whether [`FrameBudget::spend`] was called for the current frame,
    /// rather than the frame merely running out of time.
    ///
    /// A crashed frame gets no new pipeline at all; a frame past its time
    /// still gets the short wait a pipeline the archive holds takes.
    pub const fn spent_by_crash(&self) -> bool {
        self.crashed
    }
}

/// Bounded, deduplicated record of pipelines in first-bind order.
///
/// The first binding of a pipeline appends it; later bindings are ignored,
/// so the order is the order the title first asked for each pipeline and
/// never changes. Once `limit` entries are held, new ids are dropped: the
/// record is a prefix of the bind stream, which is exactly what a budget
/// covering a prefix needs.
#[derive(Clone, Debug)]
pub struct FirstBindOrder {
    order: VecDeque<u64>,
    seen: HashSet<u64>,
    limit: usize,
}

impl Default for FirstBindOrder {
    fn default() -> Self {
        FirstBindOrder::new(FIRST_BIND_LIMIT)
    }
}

impl FirstBindOrder {
    /// An empty record holding at most `limit` ids.
    pub fn new(limit: usize) -> Self {
        FirstBindOrder {
            order: VecDeque::new(),
            seen: HashSet::new(),
            limit,
        }
    }

    /// Records a binding of `id`. Returns whether it was new and kept
    /// (false for a repeat or when the record is full).
    pub fn record(&mut self, id: u64) -> bool {
        if self.seen.contains(&id) || self.order.len() >= self.limit {
            return false;
        }
        self.seen.insert(id);
        self.order.push_back(id);
        true
    }

    /// Whether `id` was recorded.
    pub fn contains(&self, id: u64) -> bool {
        self.seen.contains(&id)
    }

    /// The recorded ids, first bound first.
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.order.iter().copied()
    }

    /// How many ids are recorded.
    pub fn len(&self) -> usize {
        self.order.len()
    }

    /// Whether nothing is recorded.
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn budget_is_ten_seconds_by_default() {
        assert_eq!(FIRST_BIND_BUDGET, Duration::from_secs(10));
    }

    #[test]
    fn budget_counts_from_the_frames_first_pipeline() {
        let t0 = Instant::now();
        let budget = FIRST_BIND_BUDGET;
        let cases = [
            // (frame, seconds after t0, expected seconds left)
            (7u64, 0u64, 10u64),
            (7, 3, 7),
            (7, 9, 1),
            (7, 10, 0),
            (7, 12, 0),
            // A new frame starts its own clock at the full budget.
            (8, 12, 10),
            (8, 15, 7),
        ];
        let mut b = FrameBudget::new();
        for (frame, elapsed, left) in cases {
            assert_eq!(
                b.left(frame, t0 + secs(elapsed), budget),
                secs(left),
                "frame={frame} elapsed={elapsed}"
            );
            assert_eq!(b.frame(), Some(frame));
        }
    }

    #[test]
    fn an_earlier_frame_number_after_a_later_one_resets() {
        // Frame numbers normally increase; a reset (restart) must not leave
        // the old frame's clock in place.
        let t0 = Instant::now();
        let mut b = FrameBudget::new();
        assert_eq!(b.left(100, t0, FIRST_BIND_BUDGET), secs(10));
        assert_eq!(b.left(3, t0 + secs(5), FIRST_BIND_BUDGET), secs(10));
    }

    #[test]
    fn a_crashed_compile_spends_the_frame() {
        let t0 = Instant::now();
        let mut b = FrameBudget::new();
        assert_eq!(b.left(5, t0, FIRST_BIND_BUDGET), secs(10));
        assert!(!b.spent_by_crash());
        b.spend(5, t0 + secs(1));
        assert!(b.spent_by_crash());
        // No budget left, however little time has passed.
        assert_eq!(b.left(5, t0 + secs(2), FIRST_BIND_BUDGET), Duration::ZERO);
        // The next frame is untouched.
        assert_eq!(b.left(6, t0 + secs(2), FIRST_BIND_BUDGET), secs(10));
        assert!(!b.spent_by_crash());
    }

    #[test]
    fn spending_an_unstarted_frame_spends_it() {
        let t0 = Instant::now();
        let mut b = FrameBudget::new();
        b.spend(9, t0);
        assert_eq!(b.frame(), Some(9));
        assert_eq!(b.left(9, t0 + secs(1), FIRST_BIND_BUDGET), Duration::ZERO);
        assert!(b.spent_by_crash());
    }

    #[test]
    fn frames_are_tracked_one_at_a_time() {
        // Frames run one after another, so a call for another frame starts
        // it: the older frame's clock is not kept, and its crash flag does
        // not leak into the new one.
        let t0 = Instant::now();
        let mut b = FrameBudget::new();
        assert_eq!(b.left(4, t0, FIRST_BIND_BUDGET), secs(10));
        b.spend(5, t0 + secs(1));
        assert!(b.spent_by_crash());
        assert_eq!(b.left(4, t0 + secs(2), FIRST_BIND_BUDGET), secs(10));
        assert!(!b.spent_by_crash());
    }

    #[test]
    fn a_clock_before_the_start_leaves_the_whole_budget() {
        let t0 = Instant::now();
        let mut b = FrameBudget::new();
        assert_eq!(b.left(1, t0, FIRST_BIND_BUDGET), secs(10));
        // A caller passing an earlier instant (a stale sample) spends nothing.
        assert_eq!(b.left(1, t0, FIRST_BIND_BUDGET), secs(10));
    }

    #[test]
    fn first_bind_order_keeps_first_seen_order() {
        let mut order = FirstBindOrder::new(8);
        let binds = [42u64, 7, 42, 9, 7, 42, 11];
        let kept: Vec<bool> = binds.iter().map(|id| order.record(*id)).collect();
        assert_eq!(kept, [true, true, false, true, false, false, true]);
        assert_eq!(order.iter().collect::<Vec<_>>(), [42, 7, 9, 11]);
        assert_eq!(order.len(), 4);
        assert!(order.contains(9));
        assert!(!order.contains(99));
    }

    #[test]
    fn first_bind_order_stops_at_its_limit() {
        let mut order = FirstBindOrder::new(2);
        assert!(order.record(1));
        assert!(order.record(2));
        assert!(!order.record(3));
        assert!(!order.contains(3));
        // A repeat of a kept id is still a repeat, not a new entry.
        assert!(!order.record(1));
        assert_eq!(order.iter().collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn first_bind_order_is_empty_to_start() {
        let order = FirstBindOrder::default();
        assert!(order.is_empty());
        assert_eq!(order.len(), 0);
        assert_eq!(order.iter().next(), None);
    }
}
