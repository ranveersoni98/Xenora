// SPDX-License-Identifier: GPL-3.0-or-later

//! Model of the title's hang watchdog and of when a feeder is allowed to
//! feed it.
//!
//! The title runs a watchdog thread that looks at a heartbeat qword once a
//! second. The value is a time that title code stores as it advances. The
//! watchdog ends the process when the value has not changed for 30 looks in
//! a row, or when a section the title marked as GPU work has been open for
//! 300 s. These timings and the shape of the criteria are reference-derived
//! from the title's watchdog loop; they are not verified on Xbox hardware.
//!
//! Because the watchdog itself is guest code, a host that keeps the title's
//! main loop still for a long time (synchronous pipeline compilation, native
//! waits) can trip it even while the host is making progress. Feeding the
//! heartbeat from outside is therefore sometimes correct - but feeding it
//! blindly would hide a real hang forever. The narrow gate in
//! [`FeedPolicy`] is the compromise: feed only while the host knows of work
//! the title is actually blocked on (pipelines being compiled, or a title
//! thread waiting for one). With nothing in flight, the heartbeat is left
//! alone and the title's own watchdog still ends a genuinely stuck title.
//!
//! This module is a pure model: time is a [`Duration`] since any fixed
//! monotonic origin, so the state machines are deterministic and testable
//! without a clock, guest memory or a running title.

use std::time::Duration;

/// How often the title's watchdog looks at the heartbeat.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Unchanged looks in a row that end the process.
pub const UNCHANGED_CHECKS: u32 = 30;

/// How long a GPU-work section may stay open before the process ends.
pub const GPU_SECTION_LIMIT: Duration = Duration::from_secs(300);

/// Minimum gap between two heartbeat feeds.
///
/// The watchdog samples once a second and tolerates 30 unchanged looks, so
/// 500 ms keeps it unambiguously fed without writing on every turn.
pub const FEED_INTERVAL: Duration = Duration::from_millis(500);

/// The watchdog's thresholds. [`WatchdogLimits::default`] is the title's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchdogLimits {
    /// Minimum time between two looks at the heartbeat.
    pub check_interval: Duration,
    /// Unchanged looks in a row that end the process.
    pub unchanged_checks: u32,
    /// How long a GPU-work section may stay open.
    pub gpu_section: Duration,
}

impl Default for WatchdogLimits {
    fn default() -> Self {
        WatchdogLimits {
            check_interval: CHECK_INTERVAL,
            unchanged_checks: UNCHANGED_CHECKS,
            gpu_section: GPU_SECTION_LIMIT,
        }
    }
}

/// Why the watchdog ended the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillReason {
    /// The heartbeat did not change for [`WatchdogLimits::unchanged_checks`]
    /// looks in a row.
    HeartbeatUnchanged,
    /// A GPU-work section has been open for [`WatchdogLimits::gpu_section`].
    GpuSectionOverrun,
}

/// What one look at the heartbeat found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchdogVerdict {
    /// Keep running; the heartbeat moved or has not been static long enough.
    Alive,
    /// The watchdog would end the process.
    Kill(KillReason),
}

/// The heartbeat qword the title advances and the watchdog compares.
///
/// Only equality with an earlier value matters to the watchdog, so any write
/// that changes the value counts as the title advancing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Heartbeat(u64);

impl Heartbeat {
    /// A heartbeat holding `value`.
    pub const fn new(value: u64) -> Self {
        Heartbeat(value)
    }

    /// The current value, as the watchdog reads it.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Store `value`, as title code does when it advances.
    pub fn set(&mut self, value: u64) {
        self.0 = value;
    }

    /// Change the value, as a feeder does. Wrapping keeps the write defined
    /// at the end of the range; the watchdog only compares.
    pub fn advance(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }
}

