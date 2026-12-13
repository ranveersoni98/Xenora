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
use crate::graphics::GraphicsHandle;
use crate::imports::ImportRegistry;
use crate::memory::GuestMemory;
use crate::services::ServicesState;
use crate::services::threads::{RunState, THREAD_RETURN, ThreadNotification, prepare_worker_exit};
use std::sync::{Arc, Mutex};

/// Default instructions a thread runs before the next one gets a turn.
pub const DEFAULT_QUANTUM: usize = 1024;

/// Single source of truth for the 30 Hz guest frame interval. The title
/// derives its menu/video/sim interval from its display-rate table at
/// 30 fps -> 33,333 us (`title_frame_us`/`title_interval_us` in the
/// longroad oracle evidence, `artifacts/oracle/longroad/crates/
/// longroad-loader/src/frame_rate.rs`): the same rate feeds the present
/// interval AND the simulation's shortest step (`1 / rate`), so changing
/// the present rate without the sim site runs the game at 2x speed. Every
/// Xenora clock site that touches a guest frame must derive from these
/// constants, never a local literal:
///
/// - (a) Present pacing: `crates/cli/src/present_window.rs` — the legacy
///   loop's `FRAME_PERIOD` wait grid and the `CAMetalDisplayLink`
///   `CAFrameRateRange` (min = max = preferred = 30 Hz) both read these.
/// - (b) Scheduler time injection: this file's `idle` sleeps on the
///   injected `ServicesState::clock` to the next wait deadline, and guest
///   `QueryPerformanceCounter`/filetime reads come from that same clock
///   in 100 ns ticks (`PERFORMANCE_FREQUENCY` = 10,000,000), so one guest
///   frame is `GUEST_FRAME_INTERVAL_TICKS_100NS` ticks. The scheduler
///   quantum above is instructions, not time, and never quantizes guest
///   time to a different step.
/// - (c) Fixed-step loops: none in this file advance guest simulation by
///   a fixed step (the 500 ms watchdog feed and 10 ms slow-turn threshold
///   below are host diagnostics only). The present window's
///   `FRAME_PERIOD` grid is the only host fixed-step loop deriving from
///   this interval; the title's own minimum sim step stays guest-side.
pub const GUEST_FRAME_RATE_HZ: u32 = 30;

/// Guest frame interval in microseconds: the title table's truncated
/// `1_000_000 / 30` at 30 fps, on both 60 Hz and 120 Hz displays.
pub const GUEST_FRAME_INTERVAL_US: u32 = 33_333;

/// `GUEST_FRAME_INTERVAL_US` in the injected clock's 100 ns ticks.
pub const GUEST_FRAME_INTERVAL_TICKS_100NS: u64 = 333_330;

/// `GUEST_FRAME_INTERVAL_US` as a `Duration` for host-side pacing.
pub const GUEST_FRAME_INTERVAL: std::time::Duration =
    std::time::Duration::from_micros(GUEST_FRAME_INTERVAL_US as u64);

const _: () = {
    assert!(GUEST_FRAME_INTERVAL_US == 1_000_000 / GUEST_FRAME_RATE_HZ);
    assert!(GUEST_FRAME_INTERVAL_TICKS_100NS == GUEST_FRAME_INTERVAL_US as u64 * 10);
    assert!(GUEST_FRAME_INTERVAL.as_micros() == GUEST_FRAME_INTERVAL_US as u128);
};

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
    // PHOENIX_CIX_MILESTONE: `pipelines_created` total latched at the
    // first milestone snapshot that observed a present (the batch-1
    // baseline for `pipelines_after_first_present`); see `cix_snapshot`.
    milestone_first_present_pipelines: Mutex<Option<u64>>,
    interpreter_exit: Mutex<Option<u32>>,
    // PHOENIX_WAKE_GATE: the generation itself lives in the service hooks
    // (`ServicesState::hooks.wake_generation`), bumped directly by
    // condition/address/section wake sites and by this scheduler's pumps.
    // A blocked thread is re-dispatched from `wake` only when the generation
    // differs from the one at its last retry, a wait deadline is due, or no
    // thread can run (forced pass before `idle`, preserving deadlock checks).
    wake_last_tried: Mutex<std::collections::BTreeMap<u32, u64>>,
    // Last `report.turns` value at which each blocked thread's pending
    // call was dispatched (from `wake`, or from the `turn` Blocked arm
    // that parked it). A generation-triggered retry is rate-limited to
    // one dispatch per `WAKE_RETRY_MIN_TURNS` turns: wake generations
    // bump on unrelated signals and graphics-pump progress, so without
    // this bound every parked INFINITE waiter would re-run its
    // trampoline on nearly every busy turn. Forced passes (no ready
    // thread), due deadlines (generation gate only), and host-side
    // probe-ready waits bypass the bound — see `wake`.
    wake_last_dispatch_turn: Mutex<std::collections::BTreeMap<u32, usize>>,
    // Consecutive front-requeued turns per thread (see
    // `front_yield_streak_next`): a guest loop whose every slice stops
    // at a signaling service call would otherwise requeue at the front
    // turn after turn — paying a full graphics/wake pass per slice and
    // starving every other ready thread — regardless of how many
    // instructions each slice consumed. The streak therefore counts
    // front turns of any slice size while another thread is ready.
    front_yield_streak: Mutex<std::collections::BTreeMap<u32, u32>>,
    // Spin sampler (see `SpinTrack`): per-thread consecutive-turn
    // same-RIP/backedge counter, updated once at each preempted turn
    // end. The top spinner is surfaced by the stall dump so a freeze
    // names the spinning thread and RIP instead of only flat counters.
    spin_tracks: Mutex<std::collections::BTreeMap<u32, SpinTrack>>,
    // Holder/releaser boost (see `BLOCKED_BOOST_TURNS` below):
    // `blocked_since_turn` records the `report.turns` value at which each
    // thread parked (`RunState::Blocked`); entries are dropped when the
    // thread leaves Blocked. `releaser_boost` is the most recent thread
    // whose slice signaled (wake generation moved during its slice)
    // while another thread was blocked — the releaser/signalers most
    // likely to release the next lock or complete the work waiters need.
    // It is a one-turn credit consumed by the next `next_ready` pick.
    releaser_boost: Mutex<Option<u32>>,
    blocked_since_turn: Mutex<std::collections::BTreeMap<u32, usize>>,
    // Latch-stall alarm state (see `LatchStallState`): episodes tracked
    // across `cix_snapshot` samples, one-shot per episode. Only fed from
    // snapshots, which run only under `cix_trace`.
    latch_stall: Mutex<LatchStallState>,
    // Title-watchdog feeder (see `WatchdogFeedState` below): enabled unless
    // `XENORA_WATCHDOG_FEED=0`. The heartbeat VA itself is resolved per run
    // in `run_with_engine`, gated on the same trap bytes `cix_snapshot`
    // checks, so a different title build never feeds unrelated data.
    watchdog_feeding: bool,
    watchdog_feed: Mutex<WatchdogFeedState>,
    // Reusable `pump_graphics` buffers (see `PumpScratch`): capacities
    // are retained across turns so the per-turn graphics pump performs
    // no heap allocation of its own in steady state.
    pump_scratch: Mutex<PumpScratch>,
}

/// Per-turn buffers for `pump_graphics`, reused across turns. `cells`
/// is the revalidated fence-cell list handed to the V33/V36 pumps and
/// `before` its parallel pre-pump completed values (one `u64` per cell:
/// every surviving cell had a readable completed value at validation,
/// so no `Option` wrapper is needed). `changed_cells` collects the
/// cells whose completed value moved across the pumps. Only
/// `pump_graphics` takes this scratch, after the graphics lock, and it
/// releases it before waking address waiters or polling fence events,
/// so it never extends any existing lock ordering.
#[derive(Default)]
struct PumpScratch {
    /// Fence-cell snapshot fetched at the top of `pump_graphics`
    /// (before the graphics lock, preserving that lock ordering).
    /// The fetch API in `fences.rs` returns an owned `Vec`, so its
    /// internal clone still allocates per turn — eliminating that
    /// needs a fill-buffer API there — but the scheduler-side buffer
    /// and its capacity are retained across turns here instead of a
    /// fresh `Vec` per turn: `clear` + `extend_from_slice` reuses the
    /// grown capacity in steady state. Zero semantic change.
    snapshot: Vec<(GraphicsHandle, u64)>,
    cells: Vec<(GraphicsHandle, u64)>,
    before: Vec<u64>,
    changed_cells: Vec<u64>,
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
    /// Top spin-sampler entry at dump time (thread, RIP, consecutive
    /// same-RIP/backedge turn-end count), when any thread had ended at
    /// least two consecutive quanta at the same RIP.
    spin: Option<SpinSample>,
}

/// One thread's spin-sampler attribution at a point in time: the guest
/// thread, the RIP its quanta keep ending at, and how many consecutive
/// turn ends landed there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SpinSample {
    thread: u32,
    rip: u64,
    spins: u32,
}

/// Per-thread spin-sampler state. Updated only at a preempted turn end
/// (see `Scheduler::note_spin`), never per instruction, so sampling a
/// spinning guest costs one map update per quantum.
#[derive(Debug, Clone, Copy)]
struct SpinTrack {
    rip: u64,
    spins: u32,
}

/// Next spin track after a turn that started at `start_rip` and ended
/// at `end_rip`: the streak grows when the turn ends where the
/// previous turn end did (same-RIP quantum ends) or where this slice
/// began (a backedge to the slice entry — the slice looped back to
/// its own start); any other end RIP restarts the streak at one.
fn spin_count_next(prev: Option<SpinTrack>, start_rip: u64, end_rip: u64) -> SpinTrack {
    match prev {
        Some(track) if track.rip == end_rip || start_rip == end_rip => SpinTrack {
            rip: end_rip,
            spins: track.spins.saturating_add(1),
        },
        _ => SpinTrack {
            rip: end_rip,
            spins: 1,
        },
    }
}

/// The spinner to name in a stall dump: the highest consecutive
/// same-RIP/backedge count, offered only once a thread has repeated
/// an end RIP (at least two consecutive turn ends). Lowest thread id
/// wins ties, keeping the choice deterministic.
fn top_spin_sample(tracks: &std::collections::BTreeMap<u32, SpinTrack>) -> Option<SpinSample> {
    let mut best: Option<SpinSample> = None;
    for (&thread, track) in tracks {
        if track.spins < 2 {
            continue;
        }
        if best.is_none_or(|sample| track.spins > sample.spins) {
            best = Some(SpinSample {
                thread,
                rip: track.rip,
                spins: track.spins,
            });
        }
    }
    best
}

/// Boot-state globals sampled by `cix_snapshot` alongside the heartbeat,
/// from oracle-measured RVAs for this title build: the splash-screen
/// pointer at `+0x7453f10` (non-null while the `xbs_splash` loading bar
/// shows, cleared when the splash ends) and the `fwuiAppManager` pointer
/// at `+0x9e24e10`. Reads are memory-only — the oracle's
/// `IsAppActive`/`GetAppState` guest calls are never invoked — and every
/// field degrades to `None` (unknown) on an unreadable page rather than
/// faulting. The manager's entry count is deliberately not decoded: no
/// verified layout offset for it exists in this repo, so only the raw
/// words at the manager pointer are dumped for correlation with the
/// oracle's boot-flow sub-state hashes (see `boot_flow_hint`).
const BOOT_SPLASH_OFFSET: u64 = 0x7453f10;
const BOOT_MANAGER_OFFSET: u64 = 0x9e24e10;
/// Raw u32 words dumped from the manager pointer target.
const BOOT_MANAGER_WORDS: usize = 32;

#[derive(Debug, Clone, Copy)]
struct BootStateSample {
    splash_ptr: Option<u64>,
    manager_ptr: Option<u64>,
    manager_words: Option<[u32; BOOT_MANAGER_WORDS]>,
}

