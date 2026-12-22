// SPDX-License-Identifier: GPL-3.0-or-later

//! Energy-aware background maintenance, modelled on
//! `NSBackgroundActivityScheduler`.
//!
//! # What the platform provides
//!
//! `NSBackgroundActivityScheduler` (macOS 10.10+, unavailable on iOS, watchOS
//! and tvOS) is Foundation's interface to the XPC Activity API. An activity is
//! identified by a reverse-DNS string that stays constant across launches;
//! `interval` is the suggested gap between invocations, `tolerance` widens the
//! nominal fire date (its default is half the interval), and `repeats`
//! reschedules the activity after each run. `scheduleWithBlock:` invokes the
//! block on a serial background queue and passes a completion handler that
//! must be called with `Finished` or `Deferred`; failing to call it stops
//! rescheduling. While the block runs, `shouldDefer` reports that system
//! conditions changed (Apple's example: the Mac was unplugged and now runs on
//! battery), and the block should wrap up, save its state and complete with
//! `Deferred`. `invalidate` stops future invocations but lets a running block
//! finish. Apple's guidance is to use it for deferrable work whose interval is
//! tens of minutes or more.
//! <https://developer.apple.com/documentation/foundation/nsbackgroundactivityscheduler>
//!
//! # Xenora's maintenance work
//!
//! Three kinds of work fit that description, and they differ in how patient
//! they are:
//!
//! - **Shader and pipeline archive saves.** `BinaryArchiveSession`
//!   (`crates/cli/src/runner_graphics.rs:1079`) owns 64 sharded Metal binary
//!   archives (`BINARY_ARCHIVE_SHARDS`,
//!   `crates/cli/src/runner_graphics.rs:1026`). During the run the metal
//!   layer autosaves them on counted intervals
//!   (`crates/metal/src/archive.rs:434` and `:468`), and
//!   `crates/cli/src/runner_graphics.rs:1223` runs an idle-expiry thread that
//!   trims them. The finish-time save (`save_if_dirty`,
//!   `crates/cli/src/runner_graphics.rs:1264`, guarded exactly-once by
//!   `archive_save_attempt_due`, `:1052`) is *not* deferrable: it must run
//!   before exit or the harvested work is lost.
//! - **PSO-cache autosave.** The same session writes its shards under the
//!   `pso-cache` directory (`crates/cli/src/runner_graphics.rs:1155`). The
//!   autosave trigger is a count of harvested functions, not wall time, and
//!   its interval is seconds, not tens of minutes.
//! - **Log rotation.** No rotation exists in the tree today. The log-like
//!   artifacts are the drawn-pipeline manifest
//!   (`crates/cli/src/runner_graphics.rs:1238`), the atomically replaced drawn
//!   summary (`:1372`) and the session journal path
//!   (`crates/cli/src/bin/xenora-session/session.rs:22`). Rotation is a
//!   genuinely deferrable, low-value, unbounded-growth job - exactly the kind
//!   the scheduler is for.
//!
//! # Verdict
//!
//! Adopt `NSBackgroundActivityScheduler` only for the patient, coalescible
//! maintenance (log rotation, archive-directory eviction, a periodic
//! save-if-dirty during a long run), and keep it out of the short-interval
//! autosave path and the synchronous finish/`Drop` save. It is a macOS host
//! facility: it changes nothing about guest execution, and it must never run
//! maintenance on the guest or GPU encode thread.
//!
//! # What this module is
//!
//! The scheduler-independent half: a pure [`MaintenanceRegistry`] that decides
//! *when* a maintenance task is due, coalesces every due task into one
//! activity invocation, hands the invocation to a completion callback, and
//! answers the `shouldDefer` question from a [`PowerConditions`] snapshot and
//! a [`DeferPolicy`]. Time is a [`Duration`] since any fixed monotonic origin,
//! so the state machine is deterministic and unit-tested with a fake clock -
//! no clock, lock or platform framework of its own.
//!
//! # Platform layer
//!
//! The Objective-C object stays out of this module. The adapter would be a
//! `#[cfg(all(target_arch = "aarch64", target_os = "macos"))]` section of this
//! module that owns one `NSBackgroundActivityScheduler` per
//! [`MaintenanceKind`], calls [`MaintenanceRegistry::poll`] from its block,
//! runs the due tasks off the guest thread, and completes with
//! [`ActivityResult`]. It needs the `NSBackgroundActivityScheduler` feature of
//! `objc2-foundation`, which `crates/cli/Cargo.toml:30` does not enable today,
//! and a caller on the maintenance thread - the existing archive-expiry thread
//! at `crates/cli/src/runner_graphics.rs:1223` is the natural owner.
//! [`PowerConditions`] is filled from the platform layer's existing
//! [`crate::low_power_mode::PowerSnapshot`] sampling; battery percentage is the
//! one field that snapshot does not carry. Because nothing here links
//! Foundation, the registry also builds and tests on non-Apple hosts.

