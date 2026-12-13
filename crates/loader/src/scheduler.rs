// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic cooperative scheduler for guest threads.
//!
//! One host thread runs one guest thread at a time, in first-in, first-out
//! order, for a bounded number of instructions. The same program, quantum and
//! clock always interleave the same way. Guest threads never run concurrently,
//! so nothing here relies on a guest memory-ordering model.
//!
//! A service that has to wait returns [`ExitReason::GuestBlocked`] with RIP
//! still on its trampoline. The scheduler runs that call again when something it
//! may wait for has changed, oldest waiter first, until it completes.

use crate::cpu::{CpuState, ExecutionResult, ExitReason, Interpreter, Register};
use crate::dbt::DbtEngine;
use crate::graphics::GraphicsContext;
use crate::imports::ImportRegistry;
use crate::memory::GuestMemory;
use crate::services::ServicesState;
use crate::services::threads::{RunState, THREAD_RETURN, ThreadNotification, prepare_worker_exit};
use std::sync::{Arc, Mutex};

/// Default instructions a thread runs before the next one gets a turn.
pub const DEFAULT_QUANTUM: usize = 1024;

/// Why scheduling stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The main thread executed HLT, the synthetic process exit.
    Halted,
    /// Every thread ended.
    AllThreadsExited,
    /// No thread can run and no wait has a deadline.
    Deadlock {
        blocked: Vec<u32>,
        suspended: Vec<u32>,
    },
    BudgetExhausted,
    /// A thread stopped for a reason the guest cannot handle.
    Fault {
        thread: u32,
        reason: ExitReason,
        rip: u64,
    },
}

/// Result of one scheduled run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduleReport {
    pub outcome: Outcome,
    /// Guest instructions and service calls, including repeated waits.
    pub instructions: usize,
    /// Turns given to threads.
    pub turns: usize,
    /// Largest number of guest threads alive at once.
    pub peak_threads: usize,
    /// Main thread state when it last stopped.
    pub main: CpuState,
}

pub struct Scheduler {
    state: Arc<ServicesState>,
    quantum: usize,
    // PHOENIX_CIX_SCHEDULER: diagnostic counters are host-side only.
    cix_trace: bool,
    // PHOENIX_CX_WAIT_SITES: observational, bounded per scheduled run.
    cx_wait_trace: bool,
    cx_wait_sites: Mutex<std::collections::BTreeSet<(u32, u64, u64, u64)>>,
    cix_coalesce: bool,
    // Stall dump: threshold seconds (`XENORA_STALL_S`, 0 = off) and the
    // flat-counter episode state sampled by `cix_snapshot`. Only consulted
    // when `cix_trace` is on, so the detector costs nothing otherwise.
    stall_s: u64,
    stall: Mutex<StallState>,
    cix_steps: Mutex<std::collections::BTreeMap<u32, usize>>,
    interpreter_exit: Mutex<Option<u32>>,
    // PHOENIX_WAKE_GATE: the generation itself lives in the service hooks
    // (`ServicesState::hooks.wake_generation`), bumped directly by
    // condition/address/section wake sites and by this scheduler's pumps.
    // A blocked thread is re-dispatched from `wake` only when the generation
    // differs from the one at its last retry, a wait deadline is due, or no
    // thread can run (forced pass before `idle`, preserving deadlock checks).
    wake_last_tried: Mutex<std::collections::BTreeMap<u32, u64>>,
    // Title-watchdog feeder (see `WatchdogFeedState` below): enabled unless
    // `XENORA_WATCHDOG_FEED=0`. The heartbeat VA itself is resolved per run
    // in `run_with_engine`, gated on the same trap bytes `cix_snapshot`
    // checks, so a different title build never feeds unrelated data.
    watchdog_feeding: bool,
    watchdog_feed: Mutex<WatchdogFeedState>,
}

/// Flat-counter episode tracked across `cix_snapshot` samples for the
/// stall dump. An episode is a run of consecutive snapshots in which the
/// heartbeat advanced while `jobs_flag == 0` and `jobs_outstanding == 0`;
/// any frozen heartbeat, nonzero flag, or nonzero outstanding count ends
/// it. `dumped` makes the dump one-shot per episode.
#[derive(Default)]
struct StallState {
    prev_heartbeat: Option<u64>,
    flat_since: Option<std::time::Instant>,
    flat_heartbeat_start: Option<u64>,
    flat_jobs_word_start: Option<u32>,
    flat_snapshots: usize,
    dumped: bool,
}

/// Counters captured when a stall episode reaches the threshold.
#[derive(Debug)]
struct StallSummary {
    elapsed: std::time::Duration,
    snapshots: usize,
    heartbeat_start: u64,
    heartbeat: u64,
    jobs_outstanding: u32,
    jobs_word: u32,
    jobs_word_start: u32,
    jobs_flag: u8,
}

impl StallState {
    /// Forget the previous sample and any open episode (heartbeat not
    /// readable this snapshot, so advancing cannot be claimed).
    fn reset(&mut self) {
        self.prev_heartbeat = None;
        self.flat_since = None;
        self.flat_heartbeat_start = None;
        self.flat_jobs_word_start = None;
        self.flat_snapshots = 0;
        self.dumped = false;
    }

    /// Record one snapshot. Returns a summary exactly once per episode,
    /// when the flat condition has held for at least `threshold_s`
    /// seconds; a zero threshold disables detection entirely.
    fn observe(
        &mut self,
        now: std::time::Instant,
        heartbeat: u64,
        jobs_outstanding: u32,
        jobs_word: u32,
        jobs_flag: u8,
        threshold_s: u64,
    ) -> Option<StallSummary> {
        let advancing = self.prev_heartbeat.is_some_and(|prev| prev != heartbeat);
        self.prev_heartbeat = Some(heartbeat);
        if threshold_s == 0 || !advancing || jobs_flag != 0 || jobs_outstanding != 0 {
            self.flat_since = None;
            self.flat_heartbeat_start = None;
            self.flat_jobs_word_start = None;
            self.flat_snapshots = 0;
            self.dumped = false;
            return None;
        }
        let (since, heartbeat_start, jobs_word_start) = match self.flat_since {
            Some(since) => {
                self.flat_snapshots += 1;
                (
                    since,
                    self.flat_heartbeat_start.unwrap_or(heartbeat),
                    self.flat_jobs_word_start.unwrap_or(jobs_word),
                )
            }
            None => {
                self.flat_since = Some(now);
                self.flat_heartbeat_start = Some(heartbeat);
                self.flat_jobs_word_start = Some(jobs_word);
                self.flat_snapshots = 1;
                (now, heartbeat, jobs_word)
            }
        };
        let elapsed = now.duration_since(since);
        if self.dumped || elapsed < std::time::Duration::from_secs(threshold_s) {
            return None;
        }
        self.dumped = true;
        Some(StallSummary {
            elapsed,
            snapshots: self.flat_snapshots,
            heartbeat_start,
            heartbeat,
            jobs_outstanding,
            jobs_word,
            jobs_word_start,
            jobs_flag,
        })
    }
}

/// Stall threshold from `XENORA_STALL_S`: default 20s, 0 disables, invalid
/// values fall back to the default. Forced to 0 when the CIX trace (and
/// therefore snapshots) is off, so detection adds no overhead there.
fn parse_stall_threshold_s(cix_trace: bool, raw: Option<&str>) -> u64 {
    if !cix_trace {
        return 0;
    }
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(20)
}

