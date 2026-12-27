/// Ticks in one second of the 100-nanosecond performance counter.
const TICKS_PER_SECOND: u64 = 10_000_000;

/// Clock trait for injecting deterministic time in tests or host time in production.
pub trait Clock: Send + Sync {
    /// Return Windows 100-nanosecond intervals since January 1, 1601 (UTC).
    fn now_filetime(&self) -> u64;

    /// Return elapsed monotonic time in 100-nanosecond ticks, capped at `i64::MAX`.
    fn performance_count(&self) -> u64 {
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        // Split the Duration instead of converting the whole span to
        // nanoseconds as u128: the seconds field is always whole ticks.
        let elapsed = ORIGIN.get_or_init(Instant::now).elapsed();
        let ticks = elapsed
            .as_secs()
            .saturating_mul(TICKS_PER_SECOND)
            .saturating_add(u64::from(elapsed.subsec_nanos()) / 100);
        ticks.min(MAX_PERFORMANCE_COUNT)
    }

    /// Host wait duration corresponding to a remaining guest tick count.
    fn park_duration(&self, intervals: u64) -> std::time::Duration {
        std::time::Duration::from_nanos(intervals.saturating_mul(100))
    }

    /// Suspend the calling guest thread for `intervals` 100-nanosecond ticks.
    fn sleep(&self, intervals: u64) {
        std::thread::sleep(self.park_duration(intervals));
    }
}

/// Deterministic test clock.
pub struct MockClock {
    current: AtomicU64,
    performance_count: AtomicU64,
}

impl MockClock {
    pub fn new(initial_filetime: u64) -> Self {
        Self {
            current: AtomicU64::new(initial_filetime),
            performance_count: AtomicU64::new(0),
        }
    }

    /// Move both readings forward by `intervals` 100-nanosecond ticks. Each
    /// stops at its maximum, so neither ever runs backwards.
    pub fn advance(&self, intervals: u64) {
        self.current
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                Some(current.saturating_add(intervals))
            })
            .expect("clock update always returns a value");
        self.performance_count
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                Some(count.saturating_add(intervals).min(MAX_PERFORMANCE_COUNT))
            })
            .expect("clock update always returns a value");
    }
}

impl Clock for MockClock {
    fn now_filetime(&self) -> u64 {
        self.current.load(Ordering::SeqCst)
    }

    fn performance_count(&self) -> u64 {
        self.performance_count.load(Ordering::SeqCst)
    }

    /// Sleeping advances the mock clock instead of waiting.
    fn sleep(&self, intervals: u64) {
        self.advance(intervals);
    }
}

/// Host system UTC clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_filetime(&self) -> u64 {
        // Windows FILETIME epoch is 1601-01-01 00:00:00 UTC; the Unix epoch
        // is 11,644,473,600 seconds later, already in 100 ns ticks here so
        // the per-call conversion is one multiply and two adds.
        const FILETIME_UNIX_EPOCH: u64 = 11_644_473_600 * TICKS_PER_SECOND;
        let dur = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        FILETIME_UNIX_EPOCH + dur.as_secs() * TICKS_PER_SECOND + u64::from(dur.subsec_nanos()) / 100
    }
}

/// Environment variable that opts in to scaled guest clocks; see [`ScaledClock`].
pub const CLOCK_SLOW_ENV_VAR: &str = "XENORA_CLOCK_SLOW";

fn sanitize_clock_factor(factor: f64) -> f64 {
    if factor.is_finite() && factor > 0.0 {
        factor
    } else {
        1.0
    }
}

/// Parse a `XENORA_CLOCK_SLOW` value. Absent, empty, unparseable,
/// non-finite or non-positive values all mean the identity factor `1.0`;
/// `1.0` itself is likewise the identity.
fn parse_clock_slow_factor(raw: Option<&str>) -> f64 {
    raw.and_then(|value| value.trim().parse::<f64>().ok())
        .map(sanitize_clock_factor)
        .unwrap_or(1.0)
}

fn scale_elapsed_ticks(elapsed: u64, factor: f64) -> u64 {
    let factor = sanitize_clock_factor(factor);
    if factor == 1.0 {
        return elapsed;
    }
    // The float-to-int cast saturates, so huge elapsed/factor products stop
    // at `u64::MAX` instead of wrapping.
    (elapsed as f64 * factor) as u64
}

fn scaled_sleep_duration(intervals: u64, factor: f64) -> std::time::Duration {
    let factor = sanitize_clock_factor(factor);
    if factor == 1.0 {
        // Exactly the trait-default sleep duration.
        return std::time::Duration::from_nanos(intervals.saturating_mul(100));
    }
    std::time::Duration::from_nanos((intervals.saturating_mul(100) as f64 / factor) as u64)
}

