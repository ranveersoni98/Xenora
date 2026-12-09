// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic host audio/video timestamp synchronization.
//!
//! This original middleware core uses an audio sample clock as the master
//! clock and makes bounded hold/present/drop decisions for timestamped video
//! frames. It is not a Media Foundation ABI, decoder or renderer integration.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// 100-nanosecond units in one second, the time unit used by this host model.
pub const MEDIA_UNITS_PER_SECOND: u64 = 10_000_000;
/// Maximum frames waiting for a synchronization decision.
pub const MAX_QUEUE_DEPTH: usize = 32;
/// Minimum accepted audio sample rate.
pub const MIN_SAMPLE_RATE: u32 = 8_000;
/// Maximum accepted audio sample rate.
pub const MAX_SAMPLE_RATE: u32 = 384_000;
/// Maximum media duration accepted by this host model: 24 hours.
pub const MAX_MEDIA_DURATION_UNITS: u64 = 24 * 60 * 60 * MEDIA_UNITS_PER_SECOND;
/// Maximum duration of one video frame: sixty seconds.
pub const MAX_FRAME_DURATION_UNITS: u64 = 60 * MEDIA_UNITS_PER_SECOND;
/// Maximum lateness tolerance: ten seconds.
pub const MAX_LATE_TOLERANCE_UNITS: u64 = 10 * MEDIA_UNITS_PER_SECOND;
/// Maximum samples accepted in one clock-advance call: ten minutes at the stream rate.
pub const MAX_ADVANCE_SECONDS: u64 = 600;

/// Errors reported by the synchronization core.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaError {
    /// Stream or synchronizer configuration is invalid.
    InvalidConfig(&'static str),
    /// A timestamped frame violates ordering, duration or stream bounds.
    InvalidFrame(&'static str),
    /// The bounded frame queue is full.
    QueueFull,
    /// A seek is outside the bounded stream duration.
    SeekOutOfRange,
    /// Looping a zero-duration stream would never make progress.
    ZeroDurationLoop,
    /// The synchronizer has been closed.
    Closed,
    /// A lock was poisoned by a panicking caller.
    PoisonedLock,
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(reason) => {
                write!(f, "invalid media synchronizer configuration: {reason}")
            }
            Self::InvalidFrame(reason) => write!(f, "invalid timestamped media frame: {reason}"),
            Self::QueueFull => f.write_str("timestamped video queue is full"),
            Self::SeekOutOfRange => f.write_str("media seek is outside the stream duration"),
            Self::ZeroDurationLoop => f.write_str("a zero-duration stream cannot loop"),
            Self::Closed => f.write_str("media synchronizer is closed"),
            Self::PoisonedLock => f.write_str("media synchronizer lock is poisoned"),
        }
    }
}
impl std::error::Error for MediaError {}

/// Result type used by this crate.
pub type Result<T> = std::result::Result<T, MediaError>;

/// Looping policy after the first playback pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopMode {
    /// Play once and then report end of stream.
    Once,
    /// Restart this many additional times after the first pass.
    Count(u32),
    /// Restart indefinitely.
    Forever,
}

/// Bounded synchronization configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncConfig {
    /// Maximum queued frames, at most [`MAX_QUEUE_DEPTH`].
    pub queue_capacity: usize,
    /// How long after a frame's nominal end it may still be presented instead of dropped.
    pub late_tolerance_units: u64,
    /// Looping policy.
    pub loop_mode: LoopMode,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            queue_capacity: MAX_QUEUE_DEPTH,
            late_tolerance_units: MEDIA_UNITS_PER_SECOND / 50, // 20 ms
            loop_mode: LoopMode::Once,
        }
    }
}

impl SyncConfig {
    fn validate(&self) -> Result<()> {
        if self.queue_capacity == 0 || self.queue_capacity > MAX_QUEUE_DEPTH {
            return Err(MediaError::InvalidConfig("queue capacity must be 1..=32"));
        }
        if self.late_tolerance_units > MAX_LATE_TOLERANCE_UNITS {
            return Err(MediaError::InvalidConfig(
                "late tolerance exceeds ten seconds",
            ));
        }
        if matches!(self.loop_mode, LoopMode::Count(0)) {
            return Err(MediaError::InvalidConfig(
                "a finite loop count must be nonzero",
            ));
        }
        Ok(())
    }
}

/// One decoded video frame in presentation order. `id` is opaque caller data
/// used to correlate the decision with decoder-owned storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimestampedFrame {
    /// Caller-owned frame identifier.
    pub id: u64,
    /// Presentation timestamp in 100-nanosecond units.
    pub pts_units: u64,
    /// Positive frame duration in 100-nanosecond units.
    pub duration_units: u64,
}

