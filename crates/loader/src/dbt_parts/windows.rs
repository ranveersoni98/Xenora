// SPDX-License-Identifier: GPL-3.0-or-later

//! Direct scheduler diagnostics. Each worker merges once, after its last slice.
use super::{GuestAccess, GuestMemory};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum Source {
    Import(u64),
    DenseFallback(u64),
    Host(u64),
    InstructionRetry,
    DecodeFault,
    ExecutionExit,
    ThreadNotification,
    WorkerExit,
}

#[derive(Default)]
struct Stats {
    windows: u64,
    ok: u64,
    retries: u64,
    wait: Duration,
    hold: Duration,
}

type Rows = HashMap<Source, Stats>;
impl Stats {
    fn record<T, E>(&mut self, result: &Option<Result<T, E>>, wait: Duration, hold: Duration) {
        self.windows += u64::from(result.is_some());
        self.ok += u64::from(matches!(result, Some(Ok(_))));
        self.retries += u64::from(result.is_none());
        self.wait += wait;
        self.hold += hold;
    }
}

thread_local! {
    static LOCAL: RefCell<Option<Rows>> = const { RefCell::new(None) };
}

#[derive(Default)]
pub(crate) struct Report(Mutex<Rows>);

impl Report {
    pub(crate) fn from_env() -> Option<Arc<Self>> {
        (std::env::var_os("XENORA_SERVICE_WINDOWS").as_deref() == Some("1".as_ref()))
            .then(Arc::default)
    }

    pub(crate) fn attach(&self) -> Worker<'_> {
        let previous = LOCAL.replace(Some(Rows::new()));
        Worker {
            report: self,
            previous,
        }
    }

    pub(crate) fn print(&self, registry: Option<&crate::imports::ImportRegistry>) {
        let totals = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<_> = totals.iter().collect();
        rows.sort_unstable_by_key(|&(source, stats)| (std::cmp::Reverse(stats.windows), *source));
        eprintln!(
            "[service-windows] rows={} wait_includes_retries=true",
            rows.len()
        );
        for (source, stats) in rows {
            let label = match *source {
                Source::Import(rip) | Source::DenseFallback(rip) => registry
                    .and_then(|r| r.trampoline_label(rip))
                    .unwrap_or_else(|| format!("sentinel-or-unresolved@{rip:#x}")),
                Source::Host(rip) => format!("host@{rip:#x}"),
                _ => String::from("-"),
            };
            eprintln!(
                "[service-windows] source={source:?} service={label} windows={} ok={} retries={} wait_ns={} hold_ns={}",
                stats.windows,
                stats.ok,
                stats.retries,
                stats.wait.as_nanos(),
                stats.hold.as_nanos()
            );
        }
    }
}

pub(crate) struct Worker<'a> {
    report: &'a Report,
    previous: Option<Rows>,
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        let Some(rows) = LOCAL.replace(self.previous.take()) else {
            return;
        };
        let mut totals = self.report.0.lock().unwrap_or_else(|e| e.into_inner());
        for (source, row) in rows {
            let total = totals.entry(source).or_default();
            total.windows += row.windows;
            total.ok += row.ok;
            total.retries += row.retries;
            total.wait += row.wait;
            total.hold += row.hold;
        }
    }
}

impl GuestAccess<'_> {
    /// Time the gate request to callback entry, then the callback body alone.
    /// Record after release. A guest yield or fault still consumed a window.
    pub(crate) fn measured_exclusive<T, E>(
        &mut self,
        source: Source,
        run: impl FnOnce(&mut GuestMemory) -> Result<T, E>,
    ) -> Option<Result<T, E>> {
        if matches!(self, Self::Exclusive(_)) || !LOCAL.with_borrow(Option::is_some) {
            return self.with_exclusive(run);
        }
        let start = Instant::now();
        let mut timing = None;
        let result = self.with_exclusive(|memory| {
            let entered = Instant::now();
            let result = run(memory);
            timing = Some((entered.duration_since(start), entered.elapsed()));
            result
        });
        let (wait, hold) = timing.unwrap_or_else(|| (start.elapsed(), Duration::ZERO));
        LOCAL.with_borrow_mut(|local| {
            if let Some(rows) = local {
                rows.entry(source).or_default().record(&result, wait, hold);
            }
        });
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn already_exclusive_memory_preserves_errors_without_counting_a_pause() {
        let report = Report::default();
        let worker = report.attach();
        let mut memory = GuestMemory::new();
        let mut access = GuestAccess::Exclusive(&mut memory);
        let result = access.measured_exclusive(Source::Host(42), |_| Err::<(), _>("fault"));
        assert_eq!(result, Some(Err("fault")));
        drop(worker);
        assert!(report.0.lock().unwrap().is_empty());
    }

    #[test]
    fn retries_only_add_wait_and_faults_still_hold_windows() {
        let mut row = Stats::default();
        let tick = Duration::from_nanos(1);
        row.record::<(), ()>(&None, tick * 7, Duration::ZERO);
        row.record::<(), ()>(&Some(Err(())), tick * 3, tick * 5);
        row.record::<(), ()>(&Some(Ok(())), tick, tick * 2);
        assert_eq!((row.windows, row.ok, row.retries), (2, 1, 1));
        assert_eq!((row.wait, row.hold), (tick * 11, tick * 7));
    }

    #[test]
    fn worker_totals_separate_instruction_retries_from_imports() {
        let report = Report::default();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let _worker = report.attach();
                    LOCAL.with_borrow_mut(|local| {
                        let rows = local.as_mut().unwrap();
                        rows.entry(Source::Import(42)).or_default().windows = 3;
                        rows.entry(Source::InstructionRetry).or_default().windows = 1;
                    });
                });
            }
        });
        let totals = report.0.lock().unwrap();
        assert_eq!(totals[&Source::Import(42)].windows, 6);
        assert_eq!(totals[&Source::InstructionRetry].windows, 2);
    }
}