/// State of the title's watchdog across its periodic looks.
///
/// Looks are rate-limited to [`WatchdogLimits::check_interval`]: a call
/// before the next look is due changes nothing and reports
/// [`WatchdogVerdict::Alive`]. The first look only establishes the baseline
/// value; a later look that sees the same value counts as unchanged.
#[derive(Clone, Debug)]
pub struct TitleWatchdog {
    limits: WatchdogLimits,
    /// Value at the previous look; `None` before the first look.
    last_value: Option<u64>,
    /// Unchanged looks since the value last moved.
    unchanged: u32,
    /// Earliest time the next look may happen.
    next_check: Duration,
}

impl Default for TitleWatchdog {
    fn default() -> Self {
        Self::new(WatchdogLimits::default())
    }
}

impl TitleWatchdog {
    /// A watchdog with `limits`.
    pub fn new(limits: WatchdogLimits) -> Self {
        TitleWatchdog {
            limits,
            last_value: None,
            unchanged: 0,
            next_check: Duration::ZERO,
        }
    }

    /// Unchanged looks counted so far.
    pub const fn unchanged_checks(&self) -> u32 {
        self.unchanged
    }

    /// Look at `heartbeat` at `now` (monotonic time).
    ///
    /// `gpu_section_open_since` is the time the title marked the current
    /// GPU-work section open, if any. The section limit is checked first,
    /// matching the watchdog loop's first form: an overrun ends the process
    /// even while the heartbeat is moving.
    pub fn look(
        &mut self,
        now: Duration,
        heartbeat: Heartbeat,
        gpu_section_open_since: Option<Duration>,
    ) -> WatchdogVerdict {
        if now < self.next_check {
            return WatchdogVerdict::Alive;
        }
        self.next_check = now.saturating_add(self.limits.check_interval);
        if let Some(open) = gpu_section_open_since
            && now.saturating_sub(open) >= self.limits.gpu_section
        {
            return WatchdogVerdict::Kill(KillReason::GpuSectionOverrun);
        }
        match self.last_value {
            None => self.last_value = Some(heartbeat.get()),
            Some(previous) if previous == heartbeat.get() => {
                self.unchanged = self.unchanged.saturating_add(1);
                if self.unchanged >= self.limits.unchanged_checks {
                    return WatchdogVerdict::Kill(KillReason::HeartbeatUnchanged);
                }
            }
            Some(_) => {
                self.last_value = Some(heartbeat.get());
                self.unchanged = 0;
            }
        }
        WatchdogVerdict::Alive
    }
}

/// Whether feeding is allowed, and why.
///
/// Both counts describe work the title is blocked on *right now*:
///
/// - `pipelines_compiling`: pipelines admitted to a compile and not finished.
/// - `title_threads_waiting`: title threads parked waiting for a pipeline.
///
/// Anything else - a title thread spinning, waiting on a fence or an event,
/// or a closed GPU-work section - does not allow feeding, so a real hang
/// keeps reaching the watchdog's 30 unchanged looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FeedPolicy {
    /// Pipelines currently being compiled.
    pub pipelines_compiling: usize,
    /// Title threads currently waiting for a pipeline.
    pub title_threads_waiting: usize,
}

impl FeedPolicy {
    /// A policy from the two counts.
    pub const fn new(pipelines_compiling: usize, title_threads_waiting: usize) -> Self {
        FeedPolicy {
            pipelines_compiling,
            title_threads_waiting,
        }
    }

    /// Whether the heartbeat may be fed.
    pub const fn may_feed(&self) -> bool {
        self.pipelines_compiling > 0 || self.title_threads_waiting > 0
    }

    /// The reason feeding is allowed, for a log line.
    pub const fn reason(&self) -> FeedReason {
        if self.pipelines_compiling > 0 {
            FeedReason::Compiling
        } else if self.title_threads_waiting > 0 {
            FeedReason::Waiting
        } else {
            FeedReason::Nothing
        }
    }
}

/// Why a feed happened, or that it did not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedReason {
    /// Pipelines are being compiled.
    Compiling,
    /// A title thread is waiting for a pipeline.
    Waiting,
    /// No work in flight: no feed.
    Nothing,
}

