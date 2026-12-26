// SPDX-License-Identifier: GPL-3.0-or-later

//! Host pressure policy for rebuildable translations. The dispatch handler
//! records observations only. Each engine applies them at a guest run boundary.

use std::ffi::OsStr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::jit::JitError;

pub(crate) const MIB: usize = 1024 * 1024;
const RECOVERY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MemoryProfile {
    #[default]
    Auto,
    GiB8,
    GiB16,
    GiB24,
}

impl MemoryProfile {
    pub(crate) fn parse(selection: Option<&OsStr>) -> Result<Self, JitError> {
        let Some(selection) = selection else {
            return Ok(Self::Auto);
        };
        match selection.to_str() {
            Some("auto") => Ok(Self::Auto),
            Some("8gib") => Ok(Self::GiB8),
            Some("16gib") => Ok(Self::GiB16),
            Some("24gib") => Ok(Self::GiB24),
            _ => Err(JitError::InvalidMemoryProfile),
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::GiB8 => "8gib",
            Self::GiB16 => "16gib",
            Self::GiB24 => "24gib",
        }
    }

    pub(crate) fn effective_ram(self, physical: Option<u64>) -> Option<u64> {
        let cap = match self {
            Self::Auto => return physical,
            Self::GiB8 => 8,
            Self::GiB16 => 16,
            Self::GiB24 => 24,
        };
        physical.map(|bytes| bytes.min(cap << 30))
    }
}

/// The existing accepted range of the hosted JIT override in MiB.
pub(crate) fn normalized_jit_override(value: &str) -> Option<usize> {
    // The concurrent executor never reclaims its shared code arena, so the
    // arena size is the whole JIT budget of a long title run and a
    // multi-billion-step run exhausts 256 MiB (`JitCacheExhausted`). The
    // ceiling is therefore 1 GiB, not the single-engine 256 MiB floor;
    // values above it are still refused rather than silently clamped.
    value
        .parse()
        .ok()
        .filter(|value| (1..=MAX_JIT_OVERRIDE_MIB).contains(value))
}

/// Upper bound for `XENORA_JIT_CACHE_MIB`. Code memory is separate from the
/// guest's XMem and is only committed as blocks are written, so a 1 GiB
/// ceiling costs nothing until a title actually translates that much.
pub(crate) const MAX_JIT_OVERRIDE_MIB: usize = 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(crate) enum Pressure {
    #[default]
    Unknown,
    Normal,
    Warning,
    Critical,
}

impl Pressure {
    fn from_flags(flags: usize) -> Option<Self> {
        if flags & 0x04 != 0 {
            Some(Self::Critical)
        } else if flags & 0x02 != 0 {
            Some(Self::Warning)
        } else if flags & 0x01 != 0 {
            Some(Self::Normal)
        } else {
            None
        }
    }
}

/// One atomic snapshot. Separate wrapping counts retain a warning or critical
/// delivery even when a normal event arrives before any engine samples it.
#[derive(Clone, Copy, Default)]
pub(crate) struct PressureSample(u64);

impl PressureSample {
    const COUNT_MASK: u64 = (1 << 31) - 1;

    fn latest(self) -> Pressure {
        match self.0 & 3 {
            1 => Pressure::Normal,
            2 => Pressure::Warning,
            3 => Pressure::Critical,
            _ => Pressure::Unknown,
        }
    }

    fn warnings(self) -> u64 {
        (self.0 >> 2) & Self::COUNT_MASK
    }

    fn criticals(self) -> u64 {
        self.0 >> 33
    }