/// Decision for the oldest queued frame or for stream state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncAction {
    /// No frame is queued and input has not finished.
    WaitingForFrame,
    /// The synchronizer is paused; the master clock does not advance.
    Paused,
    /// Keep the current presentation because the next frame is in the future.
    Hold {
        /// Frame that will become presentable.
        frame_id: u64,
        /// Media units until its presentation timestamp.
        wait_units: u64,
    },
    /// Present this frame now.
    Present {
        /// Frame to present.
        frame_id: u64,
        /// Media units by which the clock is after the frame timestamp.
        late_by_units: u64,
    },
    /// Drop this frame because it exceeds the configured lateness tolerance.
    Drop {
        /// Frame to drop.
        frame_id: u64,
        /// Media units by which the clock is after the frame timestamp.
        late_by_units: u64,
    },
    /// A loop restarted and the master clock returned to zero.
    LoopRestarted {
        /// Number of completed loop restarts.
        completed_loops: u32,
    },
    /// Input finished, the queue is empty and no loop remains.
    EndOfStream,
}

struct Clock {
    base_units: u64,
    samples_since_base: u64,
    sample_rate: u32,
}

impl Clock {
    fn media_time(&self) -> u64 {
        let elapsed = (u128::from(self.samples_since_base) * u128::from(MEDIA_UNITS_PER_SECOND)
            / u128::from(self.sample_rate)) as u64;
        self.base_units.saturating_add(elapsed)
    }

    fn reset(&mut self, units: u64) {
        self.base_units = units;
        self.samples_since_base = 0;
    }

    fn sample_cap_for(&self, end_units: u64) -> u64 {
        if self.base_units >= end_units {
            return 0;
        }
        // Find the greatest n satisfying
        // base + floor(n * UNITS / rate) <= end. Because the left side is
        // integral truncation, n must be strictly below
        // (end - base + 1) * rate / UNITS.
        let remaining_plus_one = u128::from(end_units - self.base_units) + 1;
        let numerator = remaining_plus_one * u128::from(self.sample_rate);
        let divisor = u128::from(MEDIA_UNITS_PER_SECOND);
        let ceiling = numerator.div_ceil(divisor);
        ceiling.saturating_sub(1).min(u128::from(u64::MAX)) as u64
    }
}

struct State {
    clock: Clock,
    duration_units: u64,
    config: SyncConfig,
    queue: VecDeque<TimestampedFrame>,
    last_frame_end: Option<u64>,
    input_finished: bool,
    paused: bool,
    completed_loops: u32,
    last_presented: Option<(u64, u64)>,
}

struct Inner {
    state: Mutex<State>,
    closed: AtomicBool,
}

impl Inner {
    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(MediaError::Closed);
        }
        self.state.lock().map_err(|_| MediaError::PoisonedLock)
    }
}

/// Thread-safe deterministic media synchronizer. Clones share the same clock,
/// queue and lifecycle.
#[derive(Clone)]
pub struct AvSynchronizer {
    inner: Arc<Inner>,
}