/// Rate-limited heartbeat feeder.
///
/// [`Feeder::try_feed`] writes only when [`FeedPolicy::may_feed`] holds and
/// at least [`FEED_INTERVAL`] has passed since the last write.
#[derive(Clone, Debug)]
pub struct Feeder {
    interval: Duration,
    last_feed: Option<Duration>,
    feeds: u64,
}

impl Default for Feeder {
    fn default() -> Self {
        Feeder::with_interval(FEED_INTERVAL)
    }
}

impl Feeder {
    /// A feeder with the default cadence.
    pub fn new() -> Self {
        Self::default()
    }

    /// A feeder that writes at most once per `interval`.
    pub fn with_interval(interval: Duration) -> Self {
        Feeder {
            interval,
            last_feed: None,
            feeds: 0,
        }
    }

    /// Feeds written so far.
    pub const fn feeds(&self) -> u64 {
        self.feeds
    }

    /// Feed `heartbeat` at `now` if `policy` allows and the cadence has
    /// passed. Returns whether it wrote.
    pub fn try_feed(
        &mut self,
        now: Duration,
        policy: FeedPolicy,
        heartbeat: &mut Heartbeat,
    ) -> bool {
        if !policy.may_feed() {
            return false;
        }
        if let Some(last) = self.last_feed
            && now.saturating_sub(last) < self.interval
        {
            return false;
        }
        heartbeat.advance();
        self.last_feed = Some(now);
        self.feeds = self.feeds.saturating_add(1);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// Looks every second for `seconds`, with the heartbeat sequence
    /// `values` applied one look at a time (the last value repeats), and
    /// returns the first kill.
    fn run(values: &[u64], seconds: u64, gpu: Option<Duration>) -> Option<(u64, KillReason)> {
        let mut watchdog = TitleWatchdog::default();
        let mut heartbeat = Heartbeat::new(0);
        for second in 0..=seconds {
            if let Some(&value) = values.get(second as usize) {
                heartbeat.set(value);
            }
            if let WatchdogVerdict::Kill(reason) = watchdog.look(secs(second), heartbeat, gpu) {
                return Some((second, reason));
            }
        }
        None
    }

    #[test]
    fn default_limits_are_the_titles() {
        assert_eq!(
            WatchdogLimits::default(),
            WatchdogLimits {
                check_interval: Duration::from_secs(1),
                unchanged_checks: 30,
                gpu_section: Duration::from_secs(300),
            }
        );
    }

    #[test]
    fn unchanged_checks_kill_at_the_limit() {
        // First look is the baseline (0 unchanged); each later look adds one,
        // so the kill is the 31st look, at t = 30 s.
        assert_eq!(run(&[], 29, None), None);
        assert_eq!(
            run(&[], 30, None),
            Some((30, KillReason::HeartbeatUnchanged))
        );
    }

    #[test]
    fn a_moving_heartbeat_never_kills() {
        let values: Vec<u64> = (0..=120).collect();
        assert_eq!(run(&values, 120, None), None);
    }

    #[test]
    fn any_change_resets_the_count() {
        // Static for 29 looks, one change at t = 30, then static again: the
        // count restarts, so the kill moves from t = 30 to t = 60.
        let mut values = vec![7u64; 31];
        values[30] = 8;
        assert_eq!(run(&values, 59, None), None);
        assert_eq!(
            run(&values, 60, None),
            Some((60, KillReason::HeartbeatUnchanged))
        );
    }

    #[test]
    fn gpu_section_overrun_kills_while_the_heartbeat_moves() {
        // Section opened at t = 0; the heartbeat advances every look.
        let values: Vec<u64> = (0..=400).collect();
        assert_eq!(run(&values, 299, Some(Duration::ZERO)), None);
        assert_eq!(
            run(&values, 400, Some(Duration::ZERO)),
            Some((300, KillReason::GpuSectionOverrun))
        );
    }

    #[test]
    fn a_closed_gpu_section_does_not_kill() {
        let mut watchdog = TitleWatchdog::default();
        // The section is open for 100 s (far under 300) and then closed,
        // while the heartbeat keeps moving: neither criterion is reached.
        for second in 0..400u64 {
            let open = (second < 100).then_some(Duration::ZERO);
            assert_eq!(
                watchdog.look(secs(second), Heartbeat::new(second), open),
                WatchdogVerdict::Alive,
                "second={second}"
            );
        }
    }

    #[test]
    fn looks_are_rate_limited() {
        let mut watchdog = TitleWatchdog::default();
        let heartbeat = Heartbeat::new(3);
        assert_eq!(
            watchdog.look(Duration::ZERO, heartbeat, None),
            WatchdogVerdict::Alive
        );
        // Before the interval elapses: no look, no count.
        for ms in [1, 500, 999] {
            assert_eq!(
                watchdog.look(Duration::from_millis(ms), heartbeat, None),
                WatchdogVerdict::Alive
            );
        }
        assert_eq!(watchdog.unchanged_checks(), 0);
        assert_eq!(
            watchdog.look(Duration::from_secs(1), heartbeat, None),
            WatchdogVerdict::Alive
        );
        assert_eq!(watchdog.unchanged_checks(), 1);
    }

    #[test]
    fn feed_policy_gates_on_work_in_flight() {
        let cases = [
            (0, 0, false, FeedReason::Nothing),
            (1, 0, true, FeedReason::Compiling),
            (0, 1, true, FeedReason::Waiting),
            (3, 2, true, FeedReason::Compiling),
        ];
        for (compiling, waiting, allowed, reason) in cases {
            let policy = FeedPolicy::new(compiling, waiting);
            assert_eq!(
                policy.may_feed(),
                allowed,
                "compiling={compiling} waiting={waiting}"
            );
            assert_eq!(
                policy.reason(),
                reason,
                "compiling={compiling} waiting={waiting}"
            );
        }
    }

    #[test]
    fn feeder_respects_policy_and_cadence() {
        let mut feeder = Feeder::default();
        let mut heartbeat = Heartbeat::new(10);
        let busy = FeedPolicy::new(1, 0);
        let idle = FeedPolicy::default();

        assert!(!feeder.try_feed(Duration::ZERO, idle, &mut heartbeat));
        assert_eq!(heartbeat.get(), 10);
        assert!(feeder.try_feed(Duration::ZERO, busy, &mut heartbeat));
        assert_eq!(heartbeat.get(), 11);
        // Within the cadence.
        assert!(!feeder.try_feed(Duration::from_millis(499), busy, &mut heartbeat));
        assert!(feeder.try_feed(Duration::from_millis(500), busy, &mut heartbeat));
        assert_eq!(heartbeat.get(), 12);
        assert_eq!(feeder.feeds(), 2);
    }

    #[test]
    fn feeding_while_compiling_keeps_a_stalled_title_alive() {
        // A title stuck in a 60 s compile: feed every 500 ms while the
        // pipeline is compiling, then stop and watch the watchdog trip.
        let mut watchdog = TitleWatchdog::default();
        let mut feeder = Feeder::default();
        let mut heartbeat = Heartbeat::new(0);
        let busy = FeedPolicy::new(1, 1);
        let mut killed = None;
        for half_second in 0..=200u64 {
            let now = Duration::from_millis(half_second * 500);
            let compiling = now < secs(60);
            let policy = if compiling {
                busy
            } else {
                FeedPolicy::default()
            };
            feeder.try_feed(now, policy, &mut heartbeat);
            if half_second % 2 == 0
                && let WatchdogVerdict::Kill(reason) = watchdog.look(now, heartbeat, None)
            {
                killed = Some((now, reason));
                break;
            }
        }
        // The last feed is at 59.5 s; 30 unchanged looks later is 90 s.
        assert_eq!(killed, Some((secs(90), KillReason::HeartbeatUnchanged)));
    }
}