use std::time::Duration;

pub use crate::low_power_mode::PowerSource;

/// Divisor applied to an interval to get its default tolerance, matching
/// `NSBackgroundActivityScheduler`'s "default is half the interval".
pub const DEFAULT_TOLERANCE_DIVISOR: u32 = 2;

/// How long a deferred activity waits before it is due again.
///
/// The platform picks its own optimal time; the registry needs a bound that is
/// short enough to notice the Mac being plugged in and long enough not to spin.
/// A deferred task retries at `min(interval, DEFER_RETRY)`.
pub const DEFER_RETRY: Duration = Duration::from_secs(5 * 60);

/// One class of host maintenance work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MaintenanceKind {
    /// Persist harvested pipeline and shader binary archives.
    ShaderArchiveSave,
    /// Flush the prepared-pipeline caches behind the `pso-cache` directory.
    PsoCacheAutosave,
    /// Bound the on-disk logs, manifests and summaries.
    LogRotation,
}

impl MaintenanceKind {
    /// Every kind, in registry priority order.
    pub const ALL: [MaintenanceKind; 3] = [
        MaintenanceKind::ShaderArchiveSave,
        MaintenanceKind::PsoCacheAutosave,
        MaintenanceKind::LogRotation,
    ];

    /// The reverse-DNS identifier the platform scheduler tracks.
    ///
    /// It must stay constant across launches, so it names the work, never the
    /// process or the machine.
    pub const fn identifier(self) -> &'static str {
        match self {
            MaintenanceKind::ShaderArchiveSave => "com.xenora.maintenance.shader-archive-save",
            MaintenanceKind::PsoCacheAutosave => "com.xenora.maintenance.pso-cache-autosave",
            MaintenanceKind::LogRotation => "com.xenora.maintenance.log-rotation",
        }
    }

    /// Xenora's default interval for the kind.
    ///
    /// These are local policy, not Apple limits: Apple only recommends
    /// intervals of tens of minutes or more for this scheduler.
    pub const fn default_interval(self) -> Duration {
        match self {
            MaintenanceKind::ShaderArchiveSave => Duration::from_secs(30 * 60),
            MaintenanceKind::PsoCacheAutosave => Duration::from_secs(10 * 60),
            MaintenanceKind::LogRotation => Duration::from_secs(60 * 60),
        }
    }

    /// How much energy one run may cost.
    pub const fn energy_class(self) -> EnergyClass {
        match self {
            // Truncating or renaming files is cheap and keeps the disk bounded;
            // it must not be postponed indefinitely on battery.
            MaintenanceKind::LogRotation => EnergyClass::Cheap,
            // Serializing archives rewrites whole shard files.
            MaintenanceKind::ShaderArchiveSave | MaintenanceKind::PsoCacheAutosave => {
                EnergyClass::Expensive
            }
        }
    }

    /// Coalescing order inside one activity: lower runs first.
    pub const fn priority(self) -> u8 {
        match self {
            MaintenanceKind::ShaderArchiveSave => 0,
            MaintenanceKind::PsoCacheAutosave => 1,
            MaintenanceKind::LogRotation => 2,
        }
    }
}

/// Whether a task is cheap enough to run on any power source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnergyClass {
    /// Negligible energy: never deferred for power reasons.
    Cheap,
    /// Whole-file rewrites or comparable work: deferred by policy.
    Expensive,
}