/// Opt-in scaled wrapper clock, driven by `XENORA_CLOCK_SLOW`.
///
/// The variable holds a finite factor `> 0` by which elapsed guest time is
/// multiplied: both `performance_count` and `now_filetime` advance at
/// `factor` times the inner clock's rate, and `sleep` really waits for the
/// requested guest interval divided by `factor`, so sleeps, deadlines and
/// elapsed readings stay mutually consistent. A factor below `1` (for
/// example `0.1`) slows the guest-visible clocks down tenfold while sleeps
/// take ten times longer in real time; a factor above `1` speeds them up.
/// Absent, empty, unparseable, non-finite or non-positive values, and an
/// explicit `1.0`, all select the identity factor: readings and sleep
/// durations then match the inner clock exactly, with no behaviour change.
///
/// The wrapper captures its own origin — the inner readings at construction
/// — and scales only the elapsed time since then, re-anchored to those
/// origin readings. It deliberately does not scale the inner clock's
/// absolute performance count (for [`SystemClock`] that is the
/// process-global origin used by the trait default): doing so would shift
/// the guest-visible origin whenever a scaled clock replaces a running one.
/// Scaling the elapsed span keeps both readings continuous at construction
/// for every factor, and exact identities at factor `1.0`. Elapsed spans
/// use saturating subtraction, so a backwards wall-clock step in the inner
/// filetime freezes the scaled reading instead of reversing it.
pub struct ScaledClock<C = SystemClock> {
    inner: C,
    factor: f64,
    /// `factor == 1.0`: readings pass through (still clamped to the
    /// captured origins so a backwards inner step never reverses them).
    identity: bool,
    perf_origin: u64,
    filetime_origin: u64,
}

impl<C> ScaledClock<C> {
    /// Wrap `inner` with an explicit `factor` (sanitized per the rules on
    /// [`ScaledClock`]), capturing the origin readings used for scaling.
    pub fn new(inner: C, factor: f64) -> Self
    where
        C: Clock,
    {
        let factor = sanitize_clock_factor(factor);
        Self {
            perf_origin: inner.performance_count(),
            filetime_origin: inner.now_filetime(),
            inner,
            factor,
            identity: factor == 1.0,
        }
    }

    /// Wrap `inner` with the factor from `XENORA_CLOCK_SLOW` (identity when
    /// the variable is absent or invalid; see [`ScaledClock`]). The variable
    /// is read once per process and latched, like the other startup
    /// configuration.
    pub fn from_env(inner: C) -> Self
    where
        C: Clock,
    {
        Self::new(inner, clock_slow_factor())
    }

    /// The sanitized scaling factor in effect.
    pub fn factor(&self) -> f64 {
        self.factor
    }
}

impl ScaledClock<SystemClock> {
    /// [`ScaledClock::from_env`] over the host system clock.
    pub fn system_from_env() -> Self {
        Self::from_env(SystemClock)
    }
}

/// The process-wide `XENORA_CLOCK_SLOW` factor, read from the environment
/// once and latched: a clock is a process-wide object, so later changes to
/// the variable do not retime one that is already running.
fn clock_slow_factor() -> f64 {
    static FACTOR: OnceLock<f64> = OnceLock::new();
    *FACTOR
        .get_or_init(|| parse_clock_slow_factor(std::env::var(CLOCK_SLOW_ENV_VAR).ok().as_deref()))
}

impl<C: Clock> Clock for ScaledClock<C> {
    fn now_filetime(&self) -> u64 {
        let inner = self.inner.now_filetime();
        if self.identity {
            // origin + (inner - origin) saturating, folded to a max.
            return inner.max(self.filetime_origin);
        }
        self.filetime_origin.saturating_add(scale_elapsed_ticks(
            inner.saturating_sub(self.filetime_origin),
            self.factor,
        ))
    }

    fn performance_count(&self) -> u64 {
        let inner = self.inner.performance_count();
        if self.identity {
            return inner.max(self.perf_origin).min(MAX_PERFORMANCE_COUNT);
        }
        self.perf_origin
            .saturating_add(scale_elapsed_ticks(
                inner.saturating_sub(self.perf_origin),
                self.factor,
            ))
            .min(MAX_PERFORMANCE_COUNT)
    }

    fn park_duration(&self, intervals: u64) -> std::time::Duration {
        scaled_sleep_duration(intervals, self.factor)
    }
}

#[cfg(test)]
mod scaled_clock_tests {
    use super::*;
    use std::time::{Duration, Instant};

    const TICKS_PER_SECOND: u64 = 10_000_000;
    // 1970-01-01 as a FILETIME tick count; any fixed base works for scaling.
    const BASE_FILETIME: u64 = 116_444_736_000_000_000;

    #[test]
    fn clock_slow_factor_parsing() {
        assert_eq!(parse_clock_slow_factor(None), 1.0);
        for raw in [
            "", " ", "abc", "0", "0.0", "-1", "-0.5", "NaN", "inf", "-inf",
        ] {
            assert_eq!(parse_clock_slow_factor(Some(raw)), 1.0, "{raw:?}");
        }
        assert_eq!(parse_clock_slow_factor(Some("1")), 1.0);
        assert_eq!(parse_clock_slow_factor(Some("1.0")), 1.0);
        assert_eq!(parse_clock_slow_factor(Some("0.5")), 0.5);
        assert_eq!(parse_clock_slow_factor(Some(" 0.25 ")), 0.25);
        assert_eq!(parse_clock_slow_factor(Some("2")), 2.0);
        assert_eq!(parse_clock_slow_factor(Some("1e3")), 1000.0);
    }