    pub(crate) fn record(self, pressure: Pressure) -> Self {
        let warnings = self.warnings() + u64::from(pressure == Pressure::Warning);
        let criticals = self.criticals() + u64::from(pressure == Pressure::Critical);
        Self(
            ((criticals & Self::COUNT_MASK) << 33)
                | ((warnings & Self::COUNT_MASK) << 2)
                | pressure as u64,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CacheAdjustment {
    pub(crate) pressure: Pressure,
    pub(crate) publication_limit: usize,
    pub(crate) reclaim: bool,
}

pub(crate) struct CachePressure {
    previous: PressureSample,
    applied: Pressure,
    normal_since: Option<Instant>,
}

impl CachePressure {
    pub(crate) fn new(previous: PressureSample) -> Self {
        Self {
            previous,
            applied: Pressure::Normal,
            normal_since: None,
        }
    }

    pub(crate) fn adjust(
        &mut self,
        sample: PressureSample,
        hard_capacity: usize,
        clock: impl FnOnce() -> Instant,
    ) -> Option<CacheAdjustment> {
        let mut observed = sample.latest();
        if sample.criticals() != self.previous.criticals() {
            observed = Pressure::Critical;
        } else if sample.warnings() != self.previous.warnings() {
            observed = observed.max(Pressure::Warning);
        }
        self.previous = sample;

        let pressure = if observed >= Pressure::Warning {
            self.normal_since = None;
            if observed <= self.applied {
                return None;
            }
            observed
        } else if observed == Pressure::Normal && self.applied > Pressure::Normal {
            let now = clock();
            if now.duration_since(*self.normal_since.get_or_insert(now)) < RECOVERY {
                return None;
            }
            self.normal_since = None;
            Pressure::Normal
        } else {
            // Unknown data is never evidence of a continuous normal interval.
            self.normal_since = None;
            return None;
        };

        self.applied = pressure;
        let publication_limit = match pressure {
            Pressure::Warning => (hard_capacity / 2).max(MIB).min(hard_capacity),
            Pressure::Critical => (hard_capacity / 4).max(MIB).min(hard_capacity),
            Pressure::Normal | Pressure::Unknown => hard_capacity,
        };
        Some(CacheAdjustment {
            pressure,
            publication_limit,
            reclaim: pressure > Pressure::Normal,
        })
    }
}

// Wake cache owners off the dispatch queue. Multiple pending warnings
// coalesce without blocking the DBT observer on Metal or a guest lock.
static CACHE_WAKE: OnceLock<std::sync::mpsc::SyncSender<()>> = OnceLock::new();
type PressureCallback = dyn Fn() + Send + Sync;
static CACHE_OWNERS: std::sync::Mutex<Vec<std::sync::Weak<PressureCallback>>> =
    std::sync::Mutex::new(Vec::new());

pub(crate) fn register_cache_owner(owner: &std::sync::Arc<PressureCallback>) {
    CACHE_WAKE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            while rx.recv().is_ok() {
                let owners: Vec<_> = CACHE_OWNERS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .filter_map(std::sync::Weak::upgrade)
                    .collect();
                for owner in owners {
                    owner();
                }
            }
        });
        tx
    });
    let mut owners = CACHE_OWNERS.lock().unwrap_or_else(|e| e.into_inner());
    owners.retain(|x| x.strong_count() != 0);
    owners.push(std::sync::Arc::downgrade(owner));
    watch_host_pressure();
}

static OBSERVED: AtomicU64 = AtomicU64::new(0);
static INSTALLED: OnceLock<bool> = OnceLock::new();

pub(crate) fn current_pressure() -> PressureSample {
    PressureSample(OBSERVED.load(Ordering::Relaxed))
}

pub(crate) fn observed_pressure() -> &'static str {
    match current_pressure().latest() {
        Pressure::Unknown => "unknown",
        Pressure::Normal => "normal",
        Pressure::Warning => "warning",
        Pressure::Critical => "critical",
    }
}

pub(crate) fn watch_host_pressure() -> bool {
    *INSTALLED.get_or_init(install_source)
}

#[cfg(target_os = "macos")]
fn install_source() -> bool {
    use std::ffi::c_void;

    // dispatch/source.h, dispatch/object.h in the public macOS SDK. The source
    // type is an opaque exported object and its address identifies the type.
    unsafe extern "C" {
        static _dispatch_source_type_memorypressure: u8;
        fn dispatch_source_create(
            source_type: *const u8,
            handle: usize,
            mask: usize,
            queue: *mut c_void,
        ) -> *mut c_void;
        fn dispatch_source_set_event_handler_f(
            source: *mut c_void,
            handler: extern "C" fn(*mut c_void),
        );
        fn dispatch_source_get_data(source: *mut c_void) -> usize;
        fn dispatch_set_context(source: *mut c_void, context: *mut c_void);
        fn dispatch_activate(source: *mut c_void);
    }

    extern "C" fn observe(source: *mut c_void) {
        // SAFETY: the installed context is the source. It is retained for the
        // life of the process and get_data is called only by its event handler.
        let flags = unsafe { dispatch_source_get_data(source) };
        if let Some(pressure) = Pressure::from_flags(flags) {
            // A dispatch source serializes its own handlers. Only this callback
            // writes the snapshot, so no event can interleave these operations.
            let sample = current_pressure().record(pressure);
            OBSERVED.store(sample.0, Ordering::Relaxed);
            if pressure >= Pressure::Warning
                && let Some(tx) = CACHE_WAKE.get()
            {
                let _ = tx.try_send(());
            }
        }
    }

    // SAFETY: the SDK requires zero handle and the normal, warning and critical
    // flags. Null requests the default global queue. Context is set before
    // the handler captures it, and activation happens after both are configured.
    unsafe {
        let source = dispatch_source_create(
            &raw const _dispatch_source_type_memorypressure,
            0,
            0x01 | 0x02 | 0x04,
            std::ptr::null_mut(),
        );
        if source.is_null() {
            return false;
        }
        // Process-wide observer, initialized once. Holding the source does not
        // hold any guest engine, memory map, or application-owned context.
        dispatch_set_context(source, source);
        dispatch_source_set_event_handler_f(source, observe);
        dispatch_activate(source);
    }
    true
}