/// One maintenance task's schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaintenanceTask {
    /// What the task maintains.
    pub kind: MaintenanceKind,
    /// Suggested time between invocations.
    pub interval: Duration,
    /// Grace window around the nominal fire time.
    pub tolerance: Duration,
    /// Whether the task is scheduled again after each run.
    pub repeats: bool,
    /// Energy cost used by the defer policy.
    pub energy: EnergyClass,
}

impl MaintenanceTask {
    /// A repeating task for `kind` with Xenora's defaults.
    pub fn new(kind: MaintenanceKind) -> Self {
        let interval = kind.default_interval();
        MaintenanceTask {
            kind,
            interval,
            tolerance: interval / DEFAULT_TOLERANCE_DIVISOR,
            repeats: true,
            energy: kind.energy_class(),
        }
    }

    /// The same task with `interval`, and tolerance recomputed to half of it
    /// unless a later [`MaintenanceTask::with_tolerance`] overrides it.
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self.tolerance = interval / DEFAULT_TOLERANCE_DIVISOR;
        self
    }

    /// The same task with an explicit tolerance.
    pub fn with_tolerance(mut self, tolerance: Duration) -> Self {
        self.tolerance = tolerance;
        self
    }

    /// The same task scheduled once: it retires after its first `Finished`.
    pub fn once(mut self) -> Self {
        self.repeats = false;
        self
    }
}

/// A snapshot of the conditions `shouldDefer` is asked about.
///
/// The platform layer fills this; the registry never samples it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerConditions {
    /// Current power source.
    pub source: PowerSource,
    /// macOS Low Power Mode.
    pub low_power_mode: bool,
    /// Battery charge, when known.
    pub battery_percent: Option<u8>,
}

/// When expensive maintenance should give way to the system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeferPolicy {
    /// Defer on battery even outside Low Power Mode.
    pub defer_on_battery: bool,
    /// Defer on battery while Low Power Mode is on.
    pub defer_in_low_power: bool,
    /// Defer when the battery is at or below this percentage.
    pub battery_floor_percent: Option<u8>,
    /// Defer when the power source is unknown.
    pub defer_when_unknown: bool,
}

impl Default for DeferPolicy {
    /// Run on AC and on a healthy battery; defer in Low Power Mode or below
    /// 20 percent; trust an unknown source (maintenance is still deferrable
    /// by the platform scheduler itself).
    fn default() -> Self {
        DeferPolicy {
            defer_on_battery: false,
            defer_in_low_power: true,
            battery_floor_percent: Some(20),
            defer_when_unknown: false,
        }
    }
}

/// Whether `energy`-class work should be deferred under `power` and `policy`.
///
/// Cheap work is never deferred: bounding the disk matters on battery too.
/// Expensive work is never deferred on AC; on battery it follows the policy.
pub fn should_defer(energy: EnergyClass, power: &PowerConditions, policy: &DeferPolicy) -> bool {
    if energy == EnergyClass::Cheap {
        return false;
    }
    match power.source {
        PowerSource::Ac => false,
        PowerSource::Unknown => policy.defer_when_unknown,
        PowerSource::Battery => {
            policy.defer_on_battery
                || (policy.defer_in_low_power && power.low_power_mode)
                || policy
                    .battery_floor_percent
                    .zip(power.battery_percent)
                    .is_some_and(|(floor, percent)| percent <= floor)
        }
    }
}

/// How one activity invocation ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityResult {
    /// The work ran to completion; a repeating task is rescheduled.
    Finished,
    /// Conditions changed; the task is rescheduled for a better time.
    Deferred,
}

/// Identity of one activity invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RunId(u64);

impl RunId {
    /// The raw value, for logs.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// One coalesced invocation handed to the maintenance thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityRun {
    id: RunId,
    tasks: Vec<MaintenanceKind>,
    energy: EnergyClass,
    deferred: bool,
}

impl ActivityRun {
    /// Identity the completion callback must pass back.
    pub fn id(&self) -> RunId {
        self.id
    }

    /// The tasks coalesced into this one invocation, in run order.
    pub fn tasks(&self) -> &[MaintenanceKind] {
        &self.tasks
    }

    /// The most expensive energy class in the run.
    pub fn energy(&self) -> EnergyClass {
        self.energy
    }