impl BootStateSample {
    /// Sample both globals relative to `main_base`. Only called from
    /// `cix_snapshot` behind the same trap-byte build gate as the
    /// heartbeat read, so a different title build never samples these
    /// offsets. Unreadable memory yields `None` fields, never an error.
    fn sample(memory: &GuestMemory, main_base: u64) -> Self {
        let splash_ptr = memory
            .read_u64(main_base.saturating_add(BOOT_SPLASH_OFFSET))
            .ok();
        let manager_ptr = memory
            .read_u64(main_base.saturating_add(BOOT_MANAGER_OFFSET))
            .ok();
        let manager_words = manager_ptr.filter(|ptr| *ptr != 0).and_then(|ptr| {
            let mut bytes = [0u8; BOOT_MANAGER_WORDS * 4];
            memory.read_bytes(ptr, &mut bytes).ok()?;
            let mut words = [0u32; BOOT_MANAGER_WORDS];
            for (word, chunk) in words.iter_mut().zip(bytes.chunks_exact(4)) {
                *word = u32::from_le_bytes(chunk.try_into().expect("4-byte chunk"));
            }
            Some(words)
        });
        Self {
            splash_ptr,
            manager_ptr,
            manager_words,
        }
    }

    /// True while the splash pointer is non-null, false once cleared,
    /// `None` when the global could not be read.
    fn splash_open(&self) -> Option<bool> {
        self.splash_ptr.map(|ptr| ptr != 0)
    }

    fn flow_hint(&self) -> Option<&'static str> {
        // Oracle sub-state hashes first (see `boot_flow_hint`). The
        // fallbacks below are indicative only: no verified layout maps
        // the splash/manager pointers to a boot-flow stage, so
        // "movie" (splash still open) and "picker" (splash cleared but
        // the app manager exists) are correlations to check against
        // the oracle, never established stage identifications.
        if let Some(hint) = self
            .manager_words
            .as_ref()
            .and_then(|words| boot_flow_hint(words))
        {
            return Some(hint);
        }
        if self.splash_open() == Some(true) {
            return Some("movie");
        }
        if self.manager_ptr.is_some_and(|ptr| ptr != 0) {
            return Some("picker");
        }
        None
    }
}

/// Match raw manager words against the oracle-reported boot-flow
/// sub-state hashes: root app (`0xbaab6434`, pre-IIS / during `.bik`),
/// IIS (`0x45116851`), and calibration (`~0x20e58783`, approximate in
/// the oracle, so this match is indicative only).
fn boot_flow_hint(words: &[u32]) -> Option<&'static str> {
    words.iter().find_map(|&word| match word {
        0xbaab_6434 => Some("root"),
        0x4511_6851 => Some("iis"),
        0x20e5_8783 => Some("calibration~"),
        _ => None,
    })
}

/// Guest streaming-pool globals sampled by `cix_snapshot` alongside the
/// heartbeat, from Codex/larp preferred-base RVAs for this title build
/// (runtime address = main image base + RVA): the starved byte at
/// `+0x098d26d0`, used bytes at `+0x098d26d8`, the pool budget at
/// `+0x09c3e060`, and the peak at `+0x075ddb98`. The used/budget/peak
/// byte counts are read as `u64` (the used counter sits 8 bytes after
/// the starved byte and the category-budget array follows it 8 bytes
/// later, consistent with `u64` alignment). Reading `stream_used`
/// against `stream_budget` with `streaming_starved` set shows whether
/// the guest streaming pool is starved (the #5467/#2203 deadlock class)
/// or merely progressing. Reads are memory-only and every field
/// degrades to `None` (unknown) on an unreadable page rather than
/// faulting; only called inside the same trap-byte gate as the
/// heartbeat read, so a different title build never samples these
/// offsets.
const STREAMING_STARVED_OFFSET: u64 = 0x098d26d0;
const STREAMING_USED_OFFSET: u64 = 0x098d26d8;
const STREAMING_BUDGET_OFFSET: u64 = 0x09c3e060;
const STREAMING_PEAK_OFFSET: u64 = 0x075ddb98;

#[derive(Debug, Clone, Copy)]
struct StreamingSample {
    starved: Option<u8>,
    used: Option<u64>,
    budget: Option<u64>,
    peak: Option<u64>,
}

impl StreamingSample {
    /// Sample the streaming globals relative to `main_base`. Only
    /// called from `cix_snapshot` behind the trap-byte build gate.
    /// Unreadable memory yields `None` fields, never an error.
    fn sample(memory: &GuestMemory, main_base: u64) -> Self {
        Self {
            starved: memory
                .read_u8(main_base.saturating_add(STREAMING_STARVED_OFFSET))
                .ok(),
            used: memory
                .read_u64(main_base.saturating_add(STREAMING_USED_OFFSET))
                .ok(),
            budget: memory
                .read_u64(main_base.saturating_add(STREAMING_BUDGET_OFFSET))
                .ok(),
            peak: memory
                .read_u64(main_base.saturating_add(STREAMING_PEAK_OFFSET))
                .ok(),
        }
    }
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
        spin: Option<SpinSample>,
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
            spin,
        })
    }
}

/// Latch-stall alarm (one-shot `[xenora-latch-stall]` marker, sibling of
/// `[xenora-stall]`): two guest latch patterns sampled by `cix_snapshot`
/// mean a graph/latch wait is armed but nothing is outstanding to ever
/// complete it — the guest thread parked on it will never be woken by
/// guest progress.
///
/// - Condition A (`Global`): `latch_global` (the +0x608 completion
///   counter) reads exactly [`LATCH_STALL_GLOBAL_VALUE`] — armed (the
///   wait site xadds `0x8000_0000`) with one submission still counted —
///   for [`LATCH_STALL_SNAPSHOTS`] consecutive snapshots. A transient
///   armed value between submit and barrier callback is normal; ten
///   consecutive snapshots (the periodic cadence is >= 1s) is not.
/// - Condition B (`GraphZero`): `graph_outstanding` (+0xB0) reads
///   `Some(0)` while the graph lifecycle latch (+0x48) is armed, where
///   armed means its sign/arm bit [`LATCH_ARMED_BIT`] is set — the same
///   `xadd 0x8000_0000` arming idiom as the +0x608 counter. Zero
///   outstanding nodes at the submit gate means nothing was enqueued,
///   so nothing can decrement the armed latch. This fires on the first
///   snapshot the conjunction holds (already >= 1s at the periodic
///   cadence); no persistence count is required for B.
///
/// An episode is a run of consecutive snapshots satisfying one
/// condition; each condition dumps at most once per episode and re-arms
/// only after a snapshot where its condition does not hold. Unreadable
/// fields (`None`) never satisfy a condition. Purely diagnostic: no
/// scheduling decision reads this state.
const LATCH_STALL_GLOBAL_VALUE: u32 = 0x8000_0001;
const LATCH_STALL_SNAPSHOTS: usize = 10;
const LATCH_ARMED_BIT: u32 = 0x8000_0000;

fn graph_latch_armed(graph_latch48: Option<u32>) -> bool {
    graph_latch48.is_some_and(|value| value & LATCH_ARMED_BIT != 0)
}