// `os_signpost` (Instruments) intervals for `turn` and the nested
// `pump_graphics` call, gated by the existing scheduler trace flag
// (`cix_trace`, `XENORA_CIX_SCHED_TRACE`, latched in `Scheduler::new`):
// with it off, `begin` short-circuits before any FFI, log creation, or
// id generation. With it on, one process-lifetime log handle (category
// `DynamicTracing`, so `os_signpost_enabled` is true only while
// Instruments records) is cached in a `OnceLock`, and each interval pays
// exactly one `os_signpost_enabled` check at BEGIN; END reuses the
// stored active flag. Turn intervals are strictly serial — one host
// thread runs the `run_with_engine` loop and `pump_graphics` is only
// called from `turn` — so both use `OS_SIGNPOST_ID_EXCLUSIVE` instead of
// generating an id. Targets without the macOS signpost ABI get a no-op
// interval of the same shape.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[used]
static SCHEDULER_SIGNPOST_DSO: u8 = 0;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    fn _os_log_create(
        dso: *mut std::ffi::c_void,
        subsystem: *const std::ffi::c_char,
        category: *const std::ffi::c_char,
    ) -> *mut std::ffi::c_void;
    fn os_signpost_enabled(log: *mut std::ffi::c_void) -> bool;
    fn _os_signpost_emit_with_name_impl(
        dso: *mut std::ffi::c_void,
        log: *mut std::ffi::c_void,
        signpost_type: u8,
        signpost_id: u64,
        name: *const std::ffi::c_char,
        format: *const std::ffi::c_char,
        buf: *mut u8,
        size: u32,
    );
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const SCHEDULER_SIGNPOST_EXCLUSIVE: u64 = 0xEEEE_B0B5_B2B2_EEEE;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const SCHEDULER_SIGNPOST_INTERVAL_BEGIN: u8 = 1;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const SCHEDULER_SIGNPOST_INTERVAL_END: u8 = 2;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn scheduler_signpost_log() -> *mut std::ffi::c_void {
    // Stored as an address: raw pointers are neither `Send` nor `Sync`
    // for the `OnceLock`, while `os_log_t` handles are thread-safe and
    // this one is process-lifetime.
    static LOG: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LOG.get_or_init(|| unsafe {
        _os_log_create(
            &raw const SCHEDULER_SIGNPOST_DSO as *mut std::ffi::c_void,
            c"org.xenora.app".as_ptr(),
            c"DynamicTracing".as_ptr(),
        ) as usize
    }) as *mut std::ffi::c_void
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn scheduler_signpost_emit(signpost_type: u8, name: &std::ffi::CStr) {
    // SAFETY: the log handle is process-lifetime, `name` is a
    // `&'static CStr`, and the empty format carries no arguments. The
    // buffer replicates the SDK macro's no-argument form exactly:
    // `__builtin_os_log_format_buffer_size("")` is 2 and the packed
    // bytes for an empty format are `00 00`, so a zeroed buffer passed
    // with size 2 matches `OS_LOG_CALL_WITH_FORMAT_NAME`. (A null buffer
    // with size 0 traps inside libsystem even while signposts are
    // enabled; the zeroed 2-byte form survives in both states.)
    let mut buf = [0u64; 1];
    unsafe {
        _os_signpost_emit_with_name_impl(
            &raw const SCHEDULER_SIGNPOST_DSO as *mut std::ffi::c_void,
            scheduler_signpost_log(),
            signpost_type,
            SCHEDULER_SIGNPOST_EXCLUSIVE,
            name.as_ptr(),
            c"".as_ptr(),
            buf.as_mut_ptr().cast::<u8>(),
            2,
        );
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn scheduler_signpost_begin(name: &std::ffi::CStr) -> bool {
    let log = scheduler_signpost_log();
    // SAFETY: `log` is the process-lifetime handle from the cache above.
    if log.is_null() || !unsafe { os_signpost_enabled(log) } {
        return false;
    }
    scheduler_signpost_emit(SCHEDULER_SIGNPOST_INTERVAL_BEGIN, name);
    true
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn scheduler_signpost_end(name: &std::ffi::CStr) {
    scheduler_signpost_emit(SCHEDULER_SIGNPOST_INTERVAL_END, name);
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn scheduler_signpost_begin(_name: &std::ffi::CStr) -> bool {
    false
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn scheduler_signpost_end(_name: &std::ffi::CStr) {}

/// RAII `os_signpost` BEGIN/END pair; inactive unless the trace gate was
/// on and signposts were enabled at `begin`.
struct SchedulerSignpost {
    name: &'static std::ffi::CStr,
    active: bool,
}

impl SchedulerSignpost {
    #[inline]
    fn begin(enabled: bool, name: &'static std::ffi::CStr) -> Self {
        Self {
            name,
            active: enabled && scheduler_signpost_begin(name),
        }
    }
}

impl Drop for SchedulerSignpost {
    fn drop(&mut self) {
        if self.active {
            scheduler_signpost_end(self.name);
        }
    }
}

// Title-watchdog heartbeat feeder.
//
// The title ends itself (trap at `title+0x23cf683`, paired in crash
// reports with `title+0x2215c35`) when its watchdog thread sees the
// heartbeat qword at `title+0x71b6338` unchanged for 30 of its 1-second
// looks — the value only the title's main loop advances. Slow first-run
// host work (thousands of synchronous pipeline compilations, native fence
// waits) keeps that loop still long enough to trip it even though the
// host is making progress. This feeder increments the heartbeat every
// 500 ms while host work is the reason the loop is still, mirroring the
// reference model's pattern (feed while pipelines are queued/being made
// or a title thread waits on one).
//
// Xenora feeds cooperatively at the top of the `run_with_engine` loop
// rather than from a background thread: `GuestMemory` is owned by the
// scheduler thread (its regions are host buffers behind `&mut`, not a
// fixed host VA the title is mapped at), so no other thread may touch it.
// Cooperative feeding is sufficient here because the watchdog itself is
// guest code: it can only execute on a scheduler slice, clips inside one
// host service call cannot be observed by it, and the feeder runs before
// every turn dispatch — so however long a single host operation takes,
// the watchdog's next slice always sees a heartbeat fed within the last
// cadence while feed conditions held.
//
// Feed conditions, both observable by the scheduler without touching the
// graphics layer: (a) the previous turn was host-dominated (≥10 ms of
// wall time for at most one quantum of guest instructions — pipeline
// creation, graphics pumps, native waits), or (b) any guest thread is
// currently blocked in a wait (fence/pipeline waits park the waiter while
// the host progresses it). Neither condition alone feeds: the heartbeat
// must also have been static for a full cadence, so a guest main loop
// that is advancing the heartbeat itself is never written to, and a
// static heartbeat with neither condition (guest code spinning or hung
// with no host work outstanding) is deliberately not fed, leaving the
// title's own watchdog — and the scheduler's deadlock outcome — intact.
//
// The VA and trap-byte gate are exactly the ones `cix_snapshot` already
// uses to read this qword (called out there as reference-measured
// offsets); the constants below duplicate the literals there so this
// feeder stays out of that function's region.
const WATCHDOG_TRAP_OFFSET: u64 = 0x23cf683;
const WATCHDOG_HEARTBEAT_OFFSET: u64 = 0x71b6338;
const WATCHDOG_TRAP_BYTES: [u8; 11] = [
    0xc7, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x21, 0xd4, 0x8b, 0x4d,
];
/// Cadence between heartbeat increments while feeding (the watchdog
/// samples once a second and tolerates 30 unchanged looks, so 500 ms
/// keeps it unambiguously fed).
const WATCHDOG_FEED_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
/// Previous-turn wall time at or above which the turn counts as
/// host-dominated ("host busy") for feed condition (a).
const WATCHDOG_SLOW_TURN: std::time::Duration = std::time::Duration::from_millis(10);

/// Resolve the title watchdog heartbeat VA for this run: `main_image`
/// base plus the verified offset, only when the trap instruction at
/// `+0x23cf683` matches this build byte for byte (the same gate as
/// `cix_snapshot`); `None` for any other build, which leaves the feeder
/// dormant for the whole run.
fn watchdog_heartbeat_va(memory: &GuestMemory) -> Option<u64> {
    let main = memory.main_image?;
    let trap = main.base.saturating_add(WATCHDOG_TRAP_OFFSET);
    let mut trap_bytes = [0u8; 11];
    (memory.read_bytes(trap, &mut trap_bytes).is_ok() && trap_bytes == WATCHDOG_TRAP_BYTES)
        .then(|| main.base.saturating_add(WATCHDOG_HEARTBEAT_OFFSET))
}

/// Feeding state tracked across `run_with_engine` iterations. `observe`
/// is pure (sample and conditions in, value to write out) so the cadence
/// logic is unit-testable without guest memory.
#[derive(Default)]
struct WatchdogFeedState {
    prev_heartbeat: Option<u64>,
    static_since: Option<std::time::Instant>,
    /// The value this feeder last wrote; seeing it again means "still
    /// static", not "the guest advanced", so our own increments never
    /// reset the static clock.
    last_fed_value: Option<u64>,
    last_fed_at: Option<std::time::Instant>,
    /// End of the current host-busy latch: refreshed by every busy
    /// observation, expiring one cadence after the last one.
    busy_until: Option<std::time::Instant>,
    feeds: u64,
    announced: bool,
}

impl WatchdogFeedState {
    /// Sample the heartbeat at `now`. `host_busy_now` is feed condition
    /// (a) or (b) holding at this iteration. Returns the value to store
    /// (`heartbeat + 1`, wrapping) when a feed is due.
    fn observe(
        &mut self,
        now: std::time::Instant,
        heartbeat: u64,
        host_busy_now: bool,
    ) -> Option<u64> {
        if host_busy_now {
            self.busy_until = Some(now + WATCHDOG_FEED_INTERVAL);
        }
        let guest_advanced = self.prev_heartbeat.is_some_and(|prev| prev != heartbeat)
            && self.last_fed_value != Some(heartbeat);
        self.prev_heartbeat = Some(heartbeat);
        if guest_advanced || self.static_since.is_none() {
            // The guest moved the heartbeat itself (or this is the first
            // sample): the static clock starts now and nothing is fed.
            self.static_since = Some(now);
            self.last_fed_value = None;
            return None;
        }
        let busy = self.busy_until.is_some_and(|until| now <= until);
        let static_since = self.static_since?;
        if !busy || now.duration_since(static_since) < WATCHDOG_FEED_INTERVAL {
            return None;
        }
        if self
            .last_fed_at
            .is_some_and(|at| now.duration_since(at) < WATCHDOG_FEED_INTERVAL)
        {
            return None;
        }
        let new_value = heartbeat.wrapping_add(1);
        self.last_fed_value = Some(new_value);
        self.last_fed_at = Some(now);
        self.feeds = self.feeds.saturating_add(1);
        Some(new_value)
    }
}

enum Turn {
    Continue,
    Stop(Outcome),
}

/// Only instruction execution differs between engines. The scheduler owns all
/// thread state, wait retries, and termination decisions.
enum SliceEngine<'a> {
    Dbt(&'a mut DbtEngine),
    Interpreter {
        registry: &'a ImportRegistry,
        state: &'a ServicesState,
        exit_latch: &'a Mutex<Option<u32>>,
    },
}

impl SliceEngine<'_> {
    fn imports(&self) -> Option<&ImportRegistry> {
        match self {
            Self::Dbt(engine) => engine.import_registry.as_ref(),
            Self::Interpreter { registry, .. } => Some(registry),
        }
    }

    fn run_slice(
        &mut self,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
        limit: usize,
    ) -> ExecutionResult {
        match self {
            Self::Dbt(engine) => engine.run_slice(cpu, memory, limit),
            Self::Interpreter {
                registry,
                state,
                exit_latch,
            } => {
                let prior_exit = *exit_latch.lock().expect("interpreter exit latch");
                if let Some(status) = prior_exit.or_else(|| state.exit_status()) {
                    return ExecutionResult {
                        instructions_executed: 0,
                        final_state: cpu.clone(),
                        exit_reason: ExitReason::ProcessExit(status),
                    };
                }
                let mut interpreter = Interpreter::new(cpu.clone(), memory, limit);
                let reason = loop {
                    if interpreter.instructions_executed == limit {
                        break ExitReason::StepLimitExceeded;
                    }
                    let rip = interpreter.cpu.rip;
                    if registry.is_service_trampoline(rip) {
                        if let Err(reason) =
                            registry.dispatch(rip, &mut interpreter.cpu, interpreter.memory)
                        {
                            break reason;
                        }
                        interpreter.instructions_executed += 1;
                        continue;
                    }
                    match interpreter.step() {
                        Ok(None) => interpreter.instructions_executed += 1,
                        Ok(Some(reason)) => {
                            interpreter.instructions_executed += 1;
                            break reason;
                        }
                        Err(reason) => {
                            // Decode failed if the current instruction cannot be
                            // fetched or decoded. Exception dispatch needs to
                            // distinguish instruction fetch from data access.
                            let fetch = crate::x86_decode::decode(rip, |address| {
                                interpreter.memory.fetch_instruction_byte(address)
                            })
                            .is_err();
                            match crate::exceptions::dispatch_fault(
                                reason,
                                fetch,
                                &mut interpreter.cpu,
                                interpreter.memory,
                            ) {
                                Ok(()) => {
                                    interpreter.instructions_executed += usize::from(fetch);
                                }
                                Err(stop) => break stop,
                            }
                        }
                    }
                };
                *cpu = interpreter.cpu;
                if let ExitReason::ProcessExit(status) = reason {
                    let mut exited = exit_latch.lock().expect("interpreter exit latch");
                    exited.get_or_insert(status);
                }
                ExecutionResult {
                    instructions_executed: interpreter.instructions_executed,
                    final_state: cpu.clone(),
                    exit_reason: reason,
                }
            }
        }
    }
}

impl Scheduler {
    /// `quantum` is at least one instruction; a turn ends at the first block
    /// boundary that reaches it.
    pub fn new(state: Arc<ServicesState>, quantum: usize) -> Self {
        let cix_trace = std::env::var_os("XENORA_CIX_SCHED_TRACE").is_some();
        let stall_s =
            parse_stall_threshold_s(cix_trace, std::env::var("XENORA_STALL_S").ok().as_deref());
        Self {
            state,
            quantum: quantum.max(1),
            cix_trace,
            cx_wait_trace: std::env::var_os("XENORA_CX_WAIT_TRACE").is_some(),
            cx_wait_sites: Mutex::new(std::collections::BTreeSet::new()),
            cix_coalesce: std::env::var("XENORA_CIX_SLEEP_COALESCE").ok().as_deref() == Some("1"),
            stall_s,
            stall: Mutex::new(StallState::default()),
            cix_steps: Mutex::new(std::collections::BTreeMap::new()),
            interpreter_exit: Mutex::new(None),
            wake_last_tried: Mutex::new(std::collections::BTreeMap::new()),
            watchdog_feeding: std::env::var("XENORA_WATCHDOG_FEED").ok().as_deref() != Some("0"),
            watchdog_feed: Mutex::new(WatchdogFeedState::default()),
        }
    }

    /// Run `main` and every thread it creates. Only one scheduler may be
    /// attached to a service state at a time. Created threads still alive at
    /// the end are terminated with code 0 and reclaimed, so a run that had any
    /// cannot be continued.
    pub fn run(
        &self,
        engine: &mut DbtEngine,
        memory: &mut GuestMemory,
        main: &CpuState,
        budget: usize,
    ) -> Result<ScheduleReport, ExitReason> {
        self.run_with_engine(&mut SliceEngine::Dbt(engine), memory, main, budget)
    }

    /// Run the same cooperative scheduler using the x86-64 interpreter and
    /// the guest import registry, without allocating a native translation cache.
    /// Each interpreted turn stops exactly at its instruction budget.
    /// The registry must be bound to the same service state as this scheduler.
    /// This scheduler instance retains the first process exit, including
    /// terminal exceptions that bypass the service-state exit status.
    pub fn run_interpreter(
        &self,
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        main: &CpuState,
        budget: usize,
    ) -> Result<ScheduleReport, ExitReason> {
        self.run_with_engine(
            &mut SliceEngine::Interpreter {
                registry,
                state: &self.state,
                exit_latch: &self.interpreter_exit,
            },
            memory,
            main,
            budget,
        )
    }

    fn run_with_engine(
        &self,
        engine: &mut SliceEngine<'_>,
        memory: &mut GuestMemory,
        main: &CpuState,
        budget: usize,
    ) -> Result<ScheduleReport, ExitReason> {
        let main_id = self.state.attach_scheduler(main, memory)?;
        let mut report = ScheduleReport {
            outcome: Outcome::BudgetExhausted,
            instructions: 0,
            turns: 0,
            peak_threads: 1,
            main: main.clone(),
        };
        if self.cx_wait_trace {
            self.cx_wait_sites.lock().expect("CX sites").clear();
        }
        // A continued run re-derives every wait from the thread table, so no
        // retry credit survives the boundary.
        self.wake_last_tried
            .lock()
            .expect("wake generations")
            .clear();
        self.bump_wake_generation();
        let mut cix_last = std::time::Instant::now();
        let mut cix_sample = 0usize;
        // Title-watchdog feeder (see `WatchdogFeedState`): resolved once
        // per run from this build's trap bytes; the loop below feeds it
        // before every turn dispatch while host work holds the title's
        // main loop still.
        let watchdog_va = self
            .watchdog_feeding
            .then(|| watchdog_heartbeat_va(memory))
            .flatten();
        let mut last_turn_duration = std::time::Duration::ZERO;
        if self.cix_trace {
            self.cix_steps.lock().expect("CIX counters").clear();
            eprintln!(
                "[phoenix-cix] start quantum={} coalesce={}",
                self.quantum, self.cix_coalesce
            );
        }
        while report.instructions < budget {
            self.feed_watchdog(memory, watchdog_va, last_turn_duration);
            if self.cix_trace {
                cix_sample = cix_sample.wrapping_add(1);
                if cix_sample % 256 == 0 && cix_last.elapsed().as_secs() >= 1 {
                    self.cix_snapshot("periodic", main_id, &report, memory);
                    cix_last = std::time::Instant::now();
                }
            }
            let turn_started = std::time::Instant::now();
            match self.turn(engine, memory, main_id, budget, &mut report) {
                Turn::Continue => {}
                Turn::Stop(outcome) => {
                    report.outcome = outcome;
                    break;
                }
            }
            last_turn_duration = turn_started.elapsed();
        }
        if report.outcome == Outcome::BudgetExhausted && self.all_ended() {
            report.outcome = Outcome::AllThreadsExited;
        }
        if self.cix_trace {
            self.cix_snapshot("stop", main_id, &report, memory);
        }
        let feeds = self
            .watchdog_feed
            .lock()
            .expect("watchdog feed state")
            .feeds;
        if feeds > 0 {
            eprintln!("[xenora-watchdog] fed the title heartbeat {feeds} times during this run");
        }
        let continues = report.outcome == Outcome::BudgetExhausted;
        self.state
            .detach_scheduler(memory, continues.then_some(&report.main));
        self.state.detach_audio_pump(continues);
        Ok(report)
    }

    fn turn(
        &self,
        engine: &mut SliceEngine<'_>,
        memory: &mut GuestMemory,
        main_id: u32,
        budget: usize,
        report: &mut ScheduleReport,
    ) -> Turn {
        let _signpost = SchedulerSignpost::begin(self.cix_trace, c"scheduler_turn");
        // Thread notifications run on their own thread, but retain exclusive
        // scheduler turns until the module catalog can accept transitions.
        let notifying = engine
            .imports()
            .and_then(|registry| registry.module_catalog.get())
            .is_some_and(|modules| modules.notifying());
        if !notifying
            && let Err(reason) = crate::services::gdk_queue::pump_serialized_callback(
                &self.state,
                report.main.gs_base,
                memory,
            )
        {
            return Turn::Stop(Outcome::Fault {
                thread: main_id,
                reason,
                rip: report.main.rip,
            });
        }
        if !notifying
            && let Err(reason) =
                crate::services::threadpool::pump_legacy(&self.state, report.main.gs_base, memory)
        {
            return Turn::Stop(Outcome::Fault {
                thread: main_id,
                reason,
                rip: report.main.rip,
            });
        }
        if !notifying
            && !self.all_ended()
            && let Err(reason) = self.state.schedule_audio_pump(memory)
        {
            return Turn::Stop(Outcome::Fault {
                thread: main_id,
                reason,
                rip: report.main.rip,
            });
        }
        if !notifying && let Err(reason) = self.pump_graphics(memory) {
            return Turn::Stop(Outcome::Fault {
                thread: main_id,
                reason,
                rip: report.main.rip,
            });
        }
        // With nothing ready, `wake` must probe every waiter now: it is the
        // last chance before `idle` may sleep or declare deadlock. With a
        // ready thread available, unchanged waiters keep their retry credit.
        if !notifying
            && let Some(outcome) =
                self.wake(engine, memory, main_id, budget, report, !self.has_ready())
        {
            return Turn::Stop(outcome);
        }
        let Some(id) = self.next_ready() else {
            // When not notifying, the graphics pump above and the wake
            // retries have already run this turn without freeing a waiter.
            // A spent budget may have left waiters untried, and must not sleep.
            if report.instructions >= budget {
                return Turn::Continue;
            }
            return self.idle();
        };
        report.turns += 1;
        let turn = self.take_credit(id).unwrap_or(self.quantum);
        let limit = turn.min(budget.saturating_sub(report.instructions));
        if limit == 0 {
            self.requeue(id);
            return Turn::Continue;
        }
        let before = report.instructions;
        let stop = self.run_thread(engine, memory, id, main_id, limit, report);
        match stop {
            Stop::Outcome(outcome) => Turn::Stop(outcome),
            Stop::Ended => {
                // Waiters on this thread's object can now complete.
                self.bump_wake_generation();
                Turn::Continue
            }
            Stop::Notification => {
                // Even when this quantum is exhausted the callback sequence
                // retains the next turn. The total run budget still applies.
                self.requeue(id);
                Turn::Continue
            }
            Stop::Blocked => {
                {
                    let mut table = self.state.threads.lock().expect("guest thread table");
                    let sequence = table.ticket();
                    if let Some(thread) = table.threads.get_mut(&id) {
                        thread.run = RunState::Blocked(sequence);
                    }
                }
                // The wait was just evaluated and refused, so it already
                // reflects every signal up to the current generation.
                self.note_wake_tried(id);
                Turn::Continue
            }
            Stop::Preempted { front } => {
                // Signaling keeps the caller's turn, but never renews it.
                let left = turn.saturating_sub(report.instructions - before);
                let mut table = self.state.threads.lock().expect("guest thread table");
                if let Some(thread) = table.threads.get_mut(&id) {
                    if front && left > 0 {
                        thread.credit = Some(left);
                        table.queue.push_front(id);
                    } else {
                        table.queue.push_back(id);
                    }
                }
                Turn::Continue
            }
        }
    }

    /// Advance suspended V33/V36 graphics jobs at a turn boundary.
    ///
    /// A job can become runnable without any service call: a thread may
    /// spin in guest code on a guest-memory cell a suspended job writes
    /// once its `WaitValue` is satisfied, and observe the write only if a
    /// pump runs. Pumping before `wake` also covers the all-blocked case:
    /// `idle` can declare deadlock only after this pump and the wake
    /// retries following it in the same turn found no runnable thread.
    /// Each pump already runs until a pass makes no progress, so one call
    /// is maximal up to its internal bound.
    ///
    /// Slot-12 cells are published to the pumps here: a guest spinning on
    /// its fence's completed-value cell in ordinary memory made no fence
    /// service call for the scheduler to piggyback on, so pumping with an
    /// empty cell list would leave Signal-job completions invisible to it
    /// forever. The fence addresses live in the D3D12 object table, which
    /// `ServicesState` cannot reach (its `Arc` is captured by the service
    /// closures), so the fence service republishes a snapshot of them in
    /// `fences.rs` whenever it allocates or syncs a cell; the snapshot is
    /// fetched before the graphics lock is taken, so its cache lock is
    /// never held across the graphics lock (lock order in `fences.rs`
    /// publish paths is objects, then graphics, then that cache — a leaf).
    /// Each snapshotted cell is revalidated under the graphics lock —
    /// its fence must still exist and the cell must still be mapped — so a
    /// release since the snapshot (which destroys the fence handle and
    /// frees the cell) drops the entry instead of publishing into freed
    /// guest memory.
    fn pump_graphics(&self, memory: &mut GuestMemory) -> Result<(), ExitReason> {
        let _signpost = SchedulerSignpost::begin(self.cix_trace, c"pump_graphics");
        let snapshot = self.state.scheduler_fence_cell_snapshot();
        let mut graphics = self.state.graphics.lock().expect("guest graphics state");
        let frame_pending = graphics.frame_pending_submissions();
        let cells: Vec<_> = snapshot
            .into_iter()
            .filter(|&(fence, cell)| {
                graphics.fence_completed_value(fence).is_ok() && memory.read_u64(cell).is_ok()
            })
            .collect();
        let completed_values = |graphics: &GraphicsContext| {
            cells
                .iter()
                .map(|&(fence, _)| graphics.fence_completed_value(fence).ok())
                .collect::<Vec<_>>()
        };
        let before = completed_values(&graphics);
        // Same sentinel and logging as the fence service boundaries. Their
        // `FAULT` constant is module-private to `d3d12_device`.
        graphics
            .phoenix_v33_pump_with_cells(memory, &cells)
            .map_err(|error| {
                eprintln!("[PHOENIX-V33-PUMP] {error:?}");
                ExitReason::IllegalInstruction(0xfe)
            })?;
        graphics
            .phoenix_v36_pump_with_cells(memory, &cells)
            .map_err(|error| {
                eprintln!("[PHOENIX-V36-PUMP] {error:?}");
                ExitReason::IllegalInstruction(0xfe)
            })?;
        // Fence services do not signal the scheduler hooks, and the pumps
        // return no progress flag; an observable frame-pending change or
        // a changed completed value in any snapshotted fence is the cheap
        // progress signal available here. The completed-value check also
        // covers a Signal job that completes a fence without changing the
        // frame-pending count. Remaining V33/V36 job progress is still
        // caught by the forced wake when no thread is ready, before
        // `idle` can declare deadlock.
        let after = completed_values(&graphics);
        let mut changed_cells: Vec<u64> = Vec::new();
        for (i, (_, cell)) in cells.iter().enumerate() {
            if before.get(i) != after.get(i) {
                changed_cells.push(*cell);
            }
        }
        let progress =
            graphics.frame_pending_submissions() != frame_pending || !changed_cells.is_empty();
        drop(graphics);
        if progress {
            self.bump_wake_generation();
        }
        // Publication wakes address waiters on the changed cells (the
        // reference model stores then WakeByAddressAll), so a thread
        // parked in WaitOnAddress on a fence cell completes promptly
        // even without a guest WakeByAddress call.
        for cell in changed_cells {
            self.state.wake_address(cell, true);
        }
        // Fence-event registrations complete as the pumps above retire
        // fence work: poll now so a thread waiting in WaitForSingleObject
        // on a fence event wakes at pump time, not only when it next
        // reaches a fence service boundary.
        self.state.poll_ready_fence_events();
        Ok(())
    }

    fn cix_snapshot(
        &self,
        phase: &str,
        main_id: u32,
        report: &ScheduleReport,
        memory: &GuestMemory,
    ) {
        let now = self.state.clock.performance_count();
        let steps = self.cix_steps.lock().expect("CIX counters");
        let table = self.state.threads.lock().expect("guest thread table");
        // Title watchdog heartbeat (reference-measured offsets, gated on
        // the trap instruction bytes so a different build never reads
        // meaning into unrelated data): a changing heartbeat with the
        // frame loop cycling means the main loop is alive and a
        // subsystem is parked; a frozen one means the watchdog thread
        // itself is starved or the build differs.
        // (heartbeat, quit byte, jobs outstanding, jobs word, jobs flag)
        let mut sample = None;
        if let Some(main) = memory.main_image {
            let trap = main.base.saturating_add(0x23cf683);
            let heartbeat = main.base.saturating_add(0x71b6338);
            let mut trap_bytes = [0u8; 11];
            if memory.read_bytes(trap, &mut trap_bytes).is_ok()
                && trap_bytes
                    == [
                        0xc7, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x21, 0xd4, 0x8b, 0x4d,
                    ]
                && let Ok(value) = memory.read_u64(heartbeat)
            {
                let quit = memory.read_u8(heartbeat + 8).unwrap_or(0);
                // Outstanding-job counter the main load loop drains
                // (decremented per completed job at RVA 0x7c21ba4 in this
                // build): stuck >0 at steady state means a job never
                // completes upstream of the menu/movie stages.
                let jobs = memory
                    .read_u32(main.base.saturating_add(0x7c21ba4))
                    .unwrap_or(u32::MAX);
                let jobs_word = memory
                    .read_u32(main.base.saturating_add(0x7c21ba8))
                    .unwrap_or(u32::MAX);
                let jobs_flag = memory
                    .read_u8(main.base.saturating_add(0x7c21bac))
                    .unwrap_or(u8::MAX);
                sample = Some((value, quit, jobs, jobs_word, jobs_flag));
            }
        }
        if let Some((value, quit, jobs, jobs_word, jobs_flag)) = sample {
            eprintln!(
                "[phoenix-cix] heartbeat={value} quit_byte={quit} jobs_outstanding={jobs} jobs_word={jobs_word} jobs_flag={jobs_flag}"
            );
            // Stall dump: main loop alive (heartbeat advancing) but the
            // job counters flat at zero for the whole threshold window.
            // One marker per episode; the per-thread dump is the
            // `cix_trace` call at the end of this snapshot. Gated on
            // `cix_trace` like the snapshots themselves (and `stall_s`
            // is forced to 0 when that trace is off).
            if self.cix_trace && self.stall_s > 0 {
                let summary = self.stall.lock().expect("stall state").observe(
                    std::time::Instant::now(),
                    value,
                    jobs,
                    jobs_word,
                    jobs_flag,
                    self.stall_s,
                );
                if let Some(summary) = summary {
                    eprintln!(
                        "[xenora-stall] phase={phase} threshold_s={} flat_s={} snapshots={} heartbeat={}..{} heartbeat_delta={} jobs_outstanding={} jobs_word={} jobs_word_at_start={} jobs_flag={} qpc={now}",
                        self.stall_s,
                        summary.elapsed.as_secs(),
                        summary.snapshots,
                        summary.heartbeat_start,
                        summary.heartbeat,
                        summary.heartbeat.wrapping_sub(summary.heartbeat_start),
                        summary.jobs_outstanding,
                        summary.jobs_word,
                        summary.jobs_word_start,
                        summary.jobs_flag,
                    );
                }
            }
        } else if self.cix_trace && self.stall_s > 0 {
            // No readable heartbeat this snapshot: advancing cannot be
            // claimed, so any open episode (and its one-shot credit) ends.
            self.stall.lock().expect("stall state").reset();
        }
        eprintln!(
            "[phoenix-cix] phase={phase} qpc={now} main_id={main_id} main_rip={:#x} total_steps={} turns={} live_threads={} ready_queue={:?} next_deadline={:?} outcome={:?}",
            report.main.rip,
            report.instructions,
            report.turns,
            table.threads.len(),
            table.queue,
            table.next_deadline(),
            report.outcome
        );
        table.cix_trace(now, &steps);
    }

    fn all_ended(&self) -> bool {
        let table = self.state.threads.lock().expect("guest thread table");
        table.threads.is_empty()
    }

    /// Put back a thread that got no turn.
    fn requeue(&self, id: u32) {
        let mut table = self.state.threads.lock().expect("guest thread table");
        table.queue.push_front(id);
    }

    fn take_credit(&self, id: u32) -> Option<usize> {
        let mut table = self.state.threads.lock().expect("guest thread table");
        table.threads.get_mut(&id)?.credit.take()
    }

    /// Whether any queued thread can run, without removing it. Mirrors the
    /// predicate in `next_ready`.
    fn has_ready(&self) -> bool {
        let table = self.state.threads.lock().expect("guest thread table");
        table
            .queue
            .iter()
            .any(|id| table.threads.get(id).is_some_and(|t| t.suspend == 0))
    }

    fn bump_wake_generation(&self) {
        self.state.hooks.bump_wake_generation();
    }

    /// Whether any guest thread is currently parked in a wait (feed
    /// condition (b): fence/pipeline waits the host progresses via pumps
    /// and wake passes while their owner stays still).
    fn any_blocked(&self) -> bool {
        let table = self.state.threads.lock().expect("guest thread table");
        table
            .threads
            .values()
            .any(|thread| thread.suspend == 0 && matches!(thread.run, RunState::Blocked(_)))
    }

    /// Feed the title watchdog heartbeat if due (see
    /// `WatchdogFeedState`): sampled and written before every turn
    /// dispatch from the `run_with_engine` loop. `host_busy` is the
    /// previous turn having been host-dominated (≥ `WATCHDOG_SLOW_TURN`:
    /// pipeline compilation and other synchronous host work inside a
    /// service call) or any thread currently blocked in a wait. A no-op
    /// when feeding is disabled, the build did not verify, or the
    /// heartbeat sample cannot be read.
    fn feed_watchdog(
        &self,
        memory: &mut GuestMemory,
        heartbeat_va: Option<u64>,
        last_turn_duration: std::time::Duration,
    ) {
        if !self.watchdog_feeding {
            return;
        }
        let Some(va) = heartbeat_va else { return };
        let Ok(sample) = memory.read_u64(va) else {
            return;
        };
        let host_busy = last_turn_duration >= WATCHDOG_SLOW_TURN || self.any_blocked();
        let mut state = self.watchdog_feed.lock().expect("watchdog feed state");
        if let Some(new_value) = state.observe(std::time::Instant::now(), sample, host_busy)
            && memory.write_u64(va, new_value).is_ok()
            && !state.announced
        {
            state.announced = true;
            eprintln!(
                "[xenora-watchdog] feeding the title heartbeat at {va:#x} every 500ms while host work (pipeline compilation or blocked waits) keeps the title's main loop still; XENORA_WATCHDOG_FEED=0 disables"
            );
        }
    }

    /// Record a service signal made since the last sample: object releases,
    /// thread ends and pump completions set the hooks switch flag, which
    /// the GuestYield path may consume, so callers sample it immediately
    /// after a slice or pump. Condition/address/section wakes bump the
    /// generation counter directly at the wake site and need no sampling.
    fn note_signal_if_requested(&self) {
        if self.state.hooks.switch_requested() {
            self.bump_wake_generation();
        }
    }

    fn note_wake_tried(&self, id: u32) {
        let generation = self.state.hooks.wake_generation();
        self.wake_last_tried
            .lock()
            .expect("wake generations")
            .insert(id, generation);
    }

    fn wake_tried(&self, id: u32) -> Option<u64> {
        self.wake_last_tried
            .lock()
            .expect("wake generations")
            .get(&id)
            .copied()
    }

    /// Remove and return the first thread that can run.
    fn next_ready(&self) -> Option<u32> {
        let mut table = self.state.threads.lock().expect("guest thread table");
        let position = table
            .queue
            .iter()
            .position(|id| table.threads.get(id).is_some_and(|t| t.suspend == 0))?;
        table.queue.remove(position)
    }

    /// Run the pending call of every blocked thread, oldest first. A thread that
    /// ends with its call may be what an older one waits for, so that repeats
    /// the pass. Unless `forced` (no thread ready, so this pass precedes
    /// `idle`) or a wait deadline is due, a thread whose wait was already
    /// refused at the current wake generation is skipped: re-dispatching it
    /// would only re-evaluate unchanged host state. Timeouts still fire the
    /// turn their deadline passes, and signals bump the generation before
    /// the next retry.
    /// Cheap readiness probe for a blocked thread whose wake generation has
    /// not moved: host-side publications (controller input, pump results,
    /// plain guest-memory writes) can satisfy a wait without any service
    /// signal bumping the generation. Probing here is the cooperative
    /// equivalent of the reference model's poll-before-block: the retry
    /// itself (1 instruction) re-evaluates the full resume predicate.
    fn probe_wait_ready(&self, memory: &GuestMemory, id: u32) -> bool {
        let now = self.state.clock.performance_count();
        let snapshot = {
            let table = self.state.threads.lock().expect("guest thread table");
            table.wait_probe_snapshot(id, now)
        };
        match snapshot {
            crate::services::threads::WaitProbe::Ready => true,
            crate::services::threads::WaitProbe::Section { lock, teb } => {
                crate::services::section_owner_is_free(&self.state, lock, teb)
            }
            crate::services::threads::WaitProbe::Address {
                address,
                compare,
                size,
            } => {
                let width = size as usize;
                let mut current = [0u8; 8];
                memory.read_bytes(address, &mut current[..width]).is_ok()
                    && current[..width] != compare[..width]
            }
            crate::services::threads::WaitProbe::NotReady => false,
        }
    }

    fn wake(
        &self,
        engine: &mut SliceEngine<'_>,
        memory: &mut GuestMemory,
        main_id: u32,
        budget: usize,
        report: &mut ScheduleReport,
        forced: bool,
    ) -> Option<Outcome> {
        // Pumps ahead of this pass signal through the same hooks flag.
        self.note_signal_if_requested();
        loop {
            let (candidates, deadline_due) = self.blocked(report);
            let forced_pass = forced || deadline_due;
            {
                let mut tried = self.wake_last_tried.lock().expect("wake generations");
                tried.retain(|id, _| candidates.contains(id));
            }
            let mut ended = false;
            for id in candidates {
                if report.instructions >= budget {
                    return None;
                }
                let generation = self.state.hooks.wake_generation();
                // Stagger probes across turns: an unstaggered probe per
                // candidate per turn measurably slows bulk execution
                // (lock + guest-memory reads), while a satisfiable wait
                // stays satisfiable until probed within a few turns.
                let probe_turn = report.turns.wrapping_add(id as usize) % 32 == 0;
                if !wake_retry_due(self.wake_tried(id), generation, forced_pass)
                    && !(probe_turn && self.probe_wait_ready(memory, id))
                {
                    continue;
                }
                let stop = self.run_thread(engine, memory, id, main_id, 1, report);
                match stop {
                    Stop::Outcome(outcome) => return Some(outcome),
                    Stop::Blocked => self.note_wake_tried(id),
                    Stop::Ended => {
                        ended = true;
                        self.bump_wake_generation();
                    }
                    Stop::Notification | Stop::Preempted { .. } => {
                        let mut table = self.state.threads.lock().expect("guest thread table");
                        if let Some(thread) = table.threads.get_mut(&id) {
                            thread.run = RunState::Ready;
                            if matches!(stop, Stop::Notification) {
                                table.queue.push_front(id);
                                return None;
                            }
                            table.queue.push_back(id);
                        }
                    }
                }
            }
            if !ended {
                return None;
            }
        }
    }

    /// Blocked threads that are not suspended, oldest first, plus whether
    /// any wait deadline has passed (a timed wait can complete on age alone).
    fn blocked(&self, report: &mut ScheduleReport) -> (Vec<u32>, bool) {
        let table = self.state.threads.lock().expect("guest thread table");
        report.peak_threads = report.peak_threads.max(table.threads.len());
        let now = self.state.clock.performance_count();
        let deadline_due = table.next_deadline().is_some_and(|d| d <= now);
        let mut blocked: Vec<(u64, u32)> = table
            .threads
            .iter()
            .filter(|(_, thread)| thread.suspend == 0)
            .filter_map(|(&id, thread)| match thread.run {
                RunState::Blocked(sequence)
                    if !self.cix_coalesce || !table.cix_defer_sleep(id, now) =>
                {
                    Some((sequence, id))
                }
                RunState::Blocked(_) | RunState::Ready => None,
            })
            .collect();
        blocked.sort_unstable();
        (
            blocked.into_iter().map(|(_, id)| id).collect(),
            deadline_due,
        )
    }

    /// Nothing can run: advance to the next deadline or stop.
    fn idle(&self) -> Turn {
        let table = self.state.threads.lock().expect("guest thread table");
        if table.threads.is_empty() {
            return Turn::Stop(Outcome::AllThreadsExited);
        }
        let thread_deadline = table.next_deadline();
        drop(table);
        // A blocked guest can be woken by an audio callback, even if its own
        // wait has no deadline. The audio clock uses the same injected clock.
        if let Some(deadline) = thread_deadline
            .into_iter()
            .chain(self.state.audio_deadline())
            .chain(crate::services::gdk_queue::serialized_deadline(&self.state))
            .chain(crate::services::threadpool::legacy_deadline(&self.state))
            .min()
        {
            let now = self.state.clock.performance_count();
            self.state.clock.sleep(deadline.saturating_sub(now));
            // Time passing alone can complete timed waits on the next pass.
            self.bump_wake_generation();
            return Turn::Continue;
        }
        let table = self.state.threads.lock().expect("guest thread table");
        let mut blocked = Vec::new();
        let mut suspended = Vec::new();
        for (&id, thread) in &table.threads {
            if thread.suspend > 0 {
                suspended.push(id);
            } else {
                blocked.push(id);
            }
        }
        Turn::Stop(Outcome::Deadlock { blocked, suspended })
    }

    fn run_thread(
        &self,
        engine: &mut SliceEngine<'_>,
        memory: &mut GuestMemory,
        id: u32,
        main_id: u32,
        limit: usize,
        report: &mut ScheduleReport,
    ) -> Stop {
        let (mut cpu, attach_cutoff) = {
            let mut table = self.state.threads.lock().expect("guest thread table");
            let Some(thread) = table.threads.get_mut(&id) else {
                return Stop::Ended;
            };
            let Some(cpu) = thread.cpu.take() else {
                return Stop::Ended;
            };
            (cpu, thread.attach_cutoff.take())
        };
        let catalog = engine
            .imports()
            .map(|registry| registry.module_catalog.clone());
        let modules = catalog.as_ref().and_then(|catalog| catalog.get());
        if std::env::var_os("XENORA_TLS_ATTACH_TRACE").is_some()
            && attach_cutoff.is_some()
            && modules.is_none()
        {
            eprintln!("[tls-attach] thread {id} notification skipped: catalog unavailable");
        }
        let started = if let (Some(cutoff), Some(modules)) = (attach_cutoff, modules) {
            match begin_notification(modules, &mut cpu, memory, Some(cutoff), None) {
                Ok(notification) => notification,
                Err(reason) => {
                    return Stop::Outcome(Outcome::Fault {
                        thread: id,
                        reason,
                        rip: cpu.rip,
                    });
                }
            }
        } else {
            None
        };
        if let Some(notification) = started {
            let mut table = self.state.threads.lock().expect("guest thread table");
            table
                .threads
                .get_mut(&id)
                .expect("running guest thread")
                .notification = Some(notification);
        }
        self.state.hooks.take_switch();
        let result = crate::graphics::GraphicsContext::with_guest_write_epochs(
            &self.state.graphics,
            memory,
            |memory| engine.run_slice(&mut cpu, memory, limit),
        );
        // Sample before the exit-reason match consumes the flag: any signal
        // this slice made may complete another thread's wait next turn.
        self.note_signal_if_requested();
        if self.cx_wait_trace && result.exit_reason == ExitReason::GuestBlocked {
            let rsp = cpu.get(Register::Rsp);
            let caller = memory.read_u64(rsp).ok();
            let rcx = cpu.get(Register::Rcx);
            let key = (id, cpu.rip, caller.unwrap_or(0), rcx);
            let mut sites = self.cx_wait_sites.lock().expect("CX sites");
            // Bound unique sites, including waits with different first arguments.
            if sites.len() < 256 && sites.insert(key) {
                let stack: Vec<Option<u64>> = (0..16u64)
                    .map(|i| rsp.checked_add(i * 8).and_then(|p| memory.read_u64(p).ok()))
                    .collect();
                eprintln!(
                    "[phoenix-cx-wait] id={id} main={} teb={:#x} service={:#x} caller={:#x} rsp={rsp:#x} rcx={rcx:#x} rdx={:#x} r8={:#x} r9={:#x} qpc={} stack={stack:x?}",
                    id == main_id,
                    cpu.gs_base,
                    cpu.rip,
                    caller.unwrap_or(0),
                    cpu.get(Register::Rdx),
                    cpu.get(Register::R8),
                    cpu.get(Register::R9),
                    self.state.clock.performance_count()
                );
            }
        }
        // The engine does not count a call that stops it.
        let stopped = matches!(
            result.exit_reason,
            ExitReason::GuestYield
                | ExitReason::GuestBlocked
                | ExitReason::GuestThreadExited
                | ExitReason::CallbackReturned
                | ExitReason::PersistentCacheRejected
        );
        let consumed = result.instructions_executed + usize::from(stopped);
        report.instructions += consumed;
        if self.cix_trace {
            let mut steps = self.cix_steps.lock().expect("CIX counters");
            let count = steps.entry(id).or_default();
            *count = count.saturating_add(consumed);
        }
        let rip = cpu.rip;
        let returned =
            (rip == THREAD_RETURN && id != main_id).then(|| cpu.get(Register::Rax) as u32);
        let run_fls_cleanup =
            returned.is_some() && self.state.has_thread_fls_callbacks(cpu.gs_base);
        if id == main_id {
            report.main = cpu.clone();
        }
        {
            let mut table = self.state.threads.lock().expect("guest thread table");
            let Some(thread) = table.threads.get_mut(&id) else {
                return Stop::Ended;
            };
            if let Some(mut notification) = thread.notification.take() {
                if let Some(code) = thread.exit {
                    if let Some(modules) = modules {
                        modules.end_thread_notification();
                    }
                    drop(table);
                    self.state.end_thread(id, code, memory);
                    return Stop::Ended;
                }
                if rip == crate::tls::TLS_CALLBACK_RETURN {
                    if thread.suspend != 0 || !notification.valid_return(&cpu) {
                        return Stop::Outcome(Outcome::Fault {
                            thread: id,
                            reason: ExitReason::ServiceAbiViolation,
                            rip,
                        });
                    }
                    match notification.next(&mut cpu, memory) {
                        Ok(true) => {}
                        Ok(false) => {
                            if let Some(modules) = modules {
                                modules.end_thread_notification();
                            }
                            if id == main_id {
                                report.main = cpu.clone();
                            }
                            if let Some(code) = notification.exit {
                                drop(table);
                                self.state.end_thread(id, code, memory);
                                return Stop::Ended;
                            }
                            thread.cpu = Some(cpu);
                            return Stop::Preempted { front: true };
                        }
                        Err(reason) => {
                            return Stop::Outcome(Outcome::Fault {
                                thread: id,
                                reason,
                                rip,
                            });
                        }
                    }
                } else if !matches!(
                    result.exit_reason,
                    ExitReason::StepLimitExceeded | ExitReason::GuestYield
                ) || thread.suspend != 0
                {
                    let reason = if matches!(
                        result.exit_reason,
                        ExitReason::GuestBlocked
                            | ExitReason::GuestYield
                            | ExitReason::StepLimitExceeded
                    ) {
                        ExitReason::ServiceAbiViolation
                    } else {
                        result.exit_reason
                    };
                    return Stop::Outcome(Outcome::Fault {
                        thread: id,
                        reason,
                        rip,
                    });
                }
                thread.notification = Some(notification);
                if id == main_id {
                    report.main = cpu.clone();
                }
                thread.cpu = Some(cpu);
                return Stop::Notification;
            }

            if let Some(code) = thread.exit.or(returned.filter(|_| !run_fls_cleanup)) {
                if (thread.clean_exit || returned.is_some())
                    && let Some(modules) = modules
                {
                    match begin_notification(modules, &mut cpu, memory, None, Some(code)) {
                        Ok(Some(notification)) => {
                            thread.notification = Some(notification);
                            thread.exit = None;
                            if id == main_id {
                                report.main = cpu.clone();
                            }
                            thread.cpu = Some(cpu);
                            return Stop::Notification;
                        }
                        Ok(None) => {}
                        Err(reason) => {
                            return Stop::Outcome(Outcome::Fault {
                                thread: id,
                                reason,
                                rip,
                            });
                        }
                    }
                }
                drop(table);
                self.state.end_thread(id, code, memory);
                return Stop::Ended;
            }
            if let Some(code) = returned {
                if let Err(reason) = prepare_worker_exit(engine.imports(), &mut cpu, memory, code) {
                    return Stop::Outcome(Outcome::Fault {
                        thread: id,
                        reason,
                        rip,
                    });
                }
                thread.cpu = Some(cpu);
                return Stop::Preempted { front: true };
            }
            thread.cpu = Some(cpu);
        }
        match result.exit_reason {
            ExitReason::StepLimitExceeded => Stop::Preempted { front: false },
            ExitReason::GuestYield => Stop::Preempted {
                front: !self.state.hooks.take_switch(),
            },
            ExitReason::GuestBlocked => Stop::Blocked,
            ExitReason::Halt if id == main_id => Stop::Outcome(Outcome::Halted),
            reason => Stop::Outcome(Outcome::Fault {
                thread: id,
                reason,
                rip,
            }),
        }
    }
}

fn begin_notification(
    modules: &crate::services::modules::Modules,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    attach_cutoff: Option<u64>,
    exit: Option<u32>,
) -> Result<Option<ThreadNotification>, ExitReason> {
    let calls = modules.begin_thread_notification(attach_cutoff)?;
    if calls.is_empty() {
        return Ok(None);
    }
    let mut notification = ThreadNotification::new(cpu, calls, exit)?;
    notification.next(cpu, memory)?;
    Ok(Some(notification))
}

enum Stop {
    Notification,
    Blocked,
    Ended,
    Preempted { front: bool },
    Outcome(Outcome),
}

/// Whether any snapshotted fence's completed value changed across a pump.
/// `before` and `after` are built from the same cell list in the same
/// order, so a length difference can only mean the list itself changed.
fn fence_values_changed(before: &[Option<u64>], after: &[Option<u64>]) -> bool {
    before.len() != after.len()
        || before
            .iter()
            .zip(after)
            .any(|(previous, current)| previous != current)
}

/// Whether a blocked thread's pending call is worth re-dispatching: always
/// when forced, on its first retry, or when a signal bumped the generation
/// since the retry that last refused it.
fn wake_retry_due(last_tried: Option<u64>, generation: u64, forced: bool) -> bool {
    forced || last_tried.is_none_or(|tried| tried != generation)
}

#[cfg(test)]
mod wake_gate_tests {
    use super::{fence_values_changed, wake_retry_due};

    #[test]
    fn unchanged_generation_skips_retry() {
        assert!(!wake_retry_due(Some(7), 7, false));
    }

    #[test]
    fn signal_bump_makes_retry_due() {
        assert!(wake_retry_due(Some(7), 8, false));
    }

    #[test]
    fn first_retry_and_forced_pass_are_always_due() {
        assert!(wake_retry_due(None, 0, false));
        assert!(wake_retry_due(Some(7), 7, true));
    }

    #[test]
    fn unchanged_completed_values_are_not_progress() {
        assert!(!fence_values_changed(&[], &[]));
        assert!(!fence_values_changed(&[Some(3), None], &[Some(3), None]));
    }

    #[test]
    fn advanced_completed_value_is_progress() {
        assert!(fence_values_changed(&[Some(3)], &[Some(4)]));
        assert!(fence_values_changed(&[None], &[Some(0)]));
        assert!(fence_values_changed(&[Some(1), Some(2)], &[Some(1)]));
    }
}

#[cfg(test)]
mod stall_tests {
    use super::{StallState, parse_stall_threshold_s};
    use std::time::{Duration, Instant};

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    fn observe(
        state: &mut StallState,
        when: Instant,
        heartbeat: u64,
        jobs_outstanding: u32,
        jobs_word: u32,
        jobs_flag: u8,
        threshold_s: u64,
    ) -> Option<super::StallSummary> {
        state.observe(
            when,
            heartbeat,
            jobs_outstanding,
            jobs_word,
            jobs_flag,
            threshold_s,
        )
    }

    #[test]
    fn threshold_defaults_to_20_and_trace_off_forces_zero() {
        assert_eq!(parse_stall_threshold_s(false, Some("5")), 0);
        assert_eq!(parse_stall_threshold_s(false, None), 0);
        assert_eq!(parse_stall_threshold_s(true, None), 20);
        assert_eq!(parse_stall_threshold_s(true, Some("0")), 0);
        assert_eq!(parse_stall_threshold_s(true, Some("7")), 7);
        assert_eq!(parse_stall_threshold_s(true, Some("junk")), 20);
        assert_eq!(parse_stall_threshold_s(true, Some("-3")), 20);
    }

    #[test]
    fn dumps_once_when_heartbeat_advances_over_flat_zero_jobs() {
        let t0 = Instant::now();
        let mut state = StallState::default();
        // First sample only establishes the previous heartbeat.
        assert!(observe(&mut state, t0, 100, 0, 5, 0, 20).is_none());
        // Episode starts here; jobs word moves but is not part of the trigger.
        assert!(observe(&mut state, at(t0, 10), 110, 0, 5, 0, 20).is_none());
        assert!(observe(&mut state, at(t0, 20), 120, 0, 7, 0, 20).is_none());
        let summary = observe(&mut state, at(t0, 30), 130, 0, 9, 0, 20)
            .expect("flat for 20s with advancing heartbeat dumps");
        assert_eq!(summary.elapsed, Duration::from_secs(20));
        assert_eq!(summary.snapshots, 3);
        assert_eq!(summary.heartbeat_start, 110);
        assert_eq!(summary.heartbeat, 130);
        assert_eq!(summary.jobs_outstanding, 0);
        assert_eq!(summary.jobs_word, 9);
        assert_eq!(summary.jobs_word_start, 5);
        assert_eq!(summary.jobs_flag, 0);
        // One-shot: still flat and advancing, but no second dump this episode.
        assert!(observe(&mut state, at(t0, 40), 140, 0, 9, 0, 20).is_none());
    }

    #[test]
    fn nonzero_jobs_flag_or_outstanding_resets_the_episode() {
        let t0 = Instant::now();
        let mut state = StallState::default();
        assert!(observe(&mut state, t0, 100, 0, 0, 0, 5).is_none());
        assert!(observe(&mut state, at(t0, 3), 110, 0, 0, 0, 5).is_none());
        // Flag becomes nonzero: episode ends.
        assert!(observe(&mut state, at(t0, 4), 120, 0, 0, 1, 5).is_none());
        // Flat again, but the clock restarted at this sample.
        assert!(observe(&mut state, at(t0, 9), 130, 0, 0, 0, 5).is_none());
        assert!(observe(&mut state, at(t0, 13), 140, 0, 0, 0, 5).is_none());
        // Outstanding jobs nonzero also ends the (already dumped) episode.
        assert!(observe(&mut state, at(t0, 14), 150, 0, 0, 0, 5).is_some());
        assert!(observe(&mut state, at(t0, 15), 160, 3, 0, 0, 5).is_none());
        assert!(observe(&mut state, at(t0, 20), 170, 0, 0, 0, 5).is_none());
        assert!(observe(&mut state, at(t0, 25), 180, 0, 0, 0, 5).is_some());
    }

    #[test]
    fn frozen_heartbeat_resets_the_episode() {
        let t0 = Instant::now();
        let mut state = StallState::default();
        assert!(observe(&mut state, t0, 100, 0, 0, 0, 5).is_none());
        assert!(observe(&mut state, at(t0, 3), 110, 0, 0, 0, 5).is_none());
        // Watchdog case: heartbeat frozen ends the episode immediately.
        assert!(observe(&mut state, at(t0, 9), 110, 0, 0, 0, 5).is_none());
        // Advancing again starts a fresh episode, not a dump.
        assert!(observe(&mut state, at(t0, 10), 120, 0, 0, 0, 5).is_none());
        assert!(observe(&mut state, at(t0, 15), 130, 0, 0, 0, 5).is_some());
    }

    #[test]
    fn zero_threshold_never_dumps() {
        let t0 = Instant::now();
        let mut state = StallState::default();
        assert!(observe(&mut state, t0, 100, 0, 0, 0, 0).is_none());
        assert!(observe(&mut state, at(t0, 3600), 200, 0, 0, 0, 0).is_none());
    }

    #[test]
    fn reset_clears_previous_heartbeat() {
        let t0 = Instant::now();
        let mut state = StallState::default();
        assert!(observe(&mut state, t0, 100, 0, 0, 0, 5).is_none());
        assert!(observe(&mut state, at(t0, 3), 110, 0, 0, 0, 5).is_none());
        state.reset();
        // No previous heartbeat after reset, so this cannot start an episode.
        assert!(observe(&mut state, at(t0, 100), 120, 0, 0, 0, 5).is_none());
        assert!(observe(&mut state, at(t0, 105), 130, 0, 0, 0, 5).is_none());
        assert!(observe(&mut state, at(t0, 110), 140, 0, 0, 0, 5).is_some());
    }
}

#[cfg(test)]
mod watchdog_feed_tests {
    use super::WatchdogFeedState;
    use std::time::{Duration, Instant};

    fn at(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    #[test]
    fn feeds_at_500ms_cadence_while_static_and_busy() {
        let t0 = Instant::now();
        let mut state = WatchdogFeedState::default();
        // First sample only starts the static clock.
        assert_eq!(state.observe(t0, 100, true), None);
        assert_eq!(state.observe(at(t0, 499), 100, true), None);
        assert_eq!(state.observe(at(t0, 500), 100, true), Some(101));
        // Our own increment (101) is not a guest advance, and the cadence
        // gate holds the next feed for a full interval.
        assert_eq!(state.observe(at(t0, 900), 101, true), None);
        assert_eq!(state.observe(at(t0, 1000), 101, true), Some(102));
        assert_eq!(state.feeds, 2);
    }

    #[test]
    fn never_feeds_while_the_guest_is_advancing_the_heartbeat() {
        let t0 = Instant::now();
        let mut state = WatchdogFeedState::default();
        assert_eq!(state.observe(t0, 100, true), None);
        assert_eq!(state.observe(at(t0, 600), 200, true), None);
        assert_eq!(state.observe(at(t0, 1200), 300, true), None);
        assert_eq!(state.feeds, 0);
    }

    #[test]
    fn static_heartbeat_without_host_work_is_not_fed() {
        let t0 = Instant::now();
        let mut state = WatchdogFeedState::default();
        assert_eq!(state.observe(t0, 100, false), None);
        assert_eq!(state.observe(at(t0, 10_000), 100, false), None);
        assert_eq!(state.feeds, 0);
        // Host work starting later feeds immediately: the heartbeat has
        // already been static far past one cadence.
        assert_eq!(state.observe(at(t0, 10_001), 100, true), Some(101));
    }

    #[test]
    fn busy_latch_expires_one_cadence_after_the_last_busy_observation() {
        let t0 = Instant::now();
        let mut state = WatchdogFeedState::default();
        assert_eq!(state.observe(t0, 100, true), None);
        assert_eq!(state.observe(at(t0, 600), 100, true), Some(101));
        // Latch ran to t0+1100; past it, with no busy observation, the
        // cadence alone does not feed.
        assert_eq!(state.observe(at(t0, 1200), 101, false), None);
        assert_eq!(state.observe(at(t0, 5_000), 101, false), None);
        assert_eq!(state.feeds, 1);
    }

    #[test]
    fn guest_advance_after_feeding_restarts_the_static_clock() {
        let t0 = Instant::now();
        let mut state = WatchdogFeedState::default();
        assert_eq!(state.observe(t0, 100, true), None);
        assert_eq!(state.observe(at(t0, 600), 100, true), Some(101));
        // The guest resumes and writes its own time.
        assert_eq!(state.observe(at(t0, 700), 5_000, true), None);
        assert_eq!(state.observe(at(t0, 1_100), 5_000, true), None);
        assert_eq!(state.observe(at(t0, 1_200), 5_000, true), Some(5_001));
    }
}