    /// Whether the power policy already says to defer this run.
    ///
    /// A deferred run must still be completed, with [`ActivityResult::Deferred`].
    pub fn is_deferred(&self) -> bool {
        self.deferred
    }

    /// Whether the maintenance work should actually run.
    pub fn should_run(&self) -> bool {
        !self.deferred
    }

    /// Re-asks the defer question mid-run, for a long task.
    pub fn should_defer_now(&self, power: &PowerConditions, policy: &DeferPolicy) -> bool {
        should_defer(self.energy, power, policy)
    }
}

/// The record a completion callback receives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    /// The invocation that completed.
    pub run: RunId,
    /// How it ended.
    pub result: ActivityResult,
    /// The tasks it covered.
    pub tasks: Vec<MaintenanceKind>,
    /// When it completed, on the registry's clock.
    pub at: Duration,
}

/// Observed state of one registered task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskStats {
    /// When it is next due.
    pub due: Duration,
    /// Completed runs.
    pub runs: u64,
    /// Runs that ended deferred.
    pub deferrals: u64,
}

struct Scheduled {
    task: MaintenanceTask,
    due: Duration,
    runs: u64,
    deferrals: u64,
}

struct InFlight {
    id: RunId,
    tasks: Vec<MaintenanceKind>,
}

/// Called once per completed activity, after the registry state is updated.
type CompletionHandler = Box<dyn FnMut(&Completion)>;

/// The set of maintenance tasks and the one activity currently running.
///
/// At most one activity runs at a time, exactly like one serial scheduler
/// queue: every task that is due is coalesced into that activity, and a task
/// that becomes due while it runs joins the next one. Every [`poll`] result
/// must be completed, including a deferred one, or the registry stays busy -
/// the same contract as failing to call the platform completion handler.
///
/// [`poll`]: MaintenanceRegistry::poll
#[derive(Default)]
pub struct MaintenanceRegistry {
    tasks: Vec<Scheduled>,
    in_flight: Option<InFlight>,
    next_run: u64,
    policy: DeferPolicy,
    handler: Option<CompletionHandler>,
}

impl MaintenanceRegistry {
    /// An empty registry with the default defer policy.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `task`, due at `now`, unless its kind is already present.
    ///
    /// Returns whether it was registered. One kind has one schedule.
    pub fn register(&mut self, task: MaintenanceTask, now: Duration) -> bool {
        if self.tasks.iter().any(|entry| entry.task.kind == task.kind) {
            return false;
        }
        self.tasks.push(Scheduled {
            task,
            due: now,
            runs: 0,
            deferrals: 0,
        });
        self.tasks
            .sort_by_key(|entry| (entry.task.kind.priority(), entry.task.kind));
        true
    }

    /// Replaces the defer policy.
    pub fn set_policy(&mut self, policy: DeferPolicy) {
        self.policy = policy;
    }

    /// Installs the completion callback, replacing any previous one.
    ///
    /// It is called after the registry state is updated, with one
    /// [`Completion`] per completed invocation.
    pub fn set_completion_handler(&mut self, handler: impl FnMut(&Completion) + 'static) {
        self.handler = Some(Box::new(handler));
    }