impl AvSynchronizer {
    /// Creates a synchronizer for one bounded stream. `duration_units` is in
    /// 100-nanosecond units and may be zero to model a zero-duration stream.
    pub fn new(sample_rate: u32, duration_units: u64, config: SyncConfig) -> Result<Self> {
        if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
            return Err(MediaError::InvalidConfig(
                "sample rate must be 8,000..=384,000 Hz",
            ));
        }
        if duration_units > MAX_MEDIA_DURATION_UNITS {
            return Err(MediaError::InvalidConfig("media duration exceeds 24 hours"));
        }
        config.validate()?;
        if duration_units == 0 && config.loop_mode != LoopMode::Once {
            return Err(MediaError::ZeroDurationLoop);
        }
        Ok(Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    clock: Clock {
                        base_units: 0,
                        samples_since_base: 0,
                        sample_rate,
                    },
                    duration_units,
                    config,
                    queue: VecDeque::with_capacity(config.queue_capacity),
                    last_frame_end: None,
                    input_finished: false,
                    paused: false,
                    completed_loops: 0,
                    last_presented: None,
                }),
                closed: AtomicBool::new(false),
            }),
        })
    }

    /// Creates a non-looping synchronizer with default bounds.
    pub fn once(sample_rate: u32, duration_units: u64) -> Result<Self> {
        Self::new(sample_rate, duration_units, SyncConfig::default())
    }

    /// Closes the synchronizer. Further operations fail.
    pub fn close(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
    }

    /// Returns the exact integer-truncated master-clock media position in
    /// 100-nanosecond units. The rational sample position is recomputed from
    /// the total sample count, so rounding does not accumulate.
    pub fn master_time_units(&self) -> Result<u64> {
        Ok(self.inner.lock()?.clock.media_time())
    }

    /// Advances the master audio clock. A paused clock accepts the call as a
    /// no-op. Advance counts are bounded to ten minutes at the stream rate.
    pub fn advance_audio_samples(&self, samples: u64) -> Result<()> {
        let mut state = self.inner.lock()?;
        if samples > u64::from(state.clock.sample_rate) * MAX_ADVANCE_SECONDS {
            return Err(MediaError::InvalidConfig(
                "single audio advance exceeds ten minutes",
            ));
        }
        if !state.paused {
            let cap = state.clock.sample_cap_for(state.duration_units);
            let accepted = samples.min(cap.saturating_sub(state.clock.samples_since_base));
            state.clock.samples_since_base =
                state.clock.samples_since_base.checked_add(accepted).ok_or(
                    MediaError::InvalidConfig("audio sample position overflowed"),
                )?;
        }
        Ok(())
    }

    /// Pauses or resumes the master clock.
    pub fn set_paused(&self, paused: bool) -> Result<()> {
        self.inner.lock()?.paused = paused;
        Ok(())
    }

    /// Queues one decoded frame in strict non-overlapping presentation order.
    pub fn push_frame(&self, frame: TimestampedFrame) -> Result<()> {
        let mut state = self.inner.lock()?;
        if frame.duration_units == 0 {
            return Err(MediaError::InvalidFrame("frame duration is zero"));
        }
        if frame.duration_units > MAX_FRAME_DURATION_UNITS {
            return Err(MediaError::InvalidFrame(
                "frame duration exceeds sixty seconds",
            ));
        }
        if state.input_finished {
            return Err(MediaError::InvalidFrame("input is already finished"));
        }
        if state.duration_units == 0 {
            return Err(MediaError::InvalidFrame(
                "a zero-duration stream cannot contain frames",
            ));
        }
        let end = frame
            .pts_units
            .checked_add(frame.duration_units)
            .ok_or(MediaError::InvalidFrame("frame end overflowed"))?;
        if end > state.duration_units {
            return Err(MediaError::InvalidFrame(
                "frame extends beyond the stream duration",
            ));
        }
        if state
            .last_frame_end
            .is_some_and(|previous_end| frame.pts_units < previous_end)
        {
            return Err(MediaError::InvalidFrame(
                "frame timestamps regressed or overlap",
            ));
        }
        if state.queue.len() >= state.config.queue_capacity {
            return Err(MediaError::QueueFull);
        }
        state.last_frame_end = Some(end);
        state.queue.push_back(frame);
        Ok(())
    }

    /// Marks input complete. No more frames may be queued until a loop restart.
    pub fn finish_input(&self) -> Result<()> {
        self.inner.lock()?.input_finished = true;
        Ok(())
    }

    /// Seeks the master clock and discards queued not-yet-presented frames.
    /// The caller is responsible for feeding replacement frames after the seek.
    ///
    /// A seek abandons the current playback pass, so the completed-loop
    /// count resets with the clock: replaying after a seek receives the
    /// configured loop budget again instead of ending immediately once a
    /// previous pass exhausted it (the SKYFALL V73 open policy question,
    /// resolved here in favor of seek-restarts-playback semantics).
    pub fn seek_units(&self, position_units: u64) -> Result<()> {
        let mut state = self.inner.lock()?;
        if position_units > state.duration_units {
            return Err(MediaError::SeekOutOfRange);
        }
        state.clock.reset(position_units);
        state.queue.clear();
        state.last_frame_end = None;
        state.input_finished = false;
        state.last_presented = None;
        state.completed_loops = 0;
        Ok(())
    }

    /// Evaluates the oldest queued frame or stream state once. `Present` and
    /// `Drop` consume the frame; `Hold` leaves it queued.
    pub fn evaluate(&self) -> Result<SyncAction> {
        let mut state = self.inner.lock()?;
        if state.paused {
            return Ok(SyncAction::Paused);
        }
        let Some(frame) = state.queue.front().copied() else {
            let now = state.clock.media_time();
            if let Some((frame_id, end)) = state.last_presented
                && now < end
            {
                return Ok(SyncAction::Hold {
                    frame_id,
                    wait_units: end - now,
                });
            }
            if !state.input_finished {
                return Ok(SyncAction::WaitingForFrame);
            }
            if state.duration_units != 0 && state.config.loop_mode != LoopMode::Once {
                let should_restart = match state.config.loop_mode {
                    LoopMode::Once => false,
                    LoopMode::Count(count) => state.completed_loops < count,
                    LoopMode::Forever => true,
                };
                if should_restart {
                    state.completed_loops = state.completed_loops.saturating_add(1);
                    state.clock.reset(0);
                    state.input_finished = false;
                    state.last_frame_end = None;
                    state.last_presented = None;
                    return Ok(SyncAction::LoopRestarted {
                        completed_loops: state.completed_loops,
                    });
                }
            }
            return Ok(SyncAction::EndOfStream);
        };

        let now = state.clock.media_time();
        if now < frame.pts_units {
            return Ok(SyncAction::Hold {
                frame_id: frame.id,
                wait_units: frame.pts_units - now,
            });
        }
        let end = frame.pts_units + frame.duration_units;
        let late_by = now - frame.pts_units;
        let superseded = state.queue.get(1).is_some_and(|next| next.pts_units <= now);
        let presenting =
            !superseded && now <= end.saturating_add(state.config.late_tolerance_units);
        let action = if presenting {
            SyncAction::Present {
                frame_id: frame.id,
                late_by_units: late_by,
            }
        } else {
            SyncAction::Drop {
                frame_id: frame.id,
                late_by_units: late_by,
            }
        };
        state.queue.pop_front();
        if presenting {
            state.last_presented = Some((frame.id, end));
        }
        Ok(action)
    }
}