#[derive(Default)]
struct LatchStallState {
    global_run: usize,
    global_dumped: bool,
    graph_run: usize,
    graph_dumped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LatchStallKind {
    /// `latch_global == LATCH_STALL_GLOBAL_VALUE` persisted.
    Global,
    /// `graph_outstanding == 0` while the +0x48 latch is armed.
    GraphZero,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LatchStallSummary {
    kind: LatchStallKind,
    /// Consecutive snapshots satisfying the firing condition (`>=
    /// LATCH_STALL_SNAPSHOTS` for `Global`, 1 for `GraphZero`).
    snapshots: usize,
    latch_global: Option<u32>,
    graph_outstanding: Option<u32>,
    graph_latch48: Option<u32>,
}

impl LatchStallState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Record one snapshot's latch fields. Returns a summary exactly
    /// once per episode per condition (see the type-level comment).
    fn observe(
        &mut self,
        latch_global: Option<u32>,
        graph_outstanding: Option<u32>,
        graph_latch48: Option<u32>,
    ) -> Option<LatchStallSummary> {
        let global_holds = latch_global == Some(LATCH_STALL_GLOBAL_VALUE);
        if global_holds {
            self.global_run = self.global_run.saturating_add(1);
        } else {
            self.global_run = 0;
            self.global_dumped = false;
        }
        let graph_holds = graph_outstanding == Some(0) && graph_latch_armed(graph_latch48);
        if graph_holds {
            self.graph_run = self.graph_run.saturating_add(1);
        } else {
            self.graph_run = 0;
            self.graph_dumped = false;
        }
        if global_holds && !self.global_dumped && self.global_run >= LATCH_STALL_SNAPSHOTS {
            self.global_dumped = true;
            return Some(LatchStallSummary {
                kind: LatchStallKind::Global,
                snapshots: self.global_run,
                latch_global,
                graph_outstanding,
                graph_latch48,
            });
        }
        if graph_holds && !self.graph_dumped {
            self.graph_dumped = true;
            return Some(LatchStallSummary {
                kind: LatchStallKind::GraphZero,
                snapshots: self.graph_run,
                latch_global,
                graph_outstanding,
                graph_latch48,
            });
        }
        None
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
// Feed conditions, observable by the scheduler: (a) the previous turn
// was host-dominated (≥10 ms of wall time for at most one quantum of
// guest instructions — pipeline creation, graphics pumps, native
// waits), (b) any guest thread is currently blocked in a wait
// (fence/pipeline waits park the waiter while the host progresses it),
// or (c) the WAITING term — pipelines have been created (admitted to
// the graphics registries) since the last finalized draw, i.e.
// created-but-not-yet-drawn pipelines are outstanding. This mirrors
// the reference feeder condition `heartbeat != 0 && (WAITING != 0 ||
// IN_WAIT != 0 || AT_PHASES || GBV-on)`: (b) is the IN_WAIT analogue
// and (a) the AT_PHASES/host-busy analogue; (c) was the missing term.
// Condition (c) is derived in `feed_watchdog` from the milestone
// counters `milestone_counters()` already exposes (pipelines created
// and draws finalized) — no new plumbing into the graphics layer.
// Outside (c), neither condition alone feeds: the heartbeat must also
// have been static for a full cadence, so a guest main loop that is
// advancing the heartbeat itself is never written to, and a static
// heartbeat with no condition holding (guest code spinning or hung
// with no host work outstanding) is deliberately not fed, leaving the
// title's own watchdog — and the scheduler's deadlock outcome —
// intact. While (c) holds the feed is unconditional apart from the
// `heartbeat != 0` gate and the 500 ms cadence: the guest-advanced
// suppression below is skipped, so a guest advance landing while
// pipelines are outstanding does not defer feeding. The trap-byte
// build gate (`watchdog_heartbeat_va`) and the `XENORA_WATCHDOG_FEED=0`
// opt-out gate every path here, WAITING included.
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
    /// Last milestone counters sampled by `feed_watchdog` (see
    /// `note_milestones`): cumulative pipelines admitted and draws
    /// finalized in the graphics context.
    milestone_pipelines_created: Option<u64>,
    milestone_draws: Option<u64>,
    /// `pipelines_created` as of the most recent draws advance (or of
    /// the first milestone sample): created-but-not-yet-drawn
    /// pipelines are the excess over this baseline.
    pipelines_created_at_last_draw: u64,
}

impl WatchdogFeedState {
    /// Record one milestone-counter sample and report the WAITING
    /// term: pipelines were created since the last finalized draw
    /// (`pipelines_created` exceeds its value at the most recent draws
    /// advance). The cumulative totals cannot be compared directly
    /// (`pipelines_created > draws`): draws count draw calls, which
    /// quickly and permanently outnumber pipelines, so that form
    /// would switch WAITING off forever after the first frames and
    /// miss every later creation burst. The delta form instead
    /// tracks a creation burst while it is outstanding — no draw can
    /// finalize while the main loop is blocked inside synchronous
    /// pipeline creation, so WAITING holds for the whole burst and
    /// clears at the first draw after it. A draw advance rebaselines
    /// to the then-current created count, so one draw is taken as
    /// "created pipelines have begun to be consumed" even though the
    /// counters cannot say which or how many pipelines it used.
    fn note_milestones(&mut self, pipelines_created: u64, draws: u64) -> bool {
        // A created-count regression means the counters restarted
        // (new graphics context); rebaseline like a draw advance
        // rather than reporting the stale excess as outstanding.
        let created_reset = self
            .milestone_pipelines_created
            .is_some_and(|prev| pipelines_created < prev);
        if created_reset || self.milestone_draws.is_none() || self.milestone_draws != Some(draws) {
            self.pipelines_created_at_last_draw = pipelines_created;
        }
        self.milestone_pipelines_created = Some(pipelines_created);
        self.milestone_draws = Some(draws);
        pipelines_created > self.pipelines_created_at_last_draw
    }

    /// Sample the heartbeat at `now`. `host_busy_now` is feed condition
    /// (a) or (b) holding at this iteration; `waiting_now` is the
    /// WAITING term (c) from `note_milestones`. Returns the value to
    /// store (`heartbeat + 1`, wrapping) when a feed is due.
    fn observe(
        &mut self,
        now: std::time::Instant,
        heartbeat: u64,
        host_busy_now: bool,
        waiting_now: bool,
    ) -> Option<u64> {
        if host_busy_now || waiting_now {
            self.busy_until = Some(now + WATCHDOG_FEED_INTERVAL);
        }
        let guest_advanced = self.prev_heartbeat.is_some_and(|prev| prev != heartbeat)
            && self.last_fed_value != Some(heartbeat);
        self.prev_heartbeat = Some(heartbeat);
        if heartbeat == 0 {
            // Reference feeder gate: a zero heartbeat is never fed,
            // WAITING included — there is no live main loop to keep.
            return None;
        }
        if waiting_now {
            // Unconditional while WAITING holds (apart from the
            // heartbeat != 0 gate above and the cadence below): the
            // guest-advanced suppression and the static-for-a-cadence
            // requirement are both skipped, so feeding starts the
            // first iteration the term is observed and a guest
            // advance landing during a creation burst does not defer
            // it. The static clock is still initialized for the
            // non-WAITING path that follows.
            if self.static_since.is_none() {
                self.static_since = Some(now);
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
            return Some(new_value);
        }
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
            milestone_first_present_pipelines: Mutex::new(None),
            interpreter_exit: Mutex::new(None),
            wake_last_tried: Mutex::new(std::collections::BTreeMap::new()),
            wake_last_dispatch_turn: Mutex::new(std::collections::BTreeMap::new()),
            front_yield_streak: Mutex::new(std::collections::BTreeMap::new()),
            spin_tracks: Mutex::new(std::collections::BTreeMap::new()),
            releaser_boost: Mutex::new(None),
            blocked_since_turn: Mutex::new(std::collections::BTreeMap::new()),
            latch_stall: Mutex::new(LatchStallState::default()),
            watchdog_feeding: std::env::var("XENORA_WATCHDOG_FEED").ok().as_deref() != Some("0"),
            watchdog_feed: Mutex::new(WatchdogFeedState::default()),
            pump_scratch: Mutex::new(PumpScratch::default()),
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
        self.wake_last_dispatch_turn
            .lock()
            .expect("wake dispatch turns")
            .clear();
        self.front_yield_streak
            .lock()
            .expect("front yield streaks")
            .clear();
        self.spin_tracks.lock().expect("spin sampler").clear();
        self.blocked_since_turn
            .lock()
            .expect("blocked-since turns")
            .clear();
        *self.releaser_boost.lock().expect("releaser boost") = None;
        self.latch_stall.lock().expect("latch stall").reset();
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
            // Watchdog sampling is gated twice over: the per-turn
            // `Instant` below is only taken when a heartbeat VA was
            // verified for this run (with no VA, `feed_watchdog` is a
            // no-op and the duration is never consumed), and the feed
            // itself is sampled every 64 turns instead of every turn —
            // the feeder's internal 500 ms cadence and the title
            // watchdog's 30 s tolerance are both far coarser than the
            // sampling period, so behavior is unchanged.
            if watchdog_va.is_some() && report.turns & 63 == 0 {
                self.feed_watchdog(memory, watchdog_va, last_turn_duration);
            }
            if self.cix_trace {
                cix_sample = cix_sample.wrapping_add(1);
                if cix_sample % 256 == 0 && cix_last.elapsed().as_secs() >= 1 {
                    self.cix_snapshot("periodic", main_id, &report, memory);
                    cix_last = std::time::Instant::now();
                }
            }
            let turn_started = watchdog_va.is_some().then(std::time::Instant::now);
            match self.turn(engine, memory, main_id, budget, &mut report) {
                Turn::Continue => {}
                Turn::Stop(outcome) => {
                    report.outcome = outcome;
                    break;
                }
            }
            if let Some(turn_started) = turn_started {
                last_turn_duration = turn_started.elapsed();
            }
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
        let Some(id) = self.next_ready(report.turns) else {
            // When not notifying, the graphics pump above and the wake
            // retries have already run this turn without freeing a waiter.
            // A spent budget may have left waiters untried, and must not sleep.
            if report.instructions >= budget {
                return Turn::Continue;
            }
            return self.idle();
        };
        report.turns += 1;
        // Guest thread priorities are deliberately not mapped to quantum
        // here: `GuestThread` carries no priority and the services layer
        // keeps only the main thread's `SetThreadPriority` value, which
        // this scheduler never reads. Every ready thread therefore gets
        // the full FIFO quantum below, so `THREAD_PRIORITY_IDLE` receives
        // the same weight as any other ready thread — the minimum weight
        // is the whole quantum, never a starved share.
        let turn = self.take_credit(id).unwrap_or(self.quantum);
        let limit = turn.min(budget.saturating_sub(report.instructions));
        if limit == 0 {
            self.requeue(id);
            return Turn::Continue;
        }
        let before = report.instructions;
        // Slice-entry RIP for the spin sampler's backedge check; read
        // once here (the sampler itself updates only at turn end).
        let start_rip = self.thread_rip(id, main_id, report);
        // Wake generation before the slice: a move during the slice
        // means this thread signaled/released something (see the
        // Preempted arm's releaser boost).
        let generation_before = self.state.hooks.wake_generation();
        let stop = self.run_thread(engine, memory, id, main_id, limit, report);
        match stop {
            Stop::Outcome(outcome) => {
                self.clear_spin(id);
                self.clear_blocked_since(id);
                Turn::Stop(outcome)
            }
            Stop::Ended => {
                self.clear_front_yield_streak(id);
                self.clear_spin(id);
                self.clear_blocked_since(id);
                // Waiters on this thread's object can now complete.
                self.bump_wake_generation();
                Turn::Continue
            }
            Stop::Notification => {
                self.clear_front_yield_streak(id);
                self.clear_spin(id);
                self.clear_blocked_since(id);
                // Even when this quantum is exhausted the callback sequence
                // retains the next turn. The total run budget still applies.
                self.requeue(id);
                Turn::Continue
            }
            Stop::Blocked => {
                self.clear_front_yield_streak(id);
                self.clear_spin(id);
                self.note_blocked_since(id, report.turns);
                self.note_wake_dispatched(id, report.turns);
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
                let consumed = report.instructions - before;
                let left = turn.saturating_sub(consumed);
                // Spin sampler: one update per preempted turn end,
                // naming a thread whose quanta keep ending at the
                // same RIP (or looping back to the slice entry). The
                // count is only ever read by the stall dump.
                match (start_rip, self.thread_rip(id, main_id, report)) {
                    (Some(start), Some(end)) => {
                        self.note_spin(id, start, end);
                    }
                    _ => self.clear_spin(id),
                }
                self.clear_blocked_since(id);
                // Releaser boost: if this slice moved the wake
                // generation (it signaled/released/woke something)
                // while a waiter is parked, record this thread as the
                // most recent releaser. `next_ready` honors the credit
                // for exactly one pick, and only while some waiter has
                // been blocked > BLOCKED_BOOST_TURNS turns (see
                // `next_ready` and the limits comment there).
                if self.state.hooks.wake_generation() != generation_before {
                    self.note_releaser_if_waiters(id);
                }
                // Bound the signaling-keeps-the-turn rule: a slice that
                // stops at a service call requeues at the front, so a
                // tight call/yield/poll loop holds the front turn after
                // turn — each turn also pays the graphics pump and wake
                // pass — starving every other ready thread. The streak
                // therefore counts consecutive front TURNS of any slice
                // size (a ≥5-instruction poll slice must not reset it
                // forever), but only while another thread is ready to
                // take the turn being monopolized: with nobody else
                // ready, front requeueing starves no one. After
                // `MAX_CONSECUTIVE_FRONT_YIELDS` such front turns the
                // thread rotates to the back instead. Its leftover
                // credit is preserved, so no quantum is lost or
                // invented, and the streak restarts once other threads
                // have run. (`id` is not in the queue right now, so
                // `has_ready` sees only the other threads.)
                // Explicit yields (`Sleep(0)`, `SwitchToThread`) already
                // arrive with `front == false` and rotate immediately;
                // immediate-return polls (timeout=0 waits) consume one
                // counted instruction per call toward this same credit.
                let another_ready = self.has_ready();
                let streak = self.next_front_yield_streak(id, front, another_ready);
                let rotate = front && another_ready && front_yield_rotates(streak);
                if rotate {
                    self.clear_front_yield_streak(id);
                }
                let mut table = self.state.threads.lock().expect("guest thread table");
                if let Some(thread) = table.threads.get_mut(&id) {
                    if front && left > 0 {
                        thread.credit = Some(left);
                        if rotate {
                            table.queue.push_back(id);
                        } else {
                            table.queue.push_front(id);
                        }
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
        // Fetched before the graphics lock (its cache lock is a leaf,
        // never held across the graphics lock — see the doc comment
        // above); the owned buffer is then copied into the reused
        // `PumpScratch::snapshot` below once that lock is taken.
        let fetched = self.state.scheduler_fence_cell_snapshot();
        let mut graphics = self.state.graphics.lock().expect("guest graphics state");
        let frame_pending = graphics.frame_pending_submissions();
        if fetched.is_empty() {
            // No fence cells to publish: the pumps still drain suspended
            // jobs, and a frame-pending change is the only progress
            // signal available (there are no completed values to
            // compare). Same sentinel and logging as below.
            graphics
                .phoenix_v33_pump_with_cells(memory, &[])
                .map_err(|error| {
                    eprintln!("[PHOENIX-V33-PUMP] {error:?}");
                    ExitReason::IllegalInstruction(0xfe)
                })?;
            graphics
                .phoenix_v36_pump_with_cells(memory, &[])
                .map_err(|error| {
                    eprintln!("[PHOENIX-V36-PUMP] {error:?}");
                    ExitReason::IllegalInstruction(0xfe)
                })?;
            let progress = graphics.frame_pending_submissions() != frame_pending;
            drop(graphics);
            if progress {
                self.bump_wake_generation();
            }
            self.state.poll_ready_fence_events();
            return Ok(());
        }
        // Reused across turns (see `PumpScratch`): capacities survive,
        // so a steady-state turn allocates nothing here beyond the
        // snapshot clone above. The fetched snapshot is copied into
        // the retained buffer (`clear` + extend reuses its capacity);
        // the fetched `Vec` itself is freed at the end of this call.
        let mut scratch = self.pump_scratch.lock().expect("graphics pump scratch");
        scratch.snapshot.clear();
        scratch.snapshot.extend_from_slice(&fetched);
        scratch.cells.clear();
        scratch.before.clear();
        scratch.changed_cells.clear();
        // One validation pass per snapshotted cell, in the original
        // order (fence first, then the mapped-cell read): the pre-pump
        // completed value is kept from the same `fence_completed_value`
        // lookup that proves the fence still exists. This replaces the
        // previous three lookups per cell per turn (validate, collect
        // `before`, collect `after`) and the two `Vec<Option<u64>>`
        // snapshots with this single fused pass.
        // Index loop (copied pair) so pushes into `cells`/`before`
        // never borrow-conflict with the snapshot being scanned.
        for index in 0..scratch.snapshot.len() {
            let (fence, cell) = scratch.snapshot[index];
            if let Ok(value) = graphics.fence_completed_value(fence)
                && memory.read_u64(cell).is_ok()
            {
                scratch.cells.push((fence, cell));
                scratch.before.push(value);
            }
        }
        // Same sentinel and logging as the fence service boundaries. Their
        // `FAULT` constant is module-private to `d3d12_device`.
        graphics
            .phoenix_v33_pump_with_cells(memory, &scratch.cells)
            .map_err(|error| {
                eprintln!("[PHOENIX-V33-PUMP] {error:?}");
                ExitReason::IllegalInstruction(0xfe)
            })?;
        graphics
            .phoenix_v36_pump_with_cells(memory, &scratch.cells)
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
        // `idle` can declare deadlock. `before` holds a readable value
        // for every surviving cell by construction, so comparing the
        // post-pump `Option` against `Some(before)` preserves the
        // previous snapshot comparison exactly (a fence that stopped
        // resolving across the pumps still counts as changed).
        for i in 0..scratch.cells.len() {
            let (fence, cell) = scratch.cells[i];
            if graphics.fence_completed_value(fence).ok() != Some(scratch.before[i]) {
                scratch.changed_cells.push(cell);
            }
        }
        let progress = graphics.frame_pending_submissions() != frame_pending
            || !scratch.changed_cells.is_empty();
        // Take the changed list out and release both locks before
        // waking waiters or polling fence events, as before; its buffer
        // and capacity go straight back into the scratch below.
        let mut changed_cells = std::mem::take(&mut scratch.changed_cells);
        drop(scratch);
        drop(graphics);
        if progress {
            self.bump_wake_generation();
        }
        // Publication wakes address waiters on the changed cells (the
        // reference model stores then WakeByAddressAll), so a thread
        // parked in WaitOnAddress on a fence cell completes promptly
        // even without a guest WakeByAddress call.
        for &cell in &changed_cells {
            self.state.wake_address(cell, true);
        }
        changed_cells.clear();
        {
            let mut scratch = self.pump_scratch.lock().expect("graphics pump scratch");
            scratch.changed_cells = changed_cells;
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
        // Startup-milestone counters, sampled before the locks below:
        // explicit presents, pipelines admitted, draws finalized, and
        // DirectStorage outcomes. Taken alone so the graphics lock is
        // never held across the thread-table lock.
        let (presents, pipelines_created, draws) = self
            .state
            .graphics
            .lock()
            .expect("guest graphics state")
            .milestone_counters();
        // Batch split at the first present (diagnostic only): latch the
        // `pipelines_created` total the first time a snapshot observes
        // `presents > 0`, and report later creations as
        // `pipelines_after_first_present` (batch 2; batch 1 is the
        // remainder of `pipelines_created`). On the reference the guest
        // detours its frame-render-phases creation and waits for all
        // pipelines to be made before the first phases run, then creates
        // a second batch after Start; Xenora compiles synchronously at
        // creation, so no such barrier exists here and this counter is
        // only a snapshot-cadence approximation of that boundary —
        // creations between the actual first present and the latching
        // snapshot count as batch 1. A zero present count (fresh
        // graphics context) or a regressed total clears/re-latches the
        // baseline so a reused scheduler cannot report stale values.
        let pipelines_after_first_present = {
            let mut baseline = self
                .milestone_first_present_pipelines
                .lock()
                .expect("milestone baseline");
            if presents == 0 {
                *baseline = None;
                0
            } else {
                let base = baseline.get_or_insert(pipelines_created);
                if pipelines_created < *base {
                    *base = pipelines_created;
                    0
                } else {
                    pipelines_created - *base
                }
            }
        };
        let storage_completed = self
            .state
            .storage_completed
            .load(std::sync::atomic::Ordering::Relaxed);
        let storage_failed = self
            .state
            .storage_failed
            .load(std::sync::atomic::Ordering::Relaxed);
        let bink_open_calls = self
            .state
            .bink_open_calls
            .load(std::sync::atomic::Ordering::Relaxed);
        let steps = self.cix_steps.lock().expect("CIX counters");
        let table = self.state.threads.lock().expect("guest thread table");
        // Title watchdog heartbeat (reference-measured offsets, gated on
        // the trap instruction bytes so a different build never reads
        // meaning into unrelated data): a changing heartbeat with the
        // frame loop cycling means the main loop is alive and a
        // subsystem is parked; a frozen one means the watchdog thread
        // itself is starved or the build differs.
        // (heartbeat, quit byte, jobs outstanding, jobs word, jobs flag, boot state, streaming state)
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
                // Boot state (see `BootStateSample`): read inside this
                // same trap-byte gate, memory-only, every field
                // failure-tolerant.
                let boot = BootStateSample::sample(memory, main.base);
                // Streaming pool state (see `StreamingSample`): read
                // inside this same trap-byte gate, memory-only, every
                // field failure-tolerant.
                let streaming = StreamingSample::sample(memory, main.base);
                // Optional latch-counter watch (diagnostic): guest address
                // from XENORA_LATCH_WATCH_ADDR (hex), read memory-only.
                static LATCH_WATCH: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
                let latch_watch_addr = *LATCH_WATCH.get_or_init(|| {
                    std::env::var("XENORA_LATCH_WATCH_ADDR")
                        .ok()
                        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
                });
                let latch_watch = latch_watch_addr.and_then(|addr| memory.read_u32(addr).ok());
                // Optional latch-counter watch via the guest global
                // pointer (diagnostic): XENORA_LATCH_WATCH_GLOBAL holds
                // the runtime address of a pointer cell whose target is
                // the latch owner struct; the completion counter lives
                // at target+0x608 (static trace: submit increments once
                // per graph submission, the barrier callback xadds -1,
                // the wait arms with xadd 0x80000000).
                static LATCH_WATCH_GLOBAL: std::sync::OnceLock<Option<u64>> =
                    std::sync::OnceLock::new();
                let latch_global = *LATCH_WATCH_GLOBAL.get_or_init(|| {
                    std::env::var("XENORA_LATCH_WATCH_GLOBAL")
                        .ok()
                        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
                });
                let latch_global_watch = latch_global.and_then(|cell| {
                    let owner = memory.read_u64(cell).ok()?;
                    if owner == 0 {
                        return None;
                    }
                    memory.read_u32(owner + 0x608).ok()
                });
                // Same owner, graph fields (static trace): +0xB0 is the
                // outstanding graph-node count (zero at the submit gate
                // `0x14509b412` means nothing was enqueued), +0x48 is the
                // graph lifecycle latch armed by the previous-graph wait.
                let graph_fields_watch = latch_global.and_then(|cell| {
                    let owner = memory.read_u64(cell).ok()?;
                    if owner == 0 {
                        return None;
                    }
                    Some((
                        memory.read_u32(owner + 0xB0).ok(),
                        memory.read_u32(owner + 0x48).ok(),
                    ))
                });
                // Optional ring-buffer watch (diagnostic):
                // XENORA_RING_WATCH holds the runtime address of the
                // ring lock struct (hex). Count at +0x1E8, head
                // predecessor at +0x1E4; the head slot is
                // (pred + 1) % 24 in the +0x20 pointer array, and the
                // vtable is the first qword of the head object.
                // Every read failure-tolerant, like the other samples:
                // unset env, unreadable struct, null head pointer, or
                // unreadable head all degrade to `None`.
                static RING_WATCH: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
                let ring_watch = *RING_WATCH.get_or_init(|| {
                    std::env::var("XENORA_RING_WATCH")
                        .ok()
                        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
                });
                let (ring_count, ring_head_vtable) = match ring_watch {
                    Some(base) => {
                        let count = memory.read_u32(base.saturating_add(0x1E8)).ok();
                        let vtable =
                            memory
                                .read_u32(base.saturating_add(0x1E4))
                                .ok()
                                .and_then(|pred| {
                                    let cell = base
                                        .saturating_add(0x20)
                                        .saturating_add(8 * ring_head_index(pred));
                                    let head = memory.read_u64(cell).ok()?;
                                    if head == 0 {
                                        return None;
                                    }
                                    memory.read_u64(head).ok()
                                });
                        (count, vtable)
                    }
                    None => (None, None),
                };
                sample = Some((
                    value,
                    quit,
                    jobs,
                    jobs_word,
                    jobs_flag,
                    boot,
                    streaming,
                    latch_watch,
                    latch_global_watch,
                    graph_fields_watch,
                    ring_count,
                    ring_head_vtable,
                ));
            }
        }
        if let Some((
            value,
            quit,
            jobs,
            jobs_word,
            jobs_flag,
            boot,
            streaming,
            latch_watch,
            latch_global_watch,
            graph_fields_watch,
            ring_count,
            ring_head_vtable,
        )) = sample
        {
            let splash_open = boot
                .splash_open()
                .map_or("unknown", |open| if open { "true" } else { "false" });
            let splash_ptr = boot
                .splash_ptr
                .map_or_else(|| "unknown".to_owned(), |ptr| format!("{ptr:#x}"));
            let boot_mgr_ptr = boot
                .manager_ptr
                .map_or_else(|| "unknown".to_owned(), |ptr| format!("{ptr:#x}"));
            let boot_mgr_words = boot.manager_words.map_or_else(
                || "unknown".to_owned(),
                |words| {
                    words
                        .iter()
                        .map(|word| format!("{word:#010x}"))
                        .collect::<Vec<_>>()
                        .join(",")
                },
            );
            let boot_flow = boot.flow_hint().unwrap_or("unknown");
            let streaming_starved = streaming
                .starved
                .map_or_else(|| "unknown".to_owned(), |byte| byte.to_string());
            let stream_used = streaming
                .used
                .map_or_else(|| "unknown".to_owned(), |bytes| bytes.to_string());
            let stream_budget = streaming
                .budget
                .map_or_else(|| "unknown".to_owned(), |bytes| bytes.to_string());
            let stream_peak = streaming
                .peak
                .map_or_else(|| "unknown".to_owned(), |bytes| bytes.to_string());
            let graph_outstanding = graph_fields_watch.and_then(|(out, _)| out);
            let graph_latch48 = graph_fields_watch.and_then(|(_, latch)| latch);
            eprintln!(
                "[phoenix-cix] heartbeat={value} quit_byte={quit} jobs_outstanding={jobs} jobs_word={jobs_word} jobs_flag={jobs_flag} splash_open={splash_open} splash_ptr={splash_ptr} boot_mgr_ptr={boot_mgr_ptr} boot_flow={boot_flow} boot_mgr_words=[{boot_mgr_words}] streaming_starved={streaming_starved} stream_used={stream_used} stream_budget={stream_budget} stream_peak={stream_peak} latch_watch={latch_watch:x?} latch_global={latch_global_watch:x?} graph_outstanding={graph_outstanding:x?} graph_latch48={graph_latch48:x?} ring_count={ring_count:x?} ring_head_vtable={ring_head_vtable:x?}"
            );
            // Stall dump: main loop alive (heartbeat advancing) but the
            // job counters flat at zero for the whole threshold window.
            // One marker per episode; the per-thread dump is the
            // `cix_trace` call at the end of this snapshot. Gated on
            // `cix_trace` like the snapshots themselves (and `stall_s`
            // is forced to 0 when that trace is off).
            if self.cix_trace && self.stall_s > 0 {
                // Spin attribution sampled before the stall lock (the
                // two locks are never held together): the thread whose
                // quanta keep ending at one RIP, if any.
                let spin = self.top_spinner();
                let summary = self.stall.lock().expect("stall state").observe(
                    std::time::Instant::now(),
                    value,
                    jobs,
                    jobs_word,
                    jobs_flag,
                    spin,
                    self.stall_s,
                );
                if let Some(summary) = summary {
                    let (spin_thread, spin_rip, spins) = match summary.spin {
                        Some(sample) => (
                            sample.thread.to_string(),
                            format!("{:#x}", sample.rip),
                            sample.spins,
                        ),
                        None => ("unknown".to_owned(), "unknown".to_owned(), 0),
                    };
                    eprintln!(
                        "[xenora-stall] phase={phase} threshold_s={} flat_s={} snapshots={} heartbeat={}..{} heartbeat_delta={} jobs_outstanding={} jobs_word={} jobs_word_at_start={} jobs_flag={} spin_thread={spin_thread} spin_rip={spin_rip} spins={spins} splash_open={splash_open} boot_flow={boot_flow} boot_mgr_ptr={boot_mgr_ptr} qpc={now}",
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
            // Latch-stall alarm: one-shot `[xenora-latch-stall]` marker
            // per episode (see `LatchStallState`). Fed only from this
            // snapshot, so unreadable latch fields (watch disarmed or
            // owner pointer null) simply never satisfy a condition.
            if let Some(summary) = self.latch_stall.lock().expect("latch stall").observe(
                latch_global_watch,
                graph_outstanding,
                graph_latch48,
            ) {
                let condition = match summary.kind {
                    LatchStallKind::Global => "latch_global_persisted",
                    LatchStallKind::GraphZero => "graph_outstanding_zero_latched",
                };
                eprintln!(
                    "[xenora-latch-stall] phase={phase} condition={condition} snapshots={} latch_global={:x?} graph_outstanding={:x?} graph_latch48={:x?} qpc={now}",
                    summary.snapshots,
                    summary.latch_global,
                    summary.graph_outstanding,
                    summary.graph_latch48,
                );
            }
        } else if self.cix_trace {
            if self.stall_s > 0 {
                // No readable heartbeat this snapshot: advancing cannot be
                // claimed, so any open episode (and its one-shot credit) ends.
                self.stall.lock().expect("stall state").reset();
            }
            // Same for the latch alarm: no sample, no claimed episode.
            self.latch_stall.lock().expect("latch stall").reset();
        }
        // One-line milestone summary: reading presents/draws/storage
        // against jobs_outstanding shows how far startup got (offline
        // boot, intro graphics, setup/menus, world loading) without
        // correlating the scattered per-subsystem lines.
        let jobs_outstanding = match sample {
            Some((_, _, jobs, _, _, _, _, _, _, _, _, _)) => jobs.to_string(),
            None => "unavailable".to_owned(),
        };
        eprintln!(
            "[phoenix-cix] milestone phase={phase} presents={presents} pipelines_created={pipelines_created} pipelines_after_first_present={pipelines_after_first_present} draws={draws} storage_completed={storage_completed} storage_failed={storage_failed} jobs_outstanding={jobs_outstanding} bink_open_calls={bink_open_calls}"
        );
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
    /// service call) or any thread currently blocked in a wait. The
    /// WAITING term is derived here from the graphics milestone
    /// counters (taken alone, before the watchdog-feed lock, so the
    /// graphics lock is never held across it — the same standalone
    /// sampling `cix_snapshot` uses). A no-op when feeding is
    /// disabled, the build did not verify, or the heartbeat sample
    /// cannot be read.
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
        let (_, pipelines_created, draws) = self
            .state
            .graphics
            .lock()
            .expect("guest graphics state")
            .milestone_counters();
        let mut state = self.watchdog_feed.lock().expect("watchdog feed state");
        let waiting = state.note_milestones(pipelines_created, draws);
        if let Some(new_value) =
            state.observe(std::time::Instant::now(), sample, host_busy, waiting)
            && memory.write_u64(va, new_value).is_ok()
            && !state.announced
        {
            state.announced = true;
            eprintln!(
                "[xenora-watchdog] feeding the title heartbeat at {va:#x} every 500ms while host work (pipeline compilation, outstanding created-but-not-yet-drawn pipelines, or blocked waits) keeps the title's main loop still; XENORA_WATCHDOG_FEED=0 disables"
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

    /// Record the turn at which `id`'s pending call was last dispatched
    /// (from `wake`, or from the `turn` Blocked arm that parked it), for
    /// the generation-retry rate limit in `wake`.
    fn note_wake_dispatched(&self, id: u32, turns: usize) {
        self.wake_last_dispatch_turn
            .lock()
            .expect("wake dispatch turns")
            .insert(id, turns);
    }

    /// Whether `id` is currently suspended (re-checked at dispatch
    /// time in `wake`: a suspension can land earlier in the same pass,
    /// after `blocked` collected the candidates). A thread that has
    /// ended reads as not suspended; its retry ends immediately in
    /// `run_thread`, as before.
    fn thread_suspended(&self, id: u32) -> bool {
        let table = self.state.threads.lock().expect("guest thread table");
        table
            .threads
            .get(&id)
            .is_some_and(|thread| thread.suspend != 0)
    }

    /// Advance `id`'s front-turn streak (see `turn`'s Preempted arm)
    /// and return the new value; a zero streak removes the entry.
    fn next_front_yield_streak(&self, id: u32, front: bool, another_ready: bool) -> u32 {
        let mut streaks = self.front_yield_streak.lock().expect("front yield streaks");
        let next =
            front_yield_streak_next(streaks.get(&id).copied().unwrap_or(0), front, another_ready);
        if next == 0 {
            streaks.remove(&id);
        } else {
            streaks.insert(id, next);
        }
        next
    }

    fn clear_front_yield_streak(&self, id: u32) {
        self.front_yield_streak
            .lock()
            .expect("front yield streaks")
            .remove(&id);
    }

    /// Current RIP of a thread: the report's main CPU for the main
    /// thread, otherwise the CPU stored in its thread-table entry
    /// (`None` when the thread has ended or its CPU is not stored).
    /// Used only for the spin sampler's turn-boundary samples.
    fn thread_rip(&self, id: u32, main_id: u32, report: &ScheduleReport) -> Option<u64> {
        if id == main_id {
            return Some(report.main.rip);
        }
        let table = self.state.threads.lock().expect("guest thread table");
        table
            .threads
            .get(&id)
            .and_then(|thread| thread.cpu.as_ref())
            .map(|cpu| cpu.rip)
    }

    /// Record one preempted turn end for the spin sampler (see
    /// `SpinTrack`) and return the updated consecutive count.
    fn note_spin(&self, id: u32, start_rip: u64, end_rip: u64) -> u32 {
        let mut tracks = self.spin_tracks.lock().expect("spin sampler");
        let track = spin_count_next(tracks.get(&id).copied(), start_rip, end_rip);
        let spins = track.spins;
        tracks.insert(id, track);
        spins
    }

    /// Forget `id`'s spin streak (its turn blocked, ended, notified,
    /// or its end RIP could not be sampled), so a parked thread is
    /// never named as the spinner.
    fn clear_spin(&self, id: u32) {
        self.spin_tracks.lock().expect("spin sampler").remove(&id);
    }

    /// The spinner to surface in the stall dump, if any (see
    /// `top_spin_sample`).
    fn top_spinner(&self) -> Option<SpinSample> {
        let tracks = self.spin_tracks.lock().expect("spin sampler");
        top_spin_sample(&tracks)
    }

    /// Record the turn at which `id` parked, if not already recorded:
    /// wake retries re-park the same waiter, and insert-if-absent keeps
    /// the original park turn so the long-blocked measure spans the
    /// whole park.
    fn note_blocked_since(&self, id: u32, turns: usize) {
        self.blocked_since_turn
            .lock()
            .expect("blocked-since turns")
            .entry(id)
            .or_insert(turns);
    }

    /// Forget `id`'s park turn (it left Blocked: preempted, notified,
    /// ended, or faulted).
    fn clear_blocked_since(&self, id: u32) {
        self.blocked_since_turn
            .lock()
            .expect("blocked-since turns")
            .remove(&id);
    }

    /// Whether any parked thread has now been blocked for more than
    /// [`BLOCKED_BOOST_TURNS`] turns.
    fn any_long_blocked(&self, turns: usize) -> bool {
        let parked = self.blocked_since_turn.lock().expect("blocked-since turns");
        any_long_blocked_in(&parked, turns)
    }

    /// Record `id` as the most recent releaser/signalers, but only while
    /// some other thread is actually parked waiting — a signal nobody
    /// waits on earns no priority. Overwrites any earlier credit: only
    /// the most recent signaler is boosted, for one turn.
    fn note_releaser_if_waiters(&self, id: u32) {
        if self.any_blocked() {
            *self.releaser_boost.lock().expect("releaser boost") = Some(id);
        }
    }

    /// Remove and return the first thread that can run, with one
    /// exception: the most recent releaser/signalers recorded since the
    /// last pick is taken first — for exactly one pick, and only if
    /// some waiter has been blocked > [`BLOCKED_BOOST_TURNS`] turns at
    /// pick time. The credit is consumed by this pick either way
    /// (honored or expired), so a boost can never accumulate or repeat
    /// behind a spinner.
    ///
    /// Scope and limits, precisely: this scheduler cannot see lock
    /// ownership for guest-internal locks (guest-memory spinlocks,
    /// bitmap-serialized graph nodes and the like) — the owner lives in
    /// guest memory and no verified layout is decoded here, so no
    /// owner-specific boost exists for those. Service-implemented
    /// waits do record ownership (critical sections in `synch`,
    /// mutexes and `PendingWait` objects in `threads`), but those
    /// records are `pub(super)`/private to the services modules and
    /// not reachable from this file; an owner-precise boost would need
    /// a new scheduler-facing accessor there (out of scope here). What
    /// is reachable is the wake generation: any slice that signals
    /// while a waiter is parked marks its thread as releaser. For the
    /// same visibility reason INFINITE waits cannot be distinguished
    /// from timed ones here — blocked->256 turns is the proxy, and a
    /// long timed wait qualifying costs at most one boosted pick for
    /// the most recent signaler. A holder that has not signaled yet
    /// gets no boost from this mechanism; its bound is the FIFO queue
    /// plus the 8-turn front-yield rotation in `turn` (a front
    /// monopolizer rotates to the back, so every Ready holder runs
    /// within bounded turns — see `holder_boost_tests`).
    fn next_ready(&self, turns: usize) -> Option<u32> {
        let boosted = self.releaser_boost.lock().expect("releaser boost").take();
        let effective = if boosted.is_some() && self.any_long_blocked(turns) {
            boosted
        } else {
            None
        };
        let mut table = self.state.threads.lock().expect("guest thread table");
        let id = pick_ready(&table.queue, effective, |id| {
            table.threads.get(&id).is_some_and(|t| t.suspend == 0)
        })?;
        let position = table.queue.iter().position(|&queued| queued == id)?;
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
    /// Cheap readiness probe for a blocked thread, used two ways in
    /// `wake`: (a) when its wake generation has not moved, host-side
    /// publications (controller input, pump results, plain guest-memory
    /// writes) can satisfy a wait without any service signal bumping
    /// the generation; (b) when generation-due but rate-limited, to
    /// confirm the wait actually became ready before bypassing the
    /// 32-turn throttle (see `wake_may_dispatch`). Probing here is the
    /// cooperative equivalent of the reference model's
    /// poll-before-block: the retry itself (1 instruction) re-evaluates
    /// the full resume predicate, so a probe false-positive costs one
    /// counted instruction, never a wrong completion.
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
            // One lock for the retain and the per-candidate last-tried
            // snapshot, replacing the retain lock plus one lock per
            // candidate: a candidate's entry can only change when that
            // candidate itself is retried (by this pass, after its
            // decision) or by `turn`'s Blocked arm, which never runs
            // inside this pass, so the snapshot decides each retry
            // exactly as the previous per-candidate reads did. The
            // wake generation is still re-read per candidate below, so
            // a signal raised mid-pass by an earlier retry is seen by
            // later candidates in the same pass, as before. Inline
            // stack storage covers the common blocked-thread count;
            // larger passes spill to the heap once.
            const INLINE_TRIED: usize = 32;
            let mut inline_tried = [None; INLINE_TRIED];
            let mut spilled_tried: Vec<Option<u64>> = Vec::new();
            let mut inline_dispatch = [None; INLINE_TRIED];
            let mut spilled_dispatch: Vec<Option<usize>> = Vec::new();
            // With no blocked candidates both retain locks are skipped
            // outright (the common case while everything runs): stale
            // entries simply survive until the next non-empty pass
            // retains them away. The dispatch-turn snapshot rides the
            // same pass as the last-tried snapshot, so the per-candidate
            // loop below never re-locks the dispatch map; a candidate's
            // entry can only change when that candidate itself is
            // dispatched, after its decision (same reasoning as above).
            if !candidates.is_empty() {
                {
                    let mut tried = self.wake_last_tried.lock().expect("wake generations");
                    tried.retain(|id, _| candidates.iter().any(|&(_, candidate)| candidate == *id));
                    for (index, &(_, id)) in candidates.iter().enumerate() {
                        let last_tried = tried.get(&id).copied();
                        if index < INLINE_TRIED {
                            inline_tried[index] = last_tried;
                        } else {
                            spilled_tried.push(last_tried);
                        }
                    }
                }
                {
                    let mut dispatch = self
                        .wake_last_dispatch_turn
                        .lock()
                        .expect("wake dispatch turns");
                    dispatch
                        .retain(|id, _| candidates.iter().any(|&(_, candidate)| candidate == *id));
                    for (index, &(_, id)) in candidates.iter().enumerate() {
                        let last_dispatch = dispatch.get(&id).copied();
                        if index < INLINE_TRIED {
                            inline_dispatch[index] = last_dispatch;
                        } else {
                            spilled_dispatch.push(last_dispatch);
                        }
                    }
                }
            }
            let mut ended = false;
            for (index, &(_, id)) in candidates.iter().enumerate() {
                if report.instructions >= budget {
                    return None;
                }
                let generation = self.state.hooks.wake_generation();
                // Stagger probes across turns: an unstaggered probe per
                // candidate per turn measurably slows bulk execution
                // (lock + guest-memory reads), while a satisfiable wait
                // stays satisfiable until probed within a few turns.
                let probe_turn = report.turns.wrapping_add(id as usize) % 32 == 0;
                let last_tried = if index < INLINE_TRIED {
                    inline_tried[index]
                } else {
                    spilled_tried[index - INLINE_TRIED]
                };
                let last_dispatch = if index < INLINE_TRIED {
                    inline_dispatch[index]
                } else {
                    spilled_dispatch[index - INLINE_TRIED]
                };
                // Eligibility, in order: a forced pass (no ready thread,
                // so this precedes `idle`/deadlock) retries unconditionally;
                // a generation change or a due deadline (any waiter's —
                // the deadline owner cannot be identified from here, and
                // its retry normally clears the due state) makes the
                // trampoline worth re-running; otherwise only a
                // probe-ready wait (host-side publication with no signal)
                // retries. Non-forced dispatches are additionally
                // rate-limited to one per `WAKE_RETRY_MIN_TURNS` turns per
                // thread unless probe-ready: generations bump on
                // unrelated signals and pump progress, and parked INFINITE
                // waiters must not re-run their trampolines every turn
                // while other threads run. A due deadline is therefore
                // honored within that bounded window rather than
                // immediately, and immediately on the next forced pass.
                //
                // One gap in that throttle is closed here
                // (readiness-confirmed bypass, see `wake_may_dispatch`):
                // a signal landing just after a refused retry makes the
                // retry generation-due at once, yet the throttle would
                // still suppress it for up to 32 turns — long enough
                // for a runnable spinner to starve the waiter the signal
                // was meant to wake. So when (and only when) a candidate
                // is generation-due but rate-limited, its actual pending
                // readiness is probe-confirmed first; a ready wait
                // bypasses the throttle and takes the usual 1-instruction
                // retry, whose resume predicate stays authoritative.
                // The probe is not staggered here (promptness is the
                // point) and runs only for that narrow case, never for
                // every candidate every turn. Oldest-waiter order,
                // forced passes, suspended handling, budgets and the
                // notification exclusion below are all unchanged.
                let generation_due = wake_retry_due(last_tried, generation, forced);
                let probe_ready = !forced
                    && !generation_due
                    && !deadline_due
                    && probe_turn
                    && self.probe_wait_ready(memory, id);
                if !wake_candidate_eligible(forced, generation_due, deadline_due, probe_ready) {
                    continue;
                }
                let rate_limited = wake_retry_rate_limited(last_dispatch, report.turns);
                let confirmed_ready = !forced
                    && !probe_ready
                    && generation_due
                    && rate_limited
                    && self.probe_wait_ready(memory, id);
                if !wake_may_dispatch(
                    self.thread_suspended(id),
                    forced,
                    probe_ready,
                    generation_due,
                    confirmed_ready,
                    rate_limited,
                ) {
                    continue;
                }
                self.note_wake_dispatched(id, report.turns);
                let generation_before = self.state.hooks.wake_generation();
                let stop = self.run_thread(engine, memory, id, main_id, 1, report);
                match stop {
                    Stop::Outcome(outcome) => return Some(outcome),
                    Stop::Blocked => {
                        // A parked waiter is not a spinner: forget any
                        // streak from before it blocked. (Wake retries
                        // are synthetic 1-instruction slices and never
                        // feed the sampler.)
                        self.clear_spin(id);
                        // Insert-if-absent keeps the original park
                        // turn across retries, so the long-blocked
                        // measure counts the whole park, not the
                        // latest retry.
                        self.note_blocked_since(id, report.turns);
                        self.note_wake_tried(id);
                    }
                    Stop::Ended => {
                        self.clear_spin(id);
                        self.clear_blocked_since(id);
                        ended = true;
                        self.bump_wake_generation();
                    }
                    Stop::Notification | Stop::Preempted { .. } => {
                        self.clear_blocked_since(id);
                        // A wake retry that signals while others wait
                        // earns the same one-turn releaser credit as a
                        // full turn slice (see `turn`'s Preempted arm).
                        if self.state.hooks.wake_generation() != generation_before {
                            self.note_releaser_if_waiters(id);
                        }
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
    /// The `(sequence, id)` pairs are returned as collected and sorted
    /// in place, so `wake` needs no second `Vec<u32>` allocation (and
    /// collect pass) per turn.
    fn blocked(&self, report: &mut ScheduleReport) -> (Vec<(u64, u32)>, bool) {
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
        (blocked, deadline_due)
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
        // Cheap state checks first: the environment read (and its
        // `OsString` allocation) now only runs on the rare attach path
        // it diagnoses, not on every slice.
        if attach_cutoff.is_some()
            && modules.is_none()
            && std::env::var_os("XENORA_TLS_ATTACH_TRACE").is_some()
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
        // Apply any Bink writeback plane spans the return watch queued
        // during this slice (interpreter step or DBT block entries):
        // the counted-store scope above publishes stores against the
        // range table snapshot from slice entry, so a plane bound
        // mid-slice (or written through a window alias outside the
        // effective-backing range) takes its epoch bump from the
        // drained span instead. Cheap peek when the queue is empty —
        // see `drain_bink_writeback_spans`.
        let _ = crate::cpu::drain_bink_writeback_spans(&self.state.graphics);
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
        //
        // Slice-budget charging audit (helper instructions and service
        // dispatches). `ExecutionResult` carries no per-slice counts
        // for either — only `instructions_executed`, `final_state`,
        // and `exit_reason` — so there is no per-slice field reachable
        // here. The DBT counters do exist, but only as cumulative,
        // process-lifetime `DbtMetrics` on the engine (`service_calls`,
        // and `interpreter_fallbacks`, which the DBT dispatcher feeds
        // from each block's per-dispatch `helper_instructions`):
        // reachable from this file through the `SliceEngine::Dbt`
        // engine reference, but only as a before/after delta around
        // `run_slice`, and that delta is already charged exactly once:
        //
        // - Every successful DBT service dispatch (import trampoline
        //   or registered host service) increments the dispatcher's
        //   loop counter, so it already counts toward the slice limit
        //   `run_slice` was given and toward `instructions_executed`
        //   here. The one dispatch that stops the slice is the `+1`
        //   this arm adds for the stopping reasons below. The
        //   interpreter engine matches: it counts each successful
        //   dispatch in its loop and this same `+1` covers its
        //   stopping dispatch.
        // - A helper instruction is one guest instruction the block
        //   executed through the shared semantics instead of native
        //   code; it is part of the block's executed count, which the
        //   dispatcher folds into the same loop counter. It is a
        //   guest instruction already charged, not extra guest work
        //   on top of it.
        //
        // Charging a metrics delta on top would therefore double-count
        // `report.instructions` (documented as guest instructions and
        // service calls, including repeated waits) and, through
        // `consumed`, shrink the leftover credit in `turn` for work
        // already accounted. What cannot be done from here is
        // *preventive* mid-slice enforcement — ending a slice when
        // host-dispatch/helper cost exhausts the quantum before the
        // guest-instruction count does — because the slice has already
        // run when the scheduler regains control. That needs the DBT
        // dispatch loop itself (`DbtEngine::execute` in `dbt.rs`,
        // outside this file's scope) to consult a charged budget, or
        // per-slice fields on `ExecutionResult` (`cpu.rs`) populated
        // there; either is a follow-up outside the scheduler-only
        // change.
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

/// Minimum turns between generation-triggered trampoline re-dispatches of
/// one blocked thread (forced passes and probe-ready waits excepted; see
/// `wake`). Matches the probe stagger so a satisfiable wait is still
/// retried within the same bounded window.
const WAKE_RETRY_MIN_TURNS: usize = 32;

/// Whether a retry at `turns` is rate-limited given the turn of the last
/// dispatch (`None` = never dispatched, never limited).
fn wake_retry_rate_limited(last_dispatch_turn: Option<usize>, turns: usize) -> bool {
    last_dispatch_turn.is_some_and(|t| turns.wrapping_sub(t) < WAKE_RETRY_MIN_TURNS)
}

/// Whether a blocked candidate is eligible for a retry at all this pass
/// (before the rate limit): a forced pass, a generation move or due
/// deadline since its last refused retry, or a probe-ready wait.
fn wake_candidate_eligible(
    forced: bool,
    generation_due: bool,
    deadline_due: bool,
    probe_ready: bool,
) -> bool {
    forced || generation_due || deadline_due || probe_ready
}

/// Whether an eligible candidate may dispatch its 1-instruction retry
/// now, applying the rate limit with the readiness-confirmed bypass:
///
/// - suspended waiters are never dispatched (the candidate list from
///   `blocked` already excludes them; this guards a suspension landed
///   earlier in the same pass);
/// - forced passes, probe-ready waits, and non-rate-limited retries
///   always dispatch;
/// - a rate-limited retry dispatches only when the wake generation
///   moved (`generation_due`) AND the waiter's actual pending wait
///   probes ready (`confirmed_ready`, from `probe_wait_ready` — the
///   caller computes it only in exactly that case). This closes the
///   gap where a signal lands just after a refused retry: the
///   generation move makes the retry due, but the 32-turn throttle
///   would still suppress it while a spinner runs. The retry itself
///   remains authoritative (`resume_wait` re-evaluates the full
///   predicate), so a probe false-positive costs one counted
///   instruction, never a wrong completion. Oldest-waiter order,
///   budgets, and notification handling in `wake` are untouched.
fn wake_may_dispatch(
    suspended: bool,
    forced: bool,
    probe_ready: bool,
    generation_due: bool,
    confirmed_ready: bool,
    rate_limited: bool,
) -> bool {
    if suspended {
        return false;
    }
    if forced || probe_ready || !rate_limited {
        return true;
    }
    generation_due && confirmed_ready
}

/// Head slot index of the diagnostic ring watch (see `cix_snapshot`):
/// the slot after the head predecessor, modulo the 24-entry array.
fn ring_head_index(head_pred: u32) -> u64 {
    u64::from(head_pred.wrapping_add(1) % 24)
}

/// Consecutive front turns (any slice size) after which the thread
/// rotates to the back of the queue instead of requeuing at the front
/// (leftover credit preserved; see `turn`'s Preempted arm).
const MAX_CONSECUTIVE_FRONT_YIELDS: u32 = 8;

/// Next front-turn streak: increments for every front turn, whatever
/// the slice consumed, while another thread is ready to be starved by
/// the monopolized front; resets otherwise — back yields such as
/// `Sleep(0)`/`SwitchToThread`, and front turns with nobody else ready
/// (requeueing at the front then costs no other thread its turn).
/// Slice size is deliberately not an input: a poll loop whose slices
/// each consume five or more instructions before stopping at a front
/// service call must still rotate after the bound, not reset forever.
fn front_yield_streak_next(streak: u32, front: bool, another_ready: bool) -> u32 {
    if front && another_ready {
        streak.saturating_add(1)
    } else {
        0
    }
}

fn front_yield_rotates(streak: u32) -> bool {
    streak >= MAX_CONSECUTIVE_FRONT_YIELDS
}

/// Turns a thread must have been continuously blocked before the
/// most-recent releaser's one-turn boost is honored (see `next_ready`).
/// Well past the 32-turn wake-retry rate limit, so generation noise
/// alone never qualifies a waiter as long-blocked.
const BLOCKED_BOOST_TURNS: usize = 256;

/// How many turns elapsed between `parked_turn` and `turns`
/// (saturating: a reused/reset turn counter reads as zero, never a
/// huge bogus duration).
fn blocked_turns(parked_turn: usize, turns: usize) -> usize {
    turns.saturating_sub(parked_turn)
}

fn blocked_exceeds_boost(parked_turn: usize, turns: usize) -> bool {
    blocked_turns(parked_turn, turns) > BLOCKED_BOOST_TURNS
}

fn any_long_blocked_in(parked: &std::collections::BTreeMap<u32, usize>, turns: usize) -> bool {
    parked
        .values()
        .any(|&parked_turn| blocked_exceeds_boost(parked_turn, turns))
}

/// Ready-queue pick: the boosted thread first when it is queued and
/// runnable, otherwise the first runnable thread in queue order (the
/// pre-existing FIFO discipline, suspended entries skipped in both
/// cases). Pure over the queue snapshot so the boost policy is
/// testable without a scheduler.
fn pick_ready(
    queue: &std::collections::VecDeque<u32>,
    boosted: Option<u32>,
    runnable: impl Fn(u32) -> bool,
) -> Option<u32> {
    if let Some(id) = boosted
        && queue.contains(&id)
        && runnable(id)
    {
        return Some(id);
    }
    queue.iter().copied().find(|&id| runnable(id))
}

#[cfg(test)]
mod wake_gate_tests {
    use super::{
        fence_values_changed, front_yield_rotates, front_yield_streak_next, ring_head_index,
        wake_candidate_eligible, wake_may_dispatch, wake_retry_due, wake_retry_rate_limited,
    };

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
    fn generation_retries_are_rate_limited_per_thread() {
        // Never dispatched: never limited.
        assert!(!wake_retry_rate_limited(None, 0));
        assert!(!wake_retry_rate_limited(None, 100));
        // Dispatched at turn 10: limited until turn 42 (32-turn window).
        assert!(wake_retry_rate_limited(Some(10), 10));
        assert!(wake_retry_rate_limited(Some(10), 41));
        assert!(!wake_retry_rate_limited(Some(10), 42));
        assert!(!wake_retry_rate_limited(Some(10), 1_000));
    }

    #[test]
    fn front_turns_streak_regardless_of_slice_size_and_rotate_at_bound() {
        // Eight consecutive front turns while another thread is ready
        // rotate, whatever each slice consumed. The slice sizes in
        // this run are all >= 5 instructions (and up to a full quantum
        // and beyond): the streak no longer takes a size at all, so a
        // poll loop with large slices cannot reset it every turn and
        // hold the front forever.
        let mut streak = 0;
        for _slice_instructions in [5_usize, 1024, 7, 64, 5, 2048, 9, 33] {
            streak = front_yield_streak_next(streak, true, true);
        }
        assert_eq!(streak, 8);
        assert!(front_yield_rotates(streak));
        // Reset paths: a back yield (`Sleep(0)`/`SwitchToThread`), and
        // a front turn with nobody else ready (nothing is starved, so
        // nothing accumulates toward a rotation that cannot help).
        assert_eq!(front_yield_streak_next(3, false, true), 0);
        assert_eq!(front_yield_streak_next(3, true, false), 0);
        assert_eq!(front_yield_streak_next(u32::MAX, true, true), u32::MAX);
        // Rotation only at the bound.
        assert!(!front_yield_rotates(0));
        assert!(!front_yield_rotates(7));
        assert!(front_yield_rotates(8));
        assert!(front_yield_rotates(100));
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

    // Codex §5C cases at the scheduler-decision level: the full `wake`
    // pass needs a service-state harness, so these drive the same pure
    // predicates `wake` composes (`wake_retry_due`,
    // `wake_retry_rate_limited`, `wake_candidate_eligible`,
    // `wake_may_dispatch`) in cycle order. `confirmed_ready` stands in
    // for `probe_wait_ready`, which `wake` only consults in the
    // generation-due-but-rate-limited case.

    #[test]
    fn codex1_signal_just_after_refused_retry_wakes_promptly_despite_spinner() {
        // Turn 100: retry dispatched and refused (LastTried := gen 7).
        // The signal lands immediately after, bumping generation to 8.
        // A spinner thread is Ready, so wake passes keep happening
        // while the 32-turn throttle window (until turn 132) runs.
        let last_tried = Some(7);
        let last_dispatch = Some(100);
        // Turn 101: generation-due, eligible — and without readiness
        // confirmation the throttle would still suppress the retry
        // until turn 132 (the starvation the bypass closes).
        assert!(wake_retry_due(last_tried, 8, false));
        assert!(wake_candidate_eligible(false, true, false, false));
        assert!(wake_retry_rate_limited(last_dispatch, 101));
        assert!(!wake_may_dispatch(false, false, false, true, false, true));
        // Probe confirms the wait actually became ready: dispatch now,
        // one turn after the signal, not up to 31 turns later.
        assert!(wake_may_dispatch(false, false, false, true, true, true));
    }

    #[test]
    fn codex3_unrelated_generation_bumps_neither_starve_nor_rewake_waiter() {
        // Unrelated signals keep bumping the generation every turn,
        // but this waiter's own wait never becomes ready: every pass
        // stays throttled (no trampoline burn), and the waiter is not
        // starved either — when its window expires the normal retry
        // proceeds, and a readiness-confirmed signal bypasses at once.
        let last_dispatch = Some(100);
        for turns in 101..132 {
            assert!(wake_retry_rate_limited(last_dispatch, turns));
            assert!(wake_candidate_eligible(false, true, false, false));
            assert!(
                !wake_may_dispatch(false, false, false, true, false, true),
                "turns={turns}"
            );
        }
        // Window expiry: ordinary dispatch resumes without any probe.
        assert!(!wake_retry_rate_limited(last_dispatch, 132));
        assert!(wake_may_dispatch(false, false, false, true, false, false));
        // Its own signal arriving mid-window: confirmed-ready bypass.
        assert!(wake_may_dispatch(false, false, false, true, true, true));
    }

    #[test]
    fn codex6_suspended_waiter_is_never_dispatched() {
        // Even a forced pass, a probe-ready wait, an expired throttle,
        // or a confirmed-ready generation move must not dispatch a
        // suspended waiter (`wake` re-checks suspension at dispatch
        // time; `blocked` already excludes suspended threads from the
        // candidate list in the first place).
        for forced in [false, true] {
            for probe_ready in [false, true] {
                for rate_limited in [false, true] {
                    assert!(!wake_may_dispatch(
                        true,
                        forced,
                        probe_ready,
                        true,
                        true,
                        rate_limited
                    ));
                }
            }
        }
    }

    #[test]
    fn codex7_no_signal_negative_control() {
        // No generation move, no due deadline, probe not ready: not
        // even eligible, whatever the throttle state — the retry is
        // never dispatched and the trampoline never burns an
        // instruction. (`confirmed_ready` is irrelevant here because
        // `wake` only probes it for generation-due candidates.)
        assert!(!wake_retry_due(Some(7), 7, false));
        assert!(!wake_candidate_eligible(false, false, false, false));
        // Eligibility is the caller's gate (wake_candidate_eligible);
        // may_dispatch with nothing due and the throttle active must
        // still refuse (rate_limited=true is the operative case).
        assert!(!wake_may_dispatch(false, false, false, false, false, true));
        assert!(!wake_may_dispatch(false, false, false, false, true, true));
        // Negative control counterpart: a host-side publication with
        // no signal at all (probe-ready, same generation) is eligible
        // and dispatches even inside the throttle window — the
        // pre-existing probe path, unchanged.
        assert!(wake_candidate_eligible(false, false, false, true));
        assert!(wake_may_dispatch(false, false, true, false, false, true));
        // Forced pass (no ready thread) remains unconditional for
        // every non-suspended candidate.
        assert!(wake_may_dispatch(false, true, false, false, false, true));
    }

    #[test]
    fn ring_head_index_wraps_into_the_24_entry_array() {
        assert_eq!(ring_head_index(0), 1);
        assert_eq!(ring_head_index(22), 23);
        assert_eq!(ring_head_index(23), 0);
        assert_eq!(ring_head_index(24), 1);
        // Wrapping predecessor: MAX + 1 wraps to slot 0.
        assert_eq!(ring_head_index(u32::MAX), 0);
    }
}

#[cfg(test)]
mod stall_tests {
    use super::{
        SpinSample, SpinTrack, StallState, parse_stall_threshold_s, spin_count_next,
        top_spin_sample,
    };
    use std::collections::BTreeMap;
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
            None,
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
    fn spin_counts_consecutive_same_rip_and_backedge_turn_ends() {
        // First turn end at a RIP starts the streak at one.
        let track = spin_count_next(None, 0x1000, 0x2000);
        assert_eq!((track.rip, track.spins), (0x2000, 1));
        // Ending at the same RIP again increments.
        let track = spin_count_next(Some(track), 0x2000, 0x2000);
        assert_eq!((track.rip, track.spins), (0x2000, 2));
        // Ending at a new RIP resets.
        let track = spin_count_next(Some(track), 0x2000, 0x3000);
        assert_eq!((track.rip, track.spins), (0x3000, 1));
        // A backedge to the slice entry increments even when the
        // previous turn ended elsewhere.
        let track = spin_count_next(Some(track), 0x4000, 0x4000);
        assert_eq!((track.rip, track.spins), (0x4000, 2));
        // The count saturates instead of wrapping.
        let saturated = spin_count_next(
            Some(SpinTrack {
                rip: 0x4000,
                spins: u32::MAX,
            }),
            0x4000,
            0x4000,
        );
        assert_eq!(saturated.spins, u32::MAX);
    }

    #[test]
    fn top_spinner_names_highest_repeat_and_ignores_single_quanta() {
        let mut tracks = BTreeMap::new();
        // A single quantum at one RIP is not yet a spinner.
        tracks.insert(
            3,
            SpinTrack {
                rip: 0x3000,
                spins: 1,
            },
        );
        assert_eq!(top_spin_sample(&tracks), None);
        tracks.insert(
            7,
            SpinTrack {
                rip: 0x2000,
                spins: 5,
            },
        );
        tracks.insert(
            9,
            SpinTrack {
                rip: 0x9000,
                spins: 5,
            },
        );
        // Highest count wins; the tie goes to the lowest thread id.
        assert_eq!(
            top_spin_sample(&tracks),
            Some(SpinSample {
                thread: 7,
                rip: 0x2000,
                spins: 5,
            })
        );
    }

    #[test]
    fn stall_summary_surfaces_the_spinner() {
        let t0 = Instant::now();
        let mut state = StallState::default();
        let spin = SpinSample {
            thread: 7,
            rip: 0x2000,
            spins: 42,
        };
        assert!(observe(&mut state, t0, 100, 0, 0, 0, 5).is_none());
        assert!(observe(&mut state, at(t0, 3), 110, 0, 0, 0, 5).is_none());
        // At the dump sample the observed spinner is carried into the
        // summary the dump line prints (thread, RIP, spins).
        let summary = state
            .observe(at(t0, 8), 120, 0, 0, 0, Some(spin), 5)
            .expect("flat for 5s with advancing heartbeat dumps");
        assert_eq!(summary.spin, Some(spin));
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
        assert_eq!(state.observe(t0, 100, true, false), None);
        assert_eq!(state.observe(at(t0, 499), 100, true, false), None);
        assert_eq!(state.observe(at(t0, 500), 100, true, false), Some(101));
        // Our own increment (101) is not a guest advance, and the cadence
        // gate holds the next feed for a full interval.
        assert_eq!(state.observe(at(t0, 900), 101, true, false), None);
        assert_eq!(state.observe(at(t0, 1000), 101, true, false), Some(102));
        assert_eq!(state.feeds, 2);
    }

    #[test]
    fn never_feeds_while_the_guest_is_advancing_the_heartbeat() {
        let t0 = Instant::now();
        let mut state = WatchdogFeedState::default();
        assert_eq!(state.observe(t0, 100, true, false), None);
        assert_eq!(state.observe(at(t0, 600), 200, true, false), None);
        assert_eq!(state.observe(at(t0, 1200), 300, true, false), None);
        assert_eq!(state.feeds, 0);
    }

    #[test]
    fn static_heartbeat_without_host_work_is_not_fed() {
        let t0 = Instant::now();
        let mut state = WatchdogFeedState::default();
        assert_eq!(state.observe(t0, 100, false, false), None);
        assert_eq!(state.observe(at(t0, 10_000), 100, false, false), None);
        assert_eq!(state.feeds, 0);
        // Host work starting later feeds immediately: the heartbeat has
        // already been static far past one cadence.
        assert_eq!(state.observe(at(t0, 10_001), 100, true, false), Some(101));
    }

    #[test]
    fn busy_latch_expires_one_cadence_after_the_last_busy_observation() {
        let t0 = Instant::now();
        let mut state = WatchdogFeedState::default();
        assert_eq!(state.observe(t0, 100, true, false), None);
        assert_eq!(state.observe(at(t0, 600), 100, true, false), Some(101));
        // Latch ran to t0+1100; past it, with no busy observation, the
        // cadence alone does not feed.
        assert_eq!(state.observe(at(t0, 1200), 101, false, false), None);
        assert_eq!(state.observe(at(t0, 5_000), 101, false, false), None);
        assert_eq!(state.feeds, 1);
    }

    #[test]
    fn guest_advance_after_feeding_restarts_the_static_clock() {
        let t0 = Instant::now();
        let mut state = WatchdogFeedState::default();
        assert_eq!(state.observe(t0, 100, true, false), None);
        assert_eq!(state.observe(at(t0, 600), 100, true, false), Some(101));
        // The guest resumes and writes its own time.
        assert_eq!(state.observe(at(t0, 700), 5_000, true, false), None);
        assert_eq!(state.observe(at(t0, 1_100), 5_000, true, false), None);
        assert_eq!(
            state.observe(at(t0, 1_200), 5_000, true, false),
            Some(5_001)
        );
    }

    #[test]
    fn waiting_tracks_pipelines_created_since_the_last_draw() {
        let mut state = WatchdogFeedState::default();
        // First sample only establishes the baseline.
        assert!(!state.note_milestones(10, 0));
        // Creations with no intervening draw are outstanding.
        assert!(state.note_milestones(12, 0));
        assert!(state.note_milestones(15, 0));
        // The first draw after the burst rebaselines.
        assert!(!state.note_milestones(15, 5));
        assert!(!state.note_milestones(15, 9));
        // A later burst counts again, even though cumulative draws
        // (9) already exceed cumulative pipelines created: the
        // delta form, unlike `created > draws`, does not retire.
        assert!(state.note_milestones(16, 9));
        assert!(!state.note_milestones(16, 10));
    }

    #[test]
    fn waiting_feeds_unconditionally_past_guest_advances() {
        let t0 = Instant::now();
        let mut state = WatchdogFeedState::default();
        assert_eq!(state.observe(t0, 100, false, false), None);
        // WAITING holds: the guest advance (100 -> 200) does not
        // suppress the feed, and no static cadence is required.
        assert_eq!(state.observe(at(t0, 10), 200, false, true), Some(201));
        // The 500 ms cadence still applies between WAITING feeds.
        assert_eq!(state.observe(at(t0, 20), 201, false, true), None);
        assert_eq!(state.observe(at(t0, 510), 201, false, true), Some(202));
        // A further guest advance while WAITING still feeds.
        assert_eq!(
            state.observe(at(t0, 1_020), 9_000, false, true),
            Some(9_001)
        );
        assert_eq!(state.feeds, 3);
        // Once WAITING drops, guest-advance suppression is back.
        assert_eq!(state.observe(at(t0, 2_000), 9_500, false, false), None);
        assert_eq!(state.feeds, 3);
    }

    #[test]
    fn zero_heartbeat_is_never_fed_even_while_waiting() {
        let t0 = Instant::now();
        let mut state = WatchdogFeedState::default();
        assert_eq!(state.observe(t0, 0, true, true), None);
        assert_eq!(state.observe(at(t0, 10_000), 0, true, true), None);
        assert_eq!(state.feeds, 0);
    }
}

#[cfg(test)]
mod boot_state_tests {
    use super::{BootStateSample, boot_flow_hint};

    fn sample(
        splash_ptr: Option<u64>,
        manager_ptr: Option<u64>,
        words: Option<[u32; 32]>,
    ) -> BootStateSample {
        BootStateSample {
            splash_ptr,
            manager_ptr,
            manager_words: words,
        }
    }

    #[test]
    fn splash_open_tracks_pointer_presence() {
        assert_eq!(sample(Some(0x40), None, None).splash_open(), Some(true));
        assert_eq!(sample(Some(0), None, None).splash_open(), Some(false));
        // Unreadable global stays unknown, never a guessed boolean.
        assert_eq!(sample(None, None, None).splash_open(), None);
    }

    #[test]
    fn flow_hint_matches_oracle_sub_state_hashes() {
        let mut words = [0u32; 32];
        assert_eq!(boot_flow_hint(&words), None);
        words[3] = 0xbaab_6434;
        assert_eq!(sample(None, None, Some(words)).flow_hint(), Some("root"));
        words[3] = 0x4511_6851;
        assert_eq!(sample(None, None, Some(words)).flow_hint(), Some("iis"));
        words[3] = 0x20e5_8783;
        assert_eq!(
            sample(None, None, Some(words)).flow_hint(),
            Some("calibration~")
        );
        assert_eq!(sample(None, None, None).flow_hint(), None);
    }

    #[test]
    fn flow_hint_falls_back_to_movie_then_picker() {
        // No hash words: splash open wins over a live manager pointer.
        assert_eq!(
            sample(Some(0x40), Some(0x50), None).flow_hint(),
            Some("movie")
        );
        // Splash cleared (or unreadable) with a live manager: picker.
        assert_eq!(
            sample(Some(0), Some(0x50), None).flow_hint(),
            Some("picker")
        );
        assert_eq!(sample(None, Some(0x50), None).flow_hint(), Some("picker"));
        // A recognized hash wins over both fallbacks.
        let mut words = [0u32; 32];
        words[3] = 0x4511_6851;
        assert_eq!(
            sample(Some(0x40), Some(0x50), Some(words)).flow_hint(),
            Some("iis")
        );
        // Null manager and no splash: no hint, never a guessed stage.
        assert_eq!(sample(Some(0), Some(0), None).flow_hint(), None);
        assert_eq!(sample(None, None, None).flow_hint(), None);
    }
}

#[cfg(test)]
mod holder_boost_tests {
    use super::{
        BLOCKED_BOOST_TURNS, any_long_blocked_in, blocked_exceeds_boost, blocked_turns,
        front_yield_rotates, front_yield_streak_next, pick_ready,
    };
    use std::collections::{BTreeMap, VecDeque};

    fn queue(ids: &[u32]) -> VecDeque<u32> {
        ids.iter().copied().collect()
    }

    #[test]
    fn boosted_runnable_thread_is_picked_first_for_one_pick() {
        let ready = queue(&[2, 3, 1]);
        // Releaser 1 sits at the back (its signaling slice ended on a
        // full quantum, so it requeued back): the boost takes it now.
        assert_eq!(pick_ready(&ready, Some(1), |_| true), Some(1));
        // No boost: plain FIFO, unchanged.
        assert_eq!(pick_ready(&ready, None, |_| true), Some(2));
        // Boosted thread not queued (ended/blocked since signaling):
        // FIFO, never an invented pick.
        assert_eq!(pick_ready(&ready, Some(9), |_| true), Some(2));
        // Suspended everywhere runnable-filter applies to the boost too.
        assert_eq!(pick_ready(&ready, Some(1), |id| id != 1), Some(2));
        // Empty queue stays empty.
        assert_eq!(pick_ready(&queue(&[]), Some(1), |_| true), None);
    }

    #[test]
    fn long_blocked_threshold_is_strictly_over_256_turns() {
        assert_eq!(BLOCKED_BOOST_TURNS, 256);
        assert_eq!(blocked_turns(100, 100), 0);
        assert_eq!(blocked_turns(100, 356), 256);
        assert!(!blocked_exceeds_boost(100, 356));
        assert!(blocked_exceeds_boost(100, 357));
        // Turn-counter reset/reuse saturates to zero, not a huge age.
        assert_eq!(blocked_turns(500, 10), 0);
        assert!(!blocked_exceeds_boost(500, 10));

        let mut parked = BTreeMap::new();
        assert!(!any_long_blocked_in(&parked, 10_000));
        parked.insert(7, 400);
        parked.insert(9, 650);
        // At turn 656 thread 7 has waited exactly 256 turns: not yet.
        assert!(!any_long_blocked_in(&parked, 656));
        assert!(any_long_blocked_in(&parked, 657));
    }

    #[test]
    fn ready_holder_runs_within_bounded_turns_behind_a_front_spinner() {
        // Mirror of `turn`'s Preempted arm for a spinner that
        // front-requeues every turn (signaling-keeps-the-turn) while a
        // lock holder waits Ready behind it: the streak rotates the
        // spinner to the back after MAX_CONSECUTIVE_FRONT_YIELDS (8)
        // front turns, so the holder is picked on turn 9 at the
        // latest — the bound the boost's limits comment relies on.
        let spinner = 1;
        let holder = 2;
        let mut ready = queue(&[spinner, holder]);
        let mut streak = 0u32;
        let mut turns_until_holder = None;
        for turn in 1..=100 {
            let id = pick_ready(&ready, None, |_| true).expect("a ready thread");
            ready.retain(|&queued| queued != id);
            if id == holder {
                turns_until_holder = Some(turn);
                break;
            }
            assert_eq!(id, spinner);
            streak = front_yield_streak_next(streak, true, true);
            if front_yield_rotates(streak) {
                ready.push_back(id);
            } else {
                ready.push_front(id);
            }
        }
        assert_eq!(turns_until_holder, Some(9));
        assert!(turns_until_holder.is_some_and(|turns| turns <= 9));
    }

    #[test]
    fn releaser_boost_preempts_the_bound_only_for_the_signaling_turn() {
        // Same queue shape as above, but the holder signaled on its
        // last slice while a waiter was long-blocked: the boost picks
        // it immediately, ahead of the front spinner — once. The next
        // pick (credit consumed) is FIFO again.
        let spinner = 1;
        let holder = 2;
        let mut ready = queue(&[spinner, holder]);
        assert_eq!(pick_ready(&ready, Some(holder), |_| true), Some(holder));
        ready.retain(|&queued| queued != holder);
        assert_eq!(pick_ready(&ready, None, |_| true), Some(spinner));
    }
}

#[cfg(test)]
mod latch_stall_tests {
    use super::{
        LATCH_STALL_GLOBAL_VALUE, LATCH_STALL_SNAPSHOTS, LatchStallKind, LatchStallState,
        graph_latch_armed,
    };

    const ARMED: u32 = 0x8000_0000;

    #[test]
    fn armed_means_the_sign_bit_not_any_nonzero_latch() {
        assert!(graph_latch_armed(Some(ARMED)));
        assert!(graph_latch_armed(Some(0x8000_0001)));
        assert!(!graph_latch_armed(Some(0)));
        assert!(!graph_latch_armed(Some(1)));
        assert!(!graph_latch_armed(None));
    }

    #[test]
    fn persisted_armed_global_dumps_once_at_ten_snapshots() {
        let mut state = LatchStallState::default();
        for _ in 0..LATCH_STALL_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(3), Some(0)),
                None
            );
        }
        let summary = state
            .observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(3), Some(0))
            .expect("armed global persisted for 10 snapshots");
        assert_eq!(summary.kind, LatchStallKind::Global);
        assert_eq!(summary.snapshots, LATCH_STALL_SNAPSHOTS);
        assert_eq!(summary.latch_global, Some(LATCH_STALL_GLOBAL_VALUE));
        assert_eq!(summary.graph_outstanding, Some(3));
        assert_eq!(summary.graph_latch48, Some(0));
        // One-shot per episode: still persisted, no second marker.
        assert_eq!(
            state.observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(3), Some(0)),
            None
        );
        // A different counter value ends the episode; a fresh
        // persistence run dumps again.
        assert_eq!(state.observe(Some(0x8000_0000), Some(3), Some(0)), None);
        for _ in 0..LATCH_STALL_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(3), Some(0)),
                None
            );
        }
        assert!(
            state
                .observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(3), Some(0))
                .is_some()
        );
    }

    #[test]
    fn zero_graph_outstanding_while_armed_dumps_immediately_once() {
        let mut state = LatchStallState::default();
        // Unarmed latch / nonzero outstanding / unreadable: no episode.
        assert_eq!(state.observe(None, Some(0), Some(0)), None);
        assert_eq!(state.observe(None, Some(0), Some(1)), None);
        assert_eq!(state.observe(None, Some(1), Some(ARMED)), None);
        assert_eq!(state.observe(None, None, Some(ARMED)), None);
        assert_eq!(state.observe(None, Some(0), None), None);
        let summary = state
            .observe(None, Some(0), Some(ARMED))
            .expect("zero outstanding while the graph latch is armed");
        assert_eq!(summary.kind, LatchStallKind::GraphZero);
        assert_eq!(summary.snapshots, 1);
        assert_eq!(summary.graph_outstanding, Some(0));
        assert_eq!(summary.graph_latch48, Some(ARMED));
        // Still holding: no second marker this episode.
        assert_eq!(state.observe(None, Some(0), Some(ARMED)), None);
        // Work enqueued ends the episode; zero-while-armed again dumps.
        assert_eq!(state.observe(None, Some(2), Some(ARMED)), None);
        assert!(state.observe(None, Some(0), Some(ARMED)).is_some());
    }

    #[test]
    fn reset_clears_both_episodes() {
        let mut state = LatchStallState::default();
        for _ in 0..LATCH_STALL_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(0), Some(0)),
                None
            );
        }
        state.reset();
        // Counter restarted: the interrupted run no longer counts.
        for _ in 0..LATCH_STALL_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(0), Some(0)),
                None
            );
        }
        assert!(
            state
                .observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(0), Some(0))
                .is_some()
        );
    }
}