    /// The registered tasks, in priority order.
    pub fn tasks(&self) -> impl Iterator<Item = MaintenanceTask> + '_ {
        self.tasks.iter().map(|entry| entry.task)
    }

    /// When the earliest task is due, if any is registered.
    pub fn next_due(&self) -> Option<Duration> {
        self.tasks.iter().map(|entry| entry.due).min()
    }

    /// The running activity, if any.
    pub fn in_flight(&self) -> Option<RunId> {
        self.in_flight.as_ref().map(|run| run.id)
    }

    /// State of the task of `kind`, if registered.
    pub fn stats(&self, kind: MaintenanceKind) -> Option<TaskStats> {
        self.tasks
            .iter()
            .find(|entry| entry.task.kind == kind)
            .map(|entry| TaskStats {
                due: entry.due,
                runs: entry.runs,
                deferrals: entry.deferrals,
            })
    }

    /// Starts one activity covering every task due at `now`, or returns
    /// `None` when none is due or one is already running.
    ///
    /// The returned run is marked deferred when [`should_defer`] says so; the
    /// caller then completes it with [`ActivityResult::Deferred`] instead of
    /// doing the work.
    pub fn poll(&mut self, now: Duration, power: &PowerConditions) -> Option<ActivityRun> {
        if self.in_flight.is_some() {
            return None;
        }
        let mut tasks: Vec<MaintenanceKind> = self
            .tasks
            .iter()
            .filter(|entry| entry.due <= now)
            .map(|entry| entry.task.kind)
            .collect();
        if tasks.is_empty() {
            return None;
        }
        tasks.sort_by_key(|kind| (kind.priority(), *kind));
        let energy = if tasks
            .iter()
            .any(|kind| kind.energy_class() == EnergyClass::Expensive)
        {
            EnergyClass::Expensive
        } else {
            EnergyClass::Cheap
        };
        let deferred = should_defer(energy, power, &self.policy);
        let id = RunId(self.next_run);
        self.next_run = self.next_run.wrapping_add(1);
        self.in_flight = Some(InFlight {
            id,
            tasks: tasks.clone(),
        });
        Some(ActivityRun {
            id,
            tasks,
            energy,
            deferred,
        })
    }

    /// Records how run `id` ended and reschedules its tasks.
    ///
    /// A stale or unknown `id` is ignored and returns `None`; the current run
    /// is left untouched. On `Finished`, a repeating task is due one interval
    /// later and a one-shot task retires. On `Deferred`, every task stays and
    /// is due at `min(interval, DEFER_RETRY)`.
    pub fn complete(
        &mut self,
        id: RunId,
        result: ActivityResult,
        now: Duration,
    ) -> Option<Completion> {
        if self.in_flight.as_ref()?.id != id {
            return None;
        }
        let run = self.in_flight.take()?;
        for kind in &run.tasks {
            let Some(index) = self.tasks.iter().position(|entry| entry.task.kind == *kind) else {
                continue;
            };
            let retire = {
                let entry = &mut self.tasks[index];
                match result {
                    ActivityResult::Finished => {
                        entry.runs += 1;
                        if entry.task.repeats {
                            entry.due = now.saturating_add(entry.task.interval);
                            false
                        } else {
                            true
                        }
                    }
                    ActivityResult::Deferred => {
                        entry.deferrals += 1;
                        entry.due = now.saturating_add(entry.task.interval.min(DEFER_RETRY));
                        false
                    }
                }
            };
            if retire {
                self.tasks.remove(index);
            }
        }
        let completion = Completion {
            run: id,
            result,
            tasks: run.tasks,
            at: now,
        };
        if let Some(handler) = self.handler.as_mut() {
            handler(&completion);
        }
        Some(completion)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A clock the test advances by hand.
    struct FakeClock {
        now: Duration,
    }

    impl FakeClock {
        fn new() -> Self {
            FakeClock {
                now: Duration::ZERO,
            }
        }

        fn now(&self) -> Duration {
            self.now
        }

        fn advance(&mut self, by: Duration) {
            self.now = self.now.saturating_add(by);
        }
    }

    fn power(
        source: PowerSource,
        low_power_mode: bool,
        battery_percent: Option<u8>,
    ) -> PowerConditions {
        PowerConditions {
            source,
            low_power_mode,
            battery_percent,
        }
    }

    fn minutes(count: u64) -> Duration {
        Duration::from_secs(count * 60)
    }

    #[test]
    fn defaults_match_the_scheduler_shape() {
        let task = MaintenanceTask::new(MaintenanceKind::ShaderArchiveSave);
        assert_eq!(task.interval, minutes(30));
        assert_eq!(task.tolerance, task.interval / DEFAULT_TOLERANCE_DIVISOR);
        assert!(task.repeats);
        assert_eq!(task.energy, EnergyClass::Expensive);
        assert_eq!(
            MaintenanceKind::LogRotation.energy_class(),
            EnergyClass::Cheap
        );
        assert_eq!(
            MaintenanceKind::LogRotation.identifier(),
            "com.xenora.maintenance.log-rotation"
        );
        assert!(
            !MaintenanceTask::new(MaintenanceKind::LogRotation)
                .once()
                .repeats
        );
    }

    #[test]
    fn due_tasks_coalesce_into_one_run() {
        let mut registry = MaintenanceRegistry::new();
        let mut clock = FakeClock::new();
        for kind in MaintenanceKind::ALL {
            assert!(registry.register(MaintenanceTask::new(kind), clock.now()));
        }
        assert!(
            !registry.register(
                MaintenanceTask::new(MaintenanceKind::LogRotation),
                clock.now()
            ),
            "a kind has one schedule"
        );
        clock.advance(minutes(60));
        let run = registry.poll(clock.now(), &power(PowerSource::Ac, false, Some(100)));
        let run = run.expect("all three tasks are due");
        assert_eq!(run.tasks(), &MaintenanceKind::ALL);
        assert!(!run.is_deferred());
        assert!(run.should_run());
        assert_eq!(registry.in_flight(), Some(run.id()));
        assert!(
            registry
                .poll(clock.now(), &power(PowerSource::Ac, false, Some(100)))
                .is_none(),
            "one activity at a time"
        );
        assert!(
            registry
                .complete(run.id(), ActivityResult::Finished, clock.now())
                .is_some()
        );
        assert_eq!(registry.next_due(), Some(minutes(70)));
    }

    #[test]
    fn task_due_during_a_run_joins_the_next() {
        let mut registry = MaintenanceRegistry::new();
        let mut clock = FakeClock::new();
        registry.register(
            MaintenanceTask::new(MaintenanceKind::PsoCacheAutosave),
            clock.now(),
        );
        registry.register(
            MaintenanceTask::new(MaintenanceKind::LogRotation),
            clock.now(),
        );
        let ac = power(PowerSource::Ac, false, Some(100));

        // Drain the initial dues (both registered at t=0): pso is next due at
        // 10 minutes, log at 60.
        let initial = registry
            .poll(clock.now(), &ac)
            .expect("both are due at t=0");
        assert_eq!(
            initial.tasks(),
            &[
                MaintenanceKind::PsoCacheAutosave,
                MaintenanceKind::LogRotation
            ]
        );
        registry.complete(initial.id(), ActivityResult::Finished, clock.now());

        clock.advance(minutes(10));
        let first = registry.poll(clock.now(), &ac).expect("pso is due");
        assert_eq!(first.tasks(), &[MaintenanceKind::PsoCacheAutosave]);

        clock.advance(minutes(50));
        assert!(
            registry.poll(clock.now(), &ac).is_none(),
            "log became due while pso runs, but the activity is busy"
        );
        registry.complete(first.id(), ActivityResult::Finished, clock.now());

        let second = registry.poll(clock.now(), &ac).expect("log is due now");
        assert_eq!(second.tasks(), &[MaintenanceKind::LogRotation]);
        registry.complete(second.id(), ActivityResult::Finished, clock.now());
    }

    #[test]
    fn completion_handler_sees_each_outcome() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let mut registry = MaintenanceRegistry::new();
        let recorder = Rc::clone(&seen);
        registry.set_completion_handler(move |completion: &Completion| {
            recorder
                .borrow_mut()
                .push((completion.result, completion.tasks.clone()));
        });
        let mut clock = FakeClock::new();
        let ac = power(PowerSource::Ac, false, Some(100));
        registry.register(
            MaintenanceTask::new(MaintenanceKind::PsoCacheAutosave),
            clock.now(),
        );

        clock.advance(minutes(10));
        let run = registry.poll(clock.now(), &ac).unwrap();
        registry.complete(run.id(), ActivityResult::Finished, clock.now());
        clock.advance(minutes(10));
        let run = registry.poll(clock.now(), &ac).unwrap();
        registry.complete(run.id(), ActivityResult::Deferred, clock.now());

        assert_eq!(
            *seen.borrow(),
            vec![
                (
                    ActivityResult::Finished,
                    vec![MaintenanceKind::PsoCacheAutosave]
                ),
                (
                    ActivityResult::Deferred,
                    vec![MaintenanceKind::PsoCacheAutosave]
                ),
            ]
        );
    }

    #[test]
    fn battery_low_power_defers_then_retries_sooner() {
        let mut registry = MaintenanceRegistry::new();
        let mut clock = FakeClock::new();
        registry.register(
            MaintenanceTask::new(MaintenanceKind::ShaderArchiveSave),
            clock.now(),
        );
        let low_power_battery = power(PowerSource::Battery, true, Some(80));

        clock.advance(minutes(30));
        let run = registry.poll(clock.now(), &low_power_battery).unwrap();
        assert!(run.is_deferred());
        assert!(!run.should_run());
        assert!(run.should_defer_now(&low_power_battery, &DeferPolicy::default()));

        let completion = registry
            .complete(run.id(), ActivityResult::Deferred, clock.now())
            .unwrap();
        assert_eq!(completion.result, ActivityResult::Deferred);
        let stats = registry.stats(MaintenanceKind::ShaderArchiveSave).unwrap();
        assert_eq!((stats.runs, stats.deferrals), (0, 1));
        assert_eq!(
            registry.next_due(),
            Some(clock.now() + DEFER_RETRY),
            "retry is bounded by DEFER_RETRY, not the 30 minute interval"
        );

        clock.advance(DEFER_RETRY);
        let run = registry
            .poll(clock.now(), &power(PowerSource::Ac, false, Some(80)))
            .unwrap();
        assert!(!run.is_deferred());
        registry.complete(run.id(), ActivityResult::Finished, clock.now());
        assert_eq!(
            registry
                .stats(MaintenanceKind::ShaderArchiveSave)
                .unwrap()
                .runs,
            1
        );
    }

    #[test]
    fn defer_policy_table() {
        let policy = DeferPolicy::default();
        let ac = power(PowerSource::Ac, true, Some(5));
        let battery = power(PowerSource::Battery, false, Some(80));
        let low_power = power(PowerSource::Battery, true, Some(80));
        let empty = power(PowerSource::Battery, false, Some(10));
        let unknown = power(PowerSource::Unknown, false, None);

        assert!(!should_defer(EnergyClass::Expensive, &ac, &policy));
        assert!(!should_defer(EnergyClass::Expensive, &battery, &policy));
        assert!(should_defer(EnergyClass::Expensive, &low_power, &policy));
        assert!(should_defer(EnergyClass::Expensive, &empty, &policy));
        assert!(
            !should_defer(EnergyClass::Cheap, &low_power, &policy),
            "cheap work always runs"
        );
        assert!(!should_defer(EnergyClass::Expensive, &unknown, &policy));

        let cautious = DeferPolicy {
            defer_on_battery: true,
            defer_when_unknown: true,
            ..policy
        };
        assert!(should_defer(EnergyClass::Expensive, &battery, &cautious));
        assert!(should_defer(EnergyClass::Expensive, &unknown, &cautious));
    }

    #[test]
    fn non_repeating_task_retires_after_finish() {
        let mut registry = MaintenanceRegistry::new();
        let mut clock = FakeClock::new();
        registry.register(
            MaintenanceTask::new(MaintenanceKind::LogRotation).once(),
            clock.now(),
        );
        clock.advance(minutes(60));
        let run = registry
            .poll(clock.now(), &power(PowerSource::Ac, false, None))
            .unwrap();
        registry.complete(run.id(), ActivityResult::Finished, clock.now());
        assert!(registry.stats(MaintenanceKind::LogRotation).is_none());
        assert_eq!(registry.next_due(), None);
        assert!(
            registry
                .poll(clock.now(), &power(PowerSource::Ac, false, None))
                .is_none()
        );
    }

    #[test]
    fn stale_completion_is_ignored() {
        let mut registry = MaintenanceRegistry::new();
        let mut clock = FakeClock::new();
        let ac = power(PowerSource::Ac, false, Some(100));
        registry.register(
            MaintenanceTask::new(MaintenanceKind::PsoCacheAutosave),
            clock.now(),
        );
        clock.advance(minutes(10));
        let first = registry.poll(clock.now(), &ac).unwrap();
        registry.complete(first.id(), ActivityResult::Deferred, clock.now());
        clock.advance(DEFER_RETRY);
        let second = registry.poll(clock.now(), &ac).unwrap();
        assert_ne!(first.id(), second.id());
        assert_eq!(
            registry.complete(first.id(), ActivityResult::Finished, clock.now()),
            None
        );
        assert_eq!(registry.in_flight(), Some(second.id()));
        assert!(
            registry
                .complete(second.id(), ActivityResult::Finished, clock.now())
                .is_some()
        );
    }
}
