// SPDX-License-Identifier: GPL-3.0-or-later
//! Timing for completed pictures. All timestamps use one monotonic epoch.
//! The native interpolator supplies one midpoint. Triple cadence requires
//! a producer that actually supplies both one-third and two-thirds pictures.

use std::collections::VecDeque;
use std::time::Duration;

pub(crate) fn compatible_planes((w, h): (usize, usize), (ow, oh): (usize, usize)) -> bool {
    if w == 0 || h == 0 || w > ow || h > oh {
        return false;
    }
    let expected = w as f64 * oh as f64 / ow as f64;
    let ratio = expected / h as f64;
    (ratio > 0.97 && ratio < 1.03) || (expected - h as f64).abs() <= 16.
}

pub(crate) fn supported_scale(
    input: (usize, usize),
    output: (usize, usize),
    low: f32,
    high: f32,
) -> bool {
    low > 0.
        && high.is_finite()
        && [(input.0, output.0), (input.1, output.1)]
            .into_iter()
            .all(|(i, o)| i > 0 && o >= i && (low..=high).contains(&(o as f32 / i as f32)))
}

pub(crate) fn valid_motion(jitter: [f32; 2], scale: [f32; 2]) -> bool {
    jitter.into_iter().all(|j| j.abs() <= 0.5)
        && scale.into_iter().all(|s| s.is_finite() && s != 0.)
}

/// Eligibility for stationary shadow locking in a custom reconstruction pass.
/// Supply normalized depths increasing with distance, in left/right/up/down order.
/// MetalFX does not expose its internal reconstruction samples.
#[must_use]
pub fn ground_shadow_candidate(surface: f32, projected: f32, neighbors: [f32; 4]) -> bool {
    let [left, right, up, down] = neighbors;
    [surface, projected, left, right, up, down]
        .into_iter()
        .all(|z| (0.0..=1.0).contains(&z))
        && projected <= 1.3 * surface + 0.0004
        && (up - down).abs() >= (left - right).abs()
}

/// Pictures in display order. For warm-up and history resets use `Real`.
#[derive(Debug)]
pub enum Pictures<T> {
    Real(T),
    Double([T; 2]),
    Triple([T; 3]),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Next<T> {
    Empty,
    WaitUntil(Duration),
    Present(T),
    Stale(T),
}

struct Batch<T> {
    due: Duration,
    step: Duration,
    frames: std::array::IntoIter<Option<T>, 3>,
}

/// Two pending sets maximum. The consumer owns each returned picture and
/// remains responsible for retaining resources through GPU completion.
pub struct PresentQueue<T> {
    batches: VecDeque<Batch<T>>,
    next_due: Option<Duration>,
}

impl<T> Default for PresentQueue<T> {
    fn default() -> Self {
        Self {
            batches: VecDeque::with_capacity(2),
            next_due: None,
        }
    }
}

impl<T> PresentQueue<T> {
    /// Check before allocating or encoding another pair of generated frames.
    pub fn is_full(&self) -> bool {
        self.batches.len() == 2
    }

    /// Flush pending pictures on discontinuities, resize or mode changes.
    pub fn reset(&mut self) {
        self.batches.clear();
        self.next_due = None;
    }

    /// Returns the original pictures on backpressure. Anchor the first slot
    /// six milliseconds ahead; preserve phase within three milliseconds.
    pub fn enqueue(
        &mut self,
        now: Duration,
        interval: Duration,
        pictures: Pictures<T>,
    ) -> Result<(), Pictures<T>> {
        if self.is_full() {
            return Err(pictures);
        }
        let interval = interval.clamp(Duration::from_millis(4), Duration::from_millis(125));
        let target = now.saturating_add(Duration::from_millis(6));
        let due = match self.next_due {
            Some(next) if next.saturating_add(Duration::from_millis(3)) >= target => next,
            _ => target,
        };
        let (count, frames) = match pictures {
            Pictures::Real(real) => (1, [Some(real), None, None]),
            Pictures::Double([mid, real]) => (2, [Some(mid), Some(real), None]),
            Pictures::Triple(triple) => (3, triple.map(Some)),
        };
        self.next_due = Some(due.saturating_add(interval));
        self.batches.push_back(Batch {
            due,
            step: interval / count,
            frames: frames.into_iter(),
        });
        Ok(())
    }