#[cfg(not(target_os = "macos"))]
fn install_source() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dbt_pressure_flags_keep_the_strongest_delivery() {
        for (flags, expected) in [
            (0, None),
            (0x80, None),
            (1, Some(Pressure::Normal)),
            (2, Some(Pressure::Warning)),
            (3, Some(Pressure::Warning)),
            (4, Some(Pressure::Critical)),
            (7, Some(Pressure::Critical)),
        ] {
            assert_eq!(Pressure::from_flags(flags), expected);
        }
    }

    #[test]
    fn dbt_pressure_pending_alerts_are_applied_before_recovery() {
        let start = Instant::now();
        let empty = PressureSample::default();
        let mut policy = CachePressure::new(empty);
        let cap = 32 * MIB;
        assert_eq!(policy.adjust(empty, cap, || start), None);
        let warn_and_normal = empty.record(Pressure::Warning).record(Pressure::Normal);
        assert_eq!(
            policy.adjust(warn_and_normal, cap, || start),
            Some(CacheAdjustment {
                pressure: Pressure::Warning,
                publication_limit: 16 * MIB,
                reclaim: true,
            })
        );
        assert_eq!(policy.adjust(warn_and_normal, cap, || start), None);
        let critical_and_normal = warn_and_normal
            .record(Pressure::Critical)
            .record(Pressure::Normal);
        assert_eq!(
            policy.adjust(critical_and_normal, cap, || start + RECOVERY),
            Some(CacheAdjustment {
                pressure: Pressure::Critical,
                publication_limit: 8 * MIB,
                reclaim: true,
            })
        );
        let resumed = start + RECOVERY;
        assert_eq!(policy.adjust(critical_and_normal, cap, || resumed), None);
        assert_eq!(
            policy.adjust(critical_and_normal, cap, || resumed + RECOVERY
                - Duration::from_secs(1)),
            None
        );
        assert_eq!(
            policy.adjust(critical_and_normal, cap, || resumed + RECOVERY),
            Some(CacheAdjustment {
                pressure: Pressure::Normal,
                publication_limit: cap,
                reclaim: false,
            })
        );
    }

    #[test]
    fn dbt_pressure_fresh_warning_restarts_the_recovery_interval() {
        let start = Instant::now();
        let empty = PressureSample::default();
        let mut policy = CachePressure::new(empty);
        let cap = 16 * MIB;
        let warning = empty.record(Pressure::Warning);
        let normal = warning.record(Pressure::Normal);
        assert!(policy.adjust(warning, cap, || start).is_some());
        assert_eq!(policy.adjust(normal, cap, || start), None);

        let repeated = normal.record(Pressure::Warning).record(Pressure::Normal);
        let before_recovery = start + RECOVERY - Duration::from_secs(1);
        assert_eq!(policy.adjust(repeated, cap, || before_recovery), None);
        assert_eq!(policy.adjust(repeated, cap, || start + RECOVERY), None);
        let recovery = policy
            .adjust(repeated, cap, || start + 2 * RECOVERY)
            .unwrap();
        assert_eq!(recovery.pressure, Pressure::Normal);
        assert!(!recovery.reclaim);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn dbt_pressure_installs_one_native_observer() {
        assert!(watch_host_pressure());
        assert!(watch_host_pressure());
    }

    #[test]
    fn jit_override_accepts_the_full_arena_ceiling_and_refuses_out_of_range() {
        assert_eq!(normalized_jit_override("1"), Some(1));
        assert_eq!(normalized_jit_override("256"), Some(256));
        assert_eq!(normalized_jit_override("1024"), Some(1024));
        for refused in ["0", "1025", "999999", "-1", "x", ""] {
            assert_eq!(normalized_jit_override(refused), None, "{refused}");
        }
    }
}