    #[test]
    fn scaled_clock_factor_one_is_identity() {
        let mut inner = MockClock::new(BASE_FILETIME);
        // Start the inner clock away from zero so the captured origin — not
        // zero — is what an identity wrapper must reproduce.
        inner.advance(7 * TICKS_PER_SECOND);
        let scaled = ScaledClock::new(inner, 1.0);
        assert_eq!(scaled.factor(), 1.0);
        assert_eq!(scaled.performance_count(), 7 * TICKS_PER_SECOND);
        assert_eq!(scaled.now_filetime(), BASE_FILETIME + 7 * TICKS_PER_SECOND);

        scaled.inner.advance(3 * TICKS_PER_SECOND);
        assert_eq!(scaled.performance_count(), 10 * TICKS_PER_SECOND);
        assert_eq!(scaled.now_filetime(), BASE_FILETIME + 10 * TICKS_PER_SECOND);

        // Invalid explicit factors sanitize to the same identity.
        for factor in [0.0, -2.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                ScaledClock::new(MockClock::new(0), factor).factor(),
                1.0,
                "{factor}"
            );
        }
    }

    #[test]
    fn scaled_clock_scales_both_readings_and_stays_monotonic() {
        let mut inner = MockClock::new(BASE_FILETIME);
        inner.advance(7 * TICKS_PER_SECOND);
        let slow = ScaledClock::new(inner, 0.5);

        // Anchored at construction: no jump in either reading.
        assert_eq!(slow.performance_count(), 7 * TICKS_PER_SECOND);
        assert_eq!(slow.now_filetime(), BASE_FILETIME + 7 * TICKS_PER_SECOND);

        slow.inner.advance(TICKS_PER_SECOND);
        let first_perf = slow.performance_count();
        let first_filetime = slow.now_filetime();
        assert_eq!(first_perf, 7 * TICKS_PER_SECOND + TICKS_PER_SECOND / 2);
        assert_eq!(
            first_filetime,
            BASE_FILETIME + 7 * TICKS_PER_SECOND + TICKS_PER_SECOND / 2
        );

        slow.inner.advance(TICKS_PER_SECOND);
        assert!(slow.performance_count() > first_perf);
        assert!(slow.now_filetime() > first_filetime);
        assert_eq!(slow.performance_count(), 8 * TICKS_PER_SECOND);

        let fast = ScaledClock::new(MockClock::new(BASE_FILETIME), 2.0);
        fast.inner.advance(TICKS_PER_SECOND);
        assert_eq!(fast.performance_count(), 2 * TICKS_PER_SECOND);
        assert_eq!(fast.now_filetime(), BASE_FILETIME + 2 * TICKS_PER_SECOND);
    }

    #[test]
    fn scaling_and_sleep_helpers() {
        assert_eq!(scale_elapsed_ticks(TICKS_PER_SECOND, 0.5), 5_000_000);
        assert_eq!(scale_elapsed_ticks(TICKS_PER_SECOND, 2.0), 20_000_000);
        assert_eq!(scale_elapsed_ticks(999, 1.0), 999);
        assert_eq!(scale_elapsed_ticks(u64::MAX, 1.0), u64::MAX);
        assert_eq!(scale_elapsed_ticks(u64::MAX, 2.0), u64::MAX);

        // 1_000_000 ticks is 100 ms of guest time.
        assert_eq!(
            scaled_sleep_duration(1_000_000, 10.0),
            Duration::from_millis(10)
        );
        // 100_000 ticks is 10 ms; at factor 0.1 it really waits 100 ms.
        assert_eq!(
            scaled_sleep_duration(100_000, 0.1),
            Duration::from_millis(100)
        );
        assert_eq!(
            scaled_sleep_duration(123_456, 1.0),
            Duration::from_nanos(123_456 * 100)
        );
        assert_eq!(scaled_sleep_duration(0, 0.5), Duration::ZERO);
    }

    #[test]
    fn scheduler_park_tracks_guest_clock_rate() {
        for (factor, micros) in [(0.1, 10_000), (1.0, 1_000), (2.0, 500)] {
            let clock = ScaledClock::new(SystemClock, factor);
            let clock: &dyn Clock = &clock;
            assert_eq!(clock.park_duration(10_000), Duration::from_micros(micros));
        }
    }

    #[test]
    fn scaled_sleep_really_sleeps_dilated_duration() {
        // 100 ms of guest time at factor 10 really sleeps about 10 ms:
        // well under the undilated 100 ms, without returning immediately.
        let fast = ScaledClock::new(SystemClock, 10.0);
        let started = Instant::now();
        fast.sleep(1_000_000);
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(5), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(90), "{elapsed:?}");

        // 2 ms of guest time at factor 0.1 really sleeps about 20 ms.
        let slow = ScaledClock::new(SystemClock, 0.1);
        let started = Instant::now();
        slow.sleep(20_000);
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(15), "{elapsed:?}");
    }
}