    pub fn poll(&mut self, now: Duration) -> Next<T> {
        let Some(batch) = self.batches.front_mut() else {
            return Next::Empty;
        };
        if now < batch.due {
            return Next::WaitUntil(batch.due);
        }
        let frame = batch
            .frames
            .next()
            .flatten()
            .expect("empty batches are removed");
        batch.due = batch.due.saturating_add(batch.step);
        let stale = now > batch.due;
        if !matches!(batch.frames.as_slice().first(), Some(Some(_))) {
            self.batches.pop_front();
        }
        if stale {
            Next::Stale(frame)
        } else {
            Next::Present(frame)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Duration as D;
    const MS: fn(u64) -> D = D::from_millis;

    #[test]
    fn rounded_render_height_and_device_limits() {
        assert!(compatible_planes((720, 464), (1280, 800)));
        assert!(compatible_planes((720, 466), (1440, 900)));
        assert!(!compatible_planes((720, 467), (1440, 900)));
        assert!(compatible_planes((1600, 1020), (1920, 1200)));
        assert!(!compatible_planes((0, 0), (0, 0)));
        assert!(supported_scale((720, 464), (1280, 800), 1., 2.));
        assert!(!supported_scale((720, 464), (1280, 960), 1., 2.));
        assert!(!supported_scale((720, 464), (1280, 800), 1., f32::INFINITY));
    }

    #[test]
    fn reject_bad_motion_and_side_walls() {
        assert!(valid_motion([0.5, -0.5], [1., -1.]));
        for v in [f32::NAN, f32::INFINITY, 0.] {
            assert!(!valid_motion([0.; 2], [1., v]));
        }
        assert!(!valid_motion([0., 0.51], [1.; 2]));
        let ground = [0.1, 0.1, 0.2, 0.3];
        assert!(ground_shadow_candidate(0.1, 0.13, ground));
        assert!(!ground_shadow_candidate(0.1, 0.131, ground));
        assert!(!ground_shadow_candidate(0.1, 0.13, [0.2, 0.3, 0.1, 0.1]));
        assert!(!ground_shadow_candidate(0.1, 0.13, [f32::NAN; 4]));
    }

    #[test]
    fn triple_slots_stale_boundary_and_backpressure() {
        let mut q = PresentQueue::default();
        q.enqueue(MS(0), MS(30), Pictures::Triple([1, 2, 3]))
            .unwrap();
        q.enqueue(MS(33), MS(30), Pictures::Double([4, 5])).unwrap();
        assert!(q.enqueue(MS(34), MS(30), Pictures::Real(6)).is_err());
        assert_eq!(q.poll(MS(5)), Next::WaitUntil(MS(6)));
        assert_eq!(q.poll(MS(16)), Next::Present(1));
        assert_eq!(q.poll(MS(27)), Next::Stale(2));
        assert_eq!(q.poll(MS(27)), Next::Present(3));
        assert_eq!(q.poll(MS(35)), Next::WaitUntil(MS(36)));
        assert_eq!(q.poll(MS(36)), Next::Present(4));
        q.reset();
        assert_eq!(q.poll(MS(51)), Next::Empty);
    }

    #[test]
    fn clamp_intervals_and_reanchor_after_stall() {
        let mut q = PresentQueue::default();
        q.enqueue(MS(0), MS(0), Pictures::Real(1)).unwrap();
        assert_eq!(q.poll(MS(10)), Next::Present(1));
        q.enqueue(MS(100), MS(500), Pictures::Real(2)).unwrap();
        assert_eq!(q.poll(MS(101)), Next::WaitUntil(MS(106)));
        assert_eq!(q.poll(MS(232)), Next::Stale(2));
    }
}
