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
use crate::services::threads::{
    RunState, THREAD_RETURN, ThreadNotification, WaitProbe, prepare_worker_exit,
};
use std::sync::{Arc, Mutex};

/// Default instructions a thread runs before the next one gets a turn.
pub const DEFAULT_QUANTUM: usize = 1024;

/// Single source of truth for the guest frame interval. The title
/// derives its menu/video/sim interval from its display-rate table at
/// 30 fps -> 33,333 us (`title_frame_us`/`title_interval_us` in the
/// longroad oracle evidence, `artifacts/oracle/longroad/crates/
/// longroad-loader/src/frame_rate.rs`): the same rate feeds the present
/// interval AND the simulation's shortest step (`1 / rate`), so changing
/// the present rate without the sim site runs the game at 2x speed. Every
/// Xenora clock site that touches a guest frame must derive from these
/// values, never a local literal:
///
/// - (a) Present pacing: `crates/cli/src/present_window.rs` — the legacy
///   loop's frame-period wait grid and the `CAMetalDisplayLink`
///   `CAFrameRateRange` (min = max = preferred = the selected rate) both
///   read [`guest_frame_rate_hz`] / [`guest_frame_interval`].
/// - (b) Scheduler time injection: this file's `idle` sleeps on the
///   injected `ServicesState::clock` to the next wait deadline, and guest
///   `QueryPerformanceCounter`/filetime reads come from that same clock
///   in 100 ns ticks (`PERFORMANCE_FREQUENCY` = 10,000,000), so one guest
///   frame is [`guest_frame_interval_ticks_100ns`] ticks. The scheduler
///   quantum above is instructions, not time, and never quantizes guest
///   time to a different step.
/// - (c) Fixed-step loops: none in this file advance guest simulation by
///   a fixed step (the 500 ms watchdog feed and 10 ms slow-turn threshold
///   below are host diagnostics only). The present window's frame-period
///   grid is the only host fixed-step loop deriving from this interval;
///   the title's own minimum sim step stays guest-side.
///
/// The selected rate defaults to 30 Hz and can be overridden for A/B
/// measurement with `XENORA_GUEST_FRAME_RATE_HZ` (see
/// [`GUEST_FRAME_RATE_HZ_ENV_VAR`]); with the variable unset the selected
/// rate and derived interval are identical to the historical constants
/// below (30 Hz -> 33,333 us -> 333,330 ticks), so default behaviour is
/// unchanged. The `GUEST_FRAME_*` constants remain as the default values
/// for the rare const context that cannot read the environment; runtime
/// pacing sites must use the accessors so both pins follow the one
/// selected value.
pub const GUEST_FRAME_RATE_HZ: u32 = 30;

/// Default guest frame rate when `XENORA_GUEST_FRAME_RATE_HZ` is unset or
/// invalid: the historical 30 Hz.
pub const DEFAULT_GUEST_FRAME_RATE_HZ: u32 = GUEST_FRAME_RATE_HZ;

/// Environment variable overriding the guest frame rate for A/B runs
/// (parsed once via [`guest_frame_rate_hz`]).
pub const GUEST_FRAME_RATE_HZ_ENV_VAR: &str = "XENORA_GUEST_FRAME_RATE_HZ";

/// Inclusive bounds for a valid `XENORA_GUEST_FRAME_RATE_HZ` value.
pub const GUEST_FRAME_RATE_HZ_MIN: u32 = 1;
pub const GUEST_FRAME_RATE_HZ_MAX: u32 = 240;

/// Guest frame interval in microseconds at the default rate: the title
/// table's truncated `1_000_000 / 30` at 30 fps, on both 60 Hz and 120 Hz
/// displays.
pub const GUEST_FRAME_INTERVAL_US: u32 = 33_333;

/// `GUEST_FRAME_INTERVAL_US` in the injected clock's 100 ns ticks.
pub const GUEST_FRAME_INTERVAL_TICKS_100NS: u64 = 333_330;

/// `GUEST_FRAME_INTERVAL_US` as a `Duration` for host-side pacing at the
/// default rate.
pub const GUEST_FRAME_INTERVAL: std::time::Duration =
    std::time::Duration::from_micros(GUEST_FRAME_INTERVAL_US as u64);

const _: () = {
    assert!(GUEST_FRAME_INTERVAL_US == 1_000_000 / GUEST_FRAME_RATE_HZ);
    assert!(GUEST_FRAME_INTERVAL_TICKS_100NS == GUEST_FRAME_INTERVAL_US as u64 * 10);
    assert!(GUEST_FRAME_INTERVAL.as_micros() == GUEST_FRAME_INTERVAL_US as u128);
    assert!(DEFAULT_GUEST_FRAME_RATE_HZ == GUEST_FRAME_RATE_HZ);
};

/// Parse a raw `XENORA_GUEST_FRAME_RATE_HZ` value: `None`/empty yields
/// the default ([`DEFAULT_GUEST_FRAME_RATE_HZ`]), a trimmed integer in
/// `1..=240` yields itself, and anything else (zero, out of range,
/// negative, fractional, non-numeric, overflowing) also yields the
/// default. Pure, so unit tests can pin the validation without touching
/// the process environment or the parse-once latch.
pub fn parse_guest_frame_rate_hz(raw: Option<&str>) -> u32 {
    let Some(raw) = raw else {
        return DEFAULT_GUEST_FRAME_RATE_HZ;
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return DEFAULT_GUEST_FRAME_RATE_HZ;
    }
    match raw.parse::<u32>() {
        Ok(hz) if (GUEST_FRAME_RATE_HZ_MIN..=GUEST_FRAME_RATE_HZ_MAX).contains(&hz) => hz,
        _ => DEFAULT_GUEST_FRAME_RATE_HZ,
    }
}

/// Guest frame interval in microseconds for `hz`, truncated exactly as
/// the title table truncates (`1_000_000 / 30` = 33,333 at the default;
/// likewise 16,666 at 60 Hz). A zero rate (unreachable through
/// [`parse_guest_frame_rate_hz`]) yields the default interval instead of
/// dividing by zero.
pub fn guest_frame_interval_us_for_rate(hz: u32) -> u32 {
    let hz = if hz == 0 {
        DEFAULT_GUEST_FRAME_RATE_HZ
    } else {
        hz
    };
    1_000_000 / hz
}

/// Guest frame interval in 100 ns ticks for `hz`
/// ([`guest_frame_interval_us_for_rate`] microseconds, x10).
pub fn guest_frame_interval_ticks_100ns_for_rate(hz: u32) -> u64 {
    u64::from(guest_frame_interval_us_for_rate(hz)) * 10
}

static GUEST_FRAME_RATE_HZ_SELECTED: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

/// The selected guest frame rate in Hz, parsed once from
/// `XENORA_GUEST_FRAME_RATE_HZ` ([`GUEST_FRAME_RATE_HZ_ENV_VAR`]) and
/// latched for the process lifetime, so every pin (scheduler interval,
/// present-window frame grid, display-link range) derives from the same
/// value. Unset/empty/invalid values select the default 30 Hz; the
/// chosen rate is logged loudly on first use, and an invalid value logs
/// a warning naming the fallback. This is an A/B measurement gate only:
/// no rate has been measured to present better than another.
pub fn guest_frame_rate_hz() -> u32 {
    *GUEST_FRAME_RATE_HZ_SELECTED.get_or_init(|| {
        let raw = std::env::var_os(GUEST_FRAME_RATE_HZ_ENV_VAR)
            .map(|value| value.to_string_lossy().into_owned());
        let selected = parse_guest_frame_rate_hz(raw.as_deref());
        let interval_us = guest_frame_interval_us_for_rate(selected);
        match raw.as_deref() {
            None => eprintln!(
                "[guest-frame-rate] {} unset; selected default {} Hz interval_us={} interval_ticks_100ns={}",
                GUEST_FRAME_RATE_HZ_ENV_VAR,
                selected,
                interval_us,
                u64::from(interval_us) * 10,
            ),
            Some(raw_value) if raw_value.trim().is_empty() => eprintln!(
                "[guest-frame-rate] {}='' (empty); selected default {} Hz interval_us={} interval_ticks_100ns={}",
                GUEST_FRAME_RATE_HZ_ENV_VAR,
                selected,
                interval_us,
                u64::from(interval_us) * 10,
            ),
            Some(raw_value) => {
                let valid = raw_value
                    .trim()
                    .parse::<u32>()
                    .is_ok_and(|hz| (GUEST_FRAME_RATE_HZ_MIN..=GUEST_FRAME_RATE_HZ_MAX).contains(&hz));
                if valid {
                    eprintln!(
                        "[guest-frame-rate] {}={:?} selected {} Hz interval_us={} interval_ticks_100ns={}",
                        GUEST_FRAME_RATE_HZ_ENV_VAR,
                        raw_value,
                        selected,
                        interval_us,
                        u64::from(interval_us) * 10,
                    );
                } else {
                    eprintln!(
                        "[guest-frame-rate] WARNING: invalid {} value {:?} (expected integer {}..={} Hz); falling back to default {} Hz interval_us={} interval_ticks_100ns={}",
                        GUEST_FRAME_RATE_HZ_ENV_VAR,
                        raw_value,
                        GUEST_FRAME_RATE_HZ_MIN,
                        GUEST_FRAME_RATE_HZ_MAX,
                        selected,
                        interval_us,
                        u64::from(interval_us) * 10,
                    );
                }
            }
        }
        selected
    })
}

/// Selected guest frame interval in microseconds
/// ([`guest_frame_rate_hz`] through [`guest_frame_interval_us_for_rate`]).
/// Identical to [`GUEST_FRAME_INTERVAL_US`] at the default rate.
pub fn guest_frame_interval_us() -> u32 {
    guest_frame_interval_us_for_rate(guest_frame_rate_hz())
}

/// Selected guest frame interval in 100 ns ticks. Identical to
/// [`GUEST_FRAME_INTERVAL_TICKS_100NS`] at the default rate.
pub fn guest_frame_interval_ticks_100ns() -> u64 {
    guest_frame_interval_ticks_100ns_for_rate(guest_frame_rate_hz())
}

/// Selected guest frame interval as a `Duration` for host-side pacing.
/// Identical to [`GUEST_FRAME_INTERVAL`] at the default rate.
pub fn guest_frame_interval() -> std::time::Duration {
    std::time::Duration::from_micros(u64::from(guest_frame_interval_us()))
}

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

/// Cached blocked snapshot behind the wake gate (see
/// `Scheduler::wake_pass_due`): the wake generation and the earliest
/// wait deadline as of the last full `blocked` build, plus a
/// 32-bit residue mask of the blocked ids it saw (bit `r` set when
/// some blocked id is `r mod WAKE_PROBE_STAGGER_TURNS`; ids parked
/// since set their bit in `turn`'s Blocked arm). The mask is the
/// whole probe-due state the gate needs — a bit test replaces any
/// scan of the blocked set on a gate-closed turn, and no id list is
/// retained between full passes. `generation: None` (never built,
/// or reset at run start) always opens the gate, so the first pass
/// after a run boundary is a full one exactly as before.
#[derive(Default)]
struct WakeGateCache {
    generation: Option<u64>,
    probe_mask: u32,
    next_deadline: Option<u64>,
}

pub struct Scheduler {
    state: Arc<ServicesState>,
    quantum: usize,
    /// Front-turn streak cap before rotation (`XENORA_FRONT_STREAK`,
    /// diagnostic A/B override; default `MAX_CONSECUTIVE_FRONT_YIELDS`).
    front_streak_max: u32,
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
    // Bounded spurious rechecks for futex-manager waiters
    // (`XENORA_FUTEX_RECHECK=1`), keyed by `(thread id, blocked
    // sequence)` so a fresh park starts a fresh episode: see
    // `futex_recheck_due`. Empty while the switch is off.
    futex_rechecks: Mutex<std::collections::BTreeMap<(u32, u64), FutexRecheck>>,
    // Opt-in switch for the recheck above, latched once in `new`.
    futex_recheck_enabled: bool,
    // Wake-gate cache (see `WakeGateCache` / `wake_pass_due`): lets
    // `turn` skip the full `wake` pass on turns where no candidate
    // could dispatch anyway, instead of rebuilding the blocked list
    // and its retain maps every turn.
    wake_gate_cache: Mutex<WakeGateCache>,
    // Wake-gate cost-split counters (relaxed atomics, one increment
    // per non-notifying turn): full `wake` passes run vs passes the
    // gate skipped. Read only by the trace-gated milestone line in
    // `cix_snapshot`, like the tier-pick counters; the increments are
    // the only cost when the trace is off.
    wake_pass_runs: std::sync::atomic::AtomicUsize,
    /// Turn of the last generation-driven wake pass (see
    /// `wake_pass_due`): passes are coalesced to one per
    /// `WAKE_PASS_MIN_INTERVAL` turns so bursts of signals do not each pay a
    /// full waiter scan. Forced passes (nothing ready) are never delayed.
    last_wake_pass_turn: std::sync::atomic::AtomicUsize,
    wake_gate_skips: std::sync::atomic::AtomicUsize,
    // First guest-clock tick each parked finite `Sleep` was observed
    // deferred by `blocked` (see `sleep_coalesce_defer`): while another
    // thread is ready, a short sleep's re-dispatch is held until this
    // tick plus `SLEEP_COALESCE_MIN_TICKS`, so a `Sleep(1)` poll loop
    // cannot spend a full turn (plus its wake pass) every millisecond
    // of guest time while ready threads queue behind it. Entries are
    // dropped when the thread leaves Blocked (`wake` completion arms
    // clear explicitly; `blocked` retains live blocked ids as a backstop).
    sleep_coalesce_park: Mutex<std::collections::BTreeMap<u32, u64>>,
    // Attach deferrals spent per thread while another DLL notification is in
    // flight (`ATTACH_DEFERRAL_LIMIT`): a thread with a pending attach cutoff
    // is put back for a bounded number of retries so the notifying owner can
    // finish first. Cleared when its attach starts or the thread ends.
    attach_deferrals: Mutex<std::collections::BTreeMap<u32, u32>>,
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
    // Encoded as 0 = none, otherwise `id + 1` (an atomic replaces the leaf
    // mutex: the credit is a hint only the scheduler thread produces and
    // consumes, and SeqCst keeps the mutex's ordering).
    releaser_boost: std::sync::atomic::AtomicU64,
    // Last thread actually picked via releaser tier. A releaser
    // credit identical to this id is dropped at the next pick: without
    // the no-repeat rule, a thread that signals on most slices (cheap
    // wake-generation bumps during enumeration) re-earns the credit
    // every turn while any early-parked waiter stays past
    // BLOCKED_BOOST_TURNS, monopolizing picks and starving ready
    // threads queued behind it (startup builder starvation: main
    // submits an empty graph before the builder ever runs). Any
    // intervening non-releaser pick clears the record
    // (`last_releaser_after_pick`), re-arming the boost: the
    // no-repeat rule names consecutive releaser picks, not a thread
    // that merely won the releaser tier once earlier. The
    // transitive-holder tier is intentionally NOT capped here — its
    // repeat-pick semantics prevent a known InitOnce cycle class.
    last_releaser_pick: std::sync::atomic::AtomicU64,
    // Transitive-tier consecutive-pick streak and its env-gated cap
    // (`XENORA_TRANSITIVE_CAP`, 0 = unlimited/default). When capped,
    // after N consecutive picks via transitive tier the next pick
    // falls through to FIFO once and the streak resets — an experiment
    // for the startup shape where the transitive head is main and the
    // builder thread never gets a slice before main submits an empty
    // guest graph and parks. Default off: the tier's repeat semantics
    // prevent a known InitOnce cycle class (see `next_ready`).
    transitive_streak: std::sync::atomic::AtomicU32,
    transitive_cap: u32,
    // Ready-aging guard (`XENORA_READY_AGING_K`, default
    // [`DEFAULT_READY_AGING_K`], `"0"` disables; see
    // `aging_k_from`): consecutive non-FIFO picks are counted in
    // `aging_streak`; once the streak reaches the cap, one pick is
    // forced to plain FIFO (boosted/front tiers suppressed for that
    // pick and the streak resets via FIFO tier). Bounds any
    // Ready thread's wait regardless of tier re-minting — the
    // transitive cap alone cannot cover releaser/front-woken
    // alternation loops, and the transitive tier itself re-mints
    // every pick while its chain head stays Ready (recomputed, not
    // consumed, uncapped by default), so without this guard a
    // queued Ready thread can lose every pick indefinitely.
    //
    // Default-on at 16: the prior A/B at `XENORA_READY_AGING_K=16`
    // plateaued identical (the 123-node graph count was unchanged),
    // i.e. no measured harm on that shape, while the bound is the
    // only general guarantee against tier re-minting. A forced-FIFO
    // pick can suppress a just-woken waiter's recheck for one pick;
    // the woken waiter stays at the queue front, so the FIFO pick
    // is normally that recheck itself. The streak lock is only
    // taken when K > 0.
    aging_streak: std::sync::atomic::AtomicU32,
    aging_k: u32,
    // `XENORA_SETTLE_PARK` latched at construction (default on): the
    // settle-before-idle pump checks it per iteration, where an
    // `env::var_os` lookup would pay an environ lock + allocation.
    settle_park_enabled: bool,
    // Trace-gated tier-pick counters (see `TierPickCounters`): bumped
    // on a successful `next_ready` pick only when `cix_trace` is on —
    // the milestone line in `cix_snapshot` (itself trace-only) is
    // their only reader, and nothing in the pick logic reads them
    // back, so the per-pick RMW is skipped entirely with the trace off.
    tier_pick_counters: TierPickCounters,
    // Waiters `wake` completed and front-inserted since the last
    // `next_ready` pick, oldest first — plus waiters a pump signal
    // completed (`note_signal_completed_waiters`: fence-event polls,
    // fence-cell address wakes, XTaskQueue/legacy pump completions)
    // recorded before `wake` runs, so `wake` dispatches them past the
    // retry throttle/event budget and the immediate pick honors them
    // ahead of the releaser boost exactly like a wake completion.
    // The immediate pick must honor
    // that front-insertion ahead of the releaser boost: the boost
    // exists to run the signaler/release holder sooner, but when the
    // holder is the very thread whose slice released the waiter's
    // lock, honoring the boost first lets it re-acquire the lock
    // before the woken waiter's post-wait recheck runs — the signal
    // is consumed, the recheck parks INFINITE again, and the cycle
    // repeats deterministically for as long as any other waiter has
    // been blocked past `BLOCKED_BOOST_TURNS` (the graph-latch workers
    // in the 123/249 freeze). Drained by every `next_ready` pick, so
    // the priority is one pick, mirroring the boost's one-turn credit.
    wake_front_inserted: Mutex<Vec<u32>>,
    blocked_since_turn: Mutex<std::collections::BTreeMap<u32, usize>>,
    // Stall-breaker (see `force_longparked_semaphore_tokens`): last
    // forced-token turn per thread id, rate-limiting injections.
    forced_semaphore_turn: Mutex<std::collections::BTreeMap<u32, usize>>,
    /// Hybrid word wake: thread ids with a live ULW helper watching their
    /// futex word (shared with the helper so it can clear itself).
    word_armed: std::sync::Arc<Mutex<std::collections::BTreeSet<u32>>>,
    /// Persistent host worker for guest slices (`XENORA_THREADS=host`);
    /// created on first use, joined when the scheduler drops.
    host_worker: Mutex<Option<HostSliceWorker>>,
    /// Persistent host workers for parallel guest waves: spawned on first
    /// use, bounded by the configured wave width, reused every turn, and
    /// joined when the scheduler drops (see [`SlicePool`]).
    wave_pool: Mutex<SlicePool>,
    /// Per-guest-thread DBT engines (`XENORA_THREADS=concurrent`, see
    /// `threads_are_concurrent`): each guest thread executes its slices on
    /// its own engine while translations, links and block caches stay
    /// shared. Only guest threads other than the main thread are entered
    /// here; the main thread keeps the engine the caller passed.
    thread_engines: Mutex<std::collections::BTreeMap<u32, DbtEngine>>,
    /// Slices dispatched in parallel pairs so far (diagnostic: proves the
    /// concurrent executor actually overlapped guest threads; zero in every
    /// other mode and until a pair is dispatched).
    parallel_slices: std::sync::atomic::AtomicUsize,
    /// Latched `XENORA_THREADS=concurrent` for this scheduler.
    concurrent: bool,
    /// Latched `XENORA_THREADS=direct` for this scheduler: each guest thread
    /// runs continuously on its own host OS thread with no wave-boundary joins
    /// or cooperative ready queue.
    direct: bool,
    /// Latched preemptive host waits (concurrent executor only; on by
    /// default, `XENORA_PREEMPTIVE_WAITS=0` is the A/B kill switch for
    /// guest-lock waits). A blocked wave slice whose wait is a kernel object
    /// always parks its host worker on the object's own condition
    /// (`services::events::park_on_object_wait`), never on the process-wide
    /// `host_threads::WaitPark`, so a signal reaches it without a scheduler
    /// turn. Under this switch a guest-lock wait parks on `WaitPark` too
    /// instead of returning to the scheduler for a turn-based retry. An
    /// addressable guest word parks on its own watched word.
    ///
    /// Known risk: a parked waiter can sit in an owner cycle (each holder
    /// waits on the next), which no dispatch can release; the
    /// `HOST_PARK_BACKSTOP` (1 s) and the owner-chain rescue are safety nets
    /// that re-probe and name such a chain, not the mechanism. The mechanism
    /// is the release path's generation bump or word watch.
    preemptive_waits: bool,
    /// Guest threads whose CPU and engine are held by a parked wave worker
    /// (object/guest-lock parks under `preemptive_waits`, addressable-word
    /// parks always). The wake pass must not retry them: their CPU is not in
    /// the thread table, so `take_thread` would report Ended.
    ///
    /// Shared (`Arc`) with the trace-only [`BookkeepingWatchdog`], which
    /// samples it while the turn loop is wedged and cannot reach the
    /// between-turns snapshot.
    host_parked: std::sync::Arc<Mutex<std::collections::BTreeSet<u32>>>,
    /// Guest threads a parallel wave has taken but not yet folded back
    /// (debug/test bookkeeping assertion only). Their CPU is held by the
    /// wave worker, so the Ready/queued/CPU-or-parked postcondition treats
    /// them as having one until they settle.
    #[cfg(any(debug_assertions, test))]
    wave_in_flight: Mutex<std::collections::BTreeSet<u32>>,
    /// Slices that parked a host worker (diagnostic).
    host_parked_slices: std::sync::atomic::AtomicUsize,
    /// Address-wait slices that parked on their own guest word (diagnostic;
    /// a subset of the parked slices).
    word_parked_slices: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Per-thread engines minted so far (diagnostic: proves the concurrent
    /// path actually dispatched a thread onto its own engine).
    thread_engines_minted: std::sync::atomic::AtomicUsize,
    stall_breaker_enabled: bool,
    // Latch-stall alarm state (see `LatchStallState`): episodes tracked
    // across `cix_snapshot` samples, one-shot per episode. Only fed from
    // snapshots, which run only under `cix_trace`.
    latch_stall: Mutex<LatchStallState>,
    // Deadlock-cycle alarm state (see `DeadlockCycleState`): waits-for
    // cycle episodes tracked across observations, one-shot per episode.
    // Fed from the forced wake pass and from `cix_snapshot`.
    deadlock_cycle: Mutex<DeadlockCycleState>,
    // Transitive-holder edge cache (see `TransitiveEdgesCache` /
    // `transitive_edges`): the chain-scoped waits-for map for the
    // parked-long seed set, reused across picks until the wake
    // generation, blocked signature, or seed set moves.
    transitive_edges_cache: Mutex<Option<TransitiveEdgesCache>>,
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
/// `pump_graphics` takes this scratch (at its top, before the
/// graphics lock, to fill the snapshot directly), and it
/// releases it before waking address waiters or polling fence events,
/// so it never extends any existing lock ordering.
#[derive(Default)]
struct PumpScratch {
    /// Fence-cell snapshot filled at the top of `pump_graphics`
    /// (before the graphics lock, preserving that lock ordering)
    /// via fill-buffer API in `fences.rs`: no intermediate
    /// `Vec` is cloned per turn, and this buffer's capacity is
    /// retained across turns (`clear` + extend reuses the grown
    /// capacity in steady state). Zero semantic change.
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
        // Picker requires the splash global to have been read and
        // cleared; an unreadable splash (`None`) stays unknown rather
        // than being asserted as cleared.
        if self.splash_open() == Some(false) && self.manager_ptr.is_some_and(|ptr| ptr != 0) {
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
/// - Condition C (`GraphPlateau`): `graph_outstanding` reads exactly
///   the same nonzero value for [`GRAPH_PLATEAU_SNAPSHOTS`] consecutive
///   snapshots while the +0x48 latch is armed — the 123-node plateau
///   shape conditions A/B are blind to (the count neither reaches zero
///   nor is the +0x608 global necessarily persisted). Any change of
///   value, zero, unreadable (`None`), or a disarmed latch ends the
///   episode. The marker is `[xenora-graph-plateau]`, strictly
///   diagnostic like the other two: it never signals, consumes, or
///   wakes anything (this state takes only snapshot scalars, so it
///   cannot reach the scheduler, services, or stall-breaker at all).
///
/// An episode is a run of consecutive snapshots satisfying one
/// condition; each condition dumps at most once per episode and re-arms
/// only after a snapshot where its condition does not hold. Conditions
/// are checked in the order Global, GraphZero, GraphPlateau, so
/// GraphZero keeps its existing precedence. Unreadable fields (`None`)
/// never satisfy a condition. Purely diagnostic: no scheduling
/// decision reads this state.
const LATCH_STALL_GLOBAL_VALUE: u32 = 0x8000_0001;
const LATCH_STALL_SNAPSHOTS: usize = 10;
const GRAPH_PLATEAU_SNAPSHOTS: usize = LATCH_STALL_SNAPSHOTS;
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
    plateau_value: Option<u32>,
    plateau_run: usize,
    plateau_dumped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LatchStallKind {
    /// `latch_global == LATCH_STALL_GLOBAL_VALUE` persisted.
    Global,
    /// `graph_outstanding == 0` while the +0x48 latch is armed.
    GraphZero,
    /// The same nonzero `graph_outstanding` persisted while the +0x48
    /// latch is armed.
    GraphPlateau,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LatchStallSummary {
    kind: LatchStallKind,
    /// Consecutive snapshots satisfying the firing condition (`>=
    /// LATCH_STALL_SNAPSHOTS` for `Global`/`GraphPlateau`, 1 for
    /// `GraphZero`).
    snapshots: usize,
    latch_global: Option<u32>,
    graph_outstanding: Option<u32>,
    graph_latch48: Option<u32>,
    /// Owner node-list count (`u16` at owner+0x90), hoisted by
    /// `cix_snapshot` under the trap gate for the plateau marker.
    graph_nodes_count: Option<u16>,
    /// Owner latch-array count (at owner+0xa8), hoisted likewise.
    graph_latch_count: Option<u32>,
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
        graph_nodes_count: Option<u16>,
        graph_latch_count: Option<u32>,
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
        // Plateau: the exact nonzero outstanding value persists while
        // armed. A changed value starts a fresh run (and re-arms the
        // one-shot); zero/`None`/disarmed ends the episode entirely.
        let plateau_holds = match graph_outstanding {
            Some(value) if value > 0 && graph_latch_armed(graph_latch48) => {
                if self.plateau_value == Some(value) {
                    self.plateau_run = self.plateau_run.saturating_add(1);
                } else {
                    self.plateau_value = Some(value);
                    self.plateau_run = 1;
                    self.plateau_dumped = false;
                }
                true
            }
            _ => {
                self.plateau_value = None;
                self.plateau_run = 0;
                self.plateau_dumped = false;
                false
            }
        };
        // Precedence, unchanged for the existing conditions and with
        // GraphPlateau last: Global, then GraphZero, then GraphPlateau.
        if global_holds && !self.global_dumped && self.global_run >= LATCH_STALL_SNAPSHOTS {
            self.global_dumped = true;
            return Some(LatchStallSummary {
                kind: LatchStallKind::Global,
                snapshots: self.global_run,
                latch_global,
                graph_outstanding,
                graph_latch48,
                graph_nodes_count,
                graph_latch_count,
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
                graph_nodes_count,
                graph_latch_count,
            });
        }
        if plateau_holds && !self.plateau_dumped && self.plateau_run >= GRAPH_PLATEAU_SNAPSHOTS {
            self.plateau_dumped = true;
            return Some(LatchStallSummary {
                kind: LatchStallKind::GraphPlateau,
                snapshots: self.plateau_run,
                latch_global,
                graph_outstanding,
                graph_latch48,
                graph_nodes_count,
                graph_latch_count,
            });
        }
        None
    }
}

/// Generic guest-word watches sampled by `cix_snapshot` beside the latch
/// watches: `XENORA_GUEST_WATCH_WORDS` holds up to
/// [`GUEST_WATCH_WORDS_MAX`] comma-separated `0xADDR:u32`-style entries
/// (also `u8`/`u16`/`u64`, case-insensitive; bare hex addresses accepted
/// like the latch watches). The operator supplies runtime addresses
/// per run — e.g. a lock qword at `lock+0` (owner and qword in one
/// `u64`), a guard `u8`, or dependency counters — and each snapshot
/// prints them memory-only as `guest_words=[v1,v2,...]` on the heartbeat
/// line. Invalid or overflowing entries are skipped individually;
/// unreadable addresses degrade to `unknown` in place, never a fault.
const GUEST_WATCH_WORDS_MAX: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuestWatchWordKind {
    U8,
    U16,
    U32,
    U64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GuestWatchWord {
    address: u64,
    kind: GuestWatchWordKind,
}

/// Parse `XENORA_GUEST_WATCH_WORDS`; `None`/empty yields no watches and
/// at most the first [`GUEST_WATCH_WORDS_MAX`] valid entries are kept.
fn parse_guest_watch_words(raw: Option<&str>) -> Vec<GuestWatchWord> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    raw.split(',')
        .filter_map(|entry| {
            let (address, kind) = entry.trim().split_once(':')?;
            let address = address.trim();
            let hex = address
                .strip_prefix("0x")
                .or_else(|| address.strip_prefix("0X"))
                .unwrap_or(address);
            if hex.is_empty() {
                return None;
            }
            let kind = kind.trim();
            let kind = if kind.eq_ignore_ascii_case("u8") {
                GuestWatchWordKind::U8
            } else if kind.eq_ignore_ascii_case("u16") {
                GuestWatchWordKind::U16
            } else if kind.eq_ignore_ascii_case("u32") {
                GuestWatchWordKind::U32
            } else if kind.eq_ignore_ascii_case("u64") {
                GuestWatchWordKind::U64
            } else {
                return None;
            };
            Some(GuestWatchWord {
                address: u64::from_str_radix(hex, 16).ok()?,
                kind,
            })
        })
        .take(GUEST_WATCH_WORDS_MAX)
        .collect()
}

/// Sample each watch memory-only; unreadable addresses yield `None`
/// in place so positions stay aligned with the configured order.
fn sample_guest_watch_words(memory: &GuestMemory, words: &[GuestWatchWord]) -> Vec<Option<u64>> {
    words
        .iter()
        .map(|word| match word.kind {
            GuestWatchWordKind::U8 => memory.read_u8(word.address).ok().map(u64::from),
            GuestWatchWordKind::U16 => memory.read_u16(word.address).ok().map(u64::from),
            GuestWatchWordKind::U32 => memory.read_u32(word.address).ok().map(u64::from),
            GuestWatchWordKind::U64 => memory.read_u64(word.address).ok(),
        })
        .collect()
}

/// Waits-for cycle alarm (one-shot `[xenora-deadlock-cycle]` marker,
/// sibling of `[xenora-latch-stall]`): a circular wait between guest
/// threads that no wakeup can ever break — thread A holds a lock and
/// parks waiting on a lock thread B holds, while B parks waiting on a
/// lock A holds. Neither a wake generation bump nor the releaser boost
/// helps there: no signal is ever generated, because every holder is
/// itself parked. This detector is diagnostic only: it names the cycle
/// (thread ids and wait targets) and never force-releases a guest lock,
/// which would silently corrupt guest state.
///
/// Edges are thread -> wait target -> owner thread, built only where
/// ownership is known to the scheduler:
///
/// - Critical sections: a thread parked in `Pending::Section` waiting
///   for a section (`WaitProbe::Section`) is contended against the host
///   record (`section_owner_is_free` answers false for its TEB), and the
///   documented `RTL_CRITICAL_SECTION.OwningThread` field mirrored into
///   guest memory at `lock + DEADLOCK_CS_OWNER_OFFSET` names the owning
///   guest thread id. An edge is used only when both agree and the
///   named owner is a live thread other than the waiter.
/// - Condition-variable sleeps (`WaitProbe::Condition`): the sleeper
///   released an associated lock the sleep must reacquire after wakeup,
///   so it waits on that lock's owner. Only the section-lock case is
///   resolvable (host record, mirror, and `section_owner_thread` must
///   agree); SRW-associated sleeps contribute no edge — no SRW
///   owner-thread accessor exists yet, and a guessed owner would be
///   worse than a missing edge.
/// - `InitOnce` guard waits (`WaitProbe::InitOnce`): the waiter is
///   parked behind another thread's in-progress one-time
///   initialization; the `init_once_owner` accessor names the
///   initializing thread id directly.
/// - Everything else is still invisible from this file: mutex waits
///   (`PendingWait` objects) expose no owner through the
///   scheduler-reachable probes, SRW waits have no owner accessor, and
///   guest-internal locks (the function-local-static guard and the
///   registry lock in the motivating circular-wait hypothesis) have no
///   verified layout decoded here. Those waits simply contribute no
///   edge. The same edge union feeds the transitive holder boost in
///   `next_ready`: a cycle is reported only when every member is
///   blocked on a target owned by the next member. An acyclic chain of
///   long-blocked waiters is not a cycle and is never flagged.
///
/// A cycle must persist for [`DEADLOCK_CYCLE_SNAPSHOTS`] consecutive
/// observations before it dumps from the snapshot path (the periodic
/// cadence is >= 1s, so a transient lock-order inversion that some
/// running thread is about to resolve does not dump). The forced wake
/// pass (no thread ready, immediately before `idle` can declare
/// deadlock) observes with `immediate`, because there every cycle
/// member is already blocked and no ready thread remains to break the
/// cycle. One-shot per episode, like the latch-stall alarm: re-arms
/// only after an observation with no cycle.
const DEADLOCK_CYCLE_SNAPSHOTS: usize = 3;
/// `RTL_CRITICAL_SECTION.OwningThread` offset on x64 (winnt.h; the same
/// field `synch.rs` mirrors on every enter/leave).
const DEADLOCK_CS_OWNER_OFFSET: u64 = 16;

/// One waits-for edge: `waiter` is blocked on `target`, owned by
/// `owner`. The map key is the waiter thread id.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeadlockEdge {
    owner: u32,
    target: String,
}

/// What an edged blocked thread waits on (see `edge_wait_from_probe`):
/// the probe shapes that can resolve an owner scheduler-side. Shared
/// by the full diagnostic edge build (`deadlock_edges`) and the
/// chain-scoped per-pick build (`Scheduler::transitive_edges`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeWait {
    Section { lock: u64, teb: u64 },
    Condition { variable: u64, lock: u64, teb: u64 },
    InitOnce { once: u64 },
}

/// Cached transitive-holder edge map (see
/// `Scheduler::transitive_edges`): built for one
/// `(generation, blocked signature, seed set)` and reused across
/// picks until any leg moves. The signature is every Blocked
/// thread's `(id, ticket, suspend)` — the inputs the scoped build
/// probes — so a park, wake, resume, or re-park between picks
/// misses the cache even when no signal bumped the generation.
#[derive(Default)]
struct TransitiveEdgesCache {
    generation: u64,
    blocked_signature: Vec<(u32, u64, u32)>,
    seeds: Vec<u32>,
    edges: std::collections::BTreeMap<u32, DeadlockEdge>,
}

/// A waits-for cycle at dump time: the cycle threads in cycle order
/// (rotated so the smallest id is first), each waiter's
/// `(thread, owner, target)` aligned with it, and how many consecutive
/// observations held this cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeadlockCycleSummary {
    threads: Vec<u32>,
    waits: Vec<(u32, u32, String)>,
    snapshots: usize,
}

/// The cycle in a functional waits-for graph (each waiter has at most
/// one edge), or `None` when every chain ends at a thread with no edge.
/// Iteration over the `BTreeMap` keeps the choice deterministic; a
/// self-edge is ignored (a recursive acquire never parks contended).
/// The returned cycle is rotated so its smallest thread id is first.
fn find_waits_for_cycle(edges: &std::collections::BTreeMap<u32, DeadlockEdge>) -> Option<Vec<u32>> {
    let mut done: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    for &start in edges.keys() {
        if done.contains(&start) {
            continue;
        }
        let mut path: Vec<u32> = Vec::new();
        let mut positions: std::collections::BTreeMap<u32, usize> =
            std::collections::BTreeMap::new();
        let mut current = start;
        loop {
            if let Some(&index) = positions.get(&current) {
                let mut cycle: Vec<u32> = path[index..].to_vec();
                if let Some(smallest) = cycle.iter().min().copied()
                    && let Some(at) = cycle.iter().position(|&thread| thread == smallest)
                {
                    cycle.rotate_left(at);
                }
                return Some(cycle);
            }
            if done.contains(&current) {
                break;
            }
            let Some(edge) = edges.get(&current) else {
                break;
            };
            if edge.owner == current {
                break;
            }
            positions.insert(current, path.len());
            path.push(current);
            current = edge.owner;
        }
        done.extend(path);
    }
    None
}

/// Deadlock-cycle episode state across observations (see the
/// type-level comment). `dumped_key` holds the canonical (sorted by
/// waiter) edge set of the cycle already dumped, so the same cycle
/// dumps once per episode and a changed cycle is a new episode.
#[derive(Default)]
struct DeadlockCycleState {
    run_key: Option<Vec<(u32, u32, String)>>,
    run_snapshots: usize,
    dumped_key: Option<Vec<(u32, u32, String)>>,
}

impl DeadlockCycleState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Record one observation of the waits-for edges. Returns a summary
    /// exactly once per episode: when the same cycle has persisted for
    /// [`DEADLOCK_CYCLE_SNAPSHOTS`] consecutive observations, or on the
    /// first observation when `immediate` (the forced wake pass).
    fn observe(
        &mut self,
        edges: &std::collections::BTreeMap<u32, DeadlockEdge>,
        immediate: bool,
    ) -> Option<DeadlockCycleSummary> {
        let Some(cycle) = find_waits_for_cycle(edges) else {
            self.run_key = None;
            self.run_snapshots = 0;
            self.dumped_key = None;
            return None;
        };
        let waits: Vec<(u32, u32, String)> = cycle
            .iter()
            .map(|&thread| {
                let edge = &edges[&thread];
                (thread, edge.owner, edge.target.clone())
            })
            .collect();
        let mut key = waits.clone();
        key.sort();
        if self.run_key.as_ref() == Some(&key) {
            self.run_snapshots = self.run_snapshots.saturating_add(1);
        } else {
            self.run_key = Some(key.clone());
            self.run_snapshots = 1;
        }
        if self.dumped_key.as_ref() == Some(&key) {
            return None;
        }
        if !immediate && self.run_snapshots < DEADLOCK_CYCLE_SNAPSHOTS {
            return None;
        }
        self.dumped_key = Some(key);
        Some(DeadlockCycleSummary {
            threads: cycle,
            waits,
            snapshots: self.run_snapshots,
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

/// Whether the stall-breaker (`force_longparked_semaphore_tokens`) is on:
/// opt-in only (`XENORA_STALL_BREAKER=1`/`on`/`true`), default off. A forced
/// token is a guest-visible semaphore completion fabricated with no matching
/// `ReleaseSemaphore` post, so any waiter that trusts count==items (a
/// producer/consumer ring: wake means a slot was pushed) can consume an
/// empty slot — the Bink-ring NULL-this shape (case ii). Windows never
/// fabricates such a completion, and every other wake path here retries
/// without completing (the resume predicate stays authoritative), so the
/// breaker is kept only as an explicit diagnostic for the lost-post graph
/// freeze it was written for, never as a default. The previous default-on
/// (`!= "0"`) inverted that: a live run needed the env var to stop it.
/// Whether guest slices run on host threads (`XENORA_THREADS=host`).
/// Whether the concurrent executor overlaps guest slices at all.
///
/// On by default (the all-cores default); `XENORA_CONCURRENT_PAIR=0` is the
/// kill switch back to the cooperative one-slice dispatch (which boots and
/// presents). Known risk, recorded rather than assumed away: the paired mode
/// can wedge with a `RunState::Ready` thread missing from the ready queue -
/// reproduced by v94 (empty ready queue at qpc ~0.49e9) and reported by the
/// paired stress workload at round 220. It is the default because the 1:1
/// all-cores configuration was explicitly requested. The CIX snapshot names
/// such threads when it happens again.
fn parallel_pairs_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_CONCURRENT_PAIR").is_none_or(|v| v != "0"))
}

/// Stack each wave worker reserves: one OS thread with Rust's default 2 MiB
/// stack (lazily committed on macOS).
const WAVE_WORKER_STACK_BYTES: usize = 2 * 1024 * 1024;

/// Documented address-space budget for wave worker stacks: 512 MiB of
/// reserved (not resident) address space. This is the only bound on how many
/// slices one turn may dispatch besides the guest's own thread cap
/// ([`crate::services::threads::MAX_THREADS`], 128) and the per-turn
/// instruction budget. It leaves room for every guest thread runnable at once
/// plus a parked worker for every blocked one.
const WAVE_WORKER_STACK_BUDGET: usize = 512 * 1024 * 1024;

/// Live wave workers allowed by the stack budget above. There is no separate
/// pool cap: runnable demand grows the pool up to this memory budget.
const MAX_WAVE_WORKERS: usize = WAVE_WORKER_STACK_BUDGET / WAVE_WORKER_STACK_BYTES;

/// Most guest slices one scheduler turn may run at once. There is no wave
/// width cap and no host-core cap: each runnable guest thread is one slice,
/// bounded only by the worker memory budget ([`MAX_WAVE_WORKERS`]) and the
/// turn's instruction budget. `XENORA_CONCURRENT_PAIR=0` still collapses it
/// to one (the cooperative dispatch). Same known wedge risk as
/// [`parallel_pairs_enabled`], which documents the reproduced failure.
fn parallel_width() -> usize {
    static WIDTH: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *WIDTH.get_or_init(|| {
        if !parallel_pairs_enabled() {
            return 1;
        }
        MAX_WAVE_WORKERS
    })
}

/// Whether the opt-in recording-owner priority is on
/// (`XENORA_RECORDING_OWNER_BOOST=1`), latched once. This is read on
/// every scheduling pick, and `getenv` walks the whole environment
/// under its lock: with the title's several hundred variables that
/// lookup was the dominant cost inside `next_ready` (sampled live on
/// the PE, 2026-12-20: 395 of 465 samples under `getenv`).
fn recording_owner_boost_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var_os("XENORA_RECORDING_OWNER_BOOST").is_some_and(|v| v == "1"))
}

/// Admit the main guest thread as a slice of a parallel wave, latched once.
///
/// On by default (the all-cores default); `XENORA_MAIN_WAVE_SLICE=0` opts
/// out. Known risk, recorded rather than assumed away: paired runs with it
/// on stalled at 108-109 boot markers versus 145 without, and the paired
/// mode can wedge with a Ready thread missing from the ready queue (v94;
/// reported by the paired stress workload at round 220). It is the default
/// because the 1:1 all-cores configuration was explicitly requested.
fn main_wave_slice_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_MAIN_WAVE_SLICE").is_none_or(|value| value != "0")
    })
}

/// One guest lock a parking thread still owns, found by [`park_held_locks`]:
/// the lock address, its recursion depth and where the address was seen
/// (`reg:r13` or `stack+0x18`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ParkHeldLock {
    lock: u64,
    depth: u32,
    source: String,
}

/// Where a candidate lock address was seen, kept formatting-free until a
/// lock is actually held: the per-park scan tests hundreds of candidates
/// and almost none is a lock, so a `String` per candidate was pure cost.
#[derive(Clone, Copy)]
enum ParkLockSource {
    Register(&'static str),
    Stack(u64),
}

impl ParkLockSource {
    /// The diagnostic spelling, built only for a lock actually held.
    fn describe(self) -> String {
        match self {
            Self::Register(name) => format!("reg:{name}"),
            Self::Stack(offset) => format!("stack+{offset:#x}"),
        }
    }
}

/// Stack words below RSP scanned for lock addresses when a thread parks.
/// 256 words (2 KiB) covers the saved lock address in the deadline-free wait
/// path, whose frames sit several calls below the park: with 64 words a held
/// mapping lock saved at frame 4-6 was outside the scanned window.
const PARK_LOCK_STACK_WORDS: u64 = 256;

/// Whether the park-while-holding-a-lock diagnostic is enabled
/// (`XENORA_PARK_LOCK_TRACE`), latched once. Off by default: the scan is
/// read-only but must not tax the executing path when nobody reads its log.
fn park_lock_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_PARK_LOCK_TRACE").is_some())
}

/// Env-gated (`XENORA_BLOCK_TRACE=1`) block-site trace: logs the guest
/// register and stack context the first time each thread parks at a given
/// site, including the concurrent wave `Parked` path that bypasses the
/// serial post-slice fold and therefore the `phoenix-cx-wait` probe.
static BLOCK_TRACE_SITES: std::sync::Mutex<std::collections::BTreeSet<(u32, u64, u64, u64)>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

fn block_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_BLOCK_TRACE").is_some())
}

fn trace_guest_block(memory: &GuestMemory, id: u32, cpu: &CpuState, word: Option<&WordPark>) {
    if !block_trace_enabled() {
        return;
    }
    let rsp = cpu.get(Register::Rsp);
    let caller = memory.read_u64(rsp).ok();
    let key = (id, cpu.rip, caller.unwrap_or(0), cpu.get(Register::Rcx));
    let mut sites = match BLOCK_TRACE_SITES.lock() {
        Ok(s) => s,
        Err(_) => return,
    };
    if sites.len() >= 512 || !sites.insert(key) {
        return;
    }
    let stack: Vec<Option<u64>> = (0..48u64)
        .map(|i| rsp.checked_add(i * 8).and_then(|p| memory.read_u64(p).ok()))
        .collect();
    let word = word.map(|w| (w.address, w.expected));
    eprintln!(
        "[block-trace] id={id} teb={:#x} rip={:#x} rsp={rsp:#x} caller={:#x} rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x} rbp={:#x} r8={:#x} r9={:#x} r10={:#x} r11={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x} word={word:?} stack={stack:x?}",
        cpu.gs_base,
        cpu.rip,
        caller.unwrap_or(0),
        cpu.get(Register::Rax),
        cpu.get(Register::Rbx),
        cpu.get(Register::Rcx),
        cpu.get(Register::Rdx),
        cpu.get(Register::Rsi),
        cpu.get(Register::Rdi),
        cpu.get(Register::Rbp),
        cpu.get(Register::R8),
        cpu.get(Register::R9),
        cpu.get(Register::R10),
        cpu.get(Register::R11),
        cpu.get(Register::R12),
        cpu.get(Register::R13),
        cpu.get(Register::R14),
        cpu.get(Register::R15),
    );
}

/// Locks a guest thread still owns when it parks (diagnostic, logged as
/// `[park-holding-lock]`): scans the general registers and a bounded window of
/// the parked stack for addresses whose lock word is owned by this thread.
///
/// Two guest lock shapes are recognized:
/// - the title's recursive mapping lock (acquire `0x140004b40`): the qword at
///   the address holds `owner_tid << 32 | waiters` (`0xFFFF_FFFF` high half =
///   free) and the recursion count is a u32 at `+0x10`;
/// - a Windows `CRITICAL_SECTION`: the owning thread id is at `+0x10` and the
///   recursion count is an i32 at `+0x0c`.
///
/// A park while owning a lock is the shape in which a pool worker idling on
/// its pool event holds the mapping lock forever, blocking the mount resolve
/// that would feed it work.
fn park_held_locks(memory: &GuestMemory, cpu: &CpuState) -> Vec<ParkHeldLock> {
    let teb = cpu.gs_base;
    if teb == 0 {
        return Vec::new();
    }
    let Some(teb_tid) = memory
        .read_u64(teb.wrapping_add(0x48))
        .ok()
        .map(|value| value as u32)
        .filter(|&tid| tid != 0)
    else {
        return Vec::new();
    };
    // Only image-resident candidates can be the title's global locks (the
    // mapping lock lives in the image's zero-filled tail). A stack word that
    // happens to carry this thread's id in its high half is a wait-block
    // registration, not a lock: the first live sweep matched fourteen of
    // those and none was a lock. Heap critical sections are out of scope
    // here; this probe exists for the global lock. Filtering before any
    // guest read keeps the scan off the read path for every candidate that
    // cannot match.
    let image = memory
        .main_image
        .map(|image| (image.base, image.base.saturating_add(u64::from(image.size))));
    let plausible = |address: u64| {
        address != 0
            && address.is_multiple_of(8)
            && image.is_none_or(|(start, end)| address >= start && address < end)
    };
    const REGISTERS: [(Register, &str); 16] = [
        (Register::Rax, "rax"),
        (Register::Rcx, "rcx"),
        (Register::Rdx, "rdx"),
        (Register::Rbx, "rbx"),
        (Register::Rsp, "rsp"),
        (Register::Rbp, "rbp"),
        (Register::Rsi, "rsi"),
        (Register::Rdi, "rdi"),
        (Register::R8, "r8"),
        (Register::R9, "r9"),
        (Register::R10, "r10"),
        (Register::R11, "r11"),
        (Register::R12, "r12"),
        (Register::R13, "r13"),
        (Register::R14, "r14"),
        (Register::R15, "r15"),
    ];
    let mut candidates: Vec<(u64, ParkLockSource)> = REGISTERS
        .iter()
        .filter_map(|&(register, name)| {
            let address = cpu.get(register);
            plausible(address).then_some((address, ParkLockSource::Register(name)))
        })
        .collect();
    // One guest read for the whole stack window instead of one region
    // lookup per word. A faulting window keeps the old partial-window rule
    // (words in order, stop at the first unreadable one).
    let rsp = cpu.get(Register::Rsp);
    let mut stack = [0u8; (PARK_LOCK_STACK_WORDS * 8) as usize];
    if memory.read_bytes(rsp, &mut stack).is_ok() {
        for (index, word) in stack.chunks_exact(8).enumerate() {
            let address = u64::from_le_bytes(word.try_into().expect("eight bytes"));
            if plausible(address) {
                candidates.push((address, ParkLockSource::Stack(index as u64 * 8)));
            }
        }
    } else {
        for index in 0..PARK_LOCK_STACK_WORDS {
            let Some(address) = rsp.checked_add(index * 8) else {
                break;
            };
            let Ok(word) = memory.read_u64(address) else {
                break;
            };
            if plausible(word) {
                candidates.push((word, ParkLockSource::Stack(index * 8)));
            }
        }
    }
    // The title's lock code identifies the owner with the id cached in its
    // TLS block, not the TEB's ClientId (see `guest_tls_thread_id`): accept
    // either so a stale or not-yet-repaired cache cannot hide a held lock.
    // The TLS chain is read only when a candidate owner is neither zero nor
    // the TEB id, so an ordinary park pays none of its three guest reads.
    let mut tls_tid: Option<Option<u32>> = None;
    let owns = |value: u32, tls_tid: &mut Option<Option<u32>>| {
        if value == 0 {
            return false;
        }
        if value == teb_tid {
            return true;
        }
        *tls_tid.get_or_insert_with(|| guest_tls_thread_id(memory, teb)) == Some(value)
    };
    let mut held: std::collections::BTreeMap<u64, ParkHeldLock> = std::collections::BTreeMap::new();
    for (candidate, source) in candidates {
        let Ok(word) = memory.read_u64(candidate) else {
            continue;
        };
        let owner = (word >> 32) as u32;
        let depth = if owns(owner, &mut tls_tid) && owner != u32::MAX {
            memory.read_u32(candidate.wrapping_add(0x10)).unwrap_or(0)
        } else if memory
            .read_u64(candidate.wrapping_add(0x10))
            .is_ok_and(|value| owns(value as u32, &mut tls_tid))
        {
            memory.read_u32(candidate.wrapping_add(0x0c)).unwrap_or(0)
        } else {
            0
        };
        if depth > 0 {
            held.entry(candidate).or_insert(ParkHeldLock {
                lock: candidate,
                depth,
                source: source.describe(),
            });
        }
    }
    held.into_values().take(8).collect()
}

/// Log once per (thread, lock) the guest locks a parking thread still owns
/// (see [`park_held_locks`]): the lock address, its recursion depth and the
/// register or stack slot the address was found in. Shared by the
/// cooperative park path and the host-park worker so both report the same
/// `[park-holding-lock]` shape from one scan.
fn log_park_held_locks(memory: &GuestMemory, id: u32, cpu: &CpuState, locks: &[ParkHeldLock]) {
    if locks.is_empty() {
        return;
    }
    static LOGGED: std::sync::LazyLock<Mutex<std::collections::BTreeSet<(u32, u64)>>> =
        std::sync::LazyLock::new(|| Mutex::new(std::collections::BTreeSet::new()));
    let tid = memory.read_u64(cpu.gs_base.wrapping_add(0x48)).unwrap_or(0) as u32;
    let mut logged = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
    for lock in locks {
        if !logged.insert((id, lock.lock)) {
            continue;
        }
        // The title's recursive lock word is {owner TID in the high half,
        // held bit 0 | waiter count << 1 in the low half}; a critical section
        // keeps its owner at +0x10 instead. Print the raw word and both
        // readings so a stall names the owner without another watch run.
        let word = memory.read_u64(lock.lock).unwrap_or(0);
        let owner = (word >> 32) as u32;
        let mutex_owner = memory
            .read_u32(lock.lock.wrapping_add(0x10))
            .unwrap_or(u32::MAX);
        let waiters = (word as u32) >> 1;
        eprintln!(
            "[park-holding-lock] id={id} teb={:#x} tid={tid:#x} lock={:#x} depth={} source={} rip={:#x} word={word:#x} owner={owner:#x} mutex_owner={mutex_owner:#x} waiters={waiters}",
            cpu.gs_base, lock.lock, lock.depth, lock.source, cpu.rip
        );
    }
}

/// Thread id cached in the title's TLS block for `teb`, when readable.
///
/// The title's recursive mapping lock does not identify its owner with the
/// TEB's ClientId: the acquire at RVA `0x4b40` loads `gs:0x58` (the TLS
/// pointer array), dereferences slot 0, and reads the cached id at
/// `+0x1454`, filling it from `GetCurrentThreadId` on first use. Following
/// the same chain here keeps the park/lock diagnostic aligned with the value
/// the lock word actually stores; the TEB ClientId remains the fallback for
/// a thread whose cache is not yet written.
fn guest_tls_thread_id(memory: &GuestMemory, teb: u64) -> Option<u32> {
    let slots = memory.read_u64(teb.wrapping_add(0x58)).ok()?;
    if slots == 0 {
        return None;
    }
    let block = memory.read_u64(slots).ok()?;
    if block == 0 {
        return None;
    }
    memory
        .read_u32(block.wrapping_add(0x1454))
        .ok()
        .filter(|&tid| tid != 0 && tid != u32::MAX)
}

fn threads_are_hosted() -> bool {
    static HOSTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HOSTED.get_or_init(|| std::env::var_os("XENORA_THREADS").is_some_and(|v| v == "host"))
}

/// Whether guest threads execute on per-thread DBT engines over one shared
/// code arena, link arena and block cache.
///
/// On by default (the all-cores default): `XENORA_THREADS=cooperative` and
/// `XENORA_THREADS=host` are the explicit opt-outs. Every guest thread keeps
/// its own engine, so translations and links are shared while engine state
/// (epoch, metrics, watch snapshot) is not; this is what lets the parallel
/// wave run more than one thread at a time, and the mode attaches the hybrid
/// parker like `host` does.
///
/// Known risk, recorded rather than assumed away: this path can wedge with a
/// `RunState::Ready` thread missing from the ready queue (the invariant the
/// CIX snapshot reports). Reproduced by v94 (empty ready queue at
/// qpc ~0.49e9) and reported by the paired stress workload at round 220. It
/// is the default because the 1:1 all-cores configuration was explicitly
/// requested; the origin is still open.
fn threads_are_direct() -> bool {
    static DIRECT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DIRECT.get_or_init(|| std::env::var_os("XENORA_THREADS").is_none_or(|v| v == "direct"))
}

fn threads_are_concurrent() -> bool {
    static CONCURRENT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CONCURRENT.get_or_init(|| {
        std::env::var_os("XENORA_THREADS").is_none_or(|v| v == "concurrent" || v == "direct")
    })
}

/// Public-in-crate spelling of [`threads_are_concurrent`] for the DBT runtime
/// and emitter: while two guest threads may execute at once, lowering that
/// bypasses `GuestMemory`'s synchronization for writable regions (inline
/// writable span proofs, inline CASAL) must not run.
pub(crate) fn concurrent_execution() -> bool {
    #[cfg(test)]
    if let Some(value) = CONCURRENT_OVERRIDE.with(std::cell::Cell::get) {
        return value;
    }
    threads_are_concurrent()
}

/// Whether two guest threads can actually be executing at the same time:
/// concurrent mode *and* an effective parallel width above one. With
/// `XENORA_CONCURRENT_PAIR` off (or a requested width of one) the
/// executor keeps the cooperative one-slice dispatch, where exactly one
/// guest thread runs at a time.
///
/// The DBT lowering uses this, not [`concurrent_execution`], for choices
/// that are only unsafe under real overlap (the shared-memory access path
/// and the inline CASAL fast path). In single-slice dispatch the inline
/// span proofs and inline CAS are as safe as in the sequential executor,
/// and forcing the shared path instead costs a region lock and a full
/// resolution on every guest load/store: a host sample of the busy core
/// in a single-slice run showed roughly a third of its samples in
/// `SharedMemory`/`GuestMemory` resolution alone.
pub(crate) fn guest_overlap_possible() -> bool {
    #[cfg(test)]
    if let Some(value) = CONCURRENT_OVERRIDE.with(std::cell::Cell::get) {
        return value;
    }
    threads_are_concurrent() && parallel_width() > 1
}

#[cfg(test)]
thread_local! {
    /// Per-test-thread override of the concurrent latch: the environment is
    /// process-global and the library test harness runs tests in parallel, so
    /// a test that needs the concurrent lowering sets this instead of the
    /// environment (see [`ConcurrentOverride`]).
    static CONCURRENT_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Scoped per-thread override of [`concurrent_execution`] for tests; the
/// previous value is restored on drop.
#[cfg(test)]
pub(crate) struct ConcurrentOverride(Option<bool>);

#[cfg(test)]
impl ConcurrentOverride {
    pub(crate) fn set(value: bool) -> Self {
        Self(CONCURRENT_OVERRIDE.with(|cell| cell.replace(Some(value))))
    }
}

#[cfg(test)]
impl Drop for ConcurrentOverride {
    fn drop(&mut self) {
        CONCURRENT_OVERRIDE.with(|cell| cell.set(self.0));
    }
}

/// Exclusive-access wrapper for values that cross host threads while only
/// one thread may touch them. The scheduler hands the wrapped payload to a
/// single host thread and joins it before reuse, so no data race is
/// possible even though the inner types (the DBT engine and CPU state) are
/// not `Send` by themselves.
struct TokenBound<T>(T);

// SAFETY: access is serialized by construction - the value moves to one
// worker thread and is joined before the scheduler touches it again - and
// the wrapper is never shared between threads.
unsafe impl<T> Send for TokenBound<T> {}

impl<T> TokenBound<T> {
    /// Unwrap in one step, so a closure captures the whole (Send) wrapper
    /// instead of the inner field through disjoint capture.
    fn into_inner(self) -> T {
        self.0
    }
}

/// A persistent host worker that executes guest slices handed to it by the
/// scheduler thread (`XENORA_THREADS=host`). The payload crosses as raw
/// addresses because the engine, memory and CPU are borrows of the
/// scheduler's stack: the protocol - exactly one job in flight, and the
/// completion received before the scheduler touches them again - keeps the
/// reconstruction exclusive, the same invariant [`TokenBound`] documents.
///
/// The worker loop is a [`crate::host_threads::HostExecutor`] body. By
/// default the executor is token-free: the guard is inert (see
/// `host_threads`), so the body runs without ever acquiring the token and the
/// guest's own synchronization words order the slices - the native reference
/// thread model. With `XENORA_HOST_FREE_THREADS=0` the loop instead holds the
/// execution token for each slice and gives it up while it waits for the next
/// job, so guest slices still run one at a time.
struct HostSliceWorker {
    /// Runs the worker loop as a host-executor body (token or token-free).
    executor: crate::host_threads::HostExecutor,
    jobs: Option<std::sync::mpsc::Sender<HostSliceJob>>,
    done: std::sync::mpsc::Receiver<TokenBound<(CpuState, ExecutionResult)>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

/// One slice handed to the worker: raw addresses valid until the matching
/// completion is received. The CPU (which carries the TEB in `gs_base`) is
/// owned by the body for the slice, not borrowed through a pointer: the
/// worker returns it with the completion.
struct HostSliceJob {
    engine: usize,
    memory: usize,
    cpu: TokenBound<CpuState>,
    graphics: usize,
    limit: usize,
}

impl HostSliceWorker {
    fn new() -> Self {
        let (jobs, job_rx) = std::sync::mpsc::channel::<HostSliceJob>();
        let (done_tx, done) =
            std::sync::mpsc::channel::<TokenBound<(CpuState, ExecutionResult)>>();
        let executor = crate::host_threads::HostExecutor::new();
        let handle = executor.spawn(move |guard| {
            // Wait for the next slice without the token: the guest body
            // is idle, so another executor body may run. In the default
            // mode the token still serializes the slices themselves
            // (reacquired below); free-thread mode makes both calls
            // no-ops because the guard never held the token.
            loop {
                guard.relinquish();
                let Ok(job) = job_rx.recv() else {
                    break;
                };
                guard.reacquire();
                // SAFETY: the scheduler sends one job and blocks on the
                // completion before touching any of these values again,
                // so this thread has exclusive access for the job's
                // duration; the erased lifetimes never outlive the job.
                let engine = unsafe { &mut *(job.engine as *mut SliceEngine<'static>) };
                let memory = unsafe { &mut *(job.memory as *mut GuestMemory) };
                // Owned for this slice's lifetime, returned below.
                let TokenBound(mut cpu) = job.cpu;
                let graphics = unsafe {
                    &*(job.graphics
                        as *const std::sync::Arc<
                            std::sync::Mutex<crate::graphics::GraphicsContext>,
                        >)
                };
                let result = crate::graphics::GraphicsContext::with_guest_write_epochs(
                    graphics,
                    memory,
                    |memory| engine.run_slice(&mut cpu, memory, job.limit),
                );
                if done_tx.send(TokenBound((cpu, result))).is_err() {
                    break;
                }
            }
        });
        Self {
            executor,
            jobs: Some(jobs),
            done,
            handle: Some(handle),
        }
    }

    fn run(
        &self,
        engine: &mut SliceEngine<'_>,
        memory: &mut GuestMemory,
        cpu: &mut CpuState,
        graphics: &std::sync::Arc<std::sync::Mutex<crate::graphics::GraphicsContext>>,
        limit: usize,
    ) -> ExecutionResult {
        self.jobs
            .as_ref()
            .expect("guest slice worker running")
            .send(HostSliceJob {
                engine: engine as *mut SliceEngine<'_> as usize,
                memory: memory as *mut GuestMemory as usize,
                // Hand the CPU (and with it the TEB) to the body; it comes
                // back on the completion below.
                cpu: TokenBound(std::mem::take(cpu)),
                graphics: graphics as *const _ as usize,
                limit,
            })
            .expect("guest slice worker");
        let (returned, result) = self
            .done
            .recv()
            .expect("guest slice completion")
            .into_inner();
        *cpu = returned;
        result
    }
}

impl Drop for HostSliceWorker {
    fn drop(&mut self) {
        // Close the channel so the worker leaves its loop, then join it.
        drop(self.jobs.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// One guest slice handed to a [`SlicePool`] worker. The engine and CPU move
/// by value; the memory is the raw address of the scheduler's `&mut
/// GuestMemory` borrow, valid until the matching completion is received (see
/// [`SlicePool`]).
struct WaveJob {
    id: u32,
    cpu: CpuState,
    engine: DbtEngine,
    quantum: usize,
    limit: usize,
    memory: usize,
    /// Service state for the release-driven host park: a blocked slice
    /// re-probes its wait from the worker, which needs the thread table.
    state: Arc<ServicesState>,
    /// Shutdown latch: the pool sets it when the scheduler drops, waking
    /// parked slices so their workers can be joined.
    shutdown: Arc<std::sync::atomic::AtomicBool>,
    /// Completion channel for slices that parked and later woke.
    ready: std::sync::mpsc::Sender<ParkedReady>,
    /// `XENORA_PREEMPTIVE_WAITS`: park a blocked slice's host worker for a
    /// guest-lock wait instead of returning it to the scheduler for a retry.
    /// A kernel-object wait parks regardless of this switch.
    preemptive: bool,
    /// Address waits that parked on their own guest word (diagnostic).
    word_parked: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

/// A guest slice's CPU and engine, sent back after a parked slice woke.
struct ParkedReady {
    id: u32,
    cpu: CpuState,
    engine: DbtEngine,
}

/// Hands a parked slice's CPU and engine back to the scheduler exactly once,
/// including on unwind. The worker has already reported the `Parked`
/// completion when this guard is armed, so without it a panic inside
/// `park_blocked_slice` would drop the CPU and engine and leave the thread in
/// `host_parked` forever (the wake pass skips it and `idle` parks instead of
/// diagnosing).
struct ParkedHandback {
    ready: std::sync::mpsc::Sender<ParkedReady>,
    id: u32,
    cpu: Option<CpuState>,
    engine: Option<DbtEngine>,
}

impl Drop for ParkedHandback {
    fn drop(&mut self) {
        if let (Some(cpu), Some(engine)) = (self.cpu.take(), self.engine.take()) {
            let _ = self.ready.send(ParkedReady {
                id: self.id,
                cpu,
                engine,
            });
        }
    }
}

/// One completed guest slice, returned with its engine and CPU so the
/// scheduler can put them back.
struct WaveDone {
    id: u32,
    cpu: CpuState,
    engine: DbtEngine,
    result: ExecutionResult,
    quantum: usize,
}

/// One completed slice held for the exclusive post-slice fold: its CPU,
/// engine and result are reused only after the whole wave is quiescent (see
/// `run_parallel_wave`).
struct WaveTicket {
    id: u32,
    cpu: CpuState,
    engine: DbtEngine,
    result: ExecutionResult,
    quantum: usize,
}

/// How one dispatched slice finished: normally (CPU and engine returned) or
/// parked on its wait (CPU and engine stay with the worker until
/// [`ParkedReady`]).
enum WaveCompletion {
    Done(WaveDone),
    Parked {
        id: u32,
        result: ExecutionResult,
    },
    /// No free worker was available: the job never started and is returned
    /// so the scheduler can put its thread back and run it serially.
    Skipped(WaveJob),
    /// The worker panicked while running its slice. The payload is resumed on
    /// the scheduler thread once every other slice of the wave has completed,
    /// so unwinding never ends the memory borrow while a slice is still
    /// running.
    Panicked(Box<dyn std::any::Any + Send>),
}

/// One persistent host worker of a [`SlicePool`]: a job channel, a handle on
/// the thread running slices one at a time, and the shared completion sender.
struct SliceWorker {
    jobs: Option<std::sync::mpsc::Sender<TokenBound<WaveJob>>>,
    handle: Option<std::thread::JoinHandle<()>>,
    thread: std::thread::ThreadId,
    /// Set while this worker's slice is parked on a wait: the pool must not
    /// hand it another job (it is not reading its job channel).
    parked: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl SliceWorker {
    fn spawn(index: usize, done_tx: std::sync::mpsc::Sender<TokenBound<WaveCompletion>>) -> Self {
        let (jobs, job_rx) = std::sync::mpsc::channel::<TokenBound<WaveJob>>();
        let parked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_parked = std::sync::Arc::clone(&parked);
        let handle = std::thread::Builder::new()
            .name(format!("xenora-wave-{index}"))
            .spawn(move || {
                while let Ok(TokenBound(job)) = job_rx.recv() {
                    let mut cpu = job.cpu;
                    let mut engine = job.engine;
                    // One completion per job, set before either send: a
                    // panic after the send must not be reported as a second
                    // completion the wave is not waiting for.
                    let mut completed = false;
                    // The whole job body is caught, not just the slice: a
                    // panic anywhere before the completion must still reach
                    // the scheduler as a completion, or the wave would wait
                    // forever. Unwinding straight out of the worker would
                    // also end the memory borrow while sibling slices run.
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        // SAFETY: the scheduler holds the exclusive borrow of
                        // the memory for the whole wave and waits for this
                        // completion before touching it again (see
                        // [`SlicePool`]); the erased reference never outlives
                        // the job.
                        let memory = unsafe { &*(job.memory as *const GuestMemory) };
                        let result = match crate::dbt::GuestAccess::shared(memory) {
                            Ok(access) => engine.run_slice(&mut cpu, access, job.limit),
                            Err(_retry) => ExecutionResult {
                                instructions_executed: 0,
                                final_state: cpu.clone(),
                                exit_reason: ExitReason::GuestYield,
                            },
                        };
                        if result.exit_reason == ExitReason::GuestBlocked {
                            // Everything the parked slice needs is resolved
                            // while the memory reference is still valid: the
                            // guest lock it owns and, for an address wait,
                            // its own compare word. Neither descriptor holds
                            // a reference, so both outlive the hand-back. The
                            // thread table lock is released before the lock
                            // scan and before the park.
                            let (host_parkable, word) = {
                                let table = job.state.threads.lock().expect("guest thread table");
                                // A slice that still owes a DLL-notification
                                // callback must not park: the catalog stays
                                // `notifying` while it is parked, and `turn`
                                // keeps the pumps out for that flag. The
                                // serial fold treats a block inside the
                                // notification as an ABI violation, which
                                // the returned slice reaches instead.
                                let notification_pending = table
                                    .threads
                                    .get(&job.id)
                                    .is_some_and(|thread| thread.notification.is_some());
                                let host_parkable = table.wait_is_host_parkable(job.id);
                                // A kernel-object wait always takes the
                                // release-driven park, whatever the A/B
                                // switch says: its wake is the signal path on
                                // the object condition (or the slot
                                // semaphore's post), never a scheduler retry.
                                let object_wait = table.wait_is_object(job.id);
                                let release_driven =
                                    host_parkable && (object_wait || job.preemptive);
                                let word = if notification_pending || release_driven {
                                    None
                                } else {
                                    address_park_word(memory, &table, job.id)
                                };
                                blocked_slice_park(
                                    job.preemptive,
                                    object_wait,
                                    host_parkable,
                                    word,
                                    notification_pending,
                                )
                            };
                            let held_lock = if host_parkable {
                                let locks = park_held_locks(memory, &cpu);
                                if park_lock_trace_enabled() {
                                    log_park_held_locks(memory, job.id, &cpu, &locks);
                                }
                                locks.first().map(|lock| lock.lock)
                            } else {
                                None
                            };
                            if host_parkable || word.is_some() {
                                trace_guest_block(memory, job.id, &cpu, word.as_ref());
                                if word.is_some() {
                                    job.word_parked
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                                // Hand the completion back first so the
                                // scheduler's wave returns and it can keep
                                // running other guest threads. This worker
                                // then blocks on the wait's real host
                                // primitive; the release path advances
                                // `WaitPark`'s generation (or wakes the
                                // watched word) and wakes it. Mark the worker
                                // busy *before* handing the completion back:
                                // the scheduler may dispatch the next wave as
                                // soon as it receives it, and must not queue a
                                // job on a worker that is about to park.
                                worker_parked.store(true, std::sync::atomic::Ordering::SeqCst);
                                completed = true;
                                let parked =
                                    TokenBound(WaveCompletion::Parked { id: job.id, result });
                                if done_tx.send(parked).is_err() {
                                    return false;
                                }
                                park_blocked_slice(
                                    &job.state,
                                    job.id,
                                    &job.shutdown,
                                    held_lock,
                                    word,
                                );
                                worker_parked.store(false, std::sync::atomic::Ordering::SeqCst);
                                // Wake (or shutdown): give the CPU and engine
                                // back. The scheduler may have ended the thread
                                // meanwhile; it drops them then. The hand-back
                                // is a Drop guard so a panic inside the park
                                // (already reported as Parked above) still
                                // returns them instead of stranding the
                                // thread in `host_parked` forever.
                                drop(ParkedHandback {
                                    ready: job.ready,
                                    id: job.id,
                                    cpu: Some(cpu),
                                    engine: Some(engine),
                                });
                                // The scheduler may be parked in `idle` (no
                                // ready guest thread) when the backstop timeout
                                // wakes this worker without a release-side bump:
                                // wake it so the restored thread is drained now,
                                // not at the next unrelated deadline.
                                job.state.hooks.bump_wake_generation();
                                return true;
                            }
                        }
                        completed = true;
                        let done = TokenBound(WaveCompletion::Done(WaveDone {
                            id: job.id,
                            cpu,
                            engine,
                            result,
                            quantum: job.quantum,
                        }));
                        done_tx.send(done).is_ok()
                    }));
                    match outcome {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(payload) => {
                            if !completed {
                                let _ = done_tx.send(TokenBound(WaveCompletion::Panicked(payload)));
                            }
                            break;
                        }
                    }
                }
            })
            .expect("spawn wave worker");
        let thread = handle.thread().id();
        Self {
            jobs: Some(jobs),
            handle: Some(handle),
            thread,
            parked,
        }
    }
}

impl Drop for SliceWorker {
    fn drop(&mut self) {
        // Close the job channel so the worker leaves its loop after any
        // in-flight slice, then join it. The pool is only dropped when no
        // wave is in flight (dispatch drains every job before returning).
        drop(self.jobs.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Persistent host workers for the parallel guest wave.
///
/// The pool grows lazily to the number of slices a wave needs, bounded by
/// the configured wave width, and keeps every worker for the scheduler's
/// lifetime: a turn hands one slice to each worker and waits for all of
/// them, so no host thread is spawned per slice per turn.
///
/// The memory address in [`WaveJob`] is a raw pointer because the workers
/// outlive the wave's borrow. SAFETY invariant: the scheduler owns `&mut
/// GuestMemory` for the whole dispatch, sends at most one job per worker,
/// and receives every completion (or drains a panicked worker's payload)
/// before returning that borrow; a worker drops the reconstructed reference
/// at the end of its job. A slice that parks sends its completion before
/// blocking, holds no memory reference while parked, and returns its CPU and
/// engine through `ready_rx` later. A worker panic travels as
/// [`WaveCompletion::Panicked`]; the pool waits out the remaining jobs and
/// resumes the first panic, so unwinding never ends the borrow while a slice
/// is still running.
struct SlicePool {
    workers: Vec<SliceWorker>,
    /// Round-robin start for the next wave, so jobs rotate across workers.
    next: usize,
    /// Waves dispatched so far (diagnostic).
    waves: usize,
    /// CPU/engine of parked slices that woke, drained by the scheduler.
    ready_rx: Option<std::sync::mpsc::Receiver<ParkedReady>>,
    ready_tx: std::sync::mpsc::Sender<ParkedReady>,
    /// Completions of the running wave, in arrival order. Every worker holds
    /// a sender clone, so the scheduler sees each slice the moment it
    /// finishes instead of waiting for the whole wave.
    done_rx: std::sync::mpsc::Receiver<TokenBound<WaveCompletion>>,
    done_tx: std::sync::mpsc::Sender<TokenBound<WaveCompletion>>,
    /// Set when the pool drops: parked workers wake and leave instead of
    /// blocking the join.
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Default for SlicePool {
    fn default() -> Self {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        Self {
            workers: Vec::new(),
            next: 0,
            waves: 0,
            ready_rx: Some(ready_rx),
            ready_tx,
            done_rx,
            done_tx,
            shutdown: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

impl Drop for SlicePool {
    fn drop(&mut self) {
        // Wake every parked slice before the workers are joined: a worker
        // blocked in `park_blocked_slice` would otherwise never leave. A
        // slice parked on its guest word is not reachable through the
        // generation notify, so wake the watched words too.
        self.shutdown
            .store(true, std::sync::atomic::Ordering::Release);
        crate::host_threads::notify_wait_park();
        crate::host_threads::wake_all_watched_words();
    }
}

impl SlicePool {
    fn worker_count(&self) -> usize {
        self.workers.len()
    }

    fn waves(&self) -> usize {
        self.waves
    }

    #[cfg(test)]
    fn thread_ids(&self) -> Vec<std::thread::ThreadId> {
        self.workers.iter().map(|worker| worker.thread).collect()
    }

    /// Spawn workers until the pool has `count` of them. The caller bounds
    /// `count` by the configured wave width.
    #[cfg(test)]
    fn ensure(&mut self, count: usize) {
        while self.workers.len() < count {
            let index = self.workers.len();
            self.workers
                .push(SliceWorker::spawn(index, self.done_tx.clone()));
        }
    }

    /// Spawn workers until at least `count` of them are not parked on a
    /// wait. A parked worker is not reading its job channel, so it must not
    /// count against the wave width: the caller asks for as many runnable
    /// slices as it wants to dispatch, and parked slices do not shrink that.
    /// Growth is by runnable demand only, bounded by [`MAX_WAVE_WORKERS`]
    /// (the documented stack-address-space budget); no wave-width constant
    /// caps the pool.
    fn ensure_free(&mut self, count: usize) {
        let count = count.min(MAX_WAVE_WORKERS);
        loop {
            let free = self
                .workers
                .iter()
                .filter(|worker| !worker.parked.load(std::sync::atomic::Ordering::Relaxed))
                .count();
            if free >= count || self.workers.len() >= MAX_WAVE_WORKERS {
                break;
            }
            let index = self.workers.len();
            self.workers
                .push(SliceWorker::spawn(index, self.done_tx.clone()));
        }
    }

    /// Runs one job per free worker, handing each completion to `settle` the
    /// moment it arrives (arrival order), and returns the jobs no free worker
    /// could start. Waits for every started slice before returning, including
    /// when a worker panics: the panic payload is held until the rest
    /// complete, then resumed. A slice that parks still sends exactly one
    /// completion (its `Parked`), so the wait covers it too; its CPU and
    /// engine arrive later through [`Self::drain_ready`].
    fn dispatch_with(
        &mut self,
        jobs: Vec<WaveJob>,
        mut settle: impl FnMut(WaveCompletion),
    ) -> Vec<WaveJob> {
        if jobs.is_empty() {
            return Vec::new();
        }
        // A parked worker is waiting, not runnable: it must not count against
        // the wave. Grow the pool for this wave's slices first (bounded only
        // by the stack budget), then check for free workers below. The parked
        // thread itself stays in `host_parked` and is drained back by the
        // scheduler when its wait wakes.
        self.ensure_free(jobs.len());
        assert!(
            jobs.len() <= self.workers.len(),
            "wave wider than the worker pool"
        );
        let len = self.workers.len();
        let start = self.next;
        // Only workers that are not parked on a wait can take a job: a
        // parked worker is blocked in `park_blocked_slice`, not reading its
        // job channel. With fewer free workers than jobs, the surplus jobs
        // are handed back unstarted so the scheduler can restore their
        // threads and run them serially instead of waiting forever on a
        // worker that will not read them.
        let free: Vec<usize> = (0..len)
            .map(|offset| (start + offset) % len)
            .filter(|&index| {
                !self.workers[index]
                    .parked
                    .load(std::sync::atomic::Ordering::Relaxed)
            })
            .take(jobs.len())
            .collect();
        let mut jobs = jobs.into_iter();
        if free.is_empty() {
            return jobs.collect();
        }
        self.waves += 1;
        let started = free.len();
        let mut last = start;
        for index in free {
            let job = jobs.next().expect("job for a free worker");
            self.workers[index]
                .jobs
                .as_ref()
                .expect("wave worker")
                .send(TokenBound(job))
                .expect("wave worker");
            last = index;
        }
        self.next = (last + 1) % len;
        let skipped: Vec<WaveJob> = jobs.collect();
        let mut panicked: Option<Box<dyn std::any::Any + Send>> = None;
        for _ in 0..started {
            let TokenBound(completion) = self
                .done_rx
                .recv()
                .expect("wave worker completion while the pool lives");
            match completion {
                WaveCompletion::Panicked(payload) => {
                    if panicked.is_none() {
                        panicked = Some(payload);
                    }
                }
                completion => {
                    // A panic in the settle work must not end the memory
                    // borrow while sibling slices still run: hold it, finish
                    // the wave, then resume it.
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            settle(completion)
                        }))
                        && panicked.is_none()
                    {
                        panicked = Some(payload);
                    }
                }
            }
        }
        if let Some(payload) = panicked {
            std::panic::resume_unwind(payload);
        }
        skipped
    }

    /// Collecting form of [`Self::dispatch_with`] for the pool tests.
    #[cfg(test)]
    fn dispatch(&mut self, jobs: Vec<WaveJob>) -> Vec<WaveCompletion> {
        let mut done = Vec::new();
        let skipped = self.dispatch_with(jobs, |completion| done.push(completion));
        done.extend(skipped.into_iter().map(WaveCompletion::Skipped));
        done
    }

    /// CPU and engine of parked slices that have woken since the last drain.
    fn drain_ready(&mut self) -> Vec<ParkedReady> {
        self.ready_rx
            .as_ref()
            .map(|ready| ready.try_iter().collect())
            .unwrap_or_default()
    }
}

fn stall_breaker_enabled_from(raw: Option<&str>) -> bool {
    let Some(raw) = raw else { return false };
    let raw = raw.trim();
    raw == "1" || raw.eq_ignore_ascii_case("on") || raw.eq_ignore_ascii_case("true")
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

/// One loud startup line naming this binary's build time, so a run log can
/// be told apart from a stale-binary run after a dirty-tree rebuild. The
/// mechanism is the running executable's own file mtime
/// (`std::fs::metadata` on `current_exe`, read at runtime):
/// `CARGO_PKG_*` build env vars carry no timestamp, a build-script git
/// hash would mean touching build files, and shelling out to `git` at
/// runtime is not acceptable in the loader, so no source-revision hash is
/// printed — the exe path plus mtime is the provenance this run can
/// honestly claim. Printed once per process, before the first turn.
fn print_build_provenance() {
    static PRINTED: std::sync::Once = std::sync::Once::new();
    PRINTED.call_once(|| {
        let exe = std::env::current_exe();
        let stamp = exe
            .as_ref()
            .ok()
            .and_then(|path| std::fs::metadata(path).ok())
            .and_then(|meta| meta.modified().ok())
            .and_then(|mtime| mtime.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| (d.as_secs(), d.subsec_nanos()));
        match (exe, stamp) {
            (Ok(exe), Some((secs, nanos))) => eprintln!(
                "[build] exe={} mtime={} unix={secs}.{nanos:09}",
                exe.display(),
                format_unix_utc(secs)
            ),
            (Ok(exe), None) => eprintln!("[build] exe={} mtime=unavailable", exe.display()),
            (Err(error), _) => {
                eprintln!("[build] exe mtime unavailable: current_exe failed: {error}")
            }
        }
    });
}

/// Format seconds since the Unix epoch as `YYYY-MM-DD HH:MM:SS UTC`
/// (civil-from-days; the loader carries no date/time dependency).
fn format_unix_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let (hour, minute, second) = (tod / 3_600, (tod % 3_600) / 60, tod % 60);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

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
            Self::Dbt(engine) => engine.import_registry.as_deref(),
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
            Self::Dbt(engine) => {
                engine.run_slice(cpu, crate::dbt::GuestAccess::Exclusive(memory), limit)
            }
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
        // Hybrid parking is opt-in (`XENORA_THREADS=host`): idle waits then
        // return on the next guest signal instead of after a timed sleep.
        // The concurrent executor keeps that parking too: a guest thread
        // parked on a host object must not sleep-poll while another thread
        // runs on its own engine.
        let direct = threads_are_direct();
        let concurrent = threads_are_concurrent();
        if threads_are_hosted() || concurrent {
            state.hooks.attach_parker();
        }
        let stall_s =
            parse_stall_threshold_s(cix_trace, std::env::var("XENORA_STALL_S").ok().as_deref());
        Self {
            state,
            quantum: quantum.max(1),
            front_streak_max: std::env::var("XENORA_FRONT_STREAK")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(MAX_CONSECUTIVE_FRONT_YIELDS),
            cix_trace,
            cx_wait_trace: std::env::var_os("XENORA_CX_WAIT_TRACE").is_some(),
            cx_wait_sites: Mutex::new(std::collections::BTreeSet::new()),
            // Default-on (kill switch `XENORA_CIX_SLEEP_COALESCE=0`):
            // see `sleep_coalesce_enabled_from`.
            cix_coalesce: sleep_coalesce_enabled_from(
                std::env::var("XENORA_CIX_SLEEP_COALESCE").ok().as_deref(),
            ),
            stall_s,
            stall: Mutex::new(StallState::default()),
            cix_steps: Mutex::new(std::collections::BTreeMap::new()),
            milestone_first_present_pipelines: Mutex::new(None),
            interpreter_exit: Mutex::new(None),
            wake_last_tried: Mutex::new(std::collections::BTreeMap::new()),
            wake_last_dispatch_turn: Mutex::new(std::collections::BTreeMap::new()),
            futex_rechecks: Mutex::new(std::collections::BTreeMap::new()),
            futex_recheck_enabled: std::env::var("XENORA_FUTEX_RECHECK").ok().as_deref()
                == Some("1"),
            wake_gate_cache: Mutex::new(WakeGateCache::default()),
            wake_pass_runs: std::sync::atomic::AtomicUsize::new(0),
            last_wake_pass_turn: std::sync::atomic::AtomicUsize::new(0),
            wake_gate_skips: std::sync::atomic::AtomicUsize::new(0),
            sleep_coalesce_park: Mutex::new(std::collections::BTreeMap::new()),
            attach_deferrals: Mutex::new(std::collections::BTreeMap::new()),
            front_yield_streak: Mutex::new(std::collections::BTreeMap::new()),
            spin_tracks: Mutex::new(std::collections::BTreeMap::new()),
            releaser_boost: std::sync::atomic::AtomicU64::new(0),
            last_releaser_pick: std::sync::atomic::AtomicU64::new(0),
            transitive_streak: std::sync::atomic::AtomicU32::new(0),
            transitive_cap: std::env::var("XENORA_TRANSITIVE_CAP")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            aging_streak: std::sync::atomic::AtomicU32::new(0),
            aging_k: aging_k_from(std::env::var("XENORA_READY_AGING_K").ok().as_deref()),
            settle_park_enabled: std::env::var_os("XENORA_SETTLE_PARK").is_none_or(|v| v != "0"),
            tier_pick_counters: TierPickCounters::default(),
            wake_front_inserted: Mutex::new(Vec::new()),
            blocked_since_turn: Mutex::new(std::collections::BTreeMap::new()),
            forced_semaphore_turn: Mutex::new(std::collections::BTreeMap::new()),
            word_armed: std::sync::Arc::new(Mutex::new(std::collections::BTreeSet::new())),
            host_worker: Mutex::new(None),
            wave_pool: Mutex::new(SlicePool::default()),
            thread_engines: Mutex::new(std::collections::BTreeMap::new()),
            concurrent,
            direct,
            // Concurrent executor only (the park path needs the wave pool:
            // a blocked slice's worker stays parked while other workers
            // run). On by default; `XENORA_PREEMPTIVE_WAITS=0` restores the
            // cooperative retry model for A/B.
            preemptive_waits: concurrent
                && std::env::var_os("XENORA_PREEMPTIVE_WAITS")
                    .is_none_or(|value| value != "0"),
            host_parked: std::sync::Arc::new(Mutex::new(std::collections::BTreeSet::new())),
            #[cfg(any(debug_assertions, test))]
            wave_in_flight: Mutex::new(std::collections::BTreeSet::new()),
            host_parked_slices: std::sync::atomic::AtomicUsize::new(0),
            word_parked_slices: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            parallel_slices: std::sync::atomic::AtomicUsize::new(0),
            thread_engines_minted: std::sync::atomic::AtomicUsize::new(0),
            stall_breaker_enabled: stall_breaker_enabled_from(
                std::env::var("XENORA_STALL_BREAKER").ok().as_deref(),
            ),
            latch_stall: Mutex::new(LatchStallState::default()),
            deadlock_cycle: Mutex::new(DeadlockCycleState::default()),
            transitive_edges_cache: Mutex::new(None),
            watchdog_feeding: std::env::var("XENORA_WATCHDOG_FEED").ok().as_deref() != Some("0"),
            watchdog_feed: Mutex::new(WatchdogFeedState::default()),
            pump_scratch: Mutex::new(PumpScratch::default()),
        }
    }

    /// Per-guest-thread DBT engines minted by this scheduler so far
    /// (`XENORA_THREADS=concurrent`; zero in every other mode). Diagnostic
    /// for tests and run reports: the main thread keeps the caller's engine,
    /// so a run with N peak guest threads mints at most N - 1.
    pub fn concurrent_engines_minted(&self) -> usize {
        self.thread_engines_minted
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Slices dispatched in parallel pairs (`XENORA_THREADS=concurrent`;
    /// zero in every other mode). Two slices in a pair run at once.
    pub fn parallel_slices(&self) -> usize {
        self.parallel_slices
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Host worker threads the parallel wave pool has spawned so far
    /// (diagnostic: never more than the wave width, and unchanged across
    /// turns once the pool has reached its working size).
    pub fn parallel_workers(&self) -> usize {
        self.wave_pool.lock().expect("wave pool").worker_count()
    }

    /// Waves dispatched through the worker pool (diagnostic: one per
    /// scheduler turn that overlapped at least two slices).
    pub fn parallel_waves(&self) -> usize {
        self.wave_pool.lock().expect("wave pool").waves()
    }

    /// Guest slices whose host worker parked on a wait instead of returning
    /// to the scheduler (diagnostic; zero when no slice blocked).
    pub fn host_parked_slices(&self) -> usize {
        self.host_parked_slices
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Address-wait slices that parked on their own guest word (diagnostic;
    /// a subset of [`Self::host_parked_slices`], zero unless the word could
    /// be resolved).
    pub fn word_parked_slices(&self) -> usize {
        self.word_parked_slices
            .load(std::sync::atomic::Ordering::Relaxed)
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

    /// Run the guest in 1:1 direct thread mode (`XENORA_THREADS=direct`):
    /// every created guest thread owns its own host OS thread, `DbtEngine`
    /// sibling and `CpuState`, running continuously without wave-boundary
    /// joins or the cooperative ready queue. Blocked slices park directly on
    /// [`park_blocked_slice`], and all direct threads are joined at shutdown.
    fn run_direct_with_engine(
        &self,
        main_engine: &mut DbtEngine,
        memory: &mut GuestMemory,
        main_id: u32,
        main: &CpuState,
        budget: usize,
    ) -> Result<ScheduleReport, ExitReason> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct DirectBodiesGuard<'a>(&'a ServicesState);
        impl Drop for DirectBodiesGuard<'_> {
            fn drop(&mut self) {
                self.0.set_direct_bodies(false);
            }
        }
        self.state.set_direct_bodies(true);
        let _direct_guard = DirectBodiesGuard(&self.state);
        let windows = crate::dbt::windows::Report::from_env();
        let _main_windows = windows.as_ref().map(|report| report.attach());

        let shutdown = Arc::new(AtomicBool::new(false));
        let total_instructions = Arc::new(AtomicUsize::new(0));
        let peak_threads = Arc::new(AtomicUsize::new(1));
        // Only the main loop admits workers and reads the heartbeat count.
        // Scan on every turn, insert only once per worker. Keep the sorted
        // IDs contiguous so admission only traverses the guest table's tree.
        let mut spawned_count = 0usize;
        let spawned_handles: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let exited: Arc<Mutex<Vec<(u32, u32, CpuState)>>> = Arc::new(Mutex::new(Vec::new()));
        let direct_rips: Arc<Mutex<std::collections::BTreeMap<u32, std::sync::Arc<AtomicUsize>>>> =
            Arc::new(Mutex::new(std::collections::BTreeMap::new()));
        let mem_addr = memory as *const GuestMemory as usize;
        let quantum = self.quantum.max(65_536);

        let mut main_cpu = main.clone();
        let mut outcome = Outcome::BudgetExhausted;
        let mut turns = 0usize;
        let mut first_error: Option<ExitReason> = None;
        let worker_stop = Arc::new(Mutex::new(None));

        // Shared spawner closure invoked whenever a new direct guest thread is
        // observed in `pending_direct` with a ready `CpuState`.
        let spawn_pending = |engine_src: &mut DbtEngine,
                             state: &Arc<ServicesState>,
                             shutdown: &Arc<AtomicBool>,
                             total_instructions: &Arc<AtomicUsize>,
                             peak_threads: &Arc<AtomicUsize>,
                             spawned: &mut usize,
                             spawned_handles: &Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
                             exited: &Arc<Mutex<Vec<(u32, u32, CpuState)>>>| {
            let candidates: Vec<(u32, CpuState, Option<u64>)> = {
                let mut table = state.threads.lock().expect("guest thread table");
                // Started workers remain in direct_ids for wake bookkeeping.
                // Only a successful CPU handoff removes a pending candidate.
                if table.pending_direct.is_empty() {
                    return;
                }
                let ready = take_direct_workers(&mut table, main_id);
                *spawned += ready.len();
                if !ready.is_empty() {
                    let active = table.threads.len();
                    peak_threads.fetch_max(active, Ordering::Relaxed);
                }
                ready
            };
            for (id, mut cpu, mut cutoff) in candidates {
                let rip_slot = std::sync::Arc::new(AtomicUsize::new(cpu.rip as usize));
                direct_rips
                    .lock()
                    .expect("direct rip samples")
                    .insert(id, std::sync::Arc::clone(&rip_slot));
                let child_engine = engine_src.sibling();
                let worker_windows = windows.clone();
                let state = Arc::clone(state);
                let shutdown = Arc::clone(shutdown);
                let total_instructions = Arc::clone(total_instructions);
                let exited = Arc::clone(exited);
                let worker_stop = Arc::clone(&worker_stop);
                let builder = std::thread::Builder::new()
                    .name(format!("xenora-direct-{id}"))
                    .stack_size(2 * 1024 * 1024);
                let handle = builder
                    .spawn(move || {
                        let _windows = worker_windows.as_ref().map(|report| report.attach());
                        let mut engine = child_engine;
                        let catalog = engine.import_registry.as_ref().map(|r| r.module_catalog.clone());
                        let modules = catalog.as_ref().and_then(|c| c.get());
                        let mut notification: Option<ThreadNotification> = None;
                        let mut detaching = false;
                        let mut exit_code = 0u32;
                        loop {
                            if shutdown.load(Ordering::Acquire) {
                                break;
                            }
                            let done = total_instructions.load(Ordering::Relaxed);
                            if done >= budget {
                                shutdown.store(true, Ordering::Release);
                                crate::host_threads::notify_wait_park();
                                break;
                            }
                            rip_slot.store(cpu.rip as usize, Ordering::Relaxed);
                            let (terminated, suspended) = {
                                let table = state.threads.lock().expect("guest thread table");
                                match table.threads.get(&id) {
                                    Some(t) => (t.exit, t.suspend != 0),
                                    None => (Some(0), false),
                                }
                            };
                            if let Some(code) = terminated {
                                exit_code = code;
                                break;
                            }
                            if suspended {
                                let generation = crate::host_threads::wait_park_generation();
                                crate::host_threads::park_wait(
                                    generation,
                                    Some(std::time::Duration::from_millis(5)),
                                );
                                continue;
                            }
                            let slice_limit = quantum.min(budget.saturating_sub(done).max(1));
                            let mem_ref = unsafe { &*(mem_addr as *const GuestMemory) };
                            // Thread notices run on the worker's own stack. Only
                            // callback frame setup needs exclusive memory access.
                            if detaching && modules.is_none() {
                                break;
                            }
                            if let Some(modules) = modules
                                && (cutoff.is_some()
                                    || (detaching && notification.is_none())
                                    || (notification.is_some() && cpu.rip == crate::tls::TLS_CALLBACK_RETURN))
                            {
                                let Ok(mut access) = crate::dbt::GuestAccess::shared(mem_ref) else {
                                    std::thread::yield_now();
                                    continue;
                                };
                                let step = access.measured_exclusive(crate::dbt::windows::Source::ThreadNotification, |memory| {
                                    if notification.is_none() {
                                        let calls = modules.begin_thread_notification_overlapping(cutoff.take())?;
                                        if !calls.is_empty() {
                                            match notification_from_calls(calls, &mut cpu, memory, None) {
                                                Ok(sequence) => notification = sequence,
                                                Err(reason) => {
                                                    modules.end_thread_notification();
                                                    return Err(reason);
                                                }
                                            }
                                        }
                                    } else if let Some(sequence) = notification.as_mut() {
                                        if !sequence.valid_return(&cpu) {
                                            return Err(ExitReason::ServiceAbiViolation);
                                        }
                                        if !sequence.next(&mut cpu, memory)? {
                                            modules.end_thread_notification();
                                            notification = None;
                                        }
                                    }
                                    Ok(())
                                });
                                if detaching && notification.is_none() && matches!(step, Some(Ok(()))) {
                                    break;
                                }
                                if let Some(Err(reason)) = step {
                                    worker_stop.lock().expect("direct worker stop").get_or_insert(
                                        Outcome::Fault { thread: id, reason, rip: cpu.rip },
                                    );
                                    shutdown.store(true, Ordering::Release);
                                    crate::host_threads::notify_wait_park();
                                    break;
                                }
                                continue;
                            }
                            let result = crate::dbt::GuestAccess::shared(mem_ref)
                                .ok()
                                .map(|access| engine.run_slice(&mut cpu, access, slice_limit));
                            let (executed, reason) = finish_direct_slice(&mut cpu, result);
                            rip_slot.store(cpu.rip as usize, Ordering::Relaxed);
                            if executed != 0 {
                                total_instructions.fetch_add(executed, Ordering::Relaxed);
                            }
                            if notification.is_some() && cpu.rip == crate::tls::TLS_CALLBACK_RETURN {
                                continue;
                            }
                            if cpu.rip == THREAD_RETURN && notification.is_none() {
                                let code = cpu.get(Register::Rax) as u32;
                                if !state.has_thread_fls_callbacks(cpu.gs_base) {
                                    exit_code = code;
                                    detaching = true;
                                    continue;
                                }
                                let Ok(mut access) = crate::dbt::GuestAccess::shared(mem_ref) else {
                                    continue;
                                };
                                if let Some(Err(reason)) = access.measured_exclusive(crate::dbt::windows::Source::WorkerExit, |memory| {
                                    prepare_worker_exit(engine.import_registry.as_deref(), &mut cpu, memory, code)
                                }) {
                                    worker_stop.lock().expect("direct worker stop").get_or_insert(
                                        Outcome::Fault { thread: id, reason, rip: cpu.rip },
                                    );
                                    shutdown.store(true, Ordering::Release);
                                    crate::host_threads::notify_wait_park();
                                    break;
                                }
                                continue;
                            }
                            match reason {
                                ExitReason::GuestYield | ExitReason::StepLimitExceeded => {
                                    if executed == 0 {
                                        std::thread::yield_now();
                                    }
                                }
                                ExitReason::GuestBlocked => {
                                    if park_lock_trace_enabled() {
                                        let locks = park_held_locks(mem_ref, &cpu);
                                        log_park_held_locks(mem_ref, id, &cpu, &locks);
                                    }
                                    let word = {
                                        let mut table =
                                            state.threads.lock().expect("guest thread table");
                                        set_direct_blocked(&mut table, id, true);
                                        address_park_word(mem_ref, &table, id)
                                    };
                                    park_blocked_slice_with_backstop(
                                        &state, id, &shutdown, None, word,
                                        std::time::Duration::from_millis(8),
                                    );
                                    resume_direct_thread(&state, id);
                                }
                                ExitReason::GuestThreadExited if notification.is_none() => {
                                    let mut table = state.threads.lock().expect("guest thread table");
                                    let Some(thread) = table.threads.get_mut(&id) else { break };
                                    exit_code = thread.exit.take().unwrap_or(0);
                                    detaching = thread.clean_exit;
                                    if !detaching {
                                        break;
                                    }
                                }
                                ExitReason::Halt => break,
                                reason => {
                                    if let ExitReason::ProcessExit(code) = &reason {
                                        exit_code = *code;
                                    }
                                    worker_stop
                                        .lock()
                                        .expect("direct worker stop")
                                        .get_or_insert(Outcome::Fault {
                                            thread: id,
                                            reason,
                                            rip: cpu.rip,
                                        });
                                    shutdown.store(true, Ordering::Release);
                                    crate::host_threads::notify_wait_park();
                                    break;
                                }
                            }
                        }
                        if notification.is_some() && let Some(modules) = modules {
                            modules.end_thread_notification();
                        }
                        exited.lock().expect("direct exited").push((id, exit_code, cpu));
                    })
                    .expect("spawn direct guest thread");
                spawned_handles.lock().expect("direct handles").push(handle);
            }
        };

        let watchdog_va = self
            .watchdog_feeding
            .then(|| watchdog_heartbeat_va(memory))
            .flatten();
        if self.cix_trace {
            eprintln!(
                "[phoenix-direct] watchdog_feeding={} watchdog_va={watchdog_va:x?} step_limit={}",
                self.watchdog_feeding,
                if budget == usize::MAX {
                    "none".to_owned()
                } else {
                    budget.to_string()
                }
            );
        }
        let mut last_direct_hb = std::time::Instant::now();
        let mut last_direct_stack_dump = std::time::Instant::now();
        const PUMP_INTERVAL: std::time::Duration = std::time::Duration::from_millis(8);
        let last_direct_pump = std::cell::Cell::new(std::time::Instant::now());
        let completed = std::cell::Cell::new(0usize);
        let build_hash = engagement_build_hash(&self.state, std::env::var("XENORA_BUILD_HASH").ok());
        self.state.set_engagement(false);
        let mut watch = memory
            .main_image
            .zip(build_hash.as_deref())
            .and_then(|(image, hash)| crate::engagement::RegistrationWatch::new(image.base, hash));
        let mut pending = watch.is_some();
        let started_watch = std::time::Instant::now();
        let mut last_probe = started_watch;
        let mut observe = |memory: &GuestMemory, source: &str| {
            let Some(watch) = &mut watch else {
                return false;
            };
            let (registered, first) = watch.sample(memory);
            if first {
                let elapsed_ms = started_watch.elapsed().as_millis();
                let steps = total_instructions.load(Ordering::Relaxed);
                eprintln!(
                    "[phoenix-direct] engagement=true first_callback_registered=true visible_frame=unknown source={source} elapsed_ms={elapsed_ms} steps={steps}"
                );
            }
            if source != "shutdown" && registered != self.state.engagement() {
                self.state.set_engagement(registered);
                if self.cix_trace && !first {
                    eprintln!("[phoenix-direct] engagement={registered}");
                }
            }
            first
        };
        let mut pump = |memory: &mut GuestMemory, engine: &DbtEngine, teb: u64| {
            if last_direct_pump.get().elapsed() < PUMP_INTERVAL {
                return Ok(());
            }
            // Charge the interval even when the optimistic window is skipped:
            // otherwise the main loop retries immediately on every iteration
            // while a shared service dispatch holds a permit.
            last_direct_pump.set(std::time::Instant::now());
            let Some(_window) = crate::dbt::ExclusiveWindow::enter_pump() else {
                // Busy shared dispatches can starve the optimistic pump. Retry
                // only the listener read, at most four times per second.
                if pending && last_probe.elapsed() >= std::time::Duration::from_millis(250) {
                    last_probe = std::time::Instant::now();
                    if let Some(_guard) = crate::dbt::ExclusiveWindow::enter_diagnostic() {
                        pending = !observe(memory, "retry");
                    }
                }
                return Ok(());
            };
            last_probe = std::time::Instant::now();
            pending &= !observe(memory, "pump");
            // Publish completed thread handles while their joiners can still run.
            let finished = std::mem::take(&mut *exited.lock().expect("direct exited"));
            completed.set(completed.get() + finished.len());
            for (id, code, _) in finished {
                self.state.end_direct_thread(id, code, memory);
            }
            crate::cpu::drain_bink_writeback_spans(&self.state.graphics, memory);
            if watchdog_va.is_some() {
                self.feed_watchdog(memory, watchdog_va, std::time::Duration::from_secs(1));
            }
            // Defer callback thread creation during DLL notifications, as in turn().
            if !engine
                .import_registry
                .as_deref()
                .and_then(|registry| registry.module_catalog.get())
                .is_some_and(|modules| modules.notifying())
            {
                let now = self.state.clock.performance_count();
                crate::services::gdk_queue::pump_serialized_callback_at(
                    &self.state, teb, memory, now,
                )?;
                crate::services::threadpool::pump_legacy_at(&self.state, teb, memory, now)?;
                self.state.schedule_audio_pump(memory, now)?;
            }
            self.pump_graphics(memory)?;
            Ok(())
        };
        loop {
            spawn_pending(
                main_engine,
                &self.state,
                &shutdown,
                &total_instructions,
                &peak_threads,
                &mut spawned_count,
                &spawned_handles,
                &exited,
            );
            if let Err(reason) = pump(memory, main_engine, main_cpu.gs_base) {
                eprintln!("[direct-fault] source=service-pump reason={reason:?}");
                first_error = Some(reason);
                break;
            }
            if self.cix_trace && last_direct_hb.elapsed().as_secs() >= 1 {
                let done = total_instructions.load(Ordering::Relaxed);
                let spawned = spawned_count;
                let fin = completed.get();
                let (live, main_state) = {
                    let table = self.state.threads.lock().expect("guest thread table");
                    let st = table
                        .threads
                        .get(&main_id)
                        .map(|t| format!("{:?}", t.run))
                        .unwrap_or_else(|| "gone".to_owned());
                    (table.threads.len(), st)
                };
                let main_import = main_engine
                    .import_registry
                    .as_deref()
                    .and_then(|registry| registry.trampoline_label(main_cpu.rip))
                    .unwrap_or_default();
                eprintln!(
                    "[phoenix-direct] steps={done} turns={turns} live={live} spawned={spawned} exited={fin} main_rip={:#x} main_teb={:#x} main_import={main_import} main_state={main_state}",
                    main_cpu.rip, main_cpu.gs_base
                );
                if park_lock_trace_enabled()
                    && let Some(image) = memory.main_image
                {
                    let addr = image.base.wrapping_add(0x78f5e00);
                    if let Ok(word) = memory.read_u64(addr) {
                        let owner = (word >> 32) as u32;
                        let depth = memory.read_u32(addr.wrapping_add(0x10)).unwrap_or(0);
                        let futex = memory.read_u64(addr.wrapping_add(8)).unwrap_or(0);
                        let owner_rip = direct_rips
                            .lock()
                            .expect("direct rip samples")
                            .get(&owner)
                            .map(|slot| slot.load(Ordering::Relaxed))
                            .unwrap_or(0);
                        let (owner_teb, owner_state) = {
                            let table = self.state.threads.lock().expect("guest thread table");
                            table
                                .threads
                                .get(&owner)
                                .map(|t| (t.teb, format!("{:?}", t.run)))
                                .unwrap_or((0, "none".to_owned()))
                        };
                        eprintln!(
                            "[phoenix-direct-lock] addr={addr:#x} word={word:#x} owner={owner:#x} depth={depth} futex={futex:#x} owner_teb={owner_teb:#x} owner_state={owner_state} owner_rip={owner_rip:#x}"
                        );
                    }
                }
                if std::env::var_os("XENORA_DIRECT_THREAD_DUMP").is_some() {
                    let samples = direct_rips.lock().expect("direct rip samples").clone();
                    let registry = main_engine.import_registry.as_deref();
                    let lines: Vec<String> = {
                        let table = self.state.threads.lock().expect("guest thread table");
                        table
                            .threads
                            .iter()
                            .map(|(&id, thread)| {
                                let rip = if id == main_id {
                                    main_cpu.rip
                                } else {
                                    samples
                                        .get(&id)
                                        .map(|slot| slot.load(Ordering::Relaxed) as u64)
                                        .unwrap_or(0)
                                };
                                let import = registry
                                    .and_then(|r| r.trampoline_label(rip))
                                    .unwrap_or_default();
                                format!(
                                    "{id}:{rip:#x}:{import}:{:?}:suspend={}",
                                    thread.run, thread.suspend
                                )
                            })
                            .collect()
                    };
                    eprintln!("[phoenix-direct-threads] {}", lines.join(" | "));
                }
                if std::env::var_os("XENORA_DIRECT_STACK_DUMP").is_some()
                    && last_direct_stack_dump.elapsed().as_secs() >= 4
                {
                    crate::stack_walk::dump_context(&*memory, &main_cpu, "main");
                    last_direct_stack_dump = std::time::Instant::now();
                }
                last_direct_hb = std::time::Instant::now();
            }
            let done = total_instructions.load(Ordering::Relaxed);
            if done >= budget || shutdown.load(Ordering::Acquire) {
                break;
            }
            let main_suspended = {
                let table = self.state.threads.lock().expect("guest thread table");
                table
                    .threads
                    .get(&main_id)
                    .is_some_and(|thread| thread.suspend != 0)
            };
            if main_suspended {
                let generation = crate::host_threads::wait_park_generation();
                crate::host_threads::park_wait(
                    generation,
                    Some(std::time::Duration::from_millis(5)),
                );
                continue;
            }
            let slice_limit = quantum.min(budget.saturating_sub(done).max(1));
            let result = crate::dbt::GuestAccess::shared(memory)
                .ok()
                .map(|access| main_engine.run_slice(&mut main_cpu, access, slice_limit));
            let (executed, reason) = finish_direct_slice(&mut main_cpu, result);
            if executed != 0 {
                total_instructions.fetch_add(executed, Ordering::Relaxed);
            }
            turns = turns.saturating_add(1);
            match reason {
                ExitReason::GuestYield | ExitReason::StepLimitExceeded => {
                    if executed == 0 {
                        std::thread::yield_now();
                    }
                }
                ExitReason::GuestBlocked => {
                    // Keep servicing callbacks while waiting. The guest import
                    // rechecks the pending wait against its original deadline.
                    let now = self.state.clock.performance_count();
                    let (word, waiting_on_object) = {
                        let mut table = self.state.threads.lock().expect("guest thread table");
                        set_direct_blocked(&mut table, main_id, true);
                        let waiting = matches!(
                            table.infinite_object_wait_probe_snapshot(main_id, now),
                            crate::services::threads::InfiniteObjectWaitProbe::NotReady
                        );
                        (address_park_word(memory, &table, main_id), waiting)
                    };
                    // Object signals wake the park directly. Avoid replaying the
                    // same infinite wait between callback pumps. Keep the short
                    // retry if the last pump could not acquire its window.
                    let retry = std::time::Duration::from_millis(2);
                    let backstop = if waiting_on_object {
                        PUMP_INTERVAL
                            .checked_sub(last_direct_pump.get().elapsed())
                            .unwrap_or(retry)
                    } else {
                        retry
                    };
                    park_blocked_slice_with_backstop(
                        &self.state,
                        main_id,
                        &shutdown,
                        None,
                        word,
                        backstop,
                    );
                    resume_direct_thread(&self.state, main_id);
                }
                ExitReason::Halt => {
                    outcome = Outcome::Halted;
                    break;
                }
                ExitReason::GuestThreadExited => {
                    outcome = Outcome::AllThreadsExited;
                    break;
                }
                other => {
                    first_error = Some(other);
                    break;
                }
            }
        }

        shutdown.store(true, Ordering::Release);
        crate::host_threads::notify_wait_park();
        let handles = std::mem::take(&mut *spawned_handles.lock().expect("direct handles"));
        for handle in handles {
            let _ = handle.join();
        }
        drop(_main_windows);
        // Catch short runs and registrations after the last successful pump.
        if pending {
            observe(memory, "shutdown");
        }
        if let Some(report) = windows {
            report.print(main_engine.import_registry.as_deref());
        }
        let finished = std::mem::take(&mut *exited.lock().expect("direct exited"));
        // Workers have stopped, but their stacks still exist until end_direct_thread.
        if let Some(reason) = &first_error {
            eprintln!("[direct-fault] main={main_id} reason={reason:?}");
            crate::stack_walk::dump_context(memory, &main_cpu, "direct-main");
        }
        if let Some(Outcome::Fault { thread, reason, rip }) =
            worker_stop.lock().expect("direct worker stop").as_ref()
        {
            eprintln!("[direct-fault] worker={thread} rip={rip:#x} reason={reason:?}");
            if let Some(label) = main_engine.import_registry.as_deref()
                .and_then(|registry| registry.trampoline_label(*rip))
            {
                eprintln!("[direct-fault-import] worker={thread} service={label}");
            }
            if let Some((_, _, cpu)) = finished.iter().find(|(id, _, _)| id == thread) {
                crate::stack_walk::dump_context(memory, cpu, "direct-worker");
            }
        }
        for (id, code, _cpu) in finished {
            let _ = self.state.end_direct_thread(id, code, memory);
        }

        if let Some(err) = first_error {
            return Err(err);
        }
        if let Some(stop) = worker_stop.lock().expect("direct worker stop").take() {
            outcome = stop;
        }
        Ok(ScheduleReport {
            outcome,
            instructions: total_instructions.load(Ordering::Relaxed),
            turns,
            peak_threads: peak_threads.load(Ordering::Relaxed),
            main: main_cpu,
        })
    }

    fn run_with_engine(
        &self,
        engine: &mut SliceEngine<'_>,
        memory: &mut GuestMemory,
        main: &CpuState,
        budget: usize,
    ) -> Result<ScheduleReport, ExitReason> {
        print_build_provenance();
        let main_id = self.state.attach_scheduler(main, memory)?;
        // Per-thread engines share one code arena: the two reclaiming paths
        // (cache-exhaustion recycling, host-pressure retirement) discard it,
        // and a sibling may hold cached blocks and link targets into it. The
        // family therefore never reclaims; exhaustion is reported instead.
        if self.concurrent
            && let SliceEngine::Dbt(engine) = engine
        {
            engine.disable_shared_jit_reclamation();
        }
        if self.direct
            && let SliceEngine::Dbt(dbt) = engine
        {
            let result = self.run_direct_with_engine(dbt, memory, main_id, main, budget);
            let continued = result.as_ref().ok()
                .filter(|report| report.outcome == Outcome::BudgetExhausted)
                .map(|report| &report.main);
            self.state.detach_scheduler(memory, continued);
            self.state.detach_audio_pump(continued.is_some());
            return result;
        }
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
        self.sleep_coalesce_park
            .lock()
            .expect("sleep coalesce parks")
            .clear();
        *self.wake_gate_cache.lock().expect("wake gate cache") = WakeGateCache::default();
        *self
            .transitive_edges_cache
            .lock()
            .expect("transitive edges cache") = None;
        self.front_yield_streak
            .lock()
            .expect("front yield streaks")
            .clear();
        self.spin_tracks.lock().expect("spin sampler").clear();
        self.last_releaser_pick
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.transitive_streak
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.tier_pick_counters.reset();
        self.blocked_since_turn
            .lock()
            .expect("blocked-since turns")
            .clear();
        self.releaser_boost
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.latch_stall.lock().expect("latch stall").reset();
        self.deadlock_cycle.lock().expect("deadlock cycle").reset();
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
        // Trace-only bookkeeping sampler independent of the turn loop (see
        // `BookkeepingWatchdog`): a wedge inside a dispatched wave never
        // returns a turn, so the between-turns snapshot cannot report the
        // invariant that explains the freeze.
        let _bookkeeping_watchdog = self.cix_trace.then(|| {
            BookkeepingWatchdog::start(Arc::clone(&self.state), Arc::clone(&self.host_parked))
        });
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
            // Only the turn a feed can consume is timed: the feed above runs
            // when `report.turns & 63 == 0`, and the turn before it started
            // with `turns & 63` equal to 0 (no pick: same count) or 63 (one
            // pick: count incremented). Every other turn skips both clock
            // reads; the duration handed to `feed_watchdog` is unchanged.
            let turn_feeds_next = matches!(report.turns & 63, 0 | 63);
            let turn_started =
                (watchdog_va.is_some() && turn_feeds_next).then(std::time::Instant::now);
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
        // Thread engines live only for this run: clearing drops their shared
        // handles (the import registry included) before the caller's engine
        // hands its own on to cleanup.
        self.thread_engines.lock().expect("thread engines").clear();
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
        // Slices whose parked host worker woke since the last turn: their
        // guest threads go back to the front of the ready queue before any
        // pump or wake pass looks at the blocked set.
        self.drain_host_parked_ready();
        self.assert_thread_bookkeeping();
        // Thread notifications run on their own thread, but retain exclusive
        // scheduler turns until the module catalog can accept transitions.
        let notifying = engine
            .imports()
            .and_then(|registry| registry.module_catalog.get())
            .is_some_and(|modules| modules.notifying());
        // Wake generation before this turn's pumps: a move across the
        // pumps below (serialized/legacy callback pumps, graphics pump
        // fence poll/address wakes) means a pump signal may have
        // completed a parked wait — the gate for the
        // signal-completed scan before `wake` (see
        // `note_signal_completed_waiters`).
        let generation_before_pumps = self.state.hooks.wake_generation();
        // Callback/threadpool-pump cadence (see `turn_pump_due`): both
        // pumps are maximal host-side passes (worker refresh, waiter
        // polling, completed-run delivery, worker spawns), so paying
        // them on every turn makes their cost per guest instruction
        // unbounded for poll slices that stop after a handful of
        // instructions — the shape the graphics-pump gate below already
        // amortizes. The readiness and deadline probes are lazy, like
        // the graphics gate's: the interval leg short-circuits both,
        // `nothing_ready` short-circuits each deadline helper, and each
        // deadline helper runs only when its pump is otherwise denied.
        // `nothing_ready` here is the pre-pump snapshot the pump gate
        // needs; the graphics gate and `wake`'s forced flag below keep
        // their own fresh post-pump probes, unchanged.
        let pump_interval_due = report.turns % GRAPHICS_PUMP_TURN_INTERVAL == 0;
        let pumps_nothing_ready = !notifying && !pump_interval_due && !self.has_ready();
        // One clock read for this turn: the two deadline probes below and
        // the wake-gate deadline all compare against the same instant.
        let now = self.state.clock.performance_count();
        let serialized_pump_due = !notifying
            && turn_pump_due(
                report.turns,
                pumps_nothing_ready,
                !pump_interval_due
                    && !pumps_nothing_ready
                    && crate::services::gdk_queue::serialized_deadline(&self.state, now)
                        .is_some_and(|deadline| deadline <= now),
            );
        let legacy_pump_due = !notifying
            && turn_pump_due(
                report.turns,
                pumps_nothing_ready,
                !pump_interval_due
                    && !pumps_nothing_ready
                    && crate::services::threadpool::legacy_deadline(&self.state, now)
                        .is_some_and(|deadline| deadline <= now),
            );
        if serialized_pump_due
            && let Err(reason) = crate::services::gdk_queue::pump_serialized_callback_at(
                &self.state,
                report.main.gs_base,
                memory,
                now,
            )
        {
            return Turn::Stop(Outcome::Fault {
                thread: main_id,
                reason,
                rip: report.main.rip,
            });
        }
        if legacy_pump_due
            && let Err(reason) = crate::services::threadpool::pump_legacy_at(
                &self.state,
                report.main.gs_base,
                memory,
                now,
            )
        {
            return Turn::Stop(Outcome::Fault {
                thread: main_id,
                reason,
                rip: report.main.rip,
            });
        }
        if !notifying
            && !self.all_ended()
            && let Err(reason) = self.state.schedule_audio_pump(memory, now)
        {
            return Turn::Stop(Outcome::Fault {
                thread: main_id,
                reason,
                rip: report.main.rip,
            });
        }
        // Graphics-pump cadence (see `graphics_pump_due`): a maximal pump
        // (every snapshotted fence cell revalidated, both V33/V36 pumps
        // run to quiescence under the graphics lock) is not paid on every
        // turn while guest threads can run — a front-turning poll loop
        // would otherwise pay it per 1-instruction slice, starving the
        // very post-latch turns that retire the fence it waits on. The
        // readiness probe is lazy: only on turns the turn-count leg
        // already denies, so pump turns add no thread-table lock beyond
        // the one `wake` takes below for its forced flag.
        let nothing_ready =
            !notifying && report.turns % GRAPHICS_PUMP_TURN_INTERVAL != 0 && !self.has_ready();
        if !notifying
            && graphics_pump_due(report.turns, nothing_ready)
            && let Err(reason) = self.pump_graphics(memory)
        {
            return Turn::Stop(Outcome::Fault {
                thread: main_id,
                reason,
                rip: report.main.rip,
            });
        }
        // Signal-completed waiters from the pumps above (fence-event
        // polls, fence-cell address wakes, XTaskQueue/legacy
        // completions): record probe-ready blocked threads for front
        // priority this turn. Gated on the generation move those pumps
        // make when they signal anything, so non-signaling turns pay
        // no scan (see `note_signal_completed_waiters`).
        if !notifying && self.state.hooks.wake_generation() != generation_before_pumps {
            self.note_signal_completed_waiters(memory, now);
        }
        // With nothing ready, `wake` must probe every waiter now: it is the
        // last chance before `idle` may sleep or declare deadlock. With a
        // ready thread available, unchanged waiters keep their retry credit.
        // The full pass is additionally gated (`wake_pass_due`): on a turn
        // where the wake generation has not moved since the last full
        // pass, no cached deadline is due, and no cached waiter's
        // staggered probe is due, every candidate would be skipped by
        // the eligibility checks inside `wake` anyway — so the pass (its
        // blocked-list build/sort, retain maps and probes) is skipped
        // outright and the ready thread picked below runs now. Forced
        // passes (nothing ready) always run the full pass unchanged.
        //
        // A thread notification keeps the pumps out of this turn, but it
        // must not switch the retry pass off when nothing is ready: the
        // notifying thread itself may be parked on a wait that only another
        // retry can satisfy, and while it stays parked `notifying` stays
        // set, so skipping the pass would be permanent. `wake` therefore
        // still runs on that turn and refuses to start a second notification
        // (the attach-cutoff filter there).
        let forced = !self.has_ready();
        if !notifying || forced {
            if self.wake_pass_due(report.turns, forced, now) {
                self.wake_pass_runs
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if let Some(outcome) = self.wake(
                    engine, memory, main_id, budget, report, forced, now, notifying,
                ) {
                    return Turn::Stop(outcome);
                }
            } else {
                self.wake_gate_skips
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let Some(pick) = self.next_ready(report.turns, memory, report, now) else {
            // When not notifying, the graphics pump above and the wake
            // retries have already run this turn without freeing a waiter.
            // A spent budget may have left waiters untried, and must not sleep.
            if report.instructions >= budget {
                return Turn::Continue;
            }
            // Settle-before-idle: before the host sleeps with every guest
            // thread parked, run one forced pump round (serialized +
            // legacy callbacks, bypassing the interval leg but still
            // respecting `notifying`). Host-queued completions must be
            // delivered while their waiters are parked — publication
            // must never depend on the waiting thread calling again
            // (the settle-before-block shape). If the round moved the
            // wake generation or readied a thread, loop instead of
            // sleeping; the step budget bounds retries above.
            if !notifying && !self.all_ended() && self.settle_park_enabled {
                let generation_before = self.state.hooks.wake_generation();
                if let Err(reason) = crate::services::gdk_queue::pump_serialized_callback_at(
                    &self.state,
                    report.main.gs_base,
                    memory,
                    now,
                ) {
                    return Turn::Stop(Outcome::Fault {
                        thread: main_id,
                        reason,
                        rip: report.main.rip,
                    });
                }
                if let Err(reason) = crate::services::threadpool::pump_legacy_at(
                    &self.state,
                    report.main.gs_base,
                    memory,
                    now,
                ) {
                    return Turn::Stop(Outcome::Fault {
                        thread: main_id,
                        reason,
                        rip: report.main.rip,
                    });
                }
                if self.state.hooks.wake_generation() != generation_before {
                    // Settle-pump completions get the same
                    // signal-completed recording as the turn pumps:
                    // the record survives into the next turn's `wake`
                    // (nothing picks before it), so the completed
                    // waiter is dispatched and front-picked there.
                    self.note_signal_completed_waiters(memory, now);
                }
                // Re-probe parked INFINITE object waits after the settle
                // pumps, before the host sleeps (`idle` below): a pump
                // completion can signal an auto-reset event/semaphore
                // without moving the wake generation (or the signal can
                // land after this turn's forced `wake` pass already
                // refused the waiter), and neither the generation leg
                // nor `has_ready` would then keep the host awake — the
                // waiter would sleep through its own signal until some
                // unrelated deadline, or be declared deadlocked. The
                // probe is non-consuming (readiness is read, never
                // taken); a newly recorded ready waiter loops instead
                // of sleeping, and the next turn's forced pass
                // dispatches it authoritatively (a false-positive probe
                // re-parks there and is not newly recorded again, so
                // the loop cannot spin on it). Finite waits are out of
                // scope here and keep their deadline path untouched.
                let infinite_object_ready = self.note_infinite_object_waiters(now);
                if self.state.hooks.wake_generation() != generation_before
                    || self.has_ready()
                    || infinite_object_ready
                {
                    return Turn::Continue;
                }
            }
            return self.idle(now);
        };
        report.turns += 1;
        let id = pick.id;
        // Guest thread priorities are deliberately not mapped to quantum
        // here: `GuestThread` carries no priority and the services layer
        // keeps only the main thread's `SetThreadPriority` value, which
        // this scheduler never reads. Every ready thread therefore gets
        // the full FIFO quantum below, so `THREAD_PRIORITY_IDLE` receives
        // the same weight as any other ready thread — the minimum weight
        // is the whole quantum, never a starved share.
        // Leftover credit from a signaling slice, taken by `next_ready`
        // under its table lock; no credit means a fresh quantum. When the
        // pick was uncontended (no other ready thread, per
        // `next_ready`'s contention snapshot) the slice is
        // enlarged instead — see `adaptive_quantum`, which preserves the
        // leftover credit as a floor and leaves contended slices, and
        // with them the front-streak rotation below, exactly as they were.
        let turn = adaptive_quantum(self.quantum, pick.credit, pick.uncontended);
        let limit = turn.min(budget.saturating_sub(report.instructions));
        if limit == 0 {
            self.requeue(id);
            return Turn::Continue;
        }
        let before = report.instructions;
        // Slice-entry RIP for the spin sampler's backedge check; read
        // once here (the sampler itself updates only at turn end).
        let start_rip = if self.cix_trace {
            self.thread_rip(id, main_id, report)
        } else {
            None
        };
        // Wake generation before the slice: a move during the slice
        // means this thread signaled/released something (see the
        // Preempted arm's releaser boost).
        let generation_before = self.state.hooks.wake_generation();
        if self.concurrent
            && let Some(stopped) = self.run_parallel_wave(
                engine,
                memory,
                id,
                main_id,
                turn,
                limit,
                budget,
                before,
                start_rip,
                generation_before,
                report,
                now,
            )
        {
            return stopped;
        }
        let stop = self.run_thread(engine, memory, id, main_id, limit, report, false);
        self.apply_stop(
            id,
            main_id,
            stop,
            turn,
            before,
            start_rip,
            generation_before,
            report,
        )
    }

    /// Fold one finished slice back into scheduler state: clear its
    /// per-turn records, requeue or park it, and report a stopping outcome.
    #[allow(clippy::too_many_arguments)]
    fn apply_stop(
        &self,
        id: u32,
        main_id: u32,
        stop: Stop,
        turn: usize,
        before: usize,
        start_rip: Option<u64>,
        generation_before: u64,
        report: &mut ScheduleReport,
    ) -> Turn {
        let turn = match stop {
            Stop::Outcome(outcome) => {
                self.clear_spin(id);
                self.clear_blocked_since(id);
                self.requeue_if_unqueued(id);
                Turn::Stop(outcome)
            }
            Stop::Ended => {
                self.clear_attach_deferral(id);
                self.clear_front_yield_streak(id);
                self.clear_spin(id);
                self.clear_blocked_since(id);
                self.clear_cix_steps(id);
                // The thread is gone (ids are never reused), so its minted
                // engine has no owner left. A wave slice that ends here has
                // its engine in `engines_back`/the wave ticket rather than
                // this map; the hand-back gate discards it there.
                self.thread_engines
                    .lock()
                    .expect("thread engines")
                    .remove(&id);
                self.requeue_if_unqueued(id);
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
                park_blocked_bookkeeping(
                    &self.state,
                    &self.wake_gate_cache,
                    &self.wake_last_dispatch_turn,
                    &self.wake_last_tried,
                    &self.blocked_since_turn,
                    &self.futex_rechecks,
                    self.futex_recheck_enabled,
                    id,
                    report.turns,
                    generation_before,
                );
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
                if self.cix_trace {
                    match (start_rip, self.thread_rip(id, main_id, report)) {
                        (Some(start), Some(end)) => {
                            self.note_spin(id, start, end);
                        }
                        _ => self.clear_spin(id),
                    }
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
                let rotate = front && another_ready && streak >= self.front_streak_max;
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
        };
        self.assert_thread_bookkeeping();
        turn
    }

    /// Fold a slice whose host worker parked on its wait
    /// (`XENORA_PREEMPTIVE_WAITS=1`) into scheduler state: account the
    /// instructions, park the guest thread, and remember that its CPU and
    /// engine stay with the worker until [`Self::drain_host_parked_ready`].
    fn apply_host_parked(
        &self,
        id: u32,
        result: ExecutionResult,
        generation_before: u64,
        report: &mut ScheduleReport,
    ) {
        debug_assert_eq!(result.exit_reason, ExitReason::GuestBlocked);
        self.host_parked_slices
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.host_parked.lock().expect("host parked").insert(id);
        // Same charging as `finish_thread`: the stopping dispatch is not in
        // `instructions_executed`.
        let stopped = matches!(
            result.exit_reason,
            ExitReason::GuestYield
                | ExitReason::GuestBlocked
                | ExitReason::GuestThreadExited
                | ExitReason::CallbackReturned
                | ExitReason::PersistentCacheRejected
        );
        report.instructions += result.instructions_executed + usize::from(stopped);
        if self.cix_trace {
            let mut steps = self.cix_steps.lock().expect("CIX counters");
            let count = steps.entry(id).or_default();
            *count = count.saturating_add(result.instructions_executed + usize::from(stopped));
        }
        self.clear_front_yield_streak(id);
        self.clear_spin(id);
        self.note_blocked_since(id, report.turns);
        self.note_wake_dispatched(id, report.turns);
        let next_deadline = {
            let mut table = self.state.threads.lock().expect("guest thread table");
            let sequence = table.ticket();
            if let Some(thread) = table.threads.get_mut(&id) {
                thread.run = RunState::Blocked(sequence);
            }
            table.next_deadline()
        };
        {
            let mut cache = self.wake_gate_cache.lock().expect("wake gate cache");
            cache.probe_mask |= 1u32 << (id % WAKE_PROBE_STAGGER_TURNS as u32);
            cache.next_deadline = match (cache.next_deadline, next_deadline) {
                (Some(current), Some(new)) => Some(current.min(new)),
                (current, new) => current.or(new),
            };
        }
        self.note_wake_tried(id, generation_before);
        self.assert_thread_bookkeeping();
    }

    /// Put guest threads whose parked host worker woke back on the ready
    /// queue at the front, with their CPU and engine restored. A thread the
    /// scheduler ended while its worker was parked is left gone and its
    /// saved state dropped.
    fn drain_host_parked_ready(&self) {
        // The parked set, not the opt-in object-park switch, decides
        // whether anything can be waiting: addressable-word parks are
        // unconditional (see the wave worker's park decision).
        if self.host_parked.lock().expect("host parked").is_empty() {
            return;
        }
        let ready: Vec<ParkedReady> = {
            let mut pool = self.wave_pool.lock().expect("wave pool");
            pool.drain_ready()
        };
        if ready.is_empty() {
            return;
        }
        let mut front: Vec<u32> = Vec::new();
        {
            // Same lock order as the wave path: engines, then the thread
            // table. The parked set is a leaf taken inside both.
            let mut engines = self.thread_engines.lock().expect("thread engines");
            let mut table = self.state.threads.lock().expect("guest thread table");
            let mut parked = self.host_parked.lock().expect("host parked");
            for ParkedReady { id, cpu, engine } in ready {
                parked.remove(&id);
                let Some(thread) = table.threads.get_mut(&id) else {
                    continue;
                };
                engines.insert(id, engine);
                thread.cpu.get_or_insert(cpu);
                if matches!(thread.run, RunState::Blocked(_)) {
                    thread.run = RunState::Ready;
                }
                // Queue every restored runnable thread that is not already
                // queued. The old Blocked-only queue left a thread that was
                // already Ready when its worker returned out of the queue
                // forever (nothing else ever picks it).
                if thread.run == RunState::Ready && !table.queue.contains(&id) {
                    table.queue.push_front(id);
                    front.push(id);
                }
            }
        }
        if !front.is_empty() {
            let mut recorded = self
                .wake_front_inserted
                .lock()
                .expect("wake front-inserted");
            for id in front {
                front_inserted_push(&mut recorded, id);
            }
        }
    }

    /// Hand a wave slice's engine back to `engines`, but only while `id`'s
    /// guest thread still exists in the thread table. A slice that ended during
    /// the wave already had its engine dropped by [`Self::apply_stop`]'s
    /// `Ended` arm, and ids are never reused, so re-inserting would keep the
    /// dead thread's engine alive for the rest of the run.
    ///
    /// The caller holds the `thread_engines` lock; the thread table is taken
    /// inside it. That is the established engines -> table order (the same as
    /// [`Self::drain_host_parked_ready`] and the skipped-job hand-back), never
    /// the reverse.
    fn hand_back_engine(
        &self,
        engines: &mut std::collections::BTreeMap<u32, DbtEngine>,
        id: u32,
        engine: DbtEngine,
    ) {
        let table = self.state.threads.lock().expect("guest thread table");
        if table.threads.contains_key(&id) {
            engines.insert(id, engine);
        }
    }

    /// Unconditional debug/test bookkeeping assertion, run on the scheduler
    /// thread after [`Self::drain_host_parked_ready`] and after every
    /// `apply_stop`/settle fold: every Ready, non-suspended guest thread is in
    /// the ready queue and has a CPU in the table or is host-parked. A wave
    /// slice still in flight is exempt from both halves: `next_ready` took it
    /// out of the queue while its worker holds the CPU, until the slice
    /// settles. A thread on a direct host body is exempt the same way: its
    /// body owns the CPU outside the queue by design. Panics naming every
    /// violating id instead of leaving only a run state behind.
    #[cfg(any(debug_assertions, test))]
    fn assert_thread_bookkeeping(&self) {
        let parked: Vec<u32> = self
            .host_parked
            .lock()
            .expect("host parked")
            .iter()
            .copied()
            .collect();
        let in_flight: Vec<u32> = self
            .wave_in_flight
            .lock()
            .expect("wave in flight")
            .iter()
            .copied()
            .collect();
        let table = self.state.threads.lock().expect("guest thread table");
        let facts: Vec<(u32, bool, bool, bool)> = table
            .threads
            .iter()
            .map(|(&id, thread)| {
                (
                    id,
                    thread.run == RunState::Ready,
                    thread.suspend != 0,
                    thread.cpu.is_some(),
                )
            })
            .collect();
        let queued: Vec<u32> = table.queue.iter().copied().collect();
        // Direct host bodies own their thread's CPU outside the ready
        // queue by design (`ThreadTable::direct`), so they are exempt from
        // both halves exactly like an in-flight wave slice.
        let direct: Vec<u32> = table.direct_ids().collect();
        let (mut ready_not_queued, mut ready_no_cpu) =
            park_postcondition_violations(&facts, &queued, &parked);
        ready_not_queued.retain(|id| !in_flight.contains(id) && !direct.contains(id));
        ready_no_cpu.retain(|id| !in_flight.contains(id) && !direct.contains(id));
        assert!(
            ready_not_queued.is_empty() && ready_no_cpu.is_empty(),
            "thread bookkeeping invariant violated: ready_not_queued={ready_not_queued:?} \
             ready_no_cpu_unparked={ready_no_cpu:?} queue={queued:?} \
             host_parked={parked:?} in_flight={in_flight:?} direct={direct:?}"
        );
    }

    /// Release builds pay nothing: the assertion and the state it reads are
    /// compiled out.
    #[cfg(not(any(debug_assertions, test)))]
    fn assert_thread_bookkeeping(&self) {}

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
        // Filled directly into the reused `PumpScratch::snapshot`
        // before the graphics lock (the fence-cell cache lock inside
        // the fill is a leaf, never held across the graphics lock —
        // see the doc comment above; only this pump takes the
        // scratch, so taking it first extends no lock ordering). No
        // intermediate snapshot `Vec` is allocated or cloned.
        let mut scratch = self.pump_scratch.lock().expect("graphics pump scratch");
        self.state
            .fill_scheduler_fence_cell_snapshot(&mut scratch.snapshot);
        let mut graphics = self.state.graphics.lock().expect("guest graphics state");
        let frame_pending = graphics.frame_pending_submissions();
        if scratch.snapshot.is_empty() {
            drop(scratch);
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
        // so a steady-state turn allocates nothing here — the snapshot
        // was filled directly into the retained buffer above.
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
        // Copy-out snapshot, then drop the guard (the Rust reference port
        // lock-free-check pattern: judge from an owned view, never
        // hold the lock across the work). `steps` is only consumed by
        // the final `table.cix_trace`, so holding the guard would keep
        // `cix_steps` locked across `observe_deadlock_cycle`, the
        // thread-table lock below, all memory sampling, and the
        // `eprintln!` formatting — blocking every `run_thread`
        // counter update for the whole snapshot. The clone is one
        // entry per live thread at snapshot cadence; zero scheduling
        // effect (diagnostic path only).
        let mut steps = self.cix_steps.lock().expect("CIX counters").clone();
        // Deadlock-cycle alarm (see `DeadlockCycleState`): observed here,
        // before the thread-table lock below is taken, so the edge
        // builder's own table/synch acquisitions stay sequential. Like
        // the latch-stall alarm it dumps at most once per episode, and
        // only after the cycle persisted across consecutive snapshots.
        self.observe_deadlock_cycle(memory, phase, false, now);
        let table = self.state.threads.lock().expect("guest thread table");
        // Bookkeeping invariant outside a dispatched wave (see
        // `bookkeeping_violations`): a Ready, unsuspended thread must be in
        // the ready queue, and a thread with no CPU in the table must be
        // host-parked until `drain_host_parked_ready` restores it. A
        // violation is the shape that freezes the boot with an empty queue,
        // so name the threads instead of leaving only their run state.
        // Diagnostic only, like the rest of this snapshot.
        {
            let parked_ids: Vec<u32> = self
                .host_parked
                .lock()
                .expect("host parked")
                .iter()
                .copied()
                .collect();
            let (ready_not_queued, no_cpu_unparked, queued) =
                bookkeeping_violations_at(&table, &parked_ids);
            // Only a live snapshot: on the stop snapshot the thread that
            // produced the terminal outcome (Halted/Fault) is legitimately
            // left Ready and out of the queue because nothing runs again.
            if phase == "periodic" && (!ready_not_queued.is_empty() || !no_cpu_unparked.is_empty())
            {
                eprintln!(
                    "[xenora-invariant] ready_not_queued={ready_not_queued:?} no_cpu_unparked={no_cpu_unparked:?} queue={queued:?} host_parked={parked_ids:?} turns={} qpc={now}",
                    report.turns
                );
            }
        }
        // Prune dead ids from `cix_steps` (RAM2 leak hunt): the dump below
        // only reads steps for live threads, so retaining live ids only —
        // in both the internal map and the snapshot clone — bounds the map
        // by live threads between `Stop::Ended` prunes. `cix_steps` is a
        // leaf lock here (never held while acquiring the thread table), so
        // taking it under the table guard at snapshot cadence is safe.
        steps.retain(|id, _| table.threads.contains_key(id));
        self.cix_steps
            .lock()
            .expect("CIX counters")
            .retain(|id, _| table.threads.contains_key(id));
        // Debugger-grade stack walk of a body that never returns
        // (`XENORA_STACK_WALK_RIP`, see `stack_walk`): walks every parked
        // thread's saved context through the same unwind machinery the SEH
        // dispatcher uses, and after a bounded threshold dumps the full
        // frame chain, registers and pending wait of any thread still
        // sitting inside the configured range.
        crate::stack_walk::watch(
            &table,
            memory,
            main_id,
            now / 10_000,
            memory
                .main_image
                .map(|main| (main.base, u64::from(main.size))),
        );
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
                // Optional latch-counter watch via guest global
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
                // The node-list count (`u16` at +0x90, walked from the
                // ptrs at +0x88 by the submit body) and the latch-array
                // count (at +0xa8, ptrs at +0x98) ride along so the
                // graph-plateau marker carries them without enabling
                // the env-gated owner dump below; both are cheap scalar
                // reads under this same trap gate at snapshot cadence.
                let graph_fields_watch = latch_global.and_then(|cell| {
                    let owner = memory.read_u64(cell).ok()?;
                    if owner == 0 {
                        return None;
                    }
                    Some((
                        memory.read_u32(owner + 0xB0).ok(),
                        memory.read_u32(owner + 0x48).ok(),
                        memory.read_u16(owner + 0x90).ok(),
                        memory.read_u32(owner + 0xa8).ok(),
                    ))
                });
                // Optional graph-owner field dump (diagnostic): the owner
                // VA varies per run, so fixed watch words cannot reach it;
                // dereference the cell here instead and sample the head
                // fields, the outstanding-count neighbourhood, and the
                // latch counters. Env-gated, off by default.
                static GRAPH_OWNER_DUMP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let graph_owner_dump_enabled = *GRAPH_OWNER_DUMP.get_or_init(|| {
                    std::env::var_os("XENORA_GRAPH_OWNER_DUMP").is_some_and(|v| v == "1")
                });
                let graph_owner_dump = if graph_owner_dump_enabled {
                    latch_global.and_then(|cell| {
                        let owner = memory.read_u64(cell).ok()?;
                        if owner == 0 {
                            return None;
                        }
                        const OFFSETS: [u64; 20] = [
                            0x00, 0x08, 0x10, 0x18, 0x20, 0x28, 0x30, 0x38, 0x40, 0x48, 0x50, 0x58,
                            0x60, 0xA0, 0xA8, 0xB0, 0xB8, 0xC0, 0x600, 0x608,
                        ];
                        let words = OFFSETS
                            .iter()
                            .map(|&off| match memory.read_u64(owner + off) {
                                Ok(word) => format!("{word:#x}"),
                                Err(_) => "?".to_owned(),
                            })
                            .collect::<Vec<_>>()
                            .join(",");
                        // Live dependency slots at +0x30/+0x40 (wr40
                        // plateau: ptrs 0x1c07c25060 / 0x1c07c22d40 with
                        // packed meta 0xf90000013c): dump the pointed-to
                        // sub-objects' head fields the same way.
                        let sub_dump = |slot_off: u64| -> String {
                            let ptr = memory.read_u64(owner + slot_off).unwrap_or(0);
                            if ptr == 0 {
                                return format!("+{slot_off:#x}:null");
                            }
                            let sub_words = OFFSETS
                                .iter()
                                .map(|&off| match memory.read_u64(ptr + off) {
                                    Ok(word) => format!("{word:#x}"),
                                    Err(_) => "?".to_owned(),
                                })
                                .collect::<Vec<_>>()
                                .join(",");
                            format!("+{slot_off:#x}@{ptr:#x}=[{sub_words}]")
                        };
                        let subs = format!("{} {}", sub_dump(0x30), sub_dump(0x40));
                        // Ring at +0x588 (stride 0xa8 entries; head/tail/
                        // modulo u16s at +0x598/+0x59c/+0x59e per the
                        // cleanup helper) and the open-addressing hash
                        // map at +0x628 (capacity), +0x62c (used keys),
                        // +0x630 (entries, stride 0x10, u32 key first).
                        let ring = memory.read_u64(owner + 0x588).unwrap_or(0);
                        let ring_head = memory.read_u16(owner + 0x598).unwrap_or(0);
                        let ring_tail = memory.read_u16(owner + 0x59c).unwrap_or(0);
                        let ring_mod = memory.read_u16(owner + 0x59e).unwrap_or(0);
                        let ring_entry = if ring != 0 {
                            let at = ring + u64::from(ring_head) * 0xa8;
                            (0..8_u64)
                                .map(|i| match memory.read_u64(at + i * 8) {
                                    Ok(word) => format!("{word:#x}"),
                                    Err(_) => "?".to_owned(),
                                })
                                .collect::<Vec<_>>()
                                .join(",")
                        } else {
                            String::new()
                        };
                        let hash_cap = memory.read_u32(owner + 0x628).unwrap_or(0);
                        let hash_used = memory.read_u32(owner + 0x62c).unwrap_or(0);
                        let hash_base = memory.read_u64(owner + 0x630).unwrap_or(0);
                        let hash_keys = if hash_base != 0 {
                            // All occupied entries (cap is a power of two,
                            // small at plateau): idx:key:payload_qword.
                            (0..u64::from(hash_cap.min(4096)))
                                .filter_map(|i| {
                                    let key =
                                        memory.read_u32(hash_base + i * 0x10).ok()?;
                                    if key == 0 {
                                        return None;
                                    }
                                    let payload =
                                        memory.read_u64(hash_base + i * 0x10 + 8).ok();
                                    Some(format!(
                                        "{i}:{key:#x}:{}",
                                        payload.map_or_else(
                                            || "?".to_owned(),
                                            |word| format!("{word:#x}")
                                        )
                                    ))
                                })
                                .collect::<Vec<_>>()
                                .join(",")
                        } else {
                            String::new()
                        };
                        // Node list (submit body PE 0x14509b3e0 walks
                        // ptrs at +0x88, count u16 at +0x90, classifying
                        // each via PE 0x14509b890: state +0xe0, class
                        // bytes +0xe1/+0xe2, mask +0xe4, dep obj +0xe8,
                        // bucket state +0xf0, tried flag +0xf7; pending
                        // u16 at +0x8 (decremented by completion PE
                        // 0x144e53c30), type byte +0xb, dependent count
                        // byte at +0x72) and the latch-word array
                        // (completion PE 0x144e53a50 releases latches at
                        // ptrs in +0x98, count i32 at +0xa8, when +0xb0
                        // hits zero: xadd -1 at word, SetEvent at +8).
                        let nodes_ptr = memory.read_u64(owner + 0x88).unwrap_or(0);
                        let nodes_count = memory.read_u16(owner + 0x90).unwrap_or(0);
                        // Only nodes that carry state are printed: a node
                        // is interesting when it still owes dependencies
                        // (`+0x72`), has left the idle state (`+0xf0`) or
                        // carries a completion callback (`+0x50`). The
                        // first eight slots are all ctor-fresh and told us
                        // nothing, so the scan now walks the whole vector
                        // and keeps the limited, informative subset.
                        let nodes_dump = if nodes_ptr != 0 {
                            (0..u64::from(nodes_count.min(4096)))
                                .filter_map(|i| {
                                    let node =
                                        memory.read_u64(nodes_ptr + i * 8).unwrap_or(0);
                                    if node == 0 {
                                        return None;
                                    }
                                    let dep72 = memory.read_u8(node + 0x72).unwrap_or(0);
                                    let state = memory.read_u32(node + 0xf0).unwrap_or(0);
                                    let fn50 = memory.read_u64(node + 0x50).unwrap_or(0);
                                    if dep72 == 0 && state == 0 && fn50 == 0 {
                                        return None;
                                    }
                                    let g8 = |off: u64| memory.read_u8(node + off).unwrap_or(0xff);
                                    let g16 =
                                        |off: u64| memory.read_u16(node + off).unwrap_or(0xffff);
                                    let g32 =
                                        |off: u64| memory.read_u32(node + off).unwrap_or(u32::MAX);
                                    let g64 =
                                        |off: u64| memory.read_u64(node + off).unwrap_or(0);
                                    Some(format!(
                                        "{i}:{node:#x}:pend={}:typ={:#x}:dep72={}:fn50={:#x}:e0={}:e1={:#x}:e2={:#x}:e4={:#x}:e8={:#x}:f0={:#x}:f7={}:own80={:#x}:ca={}:cb={}:cc={}:cd={}:ce={:#x}:f4={}:f5={}:f8={}",
                                        g16(0x8),
                                        g8(0xb),
                                        g8(0x72),
                                        fn50,
                                        g8(0xe0),
                                        g8(0xe1),
                                        g8(0xe2),
                                        g16(0xe4),
                                        g64(0xe8),
                                        g32(0xf0),
                                        g8(0xf7),
                                        g64(0x80),
                                        g8(0xca),
                                        g8(0xcb),
                                        g8(0xcc),
                                        g8(0xcd),
                                        g16(0xce),
                                        g8(0xf4),
                                        g8(0xf5),
                                        g8(0xf8),
                                    ))
                                })
                                .take(200)
                                .collect::<Vec<_>>()
                                .join(",")
                        } else {
                            String::new()
                        };
                        let latches_ptr = memory.read_u64(owner + 0x98).unwrap_or(0);
                        let latch_count = memory.read_u32(owner + 0xa8).unwrap_or(0);
                        let latches_dump = if latches_ptr != 0 {
                            (0..u64::from(latch_count.min(8)))
                                .map(|i| {
                                    let word_at =
                                        memory.read_u64(latches_ptr + i * 8).unwrap_or(0);
                                    if word_at == 0 {
                                        return format!("{i}:null");
                                    }
                                    let word =
                                        memory.read_u32(word_at).unwrap_or(u32::MAX);
                                    let handle =
                                        memory.read_u64(word_at + 8).unwrap_or(0);
                                    format!("{i}:{word_at:#x}={word:#010x}/h{handle:#x}")
                                })
                                .collect::<Vec<_>>()
                                .join(",")
                        } else {
                            String::new()
                        };
                        // Spinlock global of the owner vfunc+0x20 scope
                        // helper (PE 0x1454f5080/0x1454f50f0): packed
                        // qword at PE 0x1471bfec0 (runtime 0x1571bfec0;
                        // hi32 = holder thread id or 0xffffffff free
                        // sentinel, lo32 = recursion count), count u32
                        // at +0x10, acquisition timestamp qword at +0x28.
                        let spin_packed = memory.read_u64(0x1571bfec0).unwrap_or(u64::MAX);
                        let spin_count = memory.read_u32(0x1571bfec0 + 0x10).unwrap_or(u32::MAX);
                        let spin_ts = memory.read_u64(0x1571bfec0 + 0x28).unwrap_or(0);
                        // Main init gate byte (PE 0x145ea6930 returns
                        // byte==2 at runtime 0x1571b9048; main's init
                        // fn spins on it before calling submit).
                        let gate_b = memory.read_u8(0x1571b9048).unwrap_or(0xff);
                        let handle_610 = memory.read_u64(owner + 0x610).unwrap_or(0);
                        let grp_c = memory.read_u32(owner + 0xc).unwrap_or(0);
                        // Classifier gate byte at +0x70 (vfunc result
                        // stored by submit body PE 0x14509b469), the
                        // +0x5b0 qword (candidate latch-word ptr for the
                        // +0x608 latch release callback shape), the
                        // wait-helper fields at +0x618/+0x620 (PE
                        // 0x14258db7a loads), and vtable slot +0x48
                        // (completion PE 0x144e53a68 compares it against
                        // the empty default PE 0x144e89130).
                        let byte_70 = memory.read_u8(owner + 0x70).unwrap_or(0xff);
                        let qword_5b0 = memory.read_u64(owner + 0x5b0).unwrap_or(0);
                        let qword_618 = memory.read_u64(owner + 0x618).unwrap_or(0);
                        let qword_620 = memory.read_u64(owner + 0x620).unwrap_or(0);
                        let vtable = memory.read_u64(owner).unwrap_or(0);
                        let vt48 = if vtable != 0 {
                            memory.read_u64(vtable + 0x48).unwrap_or(0)
                        } else {
                            0
                        };
                        // Executor context (owner+0xb8) holds the actual
                        // pool pointer at +0xa90. The pool's dispatch pump
                        // (PE 0x144e53470) takes work from the ctx dispatch
                        // array (+0x880, count +0x87c), sets claimed bits at
                        // pool+0x1870 and queues slots through PE 0x14003f470
                        // at pool+0x1868 (cap +0x1860, count +0x1864); the
                        // slot-run worker (PE 0x144e53ef0) claims slots
                        // between +0x1a90..+0x1a92 (count +0x1a94), matches
                        // them against node pointers at pool+0x1ab0 and
                        // metadata masks at pool+0x1aa0 (stride 0x220), and
                        // releases them through the free bitmap at +0x11f0.
                        // The node's flag byte +0xf4 and queued byte +0xf8
                        // gate every enqueue path. Also dump the wait-helper
                        // task ptr at +0x618 head fields (state +0xe0, word
                        // +0xf0, slot +0xce, flags +0xf4/+0xf8) that main
                        // waits on.
                        let ctxobj = memory.read_u64(owner + 0xb8).unwrap_or(0);
                        let pool_dump2 = if ctxobj != 0 {
                            let dep_count = memory.read_u32(ctxobj + 0x4).unwrap_or(0);
                            let dep_array = memory.read_u64(ctxobj + 0x8).unwrap_or(0);
                            let dispatch_count = memory.read_u32(ctxobj + 0x87c).unwrap_or(0);
                            let dispatch_array = memory.read_u64(ctxobj + 0x880).unwrap_or(0);
                            let dispatch: Vec<String> = if dispatch_array != 0 {
                                (0..u64::from(dispatch_count.min(64)))
                                    .map(|i| {
                                        let node = memory
                                            .read_u64(dispatch_array + i * 8)
                                            .unwrap_or(0);
                                        if node == 0 {
                                            return format!("{i}:null");
                                        }
                                        format!(
                                            "{i}:{node:#x}:e0={}:f0={:#x}:ce={:#x}:f4={}:f8={}",
                                            memory.read_u8(node + 0xe0).unwrap_or(0xff),
                                            memory.read_u32(node + 0xf0).unwrap_or(u32::MAX),
                                            memory.read_u16(node + 0xce).unwrap_or(0xffff),
                                            memory.read_u8(node + 0xf4).unwrap_or(0xff),
                                            memory.read_u8(node + 0xf8).unwrap_or(0xff),
                                        )
                                    })
                                    .collect()
                            } else {
                                Vec::new()
                            };
                            let pool= memory.read_u64(ctxobj + 0xa90).unwrap_or(0);
                            let pool_body = if pool != 0 {
                                let st1850 = memory.read_u8(pool + 0x1850).unwrap_or(0xff);
                                let st1851 = memory.read_u8(pool + 0x1851).unwrap_or(0xff);
                                let cap1860 = memory.read_u32(pool + 0x1860).unwrap_or(0);
                                let cnt1864 = memory.read_u32(pool + 0x1864).unwrap_or(0);
                                let qptr = memory.read_u64(pool + 0x1868).unwrap_or(0);
                                let queue: Vec<String> = if qptr != 0 {
                                    (0..u64::from(cnt1864.min(32)))
                                        .map(|i| {
                                            memory
                                                .read_u16(qptr + i * 2)
                                                .map_or_else(|_| "?".to_owned(), |w| format!("{w}"))
                                        })
                                        .collect()
                                } else {
                                    Vec::new()
                                };
                                let bitset = |base: u64| -> Vec<String> {
                                    (0..8_u64)
                                        .map(|i| {
                                            memory.read_u64(pool + base + i * 8).map_or_else(
                                                |_| "?".to_owned(),
                                                |w| format!("{w:#x}"),
                                            )
                                        })
                                        .collect()
                                };
                                let claimed = bitset(0x1870);
                                let freebm = bitset(0x11f0);
                                let lo = memory.read_u16(pool + 0x1a90).unwrap_or(0xffff);
                                let hi = memory.read_u16(pool + 0x1a92).unwrap_or(0xffff);
                                let cn = memory.read_u16(pool + 0x1a94).unwrap_or(0xffff);
                                let nodes_ptr = memory.read_u64(pool + 0x1ab0).unwrap_or(0);
                                let meta_ptr = memory.read_u64(pool + 0x1aa0).unwrap_or(0);
                                // Every non-null slot pointer in the pool's
                                // +0x1ab0 array (slot ids are node+0xce; cap
                                // bounded by the free bitmap's 248 slots and
                                // a 256-entry read limit).
                                let slots_dump = if nodes_ptr != 0 {
                                    (0..248_u64)
                                        .filter_map(|i| {
                                            let slot =
                                                memory.read_u64(nodes_ptr + i * 8).ok()?;
                                            if slot == 0 {
                                                return None;
                                            }
                                            Some(format!(
                                                "{i}:{slot:#x}:e0={}:f0={:#x}:ce={:#x}:f4={}:f8={}:d8={:#x}:fn50={:#x}",
                                                memory.read_u8(slot + 0xe0).unwrap_or(0xff),
                                                memory.read_u32(slot + 0xf0).unwrap_or(u32::MAX),
                                                memory.read_u16(slot + 0xce).unwrap_or(0xffff),
                                                memory.read_u8(slot + 0xf4).unwrap_or(0xff),
                                                memory.read_u8(slot + 0xf8).unwrap_or(0xff),
                                                memory.read_u32(slot + 0xd8).unwrap_or(u32::MAX),
                                                memory.read_u64(slot + 0x50).unwrap_or(0),
                                            ))
                                        })
                                        .take(64)
                                        .collect::<Vec<_>>()
                                        .join(",")
                                } else {
                                    String::new()
                                };
                                format!(
                                    "pool={pool:#x} st1850={st1850:#x}/{st1851:#x} qcap={cap1860} qcnt={cnt1864} q=[{}] claimed=[{}] freebm=[{}] range={lo}..{hi} claimed_cnt={cn} meta={meta_ptr:#x} nodes={nodes_ptr:#x} slots=[{slots_dump}]",
                                    queue.join(","),
                                    claimed.join(","),
                                    freebm.join(",")
                                )
                            } else {
                                "pool=null".to_owned()
                            };
                            format!(
                                "ctx={ctxobj:#x} depcnt={dep_count} deparr={dep_array:#x} dispcnt={dispatch_count} disarr={dispatch_array:#x} disp=[{}] {pool_body}",
                                dispatch.join(",")
                            )
                        } else {
                            String::new()
                        };
                        let task_dump = if qword_618 != 0 {
                            // Executor (PE 0x140063cd0) gates: mask
                            // +0xe4 vs owner+0x5e, class +0xe1/+0xe2 vs
                            // owner+0x70, dep vfunc *[depobj+0x50] where
                            // depobj is task+0xe8; ready path stores
                            // +0xf0=4 then calls *[task+0x50]. Dump dep
                            // ptr, dep fn ptr, own fn ptr, flags +0xd8,
                            // dependent array +0x78 (count +0x72), child
                            // array +0x90 (count u16 +0x98).
                            let dep = memory.read_u64(qword_618 + 0xe8).unwrap_or(0);
                            let dep_fn = if dep != 0 {
                                memory.read_u64(dep + 0x50).unwrap_or(0)
                            } else {
                                0
                            };
                            let own_fn = memory.read_u64(qword_618 + 0x50).unwrap_or(0);
                            let dep72 = memory.read_u8(qword_618 + 0x72).unwrap_or(0xff);
                            let deps: Vec<String> = (0..4_u64)
                                .map(|i| {
                                    memory.read_u64(qword_618 + 0x78 + i * 8).map_or_else(
                                        |_| "?".to_owned(),
                                        |w| format!("{w:#x}"),
                                    )
                                })
                                .collect();
                            let child_cnt =
                                memory.read_u16(qword_618 + 0x98).unwrap_or(0xffff);
                            let child_ptr = memory.read_u64(qword_618 + 0x90).unwrap_or(0);
                            // Latch subobject at task+0x0 (release
                            // vfunc PE 0x1421c3b60 loads rax=[rcx] with
                            // rcx=align16(task+0xf)=task base, then decs
                            // latch word at subobj+0x68, signalling
                            // handle at +0x70 when old==0x80000001) and
                            // dispatch ring
                            // global (PE 0x14764a8e8, runtime
                            // 0x15764a8e8: count +0x10, flag +0x18,
                            // packed head qword +0x20) ticket state.
                            let sub10 = memory.read_u64(qword_618).unwrap_or(0);
                            let sub_latch = if sub10 != 0 {
                                memory.read_u32(sub10 + 0x68).unwrap_or(u32::MAX)
                            } else {
                                0
                            };
                            let sub_handle = if sub10 != 0 {
                                memory.read_u64(sub10 + 0x70).unwrap_or(0)
                            } else {
                                0
                            };
                            let ring_cnt = memory.read_u32(0x15764a8e8 + 0x10).unwrap_or(u32::MAX);
                            let ring_flag = memory.read_u64(0x15764a8e8 + 0x18).unwrap_or(0);
                            let ring_head = memory.read_u64(0x15764a8e8 + 0x20).unwrap_or(0);
                            format!(
                                "task618={qword_618:#x}:e0={}:f0={:#x}:ce={:#x}:f4={}:f8={}:own80={:#x}:fn50={:#x}:dep={dep:#x}:dep_fn50={dep_fn:#x}:d8={:#x}:dep72={dep72}:deps=[{}]:child={child_ptr:#x}:child_cnt={child_cnt}:pend8={}:sub10={sub10:#x}:sub_latch={sub_latch:#010x}:sub_handle={sub_handle:#x}:ring_cnt={ring_cnt}:ring_flag={ring_flag:#x}:ring_head={ring_head:#x}",
                                memory.read_u8(qword_618 + 0xe0).unwrap_or(0xff),
                                memory.read_u32(qword_618 + 0xf0).unwrap_or(u32::MAX),
                                memory.read_u16(qword_618 + 0xce).unwrap_or(0xffff),
                                memory.read_u8(qword_618 + 0xf4).unwrap_or(0xff),
                                memory.read_u8(qword_618 + 0xf8).unwrap_or(0xff),
                                memory.read_u64(qword_618 + 0x80).unwrap_or(0),
                                own_fn,
                                memory.read_u32(qword_618 + 0xd8).unwrap_or(u32::MAX),
                                deps.join(","),
                                memory.read_u16(qword_618 + 0x8).unwrap_or(0xffff),
                            )
                        } else {
                            String::new()
                        };
                        // Parent search: hash payloads whose dependent
                        // list (+0x78, count byte +0x72) contains the
                        // wait task qword_618 (completion propagation
                        // PE 0x144e53c30 buckets dependents whose
                        // pending u16 at +0x8 reaches zero), plus the
                        // wait task's own children (+0x90 array, count
                        // u16 +0x98) head fields.
                        let parents_dump = if qword_618 != 0 && hash_base != 0 {
                            let mut found: Vec<String> = Vec::new();
                            for i in 0..u64::from(hash_cap.min(4096)) {
                                let Ok(key) = memory.read_u32(hash_base + i * 0x10) else {
                                    continue;
                                };
                                if key == 0 {
                                    continue;
                                }
                                let Ok(payload) = memory.read_u64(hash_base + i * 0x10 + 8)
                                else {
                                    continue;
                                };
                                if payload == 0 {
                                    continue;
                                }
                                let cnt =
                                    memory.read_u8(payload + 0x72).unwrap_or(0) as u64;
                                for d in 0..cnt.min(32) {
                                    let dep_at = memory
                                        .read_u64(payload + 0x78 + d * 8)
                                        .unwrap_or(0);
                                    if dep_at == qword_618 {
                                        found.push(format!(
                                            "{payload:#x}(key={key:#x},f0={:#x},e0={},ce={:#x},fn50={:#x})",
                                            memory.read_u32(payload + 0xf0).unwrap_or(u32::MAX),
                                            memory.read_u8(payload + 0xe0).unwrap_or(0xff),
                                            memory.read_u16(payload + 0xce).unwrap_or(0xffff),
                                            memory.read_u64(payload + 0x50).unwrap_or(0),
                                        ));
                                        break;
                                    }
                                }
                            }
                            found.join(",")
                        } else {
                            String::new()
                        };
                        let children_dump = if qword_618 != 0 {
                            let child_ptr2 =
                                memory.read_u64(qword_618 + 0x90).unwrap_or(0);
                            let child_cnt2 =
                                memory.read_u16(qword_618 + 0x98).unwrap_or(0);
                            if child_ptr2 != 0 {
                                (0..u64::from(child_cnt2.min(8)))
                                    .map(|i| {
                                        let ch =
                                            memory.read_u64(child_ptr2 + i * 8).unwrap_or(0);
                                        if ch == 0 {
                                            return format!("{i}:null");
                                        }
                                        format!(
                                            "{i}:{ch:#x}:f0={:#x}:e0={}:ce={:#x}:fn50={:#x}:pend8={}",
                                            memory.read_u32(ch + 0xf0).unwrap_or(u32::MAX),
                                            memory.read_u8(ch + 0xe0).unwrap_or(0xff),
                                            memory.read_u16(ch + 0xce).unwrap_or(0xffff),
                                            memory.read_u64(ch + 0x50).unwrap_or(0),
                                            memory.read_u16(ch + 0x8).unwrap_or(0xffff),
                                        )
                                    })
                                    .collect::<Vec<_>>()
                                    .join(",")
                            } else {
                                String::new()
                            }
                        } else {
                            String::new()
                        };
                        Some(format!(
                            "owner={owner:#x} words=[{words}] subs={subs} ring={ring:#x} head={ring_head} tail={ring_tail} mod={ring_mod} entry=[{ring_entry}] hash_cap={hash_cap} hash_used={hash_used} hash_base={hash_base:#x} keys=[{hash_keys}] nodes={nodes_ptr:#x} ncount={nodes_count} nodes=[{nodes_dump}] latches={latches_ptr:#x} lcount={latch_count} latch=[{latches_dump}] h610={handle_610:#x} grp_c={grp_c} b70={byte_70:#x} q5b0={qword_5b0:#x} q618={qword_618:#x} q620={qword_620:#x} vt48={vt48:#x} {pool_dump2} {task_dump} spin={spin_packed:#x}/{spin_count}@{spin_ts:#x} gate_b={gate_b:#x} parents=[{parents_dump}] children=[{children_dump}]"
                        ))
                    })
                } else {
                    None
                };
                // Optional guest semaphore-pool dump (diagnostic): the
                // pool pointer cell is the runtime VA of the global the
                // dequeue helper at PE 0x140006180 loads into r14 before
                // calling the pool acquire (PE 0x144e7f340: handles at
                // pool+index*8, state bytes at pool+0x3f8+index, busy
                // bitmap word at pool+0x478). Env-gated, off by default.
                static POOL_DUMP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let pool_dump_enabled = *POOL_DUMP
                    .get_or_init(|| std::env::var_os("XENORA_POOL_DUMP").is_some_and(|v| v == "1"));
                let pool_dump = if pool_dump_enabled {
                    memory.read_u64(0x1571c1390).ok().and_then(|pool| {
                        if pool == 0 {
                            return None;
                        }
                        let handles = (0..8_u64)
                            .map(|i| match memory.read_u64(pool + i * 8) {
                                Ok(word) => format!("{word:#x}"),
                                Err(_) => "?".to_owned(),
                            })
                            .collect::<Vec<_>>()
                            .join(",");
                        let states = match memory.read_u64(pool + 0x3f8) {
                            Ok(word) => format!("{word:#018x}"),
                            Err(_) => "?".to_owned(),
                        };
                        let bitmap = match memory.read_u32(pool + 0x478) {
                            Ok(word) => format!("{word:#x}"),
                            Err(_) => "?".to_owned(),
                        };
                        let tail = match memory.read_u64(pool + 0x480) {
                            Ok(word) => format!("{word:#x}"),
                            Err(_) => "?".to_owned(),
                        };
                        Some(format!(
                            "pool={pool:#x} handles=[{handles}] states={states} bitmap={bitmap} tail480={tail}"
                        ))
                    })
                } else {
                    None
                };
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
                // Generic guest-word watches (diagnostic), latched once
                // like the latch watches above: each sampled
                // memory-only and failure-tolerant by
                // `sample_guest_watch_words`.
                static GUEST_WATCH_WORDS: std::sync::OnceLock<Vec<GuestWatchWord>> =
                    std::sync::OnceLock::new();
                let guest_watch_words = GUEST_WATCH_WORDS.get_or_init(|| {
                    parse_guest_watch_words(
                        std::env::var("XENORA_GUEST_WATCH_WORDS").ok().as_deref(),
                    )
                });
                let guest_words = sample_guest_watch_words(memory, guest_watch_words)
                    .iter()
                    .map(|value| {
                        value.map_or_else(|| "unknown".to_owned(), |value| format!("{value:#x}"))
                    })
                    .collect::<Vec<_>>()
                    .join(",");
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
                    guest_words,
                    graph_owner_dump,
                    pool_dump,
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
            ref guest_words,
            ref graph_owner_dump,
            ref pool_dump,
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
            let graph_outstanding = graph_fields_watch.and_then(|(out, _, _, _)| out);
            let graph_latch48 = graph_fields_watch.and_then(|(_, latch, _, _)| latch);
            let graph_nodes_count = graph_fields_watch.and_then(|(_, _, nodes, _)| nodes);
            let graph_latch_count = graph_fields_watch.and_then(|(_, _, _, latches)| latches);
            // Engagement-screen watch (diagnostic): the account-picker
            // callback registered for the UI event means the start screen is
            // interactive. `engagement::detect` resolves the known layout's
            // RVAs against the placed image's real base and gates the bounded
            // walk on the title build hash: the main executable's BLAKE3 hex
            // recorded in `ServicesState` at image load, or the
            // `XENORA_BUILD_HASH` test/dev override (hex prefix or full hash),
            // which wins when set. An unknown build or image degrades to
            // "none" instead of reading unrelated addresses.
            //
            // Addresses are quoted as RVAs under a mapping base:
            // 0x142355ef0 and 0x152355ef0 are the SAME callback under the
            // 0x140000000 and 0x150000000 bases (RVA 0x2355ef0), not two
            // different callbacks. Never compare them across runs without
            // their base.
            static ENGAGEMENT_HASH: std::sync::OnceLock<Option<String>> =
                std::sync::OnceLock::new();
            let engagement_hash = ENGAGEMENT_HASH.get_or_init(|| {
                engagement_build_hash(&self.state, std::env::var("XENORA_BUILD_HASH").ok())
            });
            let engagement = engagement_engaged(
                memory,
                memory.main_image.map(|image| image.base),
                engagement_hash.as_deref(),
            );
            // Publish the result for the controller's menu gate: the
            // account-picker callback being registered means the start
            // screen accepts input even before the draw-count heuristic
            // would notice it.
            self.state.set_engagement(engagement.unwrap_or(false));
            let engagement_str = match engagement {
                Some(engaged) => engaged.to_string(),
                None => "none".to_owned(),
            };
            // Boot-wait ring readiness: record 4 of the 0x50-byte ring at
            // 0x1578ac9c8, dword at +0x18 (0x1578acb20). The title's
            // boot-wait loop polls it; the picker's exit slot is its only
            // writer, so a nonzero value means the picker was accepted.
            // `XENORA_PICKER_RING_FLAG` overrides the address.
            static PICKER_RING: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
            let picker_ring = PICKER_RING
                .get_or_init(|| {
                    std::env::var("XENORA_PICKER_RING_FLAG")
                        .ok()
                        .and_then(|v| {
                            u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok()
                        })
                        .or(Some(0x1578acb20))
                })
                .and_then(|flag| memory.read_u32(flag).ok());
            // Park engagement: how many slices parked, which guest threads
            // are parked right now, and which futex words have a ULW helper
            // armed. Printed unconditionally because word parks no longer
            // depend on the object-park switch. Bounded like the rest of the
            // line.
            let preempt = format!(
                " host_parked={} parked_ids={:?} word_armed={:?}",
                self.host_parked_slices
                    .load(std::sync::atomic::Ordering::Relaxed),
                self.host_parked
                    .lock()
                    .expect("host parked")
                    .iter()
                    .copied()
                    .collect::<Vec<u32>>(),
                self.word_armed
                    .lock()
                    .expect("word armed")
                    .iter()
                    .copied()
                    .collect::<Vec<u32>>(),
            );
            eprintln!(
                "[phoenix-cix] heartbeat={value} quit_byte={quit} jobs_outstanding={jobs} jobs_word={jobs_word} jobs_flag={jobs_flag} splash_open={splash_open} splash_ptr={splash_ptr} boot_mgr_ptr={boot_mgr_ptr} boot_flow={boot_flow} boot_mgr_words=[{boot_mgr_words}] streaming_starved={streaming_starved} stream_used={stream_used} stream_budget={stream_budget} stream_peak={stream_peak} latch_watch={latch_watch:x?} latch_global={latch_global_watch:x?} graph_outstanding={graph_outstanding:x?} graph_latch48={graph_latch48:x?} ring_count={ring_count:x?} ring_head_vtable={ring_head_vtable:x?} guest_words=[{guest_words}] graph_owner_dump={graph_owner_dump_str} pool_dump={pool_dump_str} engagement={engagement_str} picker_ring={picker_ring:x?}{preempt}",
                graph_owner_dump_str = graph_owner_dump.as_deref().unwrap_or("none"),
                pool_dump_str = pool_dump.as_deref().unwrap_or("none"),
            );
            // Job-graph watch (diagnostic): `XENORA_JOB_GRAPH_WATCH` holds
            // the runtime address of the graph context. Registrar stubs
            // publish dependency nodes through `fn1b8e670`, which walks a
            // hash table sized at `+0x628` with its 16-byte slots at
            // `+0x630` (key at `+0`, node pointer at `+8`) and fires a
            // node only when its remaining dependency count reaches
            // zero. This dump prints every occupied slot's key, remaining
            // dependency count (`node+0x72`), state (`node+0xf0`) and a
            // TOTAL/READY/STUCK tally, so an unreachable node is visible
            // instead of inferred. Entirely failure-tolerant: an unset
            // env, unreadable table or implausible slot degrades to a
            // skip, never a fault.
            static JOB_GRAPH_WATCH: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
            let job_graph_watch = *JOB_GRAPH_WATCH.get_or_init(|| {
                std::env::var("XENORA_JOB_GRAPH_WATCH")
                    .ok()
                    .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
            });
            if let Some(root) = job_graph_watch {
                // The env names the global that *holds* the context
                // pointer (`0x149844898` style), the same one the latch
                // and owner watches follow, so a run-to-run heap address
                // never has to be baked into a launch script.
                let base = match memory.read_u64(root) {
                    Ok(ptr) if ptr != 0 => ptr,
                    _ => root,
                };
                let size = memory.read_u32(base.saturating_add(0x628)).unwrap_or(0);
                let slots = memory.read_u64(base.saturating_add(0x630)).unwrap_or(0);
                if size != 0 && slots != 0 && size <= 0x4000 {
                    let mut total = 0u32;
                    let mut ready = 0u32;
                    let mut stuck = 0u32;
                    let mut dump = String::new();
                    for index in 0..size {
                        let slot = slots.saturating_add(u64::from(index) * 16);
                        let key = match memory.read_u32(slot) {
                            Ok(key) if key != 0 => key,
                            _ => continue,
                        };
                        total = total.saturating_add(1);
                        let node = memory.read_u64(slot.saturating_add(8)).unwrap_or(0);
                        // The scheduler arms a node exactly when its
                        // dependency counter `+0xc9` is nonzero, then clears
                        // it to `+0xca` satisfied and `+0xcc` unsatisfied
                        // (see `0x14500a192`). Those four bytes, not the
                        // `+0x72` flag read before, decide whether a node
                        // ever leaves state 2.
                        let deps = if node == 0 {
                            None
                        } else {
                            memory.read_u8(node.saturating_add(0x72)).ok()
                        };
                        let dep_count = if node == 0 {
                            None
                        } else {
                            memory.read_u8(node.saturating_add(0xc9)).ok()
                        };
                        let dep_done = if node == 0 {
                            None
                        } else {
                            memory.read_u8(node.saturating_add(0xca)).ok()
                        };
                        let dep_left = if node == 0 {
                            None
                        } else {
                            memory.read_u8(node.saturating_add(0xcc)).ok()
                        };
                        // The dependency array itself: `+0xf08` is the u16
                        // count, `+0xf0a` the u16 capacity and `+0xf10` the
                        // u32 reverse-edge count. `0x141903010` appends one
                        // entry per declared dependency, so a node whose
                        // array is empty while its thunk declared deps has
                        // lost those edges before arming.
                        let dep_array = if node == 0 {
                            None
                        } else {
                            memory.read_u16(node.saturating_add(0xf08)).ok()
                        };
                        let dep_cap = if node == 0 {
                            None
                        } else {
                            memory.read_u16(node.saturating_add(0xf0a)).ok()
                        };
                        let rev_count = if node == 0 {
                            None
                        } else {
                            memory.read_u32(node.saturating_add(0xf10)).ok()
                        };
                        let dep_remain = if node == 0 {
                            None
                        } else {
                            memory.read_u8(node.saturating_add(0xcb)).ok()
                        };
                        let pool_index = if node == 0 {
                            None
                        } else {
                            memory.read_u16(node.saturating_add(0xce)).ok()
                        };
                        let dependents = if node == 0 {
                            None
                        } else {
                            memory.read_u16(node.saturating_add(0x98)).ok()
                        };
                        let kind_e0 = if node == 0 {
                            None
                        } else {
                            memory.read_u8(node.saturating_add(0xe0)).ok()
                        };
                        let state = if node == 0 {
                            None
                        } else {
                            memory.read_u64(node.saturating_add(0xf0)).ok()
                        };
                        // Done-bit words the dependent walk tests before it
                        // notifies each dependent (`+0xa0`, one word per 64
                        // dependents; the per-dependent kind array starts at
                        // `+0xc0`): a dependent whose bit already reads set is
                        // skipped silently on every later walk of the same
                        // node, so a completed node whose dependents never
                        // moved shows its done words here.
                        let done_str = [0xa0u64, 0xa8, 0xb0]
                            .iter()
                            .map(|&off| {
                                if node == 0 {
                                    "?".to_owned()
                                } else {
                                    match memory.read_u64(node.saturating_add(off)) {
                                        Ok(word) => format!("{word:x}"),
                                        Err(_) => "?".to_owned(),
                                    }
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("/");
                        // The node pointer and its frozen body slot matter
                        // as much as the counters: a node whose `+0x50`
                        // still holds the shared default body cannot run
                        // its registered work even when its dependency
                        // count reaches zero, and the heap address is what
                        // ties this table entry to the executor trace.
                        let body = if node == 0 {
                            None
                        } else {
                            memory.read_u64(node.saturating_add(0x50)).ok()
                        };
                        let admit = if node == 0 {
                            None
                        } else {
                            memory.read_u8(node.saturating_add(0xf4)).ok()
                        };
                        // `+0xdc` is the word the publish helper
                        // (`0x141b8e670`) reads as the table key and
                        // returns on when zero: a node whose key never
                        // got written cannot be published no matter how
                        // its counters read.
                        let key_dc = if node == 0 {
                            None
                        } else {
                            memory.read_u32(node.saturating_add(0xdc)).ok()
                        };
                        let pend8 = if node == 0 {
                            None
                        } else {
                            memory.read_u16(node.saturating_add(0x8)).ok()
                        };
                        match (dep_count, dep_done, dep_remain) {
                            (Some(0), _, _) => ready = ready.saturating_add(1),
                            (_, _, Some(0)) => ready = ready.saturating_add(1),
                            (Some(total), Some(done), _) if done >= total => {
                                ready = ready.saturating_add(1);
                            }
                            (Some(_), Some(_), _) => stuck = stuck.saturating_add(1),
                            _ => {}
                        }
                        if dump.len() < 20000 {
                            use std::fmt::Write as _;
                            let _ = write!(
                                dump,
                                "{}{key:#010x}@{node:#x}#{}:k{}:pd{}:f4{}:dep{}:dc{}/{}/{}:da{}/{}:rv{}:cb{}:ce{}:dn{}:e0{}:st{}:db{done_str} ",
                                if dump.is_empty() { "" } else { "," },
                                body.map_or_else(|| "?".to_owned(), |b| format!("{b:#x}")),
                                key_dc.map_or_else(|| "?".to_owned(), |k| format!("{k:#x}")),
                                pend8.map_or_else(|| "?".to_owned(), |p| p.to_string()),
                                admit.map_or_else(|| "?".to_owned(), |a| a.to_string()),
                                deps.map_or_else(|| "?".to_owned(), |d| d.to_string()),
                                dep_count.map_or_else(|| "?".to_owned(), |d| d.to_string()),
                                dep_done.map_or_else(|| "?".to_owned(), |d| d.to_string()),
                                dep_left.map_or_else(|| "?".to_owned(), |d| d.to_string()),
                                dep_array.map_or_else(|| "?".to_owned(), |d| d.to_string()),
                                dep_cap.map_or_else(|| "?".to_owned(), |d| d.to_string()),
                                rev_count.map_or_else(|| "?".to_owned(), |d| d.to_string()),
                                dep_remain.map_or_else(|| "?".to_owned(), |d| d.to_string()),
                                pool_index.map_or_else(|| "?".to_owned(), |d| d.to_string()),
                                dependents.map_or_else(|| "?".to_owned(), |d| d.to_string()),
                                kind_e0.map_or_else(|| "?".to_owned(), |d| d.to_string()),
                                state.map_or_else(|| "?".to_owned(), |s| format!("{s:#x}")),
                            );
                        }
                    }
                    eprintln!(
                        "[job-graph] ctx={base:#x} size={size} slots={slots:#x} total={total} ready={ready} stuck={stuck} :: {dump}"
                    );
                }
            }
            // Wait-manager class table (diagnostic): `XENORA_WAIT_MGR_DUMP`
            // names the runtime address of the title's wait-manager class
            // table. Each 0x40-byte class entry holds a worker-thread array
            // at `+0x0`, a thread count at `+0x14` and a pending-work count
            // at `+0x1c`; each 0x40-byte thread slot has a state word at
            // `+0x10` and the event handle it parks on at `+0x18`. Work is
            // signalled by claiming a free slot and `SetEvent` on its
            // handle, so a nonzero pending count with every slot parked and
            // every event unsignalled is a lost signal, while a zero
            // pending count means the workers are idle because nothing was
            // queued. Failure-tolerant like the job-graph dump.
            static WAIT_MGR_DUMP: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
            let wait_mgr_dump = *WAIT_MGR_DUMP.get_or_init(|| {
                std::env::var("XENORA_WAIT_MGR_DUMP")
                    .ok()
                    .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
            });
            if let Some(base) = wait_mgr_dump {
                use std::fmt::Write as _;
                let classes = std::env::var("XENORA_WAIT_MGR_CLASSES")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(4)
                    .min(64);
                let mut out = String::new();
                for class in 0..classes {
                    let entry = base.saturating_add(class * 0x40);
                    let threads = memory.read_u64(entry).unwrap_or(0);
                    let count = memory.read_u32(entry.saturating_add(0x14)).unwrap_or(0);
                    let pending = memory.read_u32(entry.saturating_add(0x1c)).unwrap_or(0);
                    if threads == 0 && count == 0 && pending == 0 {
                        continue;
                    }
                    let _ = write!(
                        out,
                        " c{class}:pending={pending},threads={count},arr={threads:#x}"
                    );
                    // Delivered work in the class's ring queues: `ready` is
                    // the exact number of waitables a worker could dequeue
                    // now (the consumer's own sequence predicate), and each
                    // `qN:h=<index>,r=<ready>` pins a queue's consumer index.
                    // `?` means the queue array is unreadable, so `pending`
                    // above is the callback's `+0x1c` counter instead.
                    match crate::services::threads::wait_manager_queues(memory, entry) {
                        Some(queues) => {
                            let _ =
                                write!(out, ",q={},ready={}", queues.queues.len(), queues.ready);
                            for (index, (head, ready)) in queues.queues.iter().take(8).enumerate() {
                                let _ = write!(out, " q{index}:h={head:#x},r={ready}");
                            }
                        }
                        None => {
                            let _ = write!(out, ",q=?,ready=?");
                        }
                    }
                    if threads != 0 {
                        for slot in 0..count.min(8) {
                            let s = threads.saturating_add(u64::from(slot) * 0x40);
                            let state = memory.read_u32(s.saturating_add(0x10)).unwrap_or(0);
                            let handle = memory.read_u64(s.saturating_add(0x18)).unwrap_or(0);
                            // The waitable's host identity beside the handle:
                            // a thread parked on this event prints the same
                            // pointer as `o0=...` in its wait summary, which
                            // is what proves a slot-to-thread mapping in one
                            // run instead of inferring it across runs. The
                            // owning guest thread ids follow from the same
                            // identity when the thread table is free.
                            match self.state.try_waitable_address(handle) {
                                Some(pointer) => {
                                    let owners = self
                                        .state
                                        .threads
                                        .try_lock()
                                        .map(|table| table.waiters_on_waitable(pointer))
                                        .unwrap_or_default();
                                    let _ = write!(
                                        out,
                                        " [{slot}:st={state},ev={handle:#x}@{pointer:#x},t={owners:?}]"
                                    );
                                }
                                None => {
                                    let _ = write!(out, " [{slot}:st={state},ev={handle:#x}]");
                                }
                            }
                        }
                    }
                    // Opt-in rescue (`XENORA_WAIT_MGR_RESCUE=1`, default
                    // off): pending work with every slot parked on an
                    // unsignalled event is the lost-signal shape the dump
                    // describes. Re-deliver one wake per class per snapshot
                    // by signalling a parked slot's event; the worker set is
                    // never grown because the array's capacity is the
                    // guest's allocation. Off by default, so the dump stays
                    // read-only unless the switch is set.
                    static WAIT_MGR_RESCUE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                    if *WAIT_MGR_RESCUE.get_or_init(|| {
                        std::env::var_os("XENORA_WAIT_MGR_RESCUE").is_some_and(|v| v == "1")
                    }) && let Some(slot) = crate::services::threads::rescue_wait_manager_class(
                        &self.state,
                        memory,
                        entry,
                    ) {
                        let _ = write!(out, " rescue=slot{slot}");
                    }
                }
                eprintln!("[wait-mgr] base={base:#x}{out}");
            }
            // Boot-manager drain diagnostic (opt-in,
            // `XENORA_BOOT_MGR_DUMP=1`). Two distinct guest waiters poll
            // this manager (`mgr = [0x14764b240]`, block at
            // `[mgr+0x13a80]`); neither is the engagement boot-wait at
            // `0x1421b7070`, which waits on a ring cell instead:
            // the totals waiter (`0x142596510` -> `0x142596530`) loops
            // while any of five trailing qwords
            // (`+0x24f0,+0x2508,+0x2520,+0x2538,+0x2550`) is non-zero,
            // pumping a global subsystem and yielding between passes;
            // the per-index waiter (`0x141c82b20`) takes its other exit
            // when the dword at block `+0x28` (`[mgr+0x13aa8]`, read by
            // `0x1406ed120`) reaches zero, and its per-index exit sums
            // the four dwords at slot `i` (block `+0x48`, stride `0xc0`)
            // `+0,+0x18,+0x30,+0x48` via `0x141f8ae00`. The dump
            // therefore reports the totals, the block `+0x28` counter
            // and the per-index waiter's active byte together: a
            // non-zero total with `blk28` zero is the totals waiter (or
            // no waiter), not a guest that refuses to leave, and live
            // runs show the one slot-44 episode clearing all three.
            static BOOT_MGR_DUMP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if *BOOT_MGR_DUMP
                .get_or_init(|| std::env::var_os("XENORA_BOOT_MGR_DUMP").is_some_and(|v| v == "1"))
            {
                use std::fmt::Write as _;
                const BOOT_MGR_GLOBAL: u64 = 0x15764b240;
                const BOOT_MGR_BLOCK: u64 = 0x13a80;
                const SLOT_COUNT: u64 = 49;
                const SLOT_STRIDE: u64 = 0xc0;
                const SLOT_FIRST: u64 = 0x48;
                // Guest-exact per-item counters: `0x141f8ae00` sums these
                // four dwords for one index; `0x141e10090` sums the same
                // slots as qwords. Both shapes are reported so a width
                // mismatch cannot hide the live counter.
                const SLOT_DWORDS: [u64; 4] = [0, 0x18, 0x30, 0x48];
                const SLOT_TAIL: u64 = 0x60;
                // `0x1414b29a0` walks the manager in 499 buckets of 0xa0
                // from `+0x20` to `+0x13a80`; each bucket holds two
                // 16-byte records `{u32, u32 count, u64 entries}` indexed
                // by the epoch word at `[mgr+0x14]`. Entry stride is
                // 0x1c with the dispatch tag byte at `+0x17` and the
                // state field at `+0x1a`.
                const BUCKET_FIRST: u64 = 0x20;
                const BUCKET_STRIDE: u64 = 0xa0;
                const BUCKET_COUNT: u64 = 499;
                const ENTRY_STRIDE: u64 = 0x1c;
                // The per-index waiter (`0x141c82b20`) only calls the
                // dispatch walk (`0x1414b29a0`) when the gate byte at
                // file VA 0x14ab731e4 (runtime 0x15ab731e4, read by the
                // predicate at 0x1409daac0) reads non-zero, so a zero
                // here with work still queued is the difference between
                // "nothing to drain" and "draining is disabled", which
                // the counter sums alone cannot tell apart. (An earlier
                // dump read 0x15eb731e4, 4 MiB higher, and reported
                // 0xffffffff garbage for every run.)
                const DISPATCH_FLAG: u64 = 0x15ab731e4;
                let dispatch_flag = memory
                    .read_u8(DISPATCH_FLAG)
                    .map(u32::from)
                    .unwrap_or(u32::MAX);
                // The per-index waiter's own active byte (guest
                // `0x14ab731e0`, set at `0x141c82b38` and cleared at
                // `0x141c82c14`): one byte below the dispatch gate, so
                // the two together name which waiter is running.
                const WAITER_ACTIVE: u64 = 0x15ab731e0;
                let waiter_active = memory
                    .read_u8(WAITER_ACTIVE)
                    .map(u32::from)
                    .unwrap_or(u32::MAX);
                let manager = memory.read_u64(BOOT_MGR_GLOBAL).unwrap_or(0);
                if manager != 0 {
                    let block = manager.saturating_add(BOOT_MGR_BLOCK);
                    let totals: Vec<u64> = (0..5u64)
                        .map(|i| match memory.read_u64(block + 0x24f0 + i * 0x18) {
                            Ok(word) => word,
                            Err(_) => u64::MAX,
                        })
                        .collect();
                    let total: u64 = totals.iter().copied().fold(0u64, u64::saturating_add);
                    // The per-index waiter's other exit counter:
                    // `[mgr+0x13aa8]` = block `+0x28`, the dword
                    // `0x1406ed120` returns under the manager lock.
                    let blk28 = memory.read_u32(block + 0x28).unwrap_or(u32::MAX);
                    let mut live = String::new();
                    let mut live_count = 0u64;
                    for index in 0..SLOT_COUNT {
                        let slot = block + SLOT_FIRST + index * SLOT_STRIDE;
                        let dwords: Vec<u32> = SLOT_DWORDS
                            .iter()
                            .map(|off| memory.read_u32(slot + off).unwrap_or(0))
                            .collect();
                        let sum: u32 = dwords.iter().copied().fold(0u32, u32::saturating_add);
                        let tail = memory.read_u64(slot + SLOT_TAIL).unwrap_or(0);
                        if sum == 0 && tail == 0 {
                            continue;
                        }
                        live_count = live_count.saturating_add(1);
                        if live.len() > 900 {
                            continue;
                        }
                        let _ = write!(
                            live,
                            "{}slot{index}={sum}[{}]tail={tail:#x}@{}",
                            if live.is_empty() { "" } else { " " },
                            dwords
                                .iter()
                                .map(|word| format!("{word:#x}"))
                                .collect::<Vec<_>>()
                                .join(","),
                            slot,
                        );
                    }
                    eprintln!(
                        "[boot-mgr] mgr={manager:#x} block={block:#x} total={total} totals=[{}] blk28={blk28} active={waiter_active} live={live_count} :: {live}",
                        totals
                            .iter()
                            .map(|word| format!("{word:#x}"))
                            .collect::<Vec<_>>()
                            .join(","),
                    );
                    // Is the work the counters name actually queued? The
                    // drain (`0x1414b29a0`) can only process entries that
                    // are present in these buckets, so a non-zero counter
                    // total with an empty queue pins the bug on queueing
                    // rather than on the drain.
                    let epoch = memory.read_u32(manager.saturating_add(0x14)).unwrap_or(0) as u64;
                    let record = epoch.wrapping_mul(16);
                    let mut queued = 0u64;
                    let mut nonempty = 0u64;
                    let mut detail = String::new();
                    for bucket_index in 0..BUCKET_COUNT {
                        let bucket = manager
                            .saturating_add(BUCKET_FIRST)
                            .saturating_add(bucket_index * BUCKET_STRIDE);
                        let count = memory
                            .read_u32(bucket.saturating_add(4).saturating_add(record))
                            .unwrap_or(0) as u64;
                        if count == 0 {
                            continue;
                        }
                        queued = queued.saturating_add(count);
                        nonempty = nonempty.saturating_add(1);
                        if detail.len() > 900 {
                            continue;
                        }
                        let entries = memory
                            .read_u64(bucket.saturating_add(8).saturating_add(record))
                            .unwrap_or(0);
                        let mut tags = String::new();
                        for entry_index in 0..count.min(6) {
                            let entry = entries.saturating_add(entry_index * ENTRY_STRIDE);
                            // Full record so an undrained entry can be
                            // identified by its own payload rather than by
                            // its tag alone: the 0x1c-byte shape is
                            // `{u32, u32, u64 target, u64 owner}` with the
                            // dispatch tag at +0x17 and state at +0x1a.
                            let word0 = memory.read_u32(entry).unwrap_or(0);
                            let word1 = memory.read_u32(entry.saturating_add(4)).unwrap_or(0);
                            let target = memory.read_u64(entry.saturating_add(8)).unwrap_or(0);
                            let owner = memory.read_u64(entry.saturating_add(0x10)).unwrap_or(0);
                            if let Ok(state) = memory.read_u16(entry.saturating_add(0x1a)) {
                                let tag = memory.read_u8(entry.saturating_add(0x17)).unwrap_or(0);
                                let _ = write!(
                                    tags,
                                    "{}{tag:#04x}:{state:#06x}@{entry:#x}+{word0:#x},{word1:#x},tgt={target:#x},own={owner:#x}",
                                    if tags.is_empty() { "" } else { "," },
                                );
                            }
                        }
                        let _ = write!(
                            detail,
                            "{}b{bucket_index}@{bucket:#x}n={count}[{tags}]",
                            if detail.is_empty() { "" } else { " " },
                        );
                    }
                    eprintln!(
                        "[boot-mgr-buckets] epoch={epoch} queued={queued} nonempty={nonempty} dispatch_flag={dispatch_flag:#x} :: {detail}"
                    );
                }
            }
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
                graph_nodes_count,
                graph_latch_count,
            ) {
                let condition = match summary.kind {
                    LatchStallKind::Global => "latch_global_persisted",
                    LatchStallKind::GraphZero => "graph_outstanding_zero_latched",
                    LatchStallKind::GraphPlateau => "graph_outstanding_plateau",
                };
                if summary.kind == LatchStallKind::GraphPlateau {
                    // Plateau marker: diagnostic only, like the latch
                    // alarm — nothing signaled, consumed, or woken.
                    eprintln!(
                        "[xenora-graph-plateau] phase={phase} condition={condition} snapshots={} latch_global={:x?} graph_outstanding={:x?} graph_latch48={:x?} graph_nodes_count={:x?} graph_latch_count={:x?} qpc={now}",
                        summary.snapshots,
                        summary.latch_global,
                        summary.graph_outstanding,
                        summary.graph_latch48,
                        summary.graph_nodes_count,
                        summary.graph_latch_count,
                    );
                } else {
                    eprintln!(
                        "[xenora-latch-stall] phase={phase} condition={condition} snapshots={} latch_global={:x?} graph_outstanding={:x?} graph_latch48={:x?} qpc={now}",
                        summary.snapshots,
                        summary.latch_global,
                        summary.graph_outstanding,
                        summary.graph_latch48,
                    );
                }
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
            Some((_, _, jobs, _, _, _, _, _, _, _, _, _, _, _, _)) => jobs.to_string(),
            None => "unavailable".to_owned(),
        };
        let tier_picks = self.tier_pick_counters.snapshot();
        eprintln!(
            "[phoenix-cix] milestone phase={phase} presents={presents} pipelines_created={pipelines_created} pipelines_after_first_present={pipelines_after_first_present} draws={draws} storage_completed={storage_completed} storage_failed={storage_failed} jobs_outstanding={jobs_outstanding} bink_open_calls={bink_open_calls} bink_real_open_hits={} tier_picks_front_woken={} tier_picks_transitive={} tier_picks_releaser={} tier_picks_fifo={} wake_pass_runs={} wake_gate_skips={}",
            crate::module_store::bink_real_open_hits(),
            tier_picks.front_woken,
            tier_picks.transitive,
            tier_picks.releaser,
            tier_picks.fifo,
            self.wake_pass_runs
                .load(std::sync::atomic::Ordering::Relaxed),
            self.wake_gate_skips
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        crate::host_memory::log_phase_footprint_first_storage(storage_completed);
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

    /// Put a live, runnable thread back on the ready queue if it is not
    /// already there. No stop path may leave a `Ready` thread unpickable: the
    /// queue is the only place `next_ready` looks, and a host-parked thread is
    /// `Blocked` (its CPU is with a worker), so the `Ready` check is enough.
    fn requeue_if_unqueued(&self, id: u32) {
        let mut table = self.state.threads.lock().expect("guest thread table");
        if let Some(thread) = table.threads.get_mut(&id)
            && thread.run == RunState::Ready
            && !table.queue.contains(&id)
        {
            table.queue.push_back(id);
        }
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

    fn note_wake_tried(&self, id: u32, generation: u64) {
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

    /// Remember a new park episode for the bounded futex-manager recheck
    /// (`XENORA_FUTEX_RECHECK=1`). Insert-if-absent keeps the episode's
    /// first turn across wake retries; a fresh park has a fresh blocked
    /// sequence and therefore a fresh entry.
    fn note_futex_park(&self, id: u32, sequence: u64, teb: u64, turns: usize) {
        self.futex_rechecks
            .lock()
            .expect("futex rechecks")
            .entry((id, sequence))
            .or_insert(FutexRecheck {
                teb,
                futex: None,
                last_turn: turns,
                forced: 0,
            });
    }

    /// Write back one episode's classification or dispatched-recheck count.
    fn store_futex_recheck(&self, id: u32, sequence: u64, state: FutexRecheck) {
        if let Some(entry) = self
            .futex_rechecks
            .lock()
            .expect("futex rechecks")
            .get_mut(&(id, sequence))
        {
            *entry = state;
        }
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

    /// Forget `id`'s sleep-coalesce park tick when its wait completes
    /// and it leaves Blocked, so the next finite sleep it parks in is
    /// observed (and coalesced) from its own park, not a stale earlier
    /// one. Gated on `cix_coalesce` like the insertion in `blocked`, so
    /// the off path stays lock-free.
    fn clear_sleep_coalesce(&self, id: u32) {
        if self.cix_coalesce {
            self.sleep_coalesce_park
                .lock()
                .expect("sleep coalesce parks")
                .remove(&id);
        }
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
        if !self.cix_trace {
            return 0;
        }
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
        if self.cix_trace {
            self.spin_tracks.lock().expect("spin sampler").remove(&id);
        }
    }

    /// Forget `id`'s cumulative CIX step count when its thread ends.
    /// `cix_steps` is keyed by distinct thread id and was otherwise
    /// cumulative for the whole run (RAM2 leak hunt); the snapshot dump
    /// only ever looks steps up for live threads
    /// (`ThreadTable::cix_trace` iterates `self.threads`), so dropping a
    /// dead id loses nothing observable. Gated on `cix_trace` like the
    /// insertion in `run_thread`, so the off path stays lock-free. The
    /// snapshot path additionally retains live ids only, covering any
    /// removal that did not surface as `Stop::Ended` here.
    fn clear_cix_steps(&self, id: u32) {
        if self.cix_trace {
            self.cix_steps.lock().expect("CIX counters").remove(&id);
        }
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

    /// Stall-breaker: a futex-style semaphore waiter parked past
    /// `STALL_BREAKER_MIN_AGE_TURNS` gets one forced token (rate-limited
    /// to one per `STALL_BREAKER_MIN_INTERVAL_TURNS` per thread). The
    /// guest lock loop re-CASes its lock word on wake, so a spurious
    /// token is a failed CAS plus re-park; a lost release — releaser
    /// freed the guest lock word but its semaphore post never landed
    /// (the wr13 graph freeze shape: registry/guest lock words sampled
    /// free while semaphore waiters stayed parked) — is recovered on
    /// the forced wake. Token-as-lock semaphores (`maximum == 1`) are
    /// excluded inside `force_semaphore_token`. Opt-in only since the
    /// Bink-ring audit: a forced token fabricates a completion no producer
    /// posted, so default runs never inject one (see
    /// `stall_breaker_enabled_from`); `XENORA_STALL_BREAKER=1` re-enables
    /// this lost-post recovery for diagnosis. Object (handle) waits are
    /// excluded outright (wr35 queue-pop AV, same class as the wr26 ring
    /// ticket): the only remaining eligible shapes are non-Objects waits,
    /// which `force_semaphore_token_for_id` does not inject into, so the
    /// breaker is currently inert by design pending a lost-post root fix.
    fn force_longparked_semaphore_tokens(&self, turns: usize, memory: &GuestMemory) {
        const MIN_AGE_TURNS: usize = 50_000;
        const MIN_INTERVAL_TURNS: usize = 4_096;
        if !self.stall_breaker_enabled {
            return;
        }
        // Post-first-draw gate for fabricated tokens: during startup/pipeline
        // enumeration (including after the initial clear-only present where
        // `presents=1, draws=0`), futex waiters are legitimately parked while
        // their holder initializes; forcing tokens there churns CAS-fail/
        // re-park cycles and can wedge init threads (observed live at bucket=50
        // with `presents=1, draws=0`). The graph-freeze waiters this breaker
        // targets park only after real draws begin. The stack-classified Mach
        // word wake below is not a fabricated token (it waits for the guest's
        // own release store), so it may run before the first present; only the
        // `force_semaphore_token_for_id` injection is gated.
        let (presents, _, draws, _any_recording) = {
            let graphics = self.state.graphics.lock().expect("guest graphics state");
            let (presents, _, draws) = graphics.milestone_counters();
            (presents, (), draws, graphics.any_command_list_recording())
        };
        let token_injection_allowed = presents != 0 && draws != 0;
        let parked: Vec<u32> = {
            let parked = self.blocked_since_turn.lock().expect("blocked-since turns");
            parked
                .iter()
                .filter(|(_, since)| blocked_turns(**since, turns) >= MIN_AGE_TURNS)
                .map(|(&id, _)| id)
                .collect()
        };
        if parked.is_empty() {
            return;
        }
        let mut due: Vec<u32> = Vec::new();
        {
            let mut forced = self
                .forced_semaphore_turn
                .lock()
                .expect("forced semaphore turns");
            forced.retain(|id, _| parked.contains(id));
            for id in parked {
                let last = forced.get(&id).copied().unwrap_or(0);
                if turns.saturating_sub(last) >= MIN_INTERVAL_TURNS {
                    forced.insert(id, turns);
                    due.push(id);
                }
            }
        }
        if due.is_empty() {
            return;
        }
        let table = self.state.threads.lock().expect("guest thread table");
        for id in due {
            // Ring-consumer exclusion (wr26 proof): a waiter whose stack
            // references the Bink ring ticket pops the next slot
            // unconditionally on wake, so a fabricated token manufactures
            // an empty-slot pop (ring count went to -1, NULL `this` AV).
            // Futex-lock waiters re-CAS their lock word and arbitrate
            // safely; ticket waiters must only wake on a real producer
            // post, which increments the ticket they park on.
            // Object-wait exclusion (wr35 proof): handle waits proceed
            // on wake without rechecking any guest lock word, so a
            // fabricated token manufactures an empty-queue pop (thread
            // 16816: token on its semaphore, resume 2 generations
            // later, NULL head deref). Same unsafe class as the ring
            // ticket below, generalised: no Objects waiter is ever
            // force-tokened — with one narrow exception below.
            //
            // Futex-manager exception: waiters parked in the guest
            // futex manager's semaphore wait loop (saved stack carries
            // the wait-loop return address `0x150056a0d`) DO recheck:
            // after every wake the packed acquire re-CASes its lock
            // word and re-parks if still held, so a forced token is at
            // worst a spurious wakeup. The manager's LeaveCS
            // positive-word branch deliberately leaves its semaphore
            // unposted and relies on exactly that recheck running on
            // another core; under cooperative scheduling the waiter
            // never rechecks and the whole chain wedges (slot-4 CS:
            // five threads parked INFINITE, zero posts, main frozen).
            // Exempt only this stack-marked shape; the ring-ticket
            // exclusion below still takes precedence.
            if table.wait_is_object_wait(id)
                && !table.wait_stack_references_futex_manager_wait(memory, id)
            {
                static SKIPPED_OBJ: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let n = SKIPPED_OBJ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n == 1 || n % 1024 == 0 {
                    eprintln!(
                        "[stall-breaker] skipped forced token for object-wait thread={id} occurrence={n} (handle waits proceed on wake without recheck; wr35 queue-pop AV)"
                    );
                }
                continue;
            }
            // Mutex-acquire exclusion (live AV proof): waiters parked
            // through the guest mutex acquire (`0x140004b40` ->
            // `0x140a7c330` -> packed acquire -> manager wait loop)
            // carry the same wait-loop return as manager-slot waiters,
            // so the exemption above admits them, but their protected
            // sections assume a token implies queued work: the consumer
            // loop at `0x1441ea2b0` pops a global list head
            // (`[head+0x158]` at `0x1441ea314`) with no null check after
            // acquiring that mutex, and a forced token on its semaphore
            // woke it with the queue empty (null-head AV, thread 16828,
            // immediately after forced-token occurrence 24 on that
            // semaphore). Exclude this deeper-stack shape outright; the
            // manager-slot waiters the exemption was built for do not
            // carry these returns.
            if table.wait_stack_references_mutex_acquire(memory, id) {
                static SKIPPED_MUTEX: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let n = SKIPPED_MUTEX.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n == 1 || n % 1024 == 0 {
                    eprintln!(
                        "[stall-breaker] skipped forced token for mutex-acquire thread={id} occurrence={n} (token does not imply queued work; null-head pop AV)"
                    );
                }
                continue;
            }
            // Graphics-submitter gate (live AV proof): the one waiter
            // whose stack carried the submit caller chain submitted
            // two lists, one still recording, when force-woken
            // (`CommandListNotRecording` in QueueExecuteX). Its token
            // must imply "lists closed": the recording thread stamps
            // the futex word's available marker only after closing, so
            // the probe below gates the token on that guest-word
            // transition instead of on park age. `XENORA_STALL_BREAKER_
            // SUBMIT_EXCLUDE=1` restores the unconditional skip.
            if std::env::var_os("XENORA_STALL_BREAKER_SUBMIT_EXCLUDE").is_some_and(|v| v == "1")
                && table.wait_stack_references_graphics_submit(memory, id)
            {
                static SKIPPED_SUBMIT_ENV: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let n = SKIPPED_SUBMIT_ENV.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n == 1 || n % 1024 == 0 {
                    eprintln!(
                        "[stall-breaker] skipped forced token for graphics-submit thread={id} occurrence={n} (env exclusion)"
                    );
                }
                continue;
            }
            if table.wait_stack_references_graphics_submit(memory, id) {
                // Word probe: wake only once the guest serving advance
                // has stamped the futex word's available marker
                // (low7 == 0x7f), which the recording thread writes
                // after closing its lists. Any-recording alone is not
                // used: the next frame may already be recording while
                // this submitter's lists are safely closed.
                let probe = table.wait_submit_futex_word(memory, id);
                // Word-keyed wake: the manager's own state byte decides.
                // A positive state is an available permit (the real wake
                // helper would have posted it), so a parked waiter with a
                // positive state is a lost post and can be woken safely.
                // Bit 7 set means the waiter is still marked waiting and
                // must not be granted a permit it did not receive.
                let futex_state = table.wait_submit_futex_state(memory, id);
                let state_permits = futex_state.is_some_and(|(_, _, state)| state & 0x80 == 0);
                // `XENORA_STALL_BREAKER_FORCE_SUBMIT=1` wakes the submitter
                // regardless. Live A/B: the guest asserts (0x80000003) on
                // the refused submit, so this stays opt-in only.
                let force_submit =
                    std::env::var_os("XENORA_STALL_BREAKER_FORCE_SUBMIT").is_some_and(|v| v == "1");
                let ready = state_permits || force_submit;
                if !ready {
                    static SKIPPED_SUBMIT: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let n = SKIPPED_SUBMIT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if n == 1 || n % 1024 == 0 {
                        eprintln!(
                            "[stall-breaker] skipped forced token for graphics-submit thread={id} occurrence={n} probe={probe:x?} futex_state={futex_state:x?} (no permit in the manager's state byte)"
                        );
                    }
                    continue;
                }
                static SUBMIT_PROBE_READY: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let n = SUBMIT_PROBE_READY.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n <= 8 || n % 1024 == 0 {
                    eprintln!(
                        "[stall-breaker] graphics-submit probe ready thread={id} occurrence={n} word={probe:#x?}"
                    );
                }
            }
            if table.wait_stack_references_ring_ticket(memory, id) {
                static SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let n = SKIPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n == 1 || n % 1024 == 0 {
                    eprintln!(
                        "[stall-breaker] skipped forced token for ring-ticket waiter thread={id} occurrence={n} (ticket/count recheck unverified for ring consumers; wr26 empty-slot AV)"
                    );
                }
                continue;
            }
            if std::env::var_os("XENORA_STALL_BREAKER_STACK").is_some_and(|v| v == "1") {
                let words = table.wait_stack_qwords(memory, id, 24);
                eprintln!("[stall-breaker-stack] thread={id} words={words:x?}");
            }
            // Mach word wake: for the futex manager shape (proven to
            // recheck after a wake), watch the word with Mach ULW from a
            // host helper and let a real guest release wake the waiter,
            // instead of fabricating a semaphore token. The stack
            // classification is the safety gate; the mode is not.
            if table.wait_stack_references_futex_manager_wait(memory, id)
                && self.arm_word_wake_locked(memory, &table, id)
            {
                continue;
            }
            // Fabricated-token injection stays behind the post-first-draw
            // gate; the stack-classified recovery above already ran.
            if !token_injection_allowed {
                continue;
            }
            table.force_semaphore_token_for_id(&self.state, id);
        }
    }

    /// Start (once per thread) a bounded host helper that sleeps on the
    /// parked futex word through Mach ULW and marks the TEB woken when the
    /// guest really changes the word. Returns whether a helper is watching
    /// (`false`: no registry, no readable word, or already armed).
    fn arm_word_wake(&self, memory: &GuestMemory, id: u32) -> bool {
        let table = self.state.threads.lock().expect("guest thread table");
        self.arm_word_wake_locked(memory, &table, id)
    }

    /// [`Self::arm_word_wake`] under an already-held thread table: the
    /// stall breaker holds that guard across its whole forced-wake loop, so
    /// re-locking it here was a self-deadlock (`std::sync::Mutex` is not
    /// reentrant) on the first long-parked futex-manager waiter with a
    /// readable word.
    fn arm_word_wake_locked(
        &self,
        memory: &GuestMemory,
        table: &crate::services::threads::ThreadTable,
        id: u32,
    ) -> bool {
        let Some(watch) = crate::host_threads::WordWatch::global() else {
            return false;
        };
        let Some(teb) = table.threads.get(&id).map(|thread| thread.teb) else {
            return false;
        };
        let Some((guest_addr, expected)) = table.wait_submit_futex_word(memory, id) else {
            return false;
        };
        let Some((host, guest_base, _)) = memory.dense_write_span(guest_addr, 4) else {
            return false;
        };
        // `dense_write_span` names the region base; the watch must sit on the
        // word itself (the previous shape waited on the base word, so a futex
        // release anywhere else in the region never woke it).
        let Ok(offset) = usize::try_from(guest_addr - guest_base) else {
            return false;
        };
        let host = host.wrapping_add(offset);
        if !self.word_armed.lock().expect("word armed").insert(id) {
            return true;
        }
        let armed = std::sync::Arc::clone(&self.word_armed);
        let state = std::sync::Arc::clone(&self.state);
        let host = host as usize;
        std::thread::spawn(move || {
            let _guard = watch.watch(guest_addr, host, expected as u32);
            // SAFETY: `dense_write_span` proved the dense region holds this
            // word; the guard keeps the registry entry for the same span.
            let word = unsafe { &*(host as *const std::sync::atomic::AtomicU32) };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if crate::host_threads::wait_on_u32(
                    word,
                    expected as u32,
                    Some(std::time::Duration::from_millis(100)),
                ) {
                    eprintln!(
                        "[word-wake] teb={teb:#x} futex word {expected:#x} -> {:#x}: waiter readied",
                        word.load(std::sync::atomic::Ordering::Acquire)
                    );
                    state.note_word_woken(teb);
                    state.hooks.bump_wake_generation();
                    break;
                }
            }
            armed.lock().expect("word armed").remove(&id);
        });
        true
    }

    /// Forget `id`'s park turn (it left Blocked: preempted, notified,
    /// ended, or faulted).
    fn clear_blocked_since(&self, id: u32) {
        self.blocked_since_turn
            .lock()
            .expect("blocked-since turns")
            .remove(&id);
    }

    /// Snapshot of the parked threads blocked for more than
    /// [`BLOCKED_BOOST_TURNS`] turns (see `long_blocked_into`):
    /// the only entries the transitive-holder walk can resolve a
    /// head for, taken under one lock acquisition per pick and into a
    /// recycled buffer. Empty when nobody is long-blocked — the common
    /// case the boost tiers gate on, which also skips the scan.
    fn long_blocked_snapshot(&self, turns: usize) -> LongBlockedSnapshot {
        let mut buffer =
            LONG_BLOCKED_BUFFER.with(|buffer| std::mem::take(&mut *buffer.borrow_mut()));
        let parked = self.blocked_since_turn.lock().expect("blocked-since turns");
        if !parked.is_empty() {
            long_blocked_into(&parked, turns, &mut buffer);
        }
        LongBlockedSnapshot(buffer)
    }

    /// Record `id` as the most recent releaser/signalers, but only while
    /// some other thread is actually parked waiting — a signal nobody
    /// waits on earns no priority. Overwrites any earlier credit: only
    /// the most recent signaler is boosted, for one turn.
    fn note_releaser_if_waiters(&self, id: u32) {
        if self.any_blocked() {
            self.set_releaser_boost(Some(id));
        }
    }

    /// Set the one-turn releaser credit (atomic encoding: 0 = none,
    /// otherwise `id + 1`, so every `u32` id is representable).
    fn set_releaser_boost(&self, id: Option<u32>) {
        self.releaser_boost.store(
            id.map_or(0, |id| u64::from(id) + 1),
            std::sync::atomic::Ordering::SeqCst,
        );
    }

    /// Consume the one-turn releaser credit.
    fn take_releaser_boost(&self) -> Option<u32> {
        match self
            .releaser_boost
            .swap(0, std::sync::atomic::Ordering::SeqCst)
        {
            0 => None,
            encoded => Some((encoded - 1) as u32),
        }
    }

    /// Last thread picked via releaser tier (same encoding).
    fn last_releaser_pick(&self) -> Option<u32> {
        match self
            .last_releaser_pick
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            0 => None,
            encoded => Some((encoded - 1) as u32),
        }
    }

    fn set_last_releaser_pick(&self, id: Option<u32>) {
        self.last_releaser_pick.store(
            id.map_or(0, |id| u64::from(id) + 1),
            std::sync::atomic::Ordering::SeqCst,
        );
    }

    /// Record blocked threads whose waits a pump signal completed, so
    /// the very next pick (and this turn's `wake` pass) treats them as
    /// front-woken waiters instead of letting the completing signal
    /// sit behind the retry throttle, the event-probe budget, or a
    /// spinner slice that consumes it first.
    ///
    /// Identifiable completion sites in this file all funnel through
    /// the pumps `turn` runs before `wake`, and the callers gate this
    /// scan on the wake generation having moved during those pumps, so
    /// it pays its probes only on signaling turns:
    ///
    /// - fence events: `pump_graphics` polls ready fence events
    ///   (`poll_ready_fence_events`), signaling the Win32 events
    ///   fence waiters park on, and wakes fence-cell address waiters
    ///   (`wake_address` on changed completed values) — both bump the
    ///   wake generation;
    /// - XTaskQueue completion callbacks: the serialized-callback
    ///   pump (`pump_serialized_callback`, also the settle-before-idle
    ///   pump) delivers completions that signal their waiters, and the
    ///   legacy threadpool pump likewise — each signal bumps the
    ///   generation (`signal`/`wake_object_waiters` pair the bump with
    ///   every object wake).
    ///
    /// The pumps return no completed-thread ids, so completion is
    /// identified the same way `wake` identifies it: the ordinary
    /// readiness probe (`probe_wait_ready` — object/section/SRW/
    /// address/InitOnce/timed TaskQueue shapes) or the unstaggered
    /// single-object event probe (`event_wait_ready` — the fence-event
    /// shape). Probes are optimistic on contended locks, so a false
    /// positive earns one bypassed 1-instruction retry that re-parks;
    /// the retry's resume predicate stays authoritative, exactly as
    /// on the existing probe paths. Recorded ids merge deduplicated
    /// into `wake_front_inserted` (oldest waiter first), so a recorded
    /// waiter that `wake` then completes keeps a single front entry,
    /// and a recorded waiter `wake` dispatches is front-inserted into
    /// the ready queue ahead of the signaler/spinners as before. The
    /// record is still drained by the next `next_ready` pick: the
    /// priority is one pick, bounded even if the same signal shape
    /// recurs — unlike a tier credit it cannot re-mint itself every
    /// turn without a new signal; the ready-aging guard (default
    /// on, see `aging_k`) bounds consecutive non-FIFO picks from
    /// any tier regardless.
    fn note_signal_completed_waiters(&self, memory: &GuestMemory, now: u64) {
        let mut blocked: Vec<(u64, u32)> = {
            let table = self.state.threads.lock().expect("guest thread table");
            table
                .threads
                .iter()
                .filter(|(_, thread)| thread.suspend == 0)
                .filter_map(|(&id, thread)| match thread.run {
                    RunState::Blocked(sequence) => Some((sequence, id)),
                    RunState::Ready => None,
                })
                .collect()
        };
        if blocked.is_empty() {
            return;
        }
        blocked.sort_unstable();
        let completed: Vec<u32> = blocked
            .into_iter()
            .map(|(_, id)| id)
            .filter(|&id| self.probe_wait_ready(memory, id, now) || self.event_wait_ready(id, now))
            .collect();
        if completed.is_empty() {
            return;
        }
        let mut recorded = self
            .wake_front_inserted
            .lock()
            .expect("wake front-inserted");
        merge_signal_completed(&mut recorded, &completed);
    }

    /// Settle-before-idle re-probe (`turn`'s no-ready branch): record
    /// blocked threads parked in a deadline-less object wait whose
    /// objects now read ready (see
    /// `ThreadTable::infinite_object_wait_probe_snapshot` — every
    /// object count and wait-any/wait-all shape, finite waits
    /// excluded), oldest waiter first, deduplicated into
    /// `wake_front_inserted` exactly as
    /// `note_signal_completed_waiters` merges. Returns whether at
    /// least one ready waiter was *newly* recorded: the caller loops
    /// (`Turn::Continue`) instead of host-sleeping so the next turn's
    /// forced `wake` pass dispatches the waiter authoritatively,
    /// while a waiter already recorded from an earlier probe does
    /// not re-trigger the loop — its retry already re-parked (or is
    /// about to run), and re-looping on it would spin. The probe
    /// consumes nothing; claim/dispatch stays with `wake`'s retry
    /// under its existing lock discipline, never fabricated here.
    fn note_infinite_object_waiters(&self, now: u64) -> bool {
        let mut blocked: Vec<(u64, u32)> = {
            let table = self.state.threads.lock().expect("guest thread table");
            table
                .threads
                .iter()
                .filter(|(_, thread)| thread.suspend == 0)
                .filter_map(|(&id, thread)| match thread.run {
                    RunState::Blocked(sequence) => Some((sequence, id)),
                    RunState::Ready => None,
                })
                .collect()
        };
        if blocked.is_empty() {
            return false;
        }
        blocked.sort_unstable();
        let completed: Vec<u32> = blocked
            .into_iter()
            .map(|(_, id)| id)
            .filter(|&id| self.infinite_object_wait_ready(id, now))
            .collect();
        if completed.is_empty() {
            return false;
        }
        let mut recorded = self
            .wake_front_inserted
            .lock()
            .expect("wake front-inserted");
        let newly_recorded = completed.iter().any(|id| !recorded.contains(id));
        merge_signal_completed(&mut recorded, &completed);
        newly_recorded
    }

    /// Transitive holder head for the boost in `next_ready` (see
    /// `transitive_holder_head`): build the waits-for edges the
    /// parked-long chains can reach (`transitive_edges`, scoped and
    /// cached; target strings skipped — the chain walk reads only
    /// owners) and walk the chain of the longest-blocked waiter
    /// that has one. `parked_long` is the long-blocked subset
    /// `next_ready` already snapshot under one lock (see
    /// `long_blocked_snapshot`); an empty subset (nobody blocked
    /// past [`BLOCKED_BOOST_TURNS`] turns) is the caller's gate and
    /// skips this build entirely. The scoped build is likewise
    /// empty when no parked-long waiter's probe kind can contribute
    /// an edge at all (object waits contribute none): the resulting
    /// empty edge map is exactly what the full build produced for
    /// such a set, so the head — and every pick that reads it — is
    /// unchanged.
    fn transitive_holder(
        &self,
        memory: &GuestMemory,
        parked_long: &[(u32, usize)],
        turns: usize,
        now: u64,
    ) -> Option<u32> {
        let edges = self.transitive_edges(memory, parked_long, now);
        transitive_holder_head(&edges, parked_long, turns)
    }

    /// Chain-scoped waits-for edges for the transitive walk, cached
    /// across picks (see `TransitiveEdgesCache`): only edges
    /// reachable from a `parked_long` seed are built — seed waiters
    /// first, then each resolved owner that is itself blocked
    /// (worklist closure) — so unrelated blocked threads are never
    /// probed. `transitive_holder_head` reads only those reachable
    /// edges, so the head is identical to the full `deadlock_edges`
    /// build's. A cache hit (same wake generation, blocked
    /// signature, and seed set) clones the stored map without any
    /// probe or guest-memory read; the head is a heuristic boost
    /// whose pick is still guarded by `pick_ready`'s runnable
    /// check, so a map built picks ago can at worst boost a stale
    /// runnable head until a leg of the key moves. The full build
    /// (`deadlock_edges`) remains the diagnostic cycle alarm's, with
    /// target strings.
    fn transitive_edges(
        &self,
        memory: &GuestMemory,
        parked_long: &[(u32, usize)],
        now: u64,
    ) -> std::collections::BTreeMap<u32, DeadlockEdge> {
        let generation = self.state.hooks.wake_generation();
        let seeds: Vec<u32> = parked_long.iter().map(|&(id, _)| id).collect();
        // Blocked signature snapshot (one table lock, no probes):
        // every Blocked thread's (id, ticket, suspend).
        let blocked_signature: Vec<(u32, u64, u32)> = {
            let table = self.state.threads.lock().expect("guest thread table");
            table
                .threads
                .iter()
                .filter_map(|(&id, thread)| match thread.run {
                    RunState::Blocked(sequence) => Some((id, sequence, thread.suspend)),
                    RunState::Ready => None,
                })
                .collect()
        };
        {
            let cache = self
                .transitive_edges_cache
                .lock()
                .expect("transitive edges cache");
            if let Some(cached) = cache.as_ref()
                && cached.generation == generation
                && cached.blocked_signature == blocked_signature
                && cached.seeds == seeds
            {
                return cached.edges.clone();
            }
        }
        // Worklist build over chain-reachable waiters only. `live`
        // is collected lazily on the first resolved edge (the common
        // no-edged-seed case never pays for it).
        let mut edges = std::collections::BTreeMap::new();
        let mut visited: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        let mut live: Option<std::collections::BTreeSet<u32>> = None;
        let mut frontier: Vec<u32> = seeds.clone();
        while !frontier.is_empty() {
            // Probe snapshot for this frontier batch (one lock):
            // suspended, non-blocked, and object waits contribute no
            // edge — exactly the full build's per-waiter filters.
            let batch: Vec<(u32, EdgeWait)> = {
                let table = self.state.threads.lock().expect("guest thread table");
                let mut batch = Vec::new();
                for id in frontier.drain(..) {
                    if !visited.insert(id) {
                        continue;
                    }
                    let Some(thread) = table.threads.get(&id) else {
                        continue;
                    };
                    if thread.suspend != 0 || !matches!(thread.run, RunState::Blocked(_)) {
                        continue;
                    }
                    if table.wait_is_object_wait(id) {
                        continue;
                    }
                    let probe = table.wait_probe_snapshot(id, now);
                    if let Some(wait) = edge_wait_from_probe(probe) {
                        batch.push((id, wait));
                    }
                }
                batch
            };
            for (waiter, wait) in batch {
                let Some(edge) = self.resolve_deadlock_edge(memory, false, &wait) else {
                    continue;
                };
                let owner = edge.owner;
                if owner == waiter {
                    continue;
                }
                let live = live.get_or_insert_with(|| {
                    self.state
                        .threads
                        .lock()
                        .expect("guest thread table")
                        .threads
                        .keys()
                        .copied()
                        .collect()
                });
                if !live.contains(&owner) {
                    continue;
                }
                edges.insert(waiter, edge);
                if !visited.contains(&owner) {
                    frontier.push(owner);
                }
            }
        }
        *self
            .transitive_edges_cache
            .lock()
            .expect("transitive edges cache") = Some(TransitiveEdgesCache {
            generation,
            blocked_signature,
            seeds,
            edges: edges.clone(),
        });
        edges
    }

    /// Remove and return the first thread that can run, with priority
    /// exceptions in order. The return carries the picked thread's id,
    /// its leftover signaling credit (taken here under the thread
    /// table lock, `None` for a fresh quantum) — the merged
    /// `take_credit` step `turn` used to pay a second lock for — and
    /// whether the pick was uncontended (see `ReadyPick`):
    ///
    /// 1. a waiter `wake` just completed and front-inserted since the
    ///    last pick (its post-wait recheck must beat everyone — see
    ///    `wake_front_inserted`);
    /// 2. else the transitive holder head: while any thread has been
    ///    blocked > [`BLOCKED_BOOST_TURNS`] turns, the head of its
    ///    waits-for chain (the initializer still running to its
    ///    footer, the section owner a chain queues behind) is picked
    ///    **repeatedly** — recomputed at every pick, not consumed —
    ///    until it parks (the chain then extends to its own owner),
    ///    the wait completes, or the chain is cyclic (no head; the
    ///    deadlock-cycle alarm names that). Running the contributor
    ///    thread to completion without rotation while a contender is
    ///    parked on its guard also prevents the cycle that forms when
    ///    rotation lets the contender's holder park behind the guard;
    /// 3. else the most recent releaser/signalers recorded since the
    ///    last pick, for exactly one pick, only under the same
    ///    long-blocked condition. The releaser credit is consumed by
    ///    this pick either way (honored or expired); the transitive
    ///    head is not a credit and cannot accumulate.
    ///
    /// Scope and limits, precisely: ownership is known only where the
    /// services expose it scheduler-side — critical sections (host
    /// record + guest mirror), condition sleeps against a section
    /// lock, and `InitOnce` guards (`init_once_owner`). Mutex
    /// (`PendingWait` objects) and SRW waits still expose no owner
    /// accessor, and guest-internal locks (guest-memory spinlocks,
    /// the function-local-static guard, bitmap-serialized graph
    /// nodes) have no verified layout decoded here; waits on those
    /// contribute no edge, so chains through them resolve no head and
    /// fall back to tiers 1/3 and FIFO. INFINITE waits cannot be
    /// distinguished from timed ones from this file — blocked >256
    /// turns is the proxy for both tiers. A holder in no observable
    /// chain (or behind an invisible lock) gets no boost; its bound
    /// is the FIFO queue plus the 8-turn front-yield rotation in
    /// `turn` (see `holder_boost_tests`). The transitive tier also
    /// deliberately gives up its pick to tier 1 for that one pick:
    /// a just-woken waiter's recheck outranks even the chain head,
    /// and the head is simply recomputed and retaken next pick.
    /// Whether the ready queue holds at least two runnable threads, i.e.
    /// whether a boost can change the next pick at all. One short table
    /// acquisition, paid only while some thread is long-blocked; when it
    /// answers false the pick is forced and the waits-for walk is skipped.
    fn ready_has_contention(&self) -> bool {
        let table = self.state.threads.lock().expect("guest thread table");
        two_runnable_queued(table.queue.iter(), |id| {
            table
                .threads
                .get(&id)
                .is_some_and(|thread| thread.suspend == 0)
        })
    }

    fn next_ready(
        &self,
        turns: usize,
        memory: &GuestMemory,
        report: &mut ScheduleReport,
        now: u64,
    ) -> Option<ReadyPick> {
        let releaser = self.take_releaser_boost();
        // One parked-map snapshot per pick feeds both the
        // long-blocked gate and the transitive walk (previously a
        // lock+scan for the gate plus a second lock+scan+full-map
        // clone inside `transitive_holder`); the subset holds
        // exactly the entries the walk's own threshold filter
        // would keep, in the same id order, so the head — and
        // every pick that reads it — is unchanged.
        let parked_long = self.long_blocked_snapshot(turns);
        let long_blocked = !parked_long.is_empty();
        // Transitive head first (repeated, recomputed per pick); the
        // one-turn releaser credit only when no chain head resolves
        // (acyclic-but-edgeless long waits included). Releaser
        // no-repeat: a credit naming the thread picked via this tier
        // on the immediately preceding pick is dropped — a thread
        // signaling on most slices otherwise re-earns the boost every
        // turn while any waiter stays long-blocked, starving ready
        // threads queued behind it (startup builder starvation). Any
        // intervening non-releaser pick clears the record (see
        // `last_releaser_pick` / `last_releaser_after_pick`), so the
        // rule drops only consecutive releaser-tier repeats. The
        // transitive tier keeps its repeat semantics.
        // The walk can only change the pick when another runnable thread
        // is queued; with fewer, `pick_ready` is forced and every probe the
        // walk makes is wasted (it runs every pick while a stuck thread
        // stays long-blocked, though transitive picks were 0 in live logs).
        let transitive_raw = if long_blocked && self.ready_has_contention() {
            self.transitive_holder(memory, &parked_long, turns, now)
        } else {
            None
        };
        // EXPERIMENT (env-gated, default off): cap consecutive
        // transitive-tier picks so a resident head cannot monopolize
        // picks indefinitely while a ready builder thread waits.
        let transitive = if self.transitive_cap > 0
            && self
                .transitive_streak
                .load(std::sync::atomic::Ordering::SeqCst)
                >= self.transitive_cap
        {
            self.transitive_streak
                .store(0, std::sync::atomic::Ordering::SeqCst);
            None
        } else {
            transitive_raw
        };
        let last_releaser = self.last_releaser_pick();
        let releaser_eff = effective_releaser_credit(transitive, releaser, last_releaser);
        let effective = transitive.or(releaser_eff);
        // Opt-in recording-owner priority: while a command list is open,
        // prefer the thread that owns it, so the list closes promptly
        // instead of holding the submitter indefinitely. Taken before the
        // thread-table lock (graphics is always locked before threads).
        let owner_teb = if recording_owner_boost_enabled() {
            self.state
                .graphics
                .lock()
                .ok()
                .and_then(|graphics| graphics.recording_owner_teb())
        } else {
            None
        };
        let mut table = self.state.threads.lock().expect("guest thread table");
        // Peak live guest threads: sampled on every pick, not only inside a
        // wake pass (which the wake gate may skip), so a run whose workers
        // are dispatched while another thread waits still reports the true
        // maximum. This is the same table hold, no extra lock.
        report.peak_threads = report.peak_threads.max(table.threads.len());
        let owner_pick = owner_teb.and_then(|teb| {
            table.queue.iter().copied().find(|id| {
                table
                    .threads
                    .get(id)
                    .is_some_and(|thread| thread.teb == teb && thread.suspend == 0)
            })
        });
        // One-pick priority for waiters `wake` just completed and
        // front-inserted (see `wake_front_inserted`): taken here so the
        // record never outlives the pick it was minted for.
        let front_woken = std::mem::take(
            &mut *self
                .wake_front_inserted
                .lock()
                .expect("wake front-inserted"),
        );
        // Ready-aging guard: after `aging_k` consecutive non-FIFO
        // picks, suppress the boosted/front tiers for one pick so the
        // FIFO head runs regardless of tier re-minting.
        let force_fifo = self.aging_k > 0
            && aging_force_fifo(
                self.aging_streak.load(std::sync::atomic::Ordering::SeqCst),
                self.aging_k,
            );
        let effective_pick = if force_fifo {
            None
        } else {
            owner_pick.or(effective)
        };
        let front_pick: &[u32] = if force_fifo { &[] } else { &front_woken };
        // Single queue pass returning the slot to remove (see
        // `pick_ready`): no second position scan, and the picked
        // thread's leftover credit is taken here under the same table
        // lock instead of a follow-up `take_credit` lock acquisition
        // in `turn`.
        let position = pick_ready(&table.queue, effective_pick, front_pick, |id| {
            table.threads.get(&id).is_some_and(|t| t.suspend == 0)
        })?;
        let id = table.queue[position];
        // Tier of this pick, computed before the releaser record update
        // below because the update keys on it: `last_releaser_after_pick`
        // records the picked id only for a releaser-tier pick and clears
        // the record on every other tier, re-arming the boost after any
        // intervening non-releaser pick (front-woken, transitive, FIFO).
        // A failed pick (`pick_ready` returned `None` above) is no pick
        // and leaves the record untouched, as before.
        let tier = if force_fifo {
            TierPick::Fifo
        } else {
            tier_pick_for(id, &front_woken, transitive, releaser_eff)
        };
        self.set_last_releaser_pick(last_releaser_after_pick(last_releaser, tier, id));
        if self.transitive_cap > 0 {
            let streak = self
                .transitive_streak
                .load(std::sync::atomic::Ordering::SeqCst);
            let next = if transitive == Some(id) {
                streak.saturating_add(1)
            } else {
                0
            };
            self.transitive_streak
                .store(next, std::sync::atomic::Ordering::SeqCst);
        }
        if self.aging_k > 0 {
            let streak = self.aging_streak.load(std::sync::atomic::Ordering::SeqCst);
            self.aging_streak.store(
                aging_streak_next(streak, tier == TierPick::Fifo),
                std::sync::atomic::Ordering::SeqCst,
            );
        }
        // Trace-gated tier counting: the counters' only reader is the
        // milestone line in `cix_snapshot`, which runs only under
        // `cix_trace` (periodic and stop snapshots alike), and no pick
        // decision reads them back — so with the trace off, the
        // per-pick atomic RMW buys nothing and is skipped entirely.
        if self.cix_trace {
            self.tier_pick_counters.record(tier);
        }
        if self.cix_trace && turns % 100_000 == 0 {
            let tier = tier.as_str();
            eprintln!(
                "[phoenix-cix-pick] turns={turns} tier={tier} id={id} queue={} releaser={releaser:?} transitive={transitive:?} last_releaser={last_releaser:?}",
                table.queue.len()
            );
        }
        // Contention snapshot for the adaptive quantum (see
        // `adaptive_quantum`): uncontended means the picked thread is
        // the only runnable queued thread, so enlarging its slice
        // starves no Ready thread. Parked waiters do not block the
        // enlargement: the sole runnable thread is the one that can
        // release them, its slice still ends at the first service
        // stop bordering a wait, and the front-streak rotation
        // bounds it once another thread becomes ready. The check
        // short-circuits (`any` stops at the first other runnable
        // thread) under this same table lock at no extra
        // acquisition, mirroring `has_ready`'s runnable predicate
        // (queued and `suspend == 0`), so the pick pays no
        // thread-table scan ever.
        let other_ready = table
            .queue
            .iter()
            .filter(|&&queued| queued != id)
            .any(|&queued| {
                table
                    .threads
                    .get(&queued)
                    .is_some_and(|thread| thread.suspend == 0)
            });
        table.queue.remove(position);
        let credit = table
            .threads
            .get_mut(&id)
            .and_then(|thread| thread.credit.take());
        Some(ReadyPick {
            id,
            credit,
            uncontended: !other_ready,
        })
    }

    /// Return a thread `next_ready` just picked to the front of the queue,
    /// restoring the leftover credit the pick took. Used when a parallel wave
    /// is declined after gathering picks.
    fn put_back_pick(&self, id: u32, credit: Option<usize>) {
        let mut table = self.state.threads.lock().expect("guest thread table");
        if let Some(thread) = table.threads.get_mut(&id)
            && credit.is_some()
        {
            thread.credit = credit;
        }
        table.queue.push_front(id);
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
    fn probe_wait_ready(&self, memory: &GuestMemory, id: u32, now: u64) -> bool {
        let snapshot = {
            let table = self.state.threads.lock().expect("guest thread table");
            table.wait_probe_snapshot(id, now)
        };
        match snapshot {
            crate::services::threads::WaitProbe::Ready => true,
            crate::services::threads::WaitProbe::Section { lock, teb } => {
                crate::services::section_owner_is_free(&self.state, lock, teb)
            }
            crate::services::threads::WaitProbe::Srw {
                lock,
                teb,
                mode,
                ticket,
            } => crate::services::srw_can_acquire(&self.state, lock, teb, mode, ticket),
            // Still asleep and unexpired by construction (the snapshot
            // reports `Ready` once woken or deadline-expired); the
            // deadline check is kept so an expired timed guard wait
            // reads ready even if that reporting ever changes.
            crate::services::threads::WaitProbe::Condition { deadline, .. } => {
                deadline.is_some_and(|deadline| now >= deadline)
            }
            // Ready when no initialization is pending at `once` any
            // more; the retry re-evaluates the full predicate.
            crate::services::threads::WaitProbe::InitOnce { once } => {
                crate::services::init_once_owner(&self.state, once).is_none()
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

    /// Unstaggered readiness for a parked single-object INFINITE wait
    /// (see `EventWaitProbe` in `services::threads`): the event-specific
    /// snapshot the scheduler's probe stagger used to bury. A signaled
    /// lock event must dispatch its waiter on the next wake pass, not
    /// on the waiter's next stagger turn — while the pass is delayed a
    /// runnable spinner slice can consume or reset the signal (lock
    /// acquire fast paths reset their event), after which no signal
    /// remains for the waiter at all. `TemporarilyUnavailable` (the
    /// waitable lock was contended) reads as not-ready, never as a
    /// conclusive miss: the ordinary staggered probe and the
    /// generation paths still cover the waiter.
    fn event_wait_ready(&self, id: u32, now: u64) -> bool {
        let snapshot = {
            let table = self.state.threads.lock().expect("guest thread table");
            table.event_wait_probe_snapshot(id, now)
        };
        matches!(snapshot, crate::services::threads::EventWaitProbe::Ready)
    }

    /// Unstaggered readiness for any parked deadline-less object wait
    /// (see `InfiniteObjectWaitProbe` in `services::threads`): the
    /// settle-before-idle re-probe's per-waiter snapshot, covering the
    /// multi-object and wait-all INFINITE shapes the single-object
    /// event probe above leaves `NotApplicable`. Non-consuming:
    /// readiness is read, never taken, and a contended object lock
    /// reads ready (optimistic) so the authoritative retry decides.
    fn infinite_object_wait_ready(&self, id: u32, now: u64) -> bool {
        let snapshot = {
            let table = self.state.threads.lock().expect("guest thread table");
            table.infinite_object_wait_probe_snapshot(id, now)
        };
        matches!(
            snapshot,
            crate::services::threads::InfiniteObjectWaitProbe::Ready
        )
    }

    /// Waits-for edges for deadlock-cycle detection and the transitive
    /// holder boost (see `DeadlockCycleState`): one edge per blocked
    /// thread whose wait target's owner is known scheduler-side —
    /// critical-section waits (owner cross-checked between the host
    /// record and the guest `OwningThread` mirror), condition-variable
    /// sleeps against a section lock (same cross-check, plus the
    /// `section_owner_thread` accessor agreeing), and `InitOnce` guard
    /// waits (owner from the `init_once_owner` accessor). SRW-lock
    /// condition sleeps contribute no edge: no owner-thread accessor
    /// exists for SRW locks yet. The thread table lock is dropped
    /// before the synch lock is taken inside the accessors (the
    /// established lock order is synch before threads, and the two are
    /// never nested here).
    ///
    /// `targets` selects whether each edge's diagnostic target
    /// string is built: the deadlock-cycle alarm prints them, the
    /// transitive-holder walk reads only owners, so the per-pick
    /// scoped build (`transitive_edges`, via shared
    /// `resolve_deadlock_edge`) passes `false` and skips the
    /// per-edge formatting allocation (owners, keys and cycle/head
    /// resolution never read `target`).
    /// Object (handle) waits likewise skip their probe snapshot
    /// below: an `Objects` probe answers only `Ready`/`NotReady`,
    /// neither of which contributes an edge (`probe_has_edge` is
    /// false and the match arm is `_ => None`), so skipping it —
    /// and its per-object `try_lock` — leaves the returned map,
    /// the edged gate and every chain/head built from them
    /// unchanged.
    fn deadlock_edges(
        &self,
        memory: &GuestMemory,
        targets: bool,
        now: u64,
    ) -> std::collections::BTreeMap<u32, DeadlockEdge> {
        // What each blocked thread waits on, plus the live thread ids
        // an owner candidate must belong to.
        let (live, waits) = {
            let table = self.state.threads.lock().expect("guest thread table");
            let mut waits: Vec<(u32, EdgeWait)> = Vec::new();
            let mut has_edged = false;
            for (&id, thread) in &table.threads {
                if thread.suspend != 0 || !matches!(thread.run, RunState::Blocked(_)) {
                    continue;
                }
                // Object waits contribute no edge (see the doc
                // comment): skip their snapshot and its per-object
                // try_lock, which is exactly the `_ => None` arm
                // with `probe_has_edge == false` for this waiter.
                if table.wait_is_object_wait(id) {
                    continue;
                }
                let probe = table.wait_probe_snapshot(id, now);
                has_edged |= probe_has_edge(&probe);
                if let Some(wait) = edge_wait_from_probe(probe) {
                    waits.push((id, wait));
                }
            }
            // The live-id set exists only for the owner cross-check
            // below, which runs only when some wait can contribute an
            // edge: with no edged probe kind (`probe_has_edge`) the set
            // — and the whole owner/mirror build after it — is skipped
            // and the empty map is returned, exactly what the ungated
            // build produced for such a blocked set.
            let live: std::collections::BTreeSet<u32> = if has_edged {
                table.threads.keys().copied().collect()
            } else {
                std::collections::BTreeSet::new()
            };
            (live, waits)
        };
        if waits.is_empty() {
            return std::collections::BTreeMap::new();
        }
        let mut edges = std::collections::BTreeMap::new();
        for (waiter, wait) in waits {
            if let Some(edge) = self.resolve_deadlock_edge(memory, targets, &wait)
                && edge.owner != waiter
                && live.contains(&edge.owner)
            {
                edges.insert(waiter, edge);
            }
        }
        edges
    }

    /// Resolve one waiter's owner edge (the match arm body the full
    /// build originally inlined): host record / accessor first, then
    /// the guest `OwningThread` mirror word at
    /// `lock + DEADLOCK_CS_OWNER_OFFSET` when readable and in
    /// thread-id range. The caller applies the
    /// owner-is-live-and-not-the-waiter filter before inserting.
    /// `targets` selects the diagnostic target string, as in
    /// `deadlock_edges`; the per-pick path passes `false`.
    fn resolve_deadlock_edge(
        &self,
        memory: &GuestMemory,
        targets: bool,
        wait: &EdgeWait,
    ) -> Option<DeadlockEdge> {
        // Owner named by the guest `OwningThread` mirror word, when
        // readable and in thread-id range. Shared by the section
        // and condition arms.
        let mirror_owner = |lock: u64| -> Option<u32> {
            let owner_word = memory
                .read_u64(lock.saturating_add(DEADLOCK_CS_OWNER_OFFSET))
                .ok()?;
            if owner_word == 0 || owner_word > u64::from(u32::MAX) {
                return None;
            }
            Some(owner_word as u32)
        };
        match *wait {
            EdgeWait::Section { lock, teb } => {
                // Host record first: only a genuinely contended
                // section (not free, not already this waiter's)
                // can be part of a waits-for edge. The mirror then
                // names the owner; a free or unreadable section
                // contributes no edge.
                if crate::services::section_owner_is_free(&self.state, lock, teb) {
                    None
                } else {
                    mirror_owner(lock).map(|owner| DeadlockEdge {
                        owner,
                        target: if targets {
                            format!("section@{lock:#x}")
                        } else {
                            String::new()
                        },
                    })
                }
            }
            EdgeWait::Condition {
                variable,
                lock,
                teb,
            } => {
                // The sleeper must reacquire its associated lock
                // after wakeup, so it waits on that lock's owner.
                // Only the section case is resolvable here, and
                // only when host record, mirror, and the
                // `section_owner_thread` accessor all agree — an
                // SRW lock address is unknown to the section table
                // (accessor `None`), so SRW condition sleeps
                // contribute no edge rather than a guessed one.
                if crate::services::section_owner_is_free(&self.state, lock, teb) {
                    None
                } else if let Some(owner) = mirror_owner(lock)
                    && crate::services::section_owner_thread(&self.state, lock) == Some(owner)
                {
                    Some(DeadlockEdge {
                        owner,
                        target: if targets {
                            format!("condition@{variable:#x}/section@{lock:#x}")
                        } else {
                            String::new()
                        },
                    })
                } else {
                    None
                }
            }
            EdgeWait::InitOnce { once } => {
                crate::services::init_once_owner(&self.state, once).map(|owner| DeadlockEdge {
                    owner,
                    target: if targets {
                        format!("initonce@{once:#x}")
                    } else {
                        String::new()
                    },
                })
            }
        }
    }

    /// Observe the current waits-for edges once and print the one-shot
    /// `[xenora-deadlock-cycle]` line when a cycle episode fires.
    /// Diagnostic only: no lock is taken from any thread and no
    /// scheduling decision reads the result.
    fn observe_deadlock_cycle(&self, memory: &GuestMemory, phase: &str, immediate: bool, now: u64) {
        // Diagnostic path: target strings are printed, so build them.
        let edges = self.deadlock_edges(memory, true, now);
        let summary = self
            .deadlock_cycle
            .lock()
            .expect("deadlock cycle")
            .observe(&edges, immediate);
        if let Some(summary) = summary {
            let waits = summary
                .waits
                .iter()
                .map(|(waiter, owner, target)| format!("{waiter}->{owner}({target})"))
                .collect::<Vec<_>>()
                .join(",");
            eprintln!(
                "[xenora-deadlock-cycle] phase={phase} snapshots={} threads={:?} waits=[{waits}] qpc={}",
                summary.snapshots,
                summary.threads,
                self.state.clock.performance_count(),
            );
        }
    }

    /// Whether `turn` should pay a full `wake` pass this turn (see
    /// `wake_gate_open` for the pure decision). Forced passes (no
    /// ready thread: the last chance before `idle`) always run, as
    /// does the stall-breaker's periodic turn when enabled, matching
    /// the cadence inside `wake`. Otherwise the pass runs only when a
    /// signal moved the wake generation since the last full pass (any
    /// service/pump signal since then bumps it, and
    /// `note_signal_if_requested` folds a pending switch flag in
    /// first, exactly as `wake` itself did), when a pump recorded a
    /// signal-completed waiter for front priority, when a cached
    /// wait deadline has come due, or on a cached waiter's staggered
    /// probe turn (plus the periodic safety valve in `wake_gate_open`
    /// for waiters the cache has never seen). A closed gate therefore
    /// means every candidate the full pass would have collected is
    /// one its own eligibility checks would skip this turn anyway:
    /// generation-due retries need a generation move, deadline
    /// retries need a due deadline, and the only remaining dispatch
    /// path without either is a probe-ready wait, which the
    /// un-gated pass only ever confirms on the staggered probe turn
    /// (or, for the unstaggered event probe, after a signal — and a
    /// signal that readies an event wait bumps the generation, while
    /// a rate-limited generation-due candidate is confirmed by
    /// `probe_wait_ready` inside the pass the generation move opens).
    /// Signal and deadline semantics are otherwise untouched: the
    /// pass that runs is the existing one, unchanged.
    fn wake_pass_due(&self, turns: usize, forced: bool, now: u64) -> bool {
        if forced || (self.stall_breaker_enabled && turns % 256 == 0) {
            return true;
        }
        self.note_signal_if_requested();
        if !self
            .wake_front_inserted
            .lock()
            .expect("wake front-inserted")
            .is_empty()
        {
            return true;
        }
        let generation = self.state.hooks.wake_generation();
        let cache = self.wake_gate_cache.lock().expect("wake gate cache");
        let open = wake_gate_open(
            cache.generation,
            generation,
            cache.next_deadline,
            now,
            turns,
            cache.probe_mask,
        );
        drop(cache);
        if !open {
            return false;
        }
        // Coalesce: a burst of signals (each bumping the generation) would
        // otherwise pay a full waiter scan per turn. Delaying a
        // generation-driven pass by at most this many turns is bounded;
        // forced passes and the stall-breaker cadence returned above.
        let last = self
            .last_wake_pass_turn
            .load(std::sync::atomic::Ordering::Relaxed);
        if turns.saturating_sub(last) < WAKE_PASS_MIN_INTERVAL {
            return false;
        }
        self.last_wake_pass_turn
            .store(turns, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// Refresh the wake-gate cache from a full `blocked` build: the
    /// generation the pass started at, every blocked id it saw
    /// (suspended included, so a resumed waiter's probe turn still
    /// opens the gate), and the earliest pending wait deadline.
    /// Called only from `blocked`, after its table lock has dropped.
    fn note_wake_gate_snapshot(
        &self,
        blocked_ids: Vec<u32>,
        next_deadline: Option<u64>,
        generation: u64,
    ) {
        let mut cache = self.wake_gate_cache.lock().expect("wake gate cache");
        cache.generation = Some(generation);
        cache.probe_mask = blocked_ids.iter().fold(0u32, |mask, &id| {
            mask | (1u32 << (id % WAKE_PROBE_STAGGER_TURNS as u32))
        });
        cache.next_deadline = next_deadline;
    }

    fn wake(
        &self,
        engine: &mut SliceEngine<'_>,
        memory: &mut GuestMemory,
        main_id: u32,
        budget: usize,
        report: &mut ScheduleReport,
        forced: bool,
        now: u64,
        notifying: bool,
    ) -> Option<Outcome> {
        // Cost-split evidence with `scheduler_turn`/`pump_graphics`:
        // this pass runs only on gate-open turns now (see
        // `wake_pass_due`), and the signpost is trace-gated like the
        // others, so it costs one bool check when tracing is off.
        let _signpost = SchedulerSignpost::begin(self.cix_trace, c"wake_pass");
        // Pumps ahead of this pass signal through the same hooks flag.
        self.note_signal_if_requested();
        // Waiters a pump signal completed and `turn` (or the settle
        // pump) recorded in `wake_front_inserted` before this pass:
        // peeked, not drained — `next_ready` owns the drain, and a
        // recorded waiter this pass completes is front-inserted into
        // the ready queue below. A recorded candidate dispatches
        // regardless of stagger turn, event-probe budget, or the
        // 32-turn retry throttle (see `wake_probe_ready_with_signal`):
        // its signal is already landing, and deferring the retry is
        // exactly how a spinner slice consumes it first.
        let signal_recorded_front: Vec<u32> = self
            .wake_front_inserted
            .lock()
            .expect("wake front-inserted")
            .clone();
        // Forced pass (no thread ready, immediately before `idle` may
        // declare deadlock): a waits-for cycle among blocked threads
        // can never be woken, so observe it now, once per episode,
        // instead of only from the periodic snapshot. Diagnostic only.
        if forced {
            self.observe_deadlock_cycle(memory, "wake-forced", true, now);
        }
        // Stall-breaker: recover lost futex-semaphore releases for
        // waiters parked past the stall bound (see
        // `force_longparked_semaphore_tokens`). Periodic here, and
        // always on the forced pass, before candidates are collected
        // so a recovered waiter joins this pass.
        if forced || report.turns % 256 == 0 {
            self.force_longparked_semaphore_tokens(report.turns, memory);
        }
        loop {
            let (candidates, deadline_due) = self.blocked(report, now);
            // A thread parked on a host worker must not be retried here: its
            // CPU is held by that worker, so `take_thread` would report it
            // ended. The worker's wake puts it back on the ready queue.
            // A thread parked on a host worker must not be retried here: its
            // CPU is held by that worker, so `take_thread` would report it
            // ended. Only the concurrent executor has host workers, and the
            // word park is unconditional there, so the parked set (not the
            // opt-in object-park switch) decides.
            let mut candidates: Vec<(u64, u32)> = if self.concurrent {
                let parked = self.host_parked.lock().expect("host parked");
                if parked.is_empty() {
                    candidates
                } else {
                    candidates
                        .into_iter()
                        .filter(|(_, id)| !parked.contains(id))
                        .collect()
                }
            } else {
                candidates
            };
            if notifying {
                // A second DLL notification may not start while one is in
                // flight (`begin_thread_notification` refuses it and
                // `take_thread` turns that refusal into an ABI fault): keep
                // only threads that have already consumed their attach
                // cutoff (mid-notification ones have) or never need one.
                let table = self.state.threads.lock().expect("guest thread table");
                candidates.retain(|&(_, id)| {
                    table
                        .threads
                        .get(&id)
                        .is_none_or(|thread| thread.attach_cutoff.is_none())
                });
            }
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
            // Bounded futex-manager recheck snapshot (opt-in): the first
            // `FUTEX_RECHECK_INLINE` candidates are enough because the
            // candidates are oldest-first and the recheck is a safety
            // valve, not a dispatch path. No allocation on this leg.
            let mut inline_recheck: [Option<FutexRecheck>; FUTEX_RECHECK_INLINE] =
                [None; FUTEX_RECHECK_INLINE];
            // With no blocked candidates both retain locks are skipped
            // outright (the common case while everything runs): stale
            // entries simply survive until the next non-empty pass
            // retains them away. The dispatch-turn snapshot rides the
            // same pass as the last-tried snapshot, so the per-candidate
            // loop below never re-locks the dispatch map; a candidate's
            // entry can only change when that candidate itself is
            // dispatched, after its decision (same reasoning as above).
            if !candidates.is_empty() {
                // One candidate-id set for both retains below: the
                // previous per-entry `candidates.iter().any(...)` made
                // each retain quadratic in the blocked count, which a
                // many-waiter pass paid on top of its probe costs.
                // Set membership is the same predicate, so the retained
                // maps (and every retry decision reading them) are
                // identical.
                let candidate_ids: std::collections::BTreeSet<u32> =
                    candidates.iter().map(|&(_, id)| id).collect();
                {
                    let mut tried = self.wake_last_tried.lock().expect("wake generations");
                    tried.retain(|id, _| candidate_ids.contains(id));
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
                    dispatch.retain(|id, _| candidate_ids.contains(id));
                    for (index, &(_, id)) in candidates.iter().enumerate() {
                        let last_dispatch = dispatch.get(&id).copied();
                        if index < INLINE_TRIED {
                            inline_dispatch[index] = last_dispatch;
                        } else {
                            spilled_dispatch.push(last_dispatch);
                        }
                    }
                }
                if self.futex_recheck_enabled {
                    // Keyed by `(id, blocked sequence)`: retaining exactly
                    // the live candidates drops every episode that made
                    // progress (the sequence is new on the next park). The
                    // predicate is quadratic over a map that only holds
                    // classified futex waiters, avoiding another per-pass
                    // allocation.
                    let mut rechecks = self.futex_rechecks.lock().expect("futex rechecks");
                    rechecks.retain(|&(id, sequence), _| {
                        candidates
                            .iter()
                            .any(|&(queued, queued_id)| queued_id == id && queued == sequence)
                    });
                    for (index, &(sequence, id)) in candidates.iter().enumerate() {
                        if index >= FUTEX_RECHECK_INLINE {
                            break;
                        }
                        inline_recheck[index] = rechecks.get(&(id, sequence)).copied();
                    }
                }
            }
            let mut ended = false;
            // Wake-completed waiters front-inserted this pass (see the
            // Preempted arm): the count is their insertion index, so
            // same-pass completions keep oldest-waiter-first order at
            // the front of the ready queue.
            let mut front_inserted = 0usize;
            for (index, &(sequence, id)) in candidates.iter().enumerate() {
                if report.instructions >= budget {
                    return None;
                }
                let generation = self.state.hooks.wake_generation();
                // Stagger probes across turns: an unstaggered probe per
                // candidate per turn measurably slows bulk execution
                // (lock + guest-memory reads), while a satisfiable wait
                // stays satisfiable until probed within a few turns.
                let probe_turn =
                    report.turns.wrapping_add(id as usize) % WAKE_PROBE_STAGGER_TURNS == 0;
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
                // was meant to wake. So a rate-limited candidate's
                // actual pending readiness is probe-confirmed first; a
                // ready wait bypasses the throttle and takes the usual
                // 1-instruction retry, whose resume predicate stays
                // authoritative. The confirmation probe is not
                // staggered here (promptness is the point) and runs only
                // for rate-limited candidates, never for every candidate
                // every turn — generalized below past the generation-due
                // case to any rate-limited candidate (see the
                // `probe_confirmed` computation). Oldest-waiter order,
                // forced passes, suspended handling, budgets and the
                // notification exclusion below are all unchanged.
                let generation_due = wake_retry_due(last_tried, generation, forced);
                // Probe-ready, two tiers: the unstaggered event probe
                // (a single-object INFINITE wait whose object is ready
                // right now) bypasses both the stagger and an unrelated
                // due deadline; the ordinary probe keeps the stagger
                // and the deadline gate for every other wait shape.
                let staggered_ready = !forced
                    && !generation_due
                    && probe_turn
                    && self.probe_wait_ready(memory, id, now);
                // The event probe is unstaggered by design (see
                // `event_wait_ready`), but bounded per pass (see
                // `wake_event_probe_due`): post-opening pool-exhaustion
                // pollers can park many waiters, and probing all of them
                // every pass steals the turns that free the pool.
                let event_ready = !forced
                    && !generation_due
                    && wake_event_probe_due(index, candidates.len(), report.turns)
                    && self.event_wait_ready(id, now);
                let probe_ready = wake_probe_ready_with_signal(
                    wake_probe_ready(
                        forced,
                        generation_due,
                        deadline_due,
                        probe_turn,
                        staggered_ready,
                        event_ready,
                    ),
                    signal_recorded_front.contains(&id),
                );
                let rate_limited = wake_retry_rate_limited(last_dispatch, report.turns);
                // Bounded futex-manager recheck (opt-in): classify the
                // waiter's stack once, then hand it a spurious post-wait
                // re-CAS every `FUTEX_RECHECK_MIN_TURNS` turns, capped per
                // park episode. The wait resumes as satisfied without
                // consuming a semaphore count (`note_word_woken`), so the
                // guest loop re-CASes its lock word and re-parks when it is
                // still held. A park that makes progress gets a new blocked
                // sequence, and the next pass's retain drops the old entry.
                let mut recheck = if index < FUTEX_RECHECK_INLINE {
                    inline_recheck[index]
                } else {
                    None
                };
                if let Some(state) = recheck.as_mut()
                    && state.futex.is_none()
                    && report.turns.saturating_sub(state.last_turn) >= FUTEX_RECHECK_MIN_TURNS
                {
                    let futex = {
                        let table = self.state.threads.lock().expect("guest thread table");
                        table.wait_stack_references_futex_manager_wait(memory, id)
                    };
                    futex_recheck_classified(state, report.turns, futex);
                    self.store_futex_recheck(id, sequence, *state);
                    if !futex {
                        recheck = None;
                    }
                }
                let futex_recheck = recheck
                    .is_some_and(|state| futex_recheck_due(state, report.turns, rate_limited));
                // Generalized probe-confirmed bypass: a rate-limited
                // candidate whose actual pending wait probes ready is
                // dispatched this pass whether or not the wake
                // generation moved (or an unrelated deadline is due).
                // The generation-due-only confirmation this generalizes
                // left a waiter that was signaled while probe-staggered
                // (its last refused retry already sampled the current
                // generation, so `generation_due` is false) suppressed
                // for the rest of its 32-turn window — and, when a
                // spinner kept consuming or resetting the auto-reset
                // signal first, indefinitely. The probe is unstaggered
                // by design here but runs only for rate-limited
                // candidates (dispatched within the last
                // `WAKE_RETRY_MIN_TURNS` turns), never for every
                // candidate every pass; a not-ready probe changes
                // nothing, and a ready probe only earns the usual
                // 1-instruction retry, whose resume predicate stays
                // authoritative (finite waits dispatch here only when
                // the snapshot itself says ready — object satisfied or
                // deadline expired — never on age alone from here).
                let probed_ready = !forced
                    && !probe_ready
                    && rate_limited
                    && self.probe_wait_ready(memory, id, now);
                let probe_confirmed = wake_probe_ready_confirmed(rate_limited, probed_ready);
                let probe_ready = probe_ready || probe_confirmed;
                if !wake_candidate_eligible(forced, generation_due, deadline_due, probe_ready)
                    && !futex_recheck
                {
                    continue;
                }
                // Retained as `wake_may_dispatch`'s generation-due leg:
                // a generalized confirmation already folded into
                // `probe_ready` above dispatches through that tier, so
                // this only restates the same probe for the pure
                // predicate — no second probe is paid.
                let confirmed_ready = probe_confirmed && generation_due;
                if !wake_may_dispatch(
                    self.thread_suspended(id),
                    forced,
                    probe_ready || futex_recheck,
                    generation_due,
                    confirmed_ready,
                    rate_limited,
                ) {
                    continue;
                }
                self.note_wake_dispatched(id, report.turns);
                if futex_recheck && let Some(state) = recheck {
                    // Hand the waiter its post-wait recheck. A word wake is
                    // only a hint, and events.rs deliberately discards it for
                    // a semaphore wait: the guest's wait wrapper unregisters
                    // its futex slot on any return, so completing on the word
                    // alone frees a slot the word still names (the recorded
                    // livelock). For a single-object semaphore park, transfer
                    // a real permit instead; the guest loop still re-CASes and
                    // re-parks if its lock word is held. Ring-ticket and
                    // mutex-acquire waiters proceed on wake without that
                    // recheck, so they never receive a fabricated token and
                    // keep the word-wake path. Bounded by `FUTEX_RECHECK_MAX`.
                    let permit = {
                        let table = self.state.threads.lock().expect("guest thread table");
                        if table.wait_stack_references_ring_ticket(memory, id)
                            || table.wait_stack_references_mutex_acquire(memory, id)
                        {
                            false
                        } else {
                            table.force_semaphore_token_for_id(&self.state, id)
                        }
                    };
                    if !permit {
                        self.state.note_word_woken(state.teb);
                    }
                    let mut dispatched = state;
                    futex_recheck_dispatched(&mut dispatched, report.turns);
                    self.store_futex_recheck(id, sequence, dispatched);
                }
                // Object waits consume their state inside the service, so
                // the waiter has no lock word to recheck: it can queue at
                // the back and let the releaser finish its turn. Guest-lock
                // waits (section, SRW, condition) keep the front insertion.
                // A futex recheck is a guest-lock shape by construction: it
                // must run its re-CAS before the holder re-acquires.
                let object_wait = !futex_recheck && {
                    let table = self.state.threads.lock().expect("guest thread table");
                    table.wait_is_object(id)
                };
                let generation_before = self.state.hooks.wake_generation();
                let stop = self.run_thread(engine, memory, id, main_id, 1, report, true);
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
                        self.note_wake_tried(id, generation_before);
                        // Mapping-lock/futex-manager waiters: the guest's
                        // LeaveCS positive-word branch deliberately leaves the
                        // semaphore unposted and relies on the waiter's
                        // recheck on another core. Arm a Mach ULW watch on the
                        // futex word so the guest's own release store wakes
                        // this waiter for that recheck (the same word-wake the
                        // stall breaker uses, now on the release path instead
                        // of a fabricated token). The stack classification is
                        // the safety gate (the waiter re-CASes its lock word
                        // after a wake), not a scheduler mode switch.
                        let futex_wait = {
                            let table = self.state.threads.lock().expect("guest thread table");
                            table.wait_stack_references_futex_manager_wait(memory, id)
                        };
                        if futex_wait {
                            self.arm_word_wake(memory, id);
                        }
                    }
                    Stop::Ended => {
                        self.clear_spin(id);
                        self.clear_blocked_since(id);
                        self.clear_cix_steps(id);
                        self.clear_sleep_coalesce(id);
                        ended = true;
                        self.bump_wake_generation();
                    }
                    Stop::Notification | Stop::Preempted { .. } => {
                        self.clear_blocked_since(id);
                        self.clear_sleep_coalesce(id);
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
                                let mut recorded = self
                                    .wake_front_inserted
                                    .lock()
                                    .expect("wake front-inserted");
                                front_inserted_push(&mut recorded, id);
                                return None;
                            }
                            // Front-insert completed waiters ahead of the
                            // threads already queued (the signaler foremost,
                            // front-requeued after its signaling slice), in
                            // oldest-waiter order within this pass. The
                            // 1-instruction retry only consumed the signal;
                            // the waiter's post-wait guest code — for a
                            // guest lock, the lock-word recheck — is what
                            // acquires it, and it must run on the very next
                            // pick (this same `turn`, after `wake`) before
                            // the signaler or a spinner slice re-acquires
                            // the just-freed lock. Queued at the back, the
                            // woken waiter deterministically loses that
                            // race every cycle: signal consumed, lock
                            // retaken, waiter re-parked INFINITE. This is
                            // the cooperative equivalent of the reference
                            // model's host-thread wake, where the awakened
                            // thread runs its recheck on its own core while
                            // the holder is still finishing its release.
                            // An object waiter (above) has nothing to
                            // recheck, so it queues normally instead.
                            if object_wait {
                                table.queue.push_back(id);
                                continue;
                            }
                            table.queue.insert(front_inserted, id);
                            front_inserted += 1;
                            // Record for the immediate pick's front-woken
                            // priority (see `next_ready`/`pick_ready`): the
                            // releaser boost must not let the just-signaled
                            // holder re-acquire this waiter's lock before
                            // its recheck runs. Deduplicated: a waiter
                            // already recorded from its pump signal
                            // (`note_signal_completed_waiters`) keeps its
                            // single, earlier front entry.
                            let mut recorded = self
                                .wake_front_inserted
                                .lock()
                                .expect("wake front-inserted");
                            front_inserted_push(&mut recorded, id);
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
    fn blocked(&self, report: &mut ScheduleReport, now: u64) -> (Vec<(u64, u32)>, bool) {
        // Capture the generation before observing blocked threads.
        // Concurrent notifications must invalidate this snapshot.
        let snapshot_generation = self.state.hooks.wake_generation();
        // Snapshot under the table lock first: which blocked threads are
        // unexpired finite sleeps (`cix_defer_sleep`), and whether any
        // other thread is queued ready (the coalescing gate below).
        // The sleep-coalesce park map is only touched after this lock
        // drops, keeping it a leaf lock.
        let (entries, deadline_due, another_ready, next_deadline, all_blocked) = {
            let table = self.state.threads.lock().expect("guest thread table");
            report.peak_threads = report.peak_threads.max(table.threads.len());
            let next_deadline = table.next_deadline();
            let deadline_due = next_deadline.is_some_and(|d| d <= now);
            // Queued-and-runnable, mirroring `has_ready` (and therefore
            // `wake`'s forced flag): the extension is active exactly
            // while a ready thread exists for `next_ready` to pick.
            let another_ready = table.queue.iter().any(|id| {
                table
                    .threads
                    .get(id)
                    .is_some_and(|thread| thread.suspend == 0)
            });
            // `(sequence, id, unexpired finite sleep)` for the
            // candidates, plus every blocked id regardless of
            // suspension for the wake-gate cache (a waiter suspended
            // at this build and resumed later must still open the
            // gate on its probe turn; `all_blocked` is only ever read
            // by the gate, never dispatched from).
            let mut entries: Vec<(u64, u32, bool)> = Vec::new();
            let mut all_blocked: Vec<u32> = Vec::new();
            for (&id, thread) in &table.threads {
                let RunState::Blocked(sequence) = thread.run else {
                    continue;
                };
                all_blocked.push(id);
                if thread.suspend == 0 {
                    entries.push((
                        sequence,
                        id,
                        self.cix_coalesce && table.cix_defer_sleep(id, now),
                    ));
                }
            }
            (
                entries,
                deadline_due,
                another_ready,
                next_deadline,
                all_blocked,
            )
        };
        if !self.cix_coalesce {
            // Unchanged pre-coalescing candidate set (`sleep_not_due` is
            // gated on `cix_coalesce` above, so it is false throughout)
            // and no park-map lock is taken on this path.
            let mut blocked: Vec<(u64, u32)> = entries
                .into_iter()
                .map(|(sequence, id, _)| (sequence, id))
                .collect();
            blocked.sort_unstable();
            self.note_wake_gate_snapshot(all_blocked, next_deadline, snapshot_generation);
            return (blocked, deadline_due);
        }
        let mut parks = self
            .sleep_coalesce_park
            .lock()
            .expect("sleep coalesce parks");
        // Backstop retain: a thread that left Blocked by any path other
        // than `wake`'s completion arms (services-side transitions)
        // drops its park tick so its next sleep starts fresh.
        // Set membership instead of a per-entry scan of `entries`
        // (quadratic in the blocked count on many-waiter passes);
        // the retained set is identical.
        if !parks.is_empty() {
            let live: std::collections::BTreeSet<u32> = entries
                .iter()
                .map(|&(_, blocked_id, _)| blocked_id)
                .collect();
            parks.retain(|id, _| live.contains(id));
        }
        let mut blocked: Vec<(u64, u32)> = Vec::with_capacity(entries.len());
        for (sequence, id, sleep_not_due) in entries {
            if sleep_not_due {
                observe_sleep_park(&mut parks, id, now);
            }
            // Excluded while the sleep itself is unexpired (the original
            // `cix_defer_sleep` rule), and — only while another thread
            // is ready — until the coalesced wake tick past it (see
            // `sleep_coalesce_defer`). With nobody ready the extension
            // lapses, so `idle` still advances straight to the original
            // deadline and the forced wake dispatches exactly on it.
            if !sleep_not_due
                && !sleep_coalesce_defer(parks.get(&id).copied(), now, another_ready, true)
            {
                blocked.push((sequence, id));
            }
        }
        drop(parks);
        blocked.sort_unstable();
        self.note_wake_gate_snapshot(all_blocked, next_deadline, snapshot_generation);
        (blocked, deadline_due)
    }

    /// Nothing can run: advance to the next deadline or stop.
    fn idle(&self, now: u64) -> Turn {
        let table = self.state.threads.lock().expect("guest thread table");
        if table.threads.is_empty() {
            return Turn::Stop(Outcome::AllThreadsExited);
        }
        let thread_deadline = table.next_deadline();
        drop(table);
        // The turn's one clock read, taken before the (possibly contended)
        // thread-table lock above and the leaf service locks below, so it is
        // at most their scan time early: `remaining` can only err toward a
        // longer sleep by that amount, and every wake site still bumps the
        // generation to end the park early.
        // A blocked guest can be woken by an audio callback, even if its own
        // wait has no deadline. The audio clock uses the same injected clock.
        // Same evaluation order as the former chain (thread, audio, gdk,
        // threadpool); the bindings let the diagnostic name the earliest
        // source without changing which value wins the `min`.
        let audio_deadline = self.state.audio_deadline(now);
        let gdk_deadline = crate::services::gdk_queue::serialized_deadline(&self.state, now);
        let threadpool_deadline = crate::services::threadpool::legacy_deadline(&self.state, now);
        trace_idle_deadline(
            &[
                ("thread", thread_deadline),
                ("audio", audio_deadline),
                ("gdk", gdk_deadline),
                ("threadpool", threadpool_deadline),
            ],
            now,
        );
        if let Some(deadline) = thread_deadline
            .into_iter()
            .chain(audio_deadline)
            .chain(gdk_deadline)
            .chain(threadpool_deadline)
            .min()
        {
            let remaining = deadline.saturating_sub(now);
            // Sleep exactly to the deadline. A floor that rounded a short
            // wait up to 100 µs advanced the clock past the deadline, which
            // a continued run observes as the rest of its sleep being lost
            // (the scheduler resumes it late). Waking early is already free:
            // every wake site bumps the generation.
            let park_ticks = remaining;
            // Hybrid (`XENORA_THREADS=host`): wait on the generation-counted
            // parker, so any guest signal returns the idle loop at once
            // instead of after the full sleep. The deadline stays the same
            // upper bound (100-ns ticks).
            if park_ticks > 0 {
                match self.state.hooks.parker() {
                    Some(parker) => {
                        // The parker compares against its own wake counter,
                        // not the service wake generation: the two are
                        // independent atomics and differ by every signal
                        // made before the parker was attached, so passing
                        // the service generation would make every park
                        // return at once (a busy idle loop).
                        let generation = parker.generation();
                        parker.park_for(
                            generation,
                            Some(std::time::Duration::from_nanos(
                                park_ticks.saturating_mul(100),
                            )),
                        );
                    }
                    None => self.state.clock.sleep(park_ticks),
                }
            }
            // No generation bump on a plain timeout: time passing is
            // already visible through the cached deadline (`wake_pass_due`)
            // and the pump probes, while a bump wakes every parked worker
            // even though no wait state changed. A real signal bumps the
            // generation at its own site.
            return Turn::Continue;
        }
        // A parked host worker is not a deadlock: it is blocked on a wait a
        // release can still satisfy. Wait on the wake generation (the parker
        // is attached in concurrent mode) instead of declaring deadlock, and
        // let the next turn drain whatever it woke. The timeout is a
        // backstop; the release path is the wake. The parked set decides,
        // not the opt-in object-park switch: word parks are unconditional.
        if !self.host_parked.lock().expect("host parked").is_empty() {
            // `host_parked` is only populated by the wave path, which runs
            // only in the concurrent executor, and `Scheduler::new` attaches
            // the parker for that executor: this is always `Some`.
            let parker = self
                .state
                .hooks
                .parker()
                .expect("concurrent executor attaches the host parker");
            // Same counter rule as the deadline park above: the
            // parker's own generation, never the service one.
            let generation = parker.generation();
            parker.park_for(generation, Some(std::time::Duration::from_millis(10)));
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
        retry: bool,
    ) -> Stop {
        // Preserve the reason: a refused DLL notification is a fault that the
        // caller must report, not a silent "thread ended" (which would leave
        // the thread Ready, CPU restored, and out of every queue).
        let mut cpu = match self.take_thread(memory, engine.imports(), id) {
            Ok(cpu) => cpu,
            Err(stop) => return stop,
        };
        // Diagnostic only (`XENORA_GUEST_RIP_HIST=1`): attribute the busy core
        // to guest RIPs instead of host scheduler frames, with RDI beside each
        // RIP (a spin's lock address) and the return address on the guest stack
        // (the caller of a shared helper). Off by default; the stack read runs
        // only for a sampled pick.
        note_guest_rip_sample(cpu.rip, cpu.get(crate::cpu::Register::Rdi), || {
            memory
                .read_u64(cpu.get(crate::cpu::Register::Rsp))
                .unwrap_or(0)
        });
        // Hybrid (`XENORA_THREADS=host`): the slice runs on a persistent
        // host worker while this thread waits for it. Guest semantics are
        // unchanged - exactly one thread touches the engine, memory and
        // CPU at a time - and the completion is received before anything
        // below reuses them.
        let hosted = threads_are_hosted();
        // Concurrent executor, cooperative phase (`XENORA_THREADS=
        // concurrent`): each guest thread other than the main thread runs
        // its slice on its own DBT engine, minted from the main engine's
        // shared arenas and caches on first dispatch. The engine is taken
        // out of the map for the slice so no scheduler lock is held across
        // guest execution; it goes back afterwards (entries are kept for
        // the run's lifetime, bounded by the peak thread count).
        let mut thread_engine = if self.concurrent && id != main_id {
            match &mut *engine {
                SliceEngine::Dbt(main) => {
                    let mut engines = self.thread_engines.lock().expect("thread engines");
                    Some(engines.remove(&id).unwrap_or_else(|| {
                        self.thread_engines_minted
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        main.sibling()
                    }))
                }
                SliceEngine::Interpreter { .. } => None,
            }
        } else {
            None
        };
        let result = if let Some(thread_engine) = thread_engine.as_mut() {
            crate::graphics::GraphicsContext::with_guest_write_epochs(
                &self.state.graphics,
                memory,
                |memory| {
                    thread_engine.run_slice(
                        &mut cpu,
                        crate::dbt::GuestAccess::Exclusive(memory),
                        limit,
                    )
                },
            )
        } else if hosted {
            let mut slot = self.host_worker.lock().expect("host slice worker");
            let worker = slot.get_or_insert_with(HostSliceWorker::new);
            worker.run(engine, memory, &mut cpu, &self.state.graphics, limit)
        } else {
            crate::graphics::GraphicsContext::with_guest_write_epochs(
                &self.state.graphics,
                memory,
                |memory| {
                    // The scheduler's own slice goes through the same
                    // shared/quiescence gate as a wave body when the engine
                    // can: a scoped direct body may then run a translated
                    // block only while this slice is not inside one, and this
                    // slice's service callouts still take the exclusive
                    // window. The interpreter has no shared handle (it needs
                    // `&mut`), so it keeps the exclusive path.
                    if let SliceEngine::Dbt(dbt) = engine {
                        match crate::dbt::GuestAccess::shared(memory) {
                            Ok(access) => dbt.run_slice(&mut cpu, access, limit),
                            Err(_retry) => ExecutionResult {
                                instructions_executed: 0,
                                final_state: cpu.clone(),
                                exit_reason: ExitReason::GuestYield,
                            },
                        }
                    } else {
                        engine.run_slice(&mut cpu, memory, limit)
                    }
                },
            )
        };
        if let Some(thread_engine) = thread_engine.take() {
            self.thread_engines
                .lock()
                .expect("thread engines")
                .insert(id, thread_engine);
        }
        self.finish_thread(
            engine.imports(),
            memory,
            id,
            main_id,
            cpu,
            result,
            report,
            retry,
        )
    }

    /// Count one more attach deferral for `id` and report whether it should
    /// still wait: `true` while fewer than [`ATTACH_DEFERRAL_LIMIT`] retries
    /// have been spent, `false` once the budget is gone (the caller then
    /// overlaps the in-flight notification instead of faulting).
    fn defer_attach(&self, id: u32) -> bool {
        let mut deferrals = self.attach_deferrals.lock().expect("attach deferrals");
        let spent = deferrals.entry(id).or_default();
        if *spent >= ATTACH_DEFERRAL_LIMIT {
            return false;
        }
        *spent += 1;
        true
    }

    /// Drop `id`'s spent deferral count: its attach started, or it ended.
    fn clear_attach_deferral(&self, id: u32) {
        self.attach_deferrals
            .lock()
            .expect("attach deferrals")
            .remove(&id);
    }

    /// Move the thread that owns the in-flight DLL notification to the front
    /// of the ready queue when it is queued and runnable. The caller holds the
    /// thread table. A deferring thread is never queued here, so this only
    /// reorders the owner's existing entry and never duplicates it.
    fn front_queue_notifying_owner(table: &mut crate::services::threads::ThreadTable) {
        let Some(owner) = table
            .threads
            .iter()
            .find(|(_, thread)| thread.notification.is_some())
            .map(|(&id, _)| id)
        else {
            return;
        };
        if !table
            .threads
            .get(&owner)
            .is_some_and(|thread| thread.suspend == 0)
        {
            return;
        }
        if let Some(position) = table.queue.iter().position(|&queued| queued == owner) {
            table.queue.remove(position);
            table.queue.push_front(owner);
        }
    }

    /// Take one guest thread's CPU out of the table for a slice and run the
    /// host-side pre-slice work: TLS attach notification, switch bookkeeping
    /// and the deferred Bink writeback drain. Fails closed with `Ended` when
    /// the thread no longer has a CPU.
    fn take_thread(
        &self,
        memory: &mut GuestMemory,
        imports: Option<&ImportRegistry>,
        id: u32,
    ) -> Result<CpuState, Stop> {
        let (mut cpu, attach_cutoff) = {
            let mut table = self.state.threads.lock().expect("guest thread table");
            let Some(thread) = table.threads.get_mut(&id) else {
                return Err(Stop::Ended);
            };
            let Some(cpu) = thread.cpu.take() else {
                return Err(Stop::Ended);
            };
            (cpu, thread.attach_cutoff.take())
        };
        let catalog = imports.map(|registry| registry.module_catalog.clone());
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
            // A DLL notification already in flight owns the catalog. Retry
            // this attach later for a bounded number of times so the owner
            // can finish first, then overlap it: the owner may be blocked on
            // work only this thread can run, so waiting forever would
            // livelock and refusing would fault an innocent attach.
            let begun = if modules.notifying() {
                if self.defer_attach(id) {
                    // The take is rolled back exactly like the refused-start
                    // path below, but the thread is reported Preempted instead
                    // of faulted: `apply_stop` requeues it once (it is not in
                    // the queue here), and the notifying owner moves to the
                    // front so its slice drains first.
                    let mut table = self.state.threads.lock().expect("guest thread table");
                    if let Some(thread) = table.threads.get_mut(&id) {
                        thread.cpu.get_or_insert(cpu);
                        thread.attach_cutoff.get_or_insert(cutoff);
                    }
                    Self::front_queue_notifying_owner(&mut table);
                    return Err(Stop::Preempted { front: false });
                }
                modules.begin_thread_notification_overlapping(Some(cutoff))
            } else {
                modules.begin_thread_notification(Some(cutoff))
            };
            match begun.and_then(|calls| notification_from_calls(calls, &mut cpu, memory, None)) {
                Ok(notification) => {
                    self.clear_attach_deferral(id);
                    notification
                }
                Err(reason) => {
                    // Roll the take back: nothing ran, so the CPU and the
                    // unconsumed attach cutoff still belong to the thread.
                    // Leaving them out of the table strands the thread Ready
                    // with no CPU and no host park to restore it (the shape
                    // the CIX bookkeeping invariant names), and a later pick
                    // of it would report Ended instead of retrying the attach.
                    let rip = cpu.rip;
                    let mut table = self.state.threads.lock().expect("guest thread table");
                    if let Some(thread) = table.threads.get_mut(&id) {
                        thread.cpu.get_or_insert(cpu);
                        thread.attach_cutoff.get_or_insert(cutoff);
                    }
                    return Err(Stop::Outcome(Outcome::Fault {
                        thread: id,
                        reason,
                        rip,
                    }));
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
        // Retry any writeback spans the previous slice's post-slice drain
        // deferred on graphics-lock contention (`try_lock` in
        // `drain_bink_writeback_spans` leaves them queued) BEFORE this
        // slice executes guest code — a PresentX later in this slice
        // then snapshots against the fed/bumped plane instead of the
        // pre-writeback backing. Cheap peek when the queue is empty.
        // Limit (documented, not fixed here): spans queued by a
        // writeback return *during* this slice still drain only at
        // slice end below, because PresentX is a host service executed
        // inside `run_slice`; closing that intra-slice case needs a
        // drain at the PresentX service entry (outside this file).
        let pre_bumped = crate::cpu::drain_bink_writeback_spans(&self.state.graphics, memory);
        if !pre_bumped.is_empty() {
            static BINK_PRE_DRAIN_LOGGED: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = BINK_PRE_DRAIN_LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 8 {
                eprintln!(
                    "[bink-writeback-drain] bumped_handles={} thread={id} (pre-slice drain #{})",
                    pre_bumped.len(),
                    n + 1
                );
            }
        }
        Ok(cpu)
    }

    /// Log once per (thread, lock) when a thread that is parking still owns a
    /// guest lock (see [`park_held_locks`]): the lock address, its recursion
    /// depth and the register or stack slot the address was found in.
    fn note_park_holding_lock(&self, memory: &GuestMemory, id: u32, cpu: &CpuState) {
        let locks = park_held_locks(memory, cpu);
        log_park_held_locks(memory, id, cpu, &locks);
    }

    /// Fast settle for a synthetic one-instruction wake retry that reached
    /// neither a notification, an exit nor a thread return: put the CPU back
    /// and classify the stop exactly as the full path does, while skipping
    /// the fixed post-slice work a single recheck cannot have changed (an
    /// empty Bink writeback queue, wait-site and park-holding-lock
    /// diagnostics, CIX counters). A pending switch flag is left set for the
    /// next full slice's note, and every wait registration is untouched.
    /// Returns the CPU back when the full path must run: queued Bink spans,
    /// tracing enabled, a notification or exit, or any reason other than a
    /// re-park or a completed instruction.
    fn finish_retry(
        &self,
        id: u32,
        main_id: u32,
        cpu: CpuState,
        result: &ExecutionResult,
        report: &mut ScheduleReport,
    ) -> Result<Stop, CpuState> {
        // Only the two shapes a 1-instruction retry produces: it re-parks,
        // or it completes the instruction and hits the slice limit. Every
        // other reason keeps the full path (notifications, exits, yields
        // with their switch-flag side effect, faults).
        let stop = match result.exit_reason {
            ExitReason::GuestBlocked => Stop::Blocked,
            ExitReason::StepLimitExceeded => Stop::Preempted { front: false },
            _ => return Err(cpu),
        };
        if id != main_id && cpu.rip == THREAD_RETURN {
            return Err(cpu);
        }
        // Queued spans still apply, through the full drain.
        if crate::cpu::bink_writeback_pending() {
            return Err(cpu);
        }
        // The CIX counters take their lock before the thread table in the
        // full path; keep that order by leaving trace runs on the full path.
        if self.cix_trace {
            return Err(cpu);
        }
        let mut table = self.state.threads.lock().expect("guest thread table");
        let Some(thread) = table.threads.get_mut(&id) else {
            return Err(cpu);
        };
        if thread.notification.is_some() || thread.exit.is_some() {
            return Err(cpu);
        }
        // Same charging as the full path: the stopping dispatch is not in
        // `instructions_executed`.
        let stopped = matches!(
            result.exit_reason,
            ExitReason::GuestYield
                | ExitReason::GuestBlocked
                | ExitReason::GuestThreadExited
                | ExitReason::CallbackReturned
                | ExitReason::PersistentCacheRejected
        );
        if id == main_id {
            report.main = cpu.clone();
        }
        thread.cpu = Some(cpu);
        report.instructions += result.instructions_executed + usize::from(stopped);
        Ok(stop)
    }

    /// Incremental wave fold: settle one completed slice while the wave's
    /// other slices still hold shared references into `memory`.
    ///
    /// It performs exactly the post-slice work that needs no exclusive
    /// memory view: the Bink writeback drain (a read-only span apply), signal
    /// sampling, the optional wait-site and park diagnostics, instruction
    /// accounting, and the thread-table hand-back with the ready/blocked
    /// transition. A completion whose post-slice work needs the exclusive
    /// view (a pending TLS notification, a thread exit, or a worker return)
    /// returns `None` before any side effect, and the serial `finish_thread`
    /// folds it once the wave is quiescent.
    fn finish_thread_shared(
        &self,
        memory: &GuestMemory,
        id: u32,
        main_id: u32,
        cpu: &CpuState,
        result: &ExecutionResult,
        report: &mut ScheduleReport,
    ) -> Option<Stop> {
        // Diagnostic scans below read guest memory directly; they belong to
        // the exclusive fold after the wave.
        if result.exit_reason == ExitReason::GuestBlocked
            && (self.cx_wait_trace || park_lock_trace_enabled())
        {
            return None;
        }
        // The Bink writeback drain reads guest memory too: with spans queued,
        // let the exclusive fold apply them once the wave is quiescent.
        if crate::cpu::bink_writeback_pending() {
            return None;
        }
        // Decide before any side effect: deferring after accounting would
        // charge the slice twice.
        {
            let table = self.state.threads.lock().expect("guest thread table");
            if let Some(thread) = table.threads.get(&id)
                && (thread.notification.is_some()
                    || thread.exit.is_some()
                    || (id != main_id && cpu.rip == THREAD_RETURN))
            {
                return None;
            }
        }
        let bumped = crate::cpu::drain_bink_writeback_spans(&self.state.graphics, memory);
        if !bumped.is_empty() {
            static BINK_DRAIN_LOGGED: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = BINK_DRAIN_LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 8 {
                eprintln!(
                    "[bink-writeback-drain] bumped_handles={} thread={id} (drain #{})",
                    bumped.len(),
                    n + 1
                );
            }
        }
        self.note_signal_if_requested();
        if result.exit_reason == ExitReason::GuestBlocked {
            trace_guest_block(memory, id, &cpu, None);
        }
        if self.cx_wait_trace && result.exit_reason == ExitReason::GuestBlocked {
            let rsp = cpu.get(Register::Rsp);
            let caller = memory.read_u64(rsp).ok();
            let rcx = cpu.get(Register::Rcx);
            let key = (id, cpu.rip, caller.unwrap_or(0), rcx);
            let mut sites = self.cx_wait_sites.lock().expect("CX sites");
            if sites.len() < 256 && sites.insert(key) {
                let stack: Vec<Option<u64>> = (0..48u64)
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
        // Same charging as `finish_thread`: the stopping dispatch is not in
        // `instructions_executed`.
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
        if park_lock_trace_enabled() && matches!(result.exit_reason, ExitReason::GuestBlocked) {
            self.note_park_holding_lock(memory, id, cpu);
        }
        let rip = cpu.rip;
        if id == main_id {
            report.main = cpu.clone();
        }
        {
            let mut table = self.state.threads.lock().expect("guest thread table");
            let Some(thread) = table.threads.get_mut(&id) else {
                return Some(Stop::Ended);
            };
            // A running sibling may have ended this thread or queued a
            // notification since the peek above: give the slice back to the
            // exclusive fold instead of charging it here.
            if thread.notification.is_some() || thread.exit.is_some() {
                drop(table);
                report.instructions -= consumed;
                if self.cix_trace {
                    let mut steps = self.cix_steps.lock().expect("CIX counters");
                    if let Some(count) = steps.get_mut(&id) {
                        *count = count.saturating_sub(consumed);
                    }
                }
                return None;
            }
            thread.cpu = Some(cpu.clone());
        }
        Some(match result.exit_reason {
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
        })
    }

    /// Fold one finished guest slice back into the thread table and map it to
    /// a [`Stop`]: TLS notification sequencing, thread exit and FLS cleanup,
    /// the slice's instruction accounting, and the final exit-reason class.
    #[allow(clippy::too_many_arguments)]
    fn finish_thread(
        &self,
        imports: Option<&ImportRegistry>,
        memory: &mut GuestMemory,
        id: u32,
        main_id: u32,
        mut cpu: CpuState,
        result: ExecutionResult,
        report: &mut ScheduleReport,
        retry: bool,
    ) -> Stop {
        if retry {
            match self.finish_retry(id, main_id, cpu, &result, report) {
                Ok(stop) => return stop,
                Err(returned_cpu) => cpu = returned_cpu,
            }
        }
        let catalog = imports.map(|registry| registry.module_catalog.clone());
        let modules = catalog.as_ref().and_then(|catalog| catalog.get());
        // Apply any Bink writeback plane spans the return watch queued
        // during this slice (interpreter step or DBT block entries):
        // the counted-store scope above publishes stores against the
        // range table snapshot from slice entry, so a plane bound
        // mid-slice (or written through a window alias outside the
        // effective-backing range) takes its epoch bump from the
        // drained span instead. Cheap peek when the queue is empty —
        // see `drain_bink_writeback_spans`.
        let bumped = crate::cpu::drain_bink_writeback_spans(&self.state.graphics, memory);
        if !bumped.is_empty() {
            static BINK_DRAIN_LOGGED: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = BINK_DRAIN_LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 8 {
                eprintln!(
                    "[bink-writeback-drain] bumped_handles={} thread={id} (drain #{})",
                    bumped.len(),
                    n + 1
                );
            }
        }
        // Sample before the exit-reason match consumes the flag: any signal
        // this slice made may complete another thread's wait next turn.
        self.note_signal_if_requested();
        if result.exit_reason == ExitReason::GuestBlocked {
            trace_guest_block(memory, id, &cpu, None);
        }
        if self.cx_wait_trace && result.exit_reason == ExitReason::GuestBlocked {
            let rsp = cpu.get(Register::Rsp);
            let caller = memory.read_u64(rsp).ok();
            let rcx = cpu.get(Register::Rcx);
            let key = (id, cpu.rip, caller.unwrap_or(0), rcx);
            let mut sites = self.cx_wait_sites.lock().expect("CX sites");
            // Bound unique sites, including waits with different first arguments.
            if sites.len() < 256 && sites.insert(key) {
                let stack: Vec<Option<u64>> = (0..48u64)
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
        if park_lock_trace_enabled() && matches!(result.exit_reason, ExitReason::GuestBlocked) {
            // Diagnostic (`XENORA_PARK_LOCK_TRACE=1`): a thread parking while
            // it still owns a guest lock is the shape that deadlocks the
            // title's pool worker against the mapping lock (see
            // `park_held_locks`). Off by default so the executing path stays
            // byte-identical.
            self.note_park_holding_lock(memory, id, &cpu);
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
                if let Err(reason) = prepare_worker_exit(imports, &mut cpu, memory, code) {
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

    /// Run a wave of ready guest threads' slices at once (concurrent executor).
    ///
    /// The first thread is the one `turn` picked; the rest are the following
    /// ready picks, with no wave width or host-core cap: every runnable guest
    /// thread joins the wave, bounded only by the worker stack budget and the
    /// turn's instruction budget (`XENORA_CONCURRENT_PAIR=0` still selects the
    /// cooperative one-slice dispatch). The main guest thread is a
    /// slice like any other: it is taken from the same queue, runs on a
    /// sibling engine over the shared arenas and caches, and is folded back
    /// through the same accounting, so a spinner cannot hold the wave while
    /// the lock owner it waits for is left out. Every slice must have a CPU
    /// and is pre-checked for pending TLS attach work, because starting two
    /// notifications at once is refused by the module catalog. Slices run over
    /// the shared per-region memory handle: service callouts that need the
    /// exclusive view take the executor's Exclusive window, which quiesces the
    /// other slices at block boundaries, so main's service ordering is the
    /// same as any other slice's. Returns `None` (putting the extra picks
    /// back) when fewer than two slices qualify, so the caller runs the
    /// ordinary single slice.
    ///
    /// Completions are settled incrementally, in arrival order: each slice's
    /// accounting and requeue happen as it finishes, while the remaining
    /// slices keep running. Engines and memory are still reused only after
    /// the whole wave completes (quiescence stays exact): a completion whose
    /// post-slice work needs the exclusive memory view (a TLS notification, a
    /// thread exit or a thread return) is held and folded by the serial path
    /// once every slice is done.
    ///
    /// The counted-store scope (`with_guest_write_epochs`) is skipped for
    /// these slices: it hands the slice `&mut GuestMemory`, which overlapping
    /// slices cannot both hold. CPU stores still go through the shared
    /// handle; only the guest-backed texture epoch publication is deferred
    /// to the next exclusive slice.
    #[allow(clippy::too_many_arguments)]
    fn run_parallel_wave(
        &self,
        engine: &mut SliceEngine<'_>,
        memory: &mut GuestMemory,
        first: u32,
        main_id: u32,
        turn: usize,
        first_limit: usize,
        budget: usize,
        before: usize,
        start_rip: Option<u64>,
        generation_before: u64,
        report: &mut ScheduleReport,
        now: u64,
    ) -> Option<Turn> {
        if !self.concurrent {
            return None;
        }
        let width = parallel_width();
        if width < 2 {
            return None;
        }
        // The main thread keeps the caller's engine unless main-slice
        // admission is explicitly enabled (see `main_wave_slice_enabled`).
        if first == main_id && !main_wave_slice_enabled() {
            return None;
        }
        let SliceEngine::Dbt(main_engine) = engine else {
            return None;
        };
        let imports = main_engine.import_registry.clone();
        // One slice of the wave: picked thread, its quantum and limit.
        struct WaveSlice {
            id: u32,
            quantum: usize,
            credit: Option<usize>,
            limit: usize,
        }
        let mut slices = vec![WaveSlice {
            id: first,
            quantum: turn,
            credit: None,
            limit: first_limit,
        }];
        while slices.len() < width {
            let Some(pick) = self.next_ready(report.turns, memory, report, now) else {
                break;
            };
            if pick.id == main_id && !main_wave_slice_enabled() {
                self.put_back_pick(pick.id, pick.credit);
                break;
            }
            let quantum = adaptive_quantum(self.quantum, pick.credit, pick.uncontended);
            let reserved: usize = slices.iter().map(|slice| slice.limit).sum();
            let remaining = budget.saturating_sub(report.instructions.saturating_add(reserved));
            let limit = quantum.min(remaining);
            if limit == 0 {
                self.put_back_pick(pick.id, pick.credit);
                break;
            }
            slices.push(WaveSlice {
                id: pick.id,
                quantum,
                credit: pick.credit,
                limit,
            });
        }
        if slices.len() < 2 {
            return None;
        }
        // A thread's first slice starts its DLL attach notification, which
        // holds the dynamic module catalog's `notifying` state until every
        // callback returns; only one thread may be notifying at a time.
        // Taking two such threads here would run their pre-slice attach work
        // back to back, so the second would fault on the first's
        // `notifying` (the catalog refuses a concurrent notification).
        // Pending attach work therefore never overlaps while a notification
        // is already in flight, and at most one slice of a wave may carry it;
        // the serial path front-queues the notifier and drains it before any
        // other attach begins.
        let attaching: Vec<u32> = {
            let table = self.state.threads.lock().expect("guest thread table");
            slices
                .iter()
                .map(|slice| slice.id)
                .filter(|id| {
                    table.threads.get(id).is_some_and(|thread| {
                        thread.attach_cutoff.is_some() || thread.notification.is_some()
                    })
                })
                .collect()
        };
        let notifying = || {
            imports
                .as_deref()
                .and_then(|registry| registry.module_catalog.get())
                .is_some_and(|modules| modules.notifying())
        };
        if !attaching.is_empty() && notifying() {
            for slice in &slices[1..] {
                self.put_back_pick(slice.id, slice.credit);
            }
            return None;
        }
        // The check above kept the wave free of concurrent attach work, so
        // `take_thread` starts at most one DLL notification here. Its
        // remaining pre-slice work (switch note, deferred writeback drain)
        // runs for every slice, one after the other, before the slices
        // overlap.
        let mut taken: Vec<(u32, CpuState, usize, usize)> = Vec::new();
        for (index, slice) in slices.iter().enumerate() {
            // Starting a second DLL attach notification while one runs is
            // refused by the module catalog; only the first attach of a wave
            // may begin one (the pre-check above proved none is in flight).
            if index > 0 && attaching.contains(&slice.id) && notifying() {
                {
                    let mut table = self.state.threads.lock().expect("guest thread table");
                    for (id, cpu, _, _) in taken.drain(..) {
                        if let Some(thread) = table.threads.get_mut(&id) {
                            thread.cpu = Some(cpu);
                        }
                    }
                }
                // Every slice but the first goes back: the first is the
                // caller's pick and runs on the serial path, while slices
                // 1..index had their CPUs restored above and must be queued
                // again or they stay Ready with nothing to pick them.
                for slice in &slices[1..] {
                    self.put_back_pick(slice.id, slice.credit);
                }
                return None;
            }
            match self.take_thread(memory, imports.as_deref(), slice.id) {
                Ok(cpu) => taken.push((slice.id, cpu, slice.quantum, slice.limit)),
                Err(stop) => {
                    if index == 0 {
                        return Some(self.apply_stop(
                            slice.id,
                            main_id,
                            stop,
                            turn,
                            before,
                            start_rip,
                            generation_before,
                            report,
                        ));
                    }
                    {
                        let mut table = self.state.threads.lock().expect("guest thread table");
                        for (id, cpu, _, _) in taken.drain(..) {
                            if let Some(thread) = table.threads.get_mut(&id) {
                                thread.cpu = Some(cpu);
                            }
                        }
                    }
                    // The first slice is the caller's pick: it runs on the
                    // ordinary path while the rest go back in the queue.
                    for slice in &slices[1..] {
                        self.put_back_pick(slice.id, slice.credit);
                    }
                    return None;
                }
            }
        }
        let mut jobs: Vec<(u32, CpuState, DbtEngine, usize, usize)> = Vec::new();
        {
            let mut engines = self.thread_engines.lock().expect("thread engines");
            for (id, cpu, quantum, limit) in taken {
                let engine = engines.remove(&id).unwrap_or_else(|| {
                    self.thread_engines_minted
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    main_engine.sibling()
                });
                jobs.push((id, cpu, engine, quantum, limit));
            }
        }
        self.parallel_slices
            .fetch_add(jobs.len(), std::sync::atomic::Ordering::Relaxed);
        let memory_view = memory as *const GuestMemory as usize;
        // Engines of settled slices: returned to the map only after the whole
        // wave is quiescent, never while a sibling slice still runs.
        let mut engines_back: Vec<(u32, DbtEngine)> = Vec::new();
        // Completions whose post-slice work needs the exclusive memory view:
        // folded by the serial path once the wave is quiescent.
        let mut deferred: Vec<WaveTicket> = Vec::new();
        let mut parked_any = false;
        let mut settled_any = false;
        let mut wave_turn = Turn::Continue;
        {
            let mut pool = self.wave_pool.lock().expect("wave pool");
            let preemptive = self.preemptive_waits;
            let jobs: Vec<WaveJob> = jobs
                .into_iter()
                .map(|(id, cpu, engine, quantum, limit)| WaveJob {
                    id,
                    cpu,
                    engine,
                    quantum,
                    limit,
                    memory: memory_view,
                    state: Arc::clone(&self.state),
                    shutdown: Arc::clone(&pool.shutdown),
                    ready: pool.ready_tx.clone(),
                    preemptive,
                    word_parked: std::sync::Arc::clone(&self.word_parked_slices),
                })
                .collect();
            #[cfg(any(debug_assertions, test))]
            self.wave_in_flight
                .lock()
                .expect("wave in flight")
                .extend(jobs.iter().map(|job| job.id));
            let skipped = pool.dispatch_with(jobs, |completion| match completion {
                WaveCompletion::Done(done_slice) => {
                    let WaveDone {
                        id,
                        cpu,
                        engine,
                        result,
                        quantum,
                    } = done_slice;
                    let slice_before = report.instructions;
                    match self.finish_thread_shared(&*memory, id, main_id, &cpu, &result, report) {
                        Some(stop) => {
                            settled_any = true;
                            engines_back.push((id, engine));
                            let stopped = self.apply_stop(
                                id,
                                main_id,
                                stop,
                                quantum,
                                slice_before,
                                start_rip,
                                generation_before,
                                report,
                            );
                            #[cfg(any(debug_assertions, test))]
                            self.wave_in_flight
                                .lock()
                                .expect("wave in flight")
                                .remove(&id);
                            if matches!(wave_turn, Turn::Continue) {
                                wave_turn = stopped;
                            }
                        }
                        None => deferred.push(WaveTicket {
                            id,
                            cpu,
                            engine,
                            result,
                            quantum,
                        }),
                    }
                }
                WaveCompletion::Parked { id, result } => {
                    parked_any = true;
                    // A parked slice consumed its turn at the wait; the
                    // worker keeps its CPU and engine until the wait's
                    // release wakes it (`drain_host_parked_ready`).
                    self.apply_host_parked(id, result, generation_before, report);
                    #[cfg(any(debug_assertions, test))]
                    self.wave_in_flight
                        .lock()
                        .expect("wave in flight")
                        .remove(&id);
                }
                WaveCompletion::Skipped(_) | WaveCompletion::Panicked(_) => {
                    unreachable!("the pool settles only started slices")
                }
            });
            {
                let mut engines = self.thread_engines.lock().expect("thread engines");
                for (id, engine) in engines_back.drain(..) {
                    self.hand_back_engine(&mut engines, id, engine);
                }
                // Jobs no worker could start: put their threads (CPU, engine
                // and queue place) back exactly as `next_ready` took them,
                // front in their original order, so the serial path or the
                // next wave runs them.
                for job in skipped.into_iter().rev() {
                    engines.insert(job.id, job.engine);
                    let mut table = self.state.threads.lock().expect("guest thread table");
                    if let Some(thread) = table.threads.get_mut(&job.id) {
                        thread.cpu = Some(job.cpu);
                        table.queue.push_front(job.id);
                    }
                    #[cfg(any(debug_assertions, test))]
                    self.wave_in_flight
                        .lock()
                        .expect("wave in flight")
                        .remove(&job.id);
                }
            }
        }
        // Nothing ran and nothing parked: hand the turn back to the serial
        // path with the first pick restored.
        if !settled_any && !parked_any && deferred.is_empty() {
            return None;
        }
        let imports = imports.as_deref();
        for WaveTicket {
            id,
            cpu,
            engine,
            result,
            quantum,
        } in deferred
        {
            // The exclusive post-slice work runs now that every slice of the
            // wave has completed: a notification or exit callback may run
            // guest code and must not race a sibling slice.
            let slice_before = report.instructions;
            let stop = self.finish_thread(imports, memory, id, main_id, cpu, result, report, false);
            let stopped = self.apply_stop(
                id,
                main_id,
                stop,
                quantum,
                slice_before,
                start_rip,
                generation_before,
                report,
            );
            #[cfg(any(debug_assertions, test))]
            self.wave_in_flight
                .lock()
                .expect("wave in flight")
                .remove(&id);
            if matches!(wave_turn, Turn::Continue) {
                wave_turn = stopped;
            }
            {
                let mut engines = self.thread_engines.lock().expect("thread engines");
                self.hand_back_engine(&mut engines, id, engine);
            }
        }
        self.assert_thread_bookkeeping();
        Some(wave_turn)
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
    notification_from_calls(calls, cpu, memory, exit)
}

/// Build and enter the first callback of a notification from an already
/// started sequence. Shared by the ordinary start and the scheduler's
/// bounded overlapping start.
fn notification_from_calls(
    calls: std::collections::VecDeque<crate::module_runtime::InitializerCall>,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    exit: Option<u32>,
) -> Result<Option<ThreadNotification>, ExitReason> {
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

/// Turns between staggered readiness probes of one blocked thread
/// (see `probe_turn` in `wake`): candidate `id` is probe-due on turns
/// where `(turns + id) % WAKE_PROBE_STAGGER_TURNS == 0`. The wake gate
/// (`wake_gate_open` / `wake_probe_mask_due`) mirrors this cadence
/// exactly, so gating the full pass to probe-due turns cannot delay
/// a staggered probe by even one turn.
const WAKE_PROBE_STAGGER_TURNS: usize = 32;

/// Whether any cached blocked id is due its staggered probe this
/// turn, answered from the residue mask alone (bit `r` set when some
/// blocked id is `r mod WAKE_PROBE_STAGGER_TURNS`): probe-due means
/// `(turns + id) % WAKE_PROBE_STAGGER_TURNS == 0` for some blocked
/// `id`, i.e. `id`'s residue is the complement of `turns`' residue —
/// one shift and test, no scan of the blocked set on the
/// gate-closed path. Mirrors `probe_turn` in `wake` exactly. Pure;
/// `wake_gate_open` is the caller.
fn wake_probe_mask_due(probe_mask: u32, turns: usize) -> bool {
    let residue =
        (WAKE_PROBE_STAGGER_TURNS - turns % WAKE_PROBE_STAGGER_TURNS) % WAKE_PROBE_STAGGER_TURNS;
    (probe_mask >> residue) & 1 == 1
}

/// Whether a full `wake` pass may run this turn, as opposed to being
/// skipped because every candidate it would collect is one its own
/// eligibility checks would skip anyway (see `Scheduler::wake_pass_due`
/// for the caller-side legs: forced passes, signal-recorded front
/// waiters and the stall-breaker period never reach this predicate).
/// The pass runs when:
///
/// - it has never run (`last_generation: None` — a fresh cache always
///   builds one full pass, exactly as the un-gated scheduler did);
/// - the wake generation moved since the last full build (a signal,
///   pump completion or thread end landed — generation-due retries,
///   including probe-confirmed rate-limit bypasses, then dispatch as
///   before);
/// - a wait deadline known at the last build has come due (timed
///   waits completing on age alone keep their deadline path; the
///   forced pass before `idle` covers deadlines created since); or
/// - a cached blocked id is probe-due this turn (the residue mask),
///   or the periodic safety valve (`turns % WAKE_PROBE_STAGGER_TURNS
///   == 0`) fires — the valve bounds recovery for any waiter the
///   cache never saw (parked services-side, suspended at build
///   time, …) to one stagger window, the same bound the staggered
///   probe always had.
///
/// Pure, so the gate's open/close decision is testable without a
/// scheduler; `wake_pass_due` is the only caller.
fn wake_gate_open(
    last_generation: Option<u64>,
    generation: u64,
    next_deadline: Option<u64>,
    now: u64,
    turns: usize,
    probe_mask: u32,
) -> bool {
    if last_generation.is_none_or(|last| last != generation) {
        return true;
    }
    if next_deadline.is_some_and(|deadline| deadline <= now) {
        return true;
    }
    turns % WAKE_PROBE_STAGGER_TURNS == 0 || wake_probe_mask_due(probe_mask, turns)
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
const WAKE_RETRY_MIN_TURNS: usize = WAKE_PROBE_STAGGER_TURNS;

/// Retries an attach waits for the in-flight DLL notification to finish
/// before it overlaps it (`begin_thread_notification_overlapping`). The
/// owner may be blocked on work only the attaching thread can run, so the
/// wait is bounded instead of indefinite: after this many deferrals the
/// attach proceeds alongside the owner rather than faulting.
const ATTACH_DEFERRAL_LIMIT: u32 = 32;

/// Bounded spurious rechecks for futex-manager waiters
/// (`XENORA_FUTEX_RECHECK=1`): one recheck per `FUTEX_RECHECK_MIN_TURNS`
/// turns of one park episode, at most `FUTEX_RECHECK_MAX` per episode.
/// The guest's futex loop re-CASes its lock word after every wake and
/// re-parks if it is still held, so a spurious wake costs one failed CAS
/// and a re-park; it never consumes a semaphore token. This is the
/// cooperative-scheduler substitute for the cross-core recheck the
/// guest's positive-word LeaveCS path relies on. `FUTEX_RECHECK_INLINE`
/// bounds the per-pass snapshot to the oldest candidates without an
/// allocation.
const FUTEX_RECHECK_MIN_TURNS: usize = 64;
const FUTEX_RECHECK_MAX: u16 = 8;
const FUTEX_RECHECK_INLINE: usize = 32;

/// One park episode's bounded futex-manager recheck state, keyed by
/// `(thread id, blocked sequence)`: a fresh park gets a fresh sequence,
/// so progress resets the episode by construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FutexRecheck {
    /// The parked thread's TEB, for the word-wake resume mark.
    teb: u64,
    /// `None` until the stack is scanned; `Some(false)` is not the futex
    /// manager wait loop and is never rechecked.
    futex: Option<bool>,
    /// Turn of the park or of the last dispatched recheck.
    last_turn: usize,
    /// Rechecks dispatched in this episode.
    forced: u16,
}

/// Whether a futex-manager waiter is due for one bounded spurious
/// recheck. `rate_limited` is the wake-retry throttle, so a recheck
/// never dispatches more than once per `WAKE_RETRY_MIN_TURNS`.
fn futex_recheck_due(state: FutexRecheck, turns: usize, rate_limited: bool) -> bool {
    state.futex == Some(true)
        && state.forced < FUTEX_RECHECK_MAX
        && !rate_limited
        // Saturating: a turn counter that reset below the park turn reads
        // as zero age, never as a wrapped huge one.
        && turns.saturating_sub(state.last_turn) >= FUTEX_RECHECK_MIN_TURNS
}

/// Record that the waiter's stack was classified at `turns`.
fn futex_recheck_classified(state: &mut FutexRecheck, turns: usize, futex: bool) {
    state.futex = Some(futex);
    state.last_turn = turns;
}

/// Record one dispatched recheck.
fn futex_recheck_dispatched(state: &mut FutexRecheck, turns: usize) {
    state.last_turn = turns;
    state.forced += 1;
}

/// Minimum guest-clock separation between a finite `Sleep` park and
/// its scheduler re-dispatch while another thread is ready, in the
/// injected clock's 100 ns ticks: 8 ms (`8 * 10_000` ticks/ms). A
/// `Sleep(1)` poller therefore re-dispatches at most once per 8 ms of
/// guest time instead of once per 1 ms (plus a full turn and wake pass
/// per iteration), while ready threads run uninterrupted in between.
///
/// Safety bounds, precisely:
///
/// - Only plain finite sleeps are coalesced: a park tick is recorded
///   only for threads `ThreadTable::cix_defer_sleep` reports, which
///   matches `Pending::Sleep(Some(deadline))` alone (`services/
///   threads.rs`). Timed object waits, condition sleeps, address
///   waits and every other pending kind keep their exact deadline and
///   signal paths untouched — nothing signalled is ever delayed here,
///   because a plain `Sleep` has no signal to consume.
/// - Never early: the resume predicate in `sleep_thread` refuses
///   until the original deadline, and the coalesced tick is at or
///   after the park (for a sleep longer than 8 ms the original
///   unexpired-deferral rule still governs to its own deadline, so
///   the extension is a no-op there). Overshoot is bounded by this
///   8 ms window for sleeps shorter than it — the same best-effort
///   granularity Windows itself applies to `Sleep` absent a raised
///   timer resolution.
/// - Inert when nothing else is ready: with no Ready thread the
///   extension lapses, so a lone sleeper is still dispatched on its
///   exact deadline by the forced wake pass and `idle` still sleeps
///   the host clock straight to `next_deadline` (no idle spin).
const SLEEP_COALESCE_MIN_TICKS: u64 = 80_000;

/// Coalesced wake tick for a sleep first observed parked at
/// `park_tick`: the earliest tick its re-dispatch may run while
/// another thread is ready. Saturating, so a park near the clock cap
/// cannot wrap into the past.
fn sleep_coalesce_until(park_tick: u64) -> u64 {
    park_tick.saturating_add(SLEEP_COALESCE_MIN_TICKS)
}

/// Whether a blocked thread whose original sleep deadline has passed
/// must still be held out of `wake`'s candidates by sleep coalescing:
/// coalescing on, another thread ready to use the host time, a
/// recorded park tick, and the
/// coalesced wake tick not yet reached. `park_tick` is `None` for
/// every wait that is not an observed finite sleep, which keeps all
/// signalled and non-sleep timed waits on their existing paths. Pure;
/// `blocked` is the only caller.
fn sleep_coalesce_defer(
    park_tick: Option<u64>,
    now: u64,
    another_ready: bool,
    coalesce: bool,
) -> bool {
    coalesce && another_ready && park_tick.is_some_and(|park| now < sleep_coalesce_until(park))
}

/// Record `id`'s park tick on first observation and return the
/// recorded tick: insert-if-absent, so wake retries re-parking the
/// same sleep keep the original park (and its coalesced wake tick)
/// instead of pushing the wake out on every refused retry. Pure;
/// `blocked` is the only caller.
fn observe_sleep_park(parks: &mut std::collections::BTreeMap<u32, u64>, id: u32, now: u64) -> u64 {
    *parks.entry(id).or_insert(now)
}

/// Whether finite-sleep coalescing is enabled for a raw
/// `XENORA_CIX_SLEEP_COALESCE` value: default-on, with the exact
/// value `"0"` as the kill switch (unset, `"1"`, empty or any other
/// value enables; only `"0"` disables, mirroring
/// `XENORA_WATCHDOG_FEED=0` / `XENORA_SETTLE_PARK=0`). Pure, so the
/// default flip is pinned without touching the process environment.
fn sleep_coalesce_enabled_from(raw: Option<&str>) -> bool {
    raw != Some("0")
}

/// Unstaggered event-probe budget per `wake` pass (see
/// `wake_event_probe_due`). Mirrors the reference model's bounded
/// poll-before-block: upstream `larp` (`waits.rs`, inherited by the
/// larp-xmem fork) caps its wait spin at `MAX_WAIT_SPIN_US = 200` us
/// because longer polling "can steal time from workers", and its
/// `framewaits.rs` counts the title's `Sleep(1)` loops "where a pool
/// has run out (its transient pages, its command lists, its job
/// slots)" — post-opening, many such waiters park at once, so an
/// unbounded per-pass probe of every candidate delays the very turns
/// that free the pool. Sources:
/// <https://raw.githubusercontent.com/larpcity/larp/main/crates/larp-hle/src/modules/waits.rs>,
/// <https://raw.githubusercontent.com/larpcity/larp/main/crates/larp-gpu/src/framewaits.rs>.
const WAKE_EVENT_PROBE_BUDGET: usize = 8;

/// Candidate-set size at or below which every candidate takes the
/// unstaggered event probe on every pass (see `wake_event_probe_due`):
/// a small blocked set — the common case, and the live stall shape of
/// one INFINITE waiter signaled among a handful of parked threads —
/// must never wait out a rotating budget window, whose turn-keyed
/// advance can alias against the wake gate's own cadence and miss the
/// same index pass after pass. Larger sets keep the bounded rotating
/// window: probing every one of many pool-exhaustion pollers per pass
/// would steal the very turns that free the pool.
const WAKE_EVENT_PROBE_UNBOUNDED_MAX_CANDIDATES: usize = 32;

/// Whether candidate `index` (oldest-first, of `candidates` blocked
/// waiters) may take the unstaggered event probe on this pass. At or
/// below [`WAKE_EVENT_PROBE_UNBOUNDED_MAX_CANDIDATES`] candidates,
/// always: the whole (small) blocked set is probed every pass, so a
/// signaled INFINITE waiter is confirmed on the first pass after its
/// signal regardless of its index. Above it, at most
/// [`WAKE_EVENT_PROBE_BUDGET`] probes run per pass, in a window that
/// advances by the budget each turn, so every candidate is probed at
/// least once every `ceil(candidates / WAKE_EVENT_PROBE_BUDGET)`
/// wake passes while a ready thread keeps `turns` advancing (the
/// all-blocked case is a forced pass and never reaches this probe).
/// Generation-due and forced dispatches, which do not probe, are
/// unaffected, as is the front-woken pick tier for completed waiters.
fn wake_event_probe_due(index: usize, candidates: usize, turns: usize) -> bool {
    if candidates <= WAKE_EVENT_PROBE_UNBOUNDED_MAX_CANDIDATES {
        return true;
    }
    let start = turns.wrapping_mul(WAKE_EVENT_PROBE_BUDGET) % candidates;
    let offset = if index >= start {
        index - start
    } else {
        index + candidates - start
    };
    offset < WAKE_EVENT_PROBE_BUDGET
}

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
/// - a rate-limited retry dispatches when the waiter's actual
///   pending wait probes ready, folded by the caller into
///   `probe_ready` (`wake_probe_ready_confirmed`, generalized past
///   the generation-due case below); the `confirmed_ready` leg here
///   is the same confirmation stated for a generation-due
///   caller-computed probe. This closes the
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

/// Whether a blocked candidate is probe-ready this pass (see the
/// `probe_ready` computation in `wake`): never on a forced pass or when
/// the wake generation already made the retry due (those paths dispatch
/// without a probe); otherwise either the unstaggered event probe
/// confirmed a single-object INFINITE wait is ready (`event_ready`,
/// from `Scheduler::event_wait_ready` — immune to the stagger and to
/// an unrelated waiter's due deadline), or the ordinary staggered
/// probe confirmed readiness on this candidate's probe turn with no
/// deadline due (`staggered_ready`, already gated on `probe_turn` by
/// the caller).
fn wake_probe_ready(
    forced: bool,
    generation_due: bool,
    deadline_due: bool,
    probe_turn: bool,
    staggered_ready: bool,
    event_ready: bool,
) -> bool {
    !forced && !generation_due && (event_ready || (!deadline_due && probe_turn && staggered_ready))
}

/// Backstop of a host park (object/guest-lock parks under
/// `XENORA_PREEMPTIVE_WAITS=1`, addressable-word parks always): after this
/// long with the wait still not ready, the owner rescue below gets one
/// chance before the slice parks again.
const HOST_PARK_BACKSTOP: std::time::Duration = std::time::Duration::from_secs(1);

/// An address wait's own compare word, resolved by the wave worker while it
/// still holds the memory reference (the parked slice holds none). The host
/// address is the dense region storage of the aligned 4-byte guest word; the
/// waiter blocks on that word through Mach ULW and the guest store path wakes
/// it through [`crate::host_threads::WordWatch`], so the wait ends on the
/// actual waitable instead of an unrelated global signal.
pub(crate) struct WordPark {
    watch: &'static crate::host_threads::WordWatch,
    /// Aligned guest address the store registry is keyed by.
    address: u64,
    /// Host address of the same 4-byte word.
    host: usize,
    /// Word value observed when the descriptor was built.
    expected: u32,
}

/// What one blocked slice hands to a host park, if anything:
/// `(host_parkable, word)`.
///
/// A kernel-object wait (`object_wait`) always parks on the object's own
/// condition: the signal path notifies it, so it never returns to the
/// scheduler for a retry. The `preemptive` switch still selects the park for
/// the other host-parkable shapes (guest locks). An addressable guest word
/// parks whenever it resolves, whatever the switch or the thread mode (the
/// word watch is the Mach ULW wait). A pending DLL notification forbids
/// every park: the slice must return to the scheduler so the notification
/// can finish (see the wave worker). Pure so the decision is testable
/// without running guest code; the wave worker is the only caller.
fn blocked_slice_park<W>(
    preemptive: bool,
    object_wait: bool,
    host_parkable: bool,
    word: Option<W>,
    notification_pending: bool,
) -> (bool, Option<W>) {
    if notification_pending {
        return (false, None);
    }
    if host_parkable && (object_wait || preemptive) {
        return (true, None);
    }
    (false, word)
}

/// Resolve the word an address wait may park on: 1/2/4-byte waits whose
/// aligned 4-byte word lies in one writable dense region. Wider waits and
/// non-dense words keep the cooperative retry (no word to wait on).
fn address_park_word(
    memory: &GuestMemory,
    table: &crate::services::threads::ThreadTable,
    id: u32,
) -> Option<WordPark> {
    let watch = crate::host_threads::WordWatch::global()?;
    let (address, size) = table.pending_address(id)?;
    if size > 4 {
        return None;
    }
    let aligned = address & !3;
    let (host, guest_base, _) = memory.dense_write_span(aligned, 4)?;
    let offset = usize::try_from(aligned.checked_sub(guest_base)?).ok()?;
    let host = host.wrapping_add(offset);
    // SAFETY: `dense_write_span` proved an aligned, writable, 4-byte dense
    // word at `host`; the waiter keeps the guest word logically live for the
    // whole wait (Windows requires the address to stay valid while waiting),
    // and the region's storage does not move while the region is mapped.
    let expected = unsafe {
        (*(host as *const std::sync::atomic::AtomicU32)).load(std::sync::atomic::Ordering::Acquire)
    };
    Some(WordPark {
        watch,
        address: aligned,
        host: host as usize,
        expected,
    })
}

/// Block a wave worker whose guest slice just parked on a wait
/// (`XENORA_PREEMPTIVE_WAITS=1`) until the wait's readiness probe reports
/// it can run again, or the pool shuts down.
///
/// The probe is non-consuming (`ThreadTable::wait_probe_snapshot`) and uses
/// `try_lock` on every waitable, so it never blocks behind the guest thread
/// that will satisfy the wait. Parking is generation-based: the generation
/// is sampled before the probe, so a release landing between probe and park
/// is observed by the park instead of lost. The timeout is only a backstop
/// for a wake site that forgot to bump the generation; the normal wake is
/// `SchedulerHooks::signal`/`bump_wake_generation` calling
/// `notify_wait_park`.
///
/// `word` names an address wait's own guest word (see [`WordPark`]): that
/// slice parks on the word itself, so a guest store or `WakeByAddress` on
/// it ends the wait directly, and the park never sleeps past the wait's
/// deadline.
///
/// `held_lock` is the guest lock this slice still owned when it parked
/// (the `[park-holding-lock]` detection, taken by the worker while it can
/// still read guest memory). After one backstop with the wait still not
/// ready, the owner rescue dispatches the lock owner once for a recheck
/// instead of re-parking it forever: a parked owner holding a lock blocks
/// every other thread that needs it, and a lost wake otherwise keeps both
/// sides parked.
fn park_blocked_slice(
    state: &ServicesState,
    id: u32,
    shutdown: &std::sync::atomic::AtomicBool,
    held_lock: Option<u64>,
    word: Option<WordPark>,
) {
    park_blocked_slice_with_backstop(state, id, shutdown, held_lock, word, HOST_PARK_BACKSTOP);
}

// Walk in thread-id order without allocating an ID snapshot every turn
// while a suspended worker waits for its first resume.
fn take_direct_workers(
    table: &mut crate::services::threads::ThreadTable,
    main_id: u32,
) -> Vec<(u32, CpuState, Option<u64>)> {
    let mut ready = Vec::new();
    let threads = &mut table.threads;
    table.pending_direct.retain(|&id| {
        if id != main_id
            && let Some(thread) = threads.get_mut(&id)
            && thread.exit.is_none()
            && thread.suspend == 0
            && matches!(thread.run, RunState::Ready)
            && let Some(cpu) = thread.cpu.take()
        {
            ready.push((id, cpu, thread.attach_cutoff.take()));
            return false;
        }
        true
    });
    ready
}

// A failed permit acquisition leaves the CPU untouched. A real slice can
// change registers even when it reports zero retired instructions.
fn finish_direct_slice(cpu: &mut CpuState, result: Option<ExecutionResult>) -> (usize, ExitReason) {
    let Some(result) = result else {
        return (0, ExitReason::GuestYield);
    };
    *cpu = result.final_state;
    (result.instructions_executed, result.exit_reason)
}

fn set_direct_blocked(table: &mut crate::services::threads::ThreadTable, id: u32, blocked: bool) {
    let ticket = blocked.then(|| table.ticket());
    if let Some(thread) = table.threads.get_mut(&id)
        && thread.exit.is_none()
    {
        match (ticket, &thread.run) {
            (Some(ticket), RunState::Ready) => thread.run = RunState::Blocked(ticket),
            (None, RunState::Blocked(_)) => thread.run = RunState::Ready,
            _ => {}
        }
    }
}

fn resume_direct_thread(state: &ServicesState, id: u32) {
    let mut table = state.threads.lock().expect("guest thread table");
    set_direct_blocked(&mut table, id, false);
}

/// [`park_blocked_slice`] with an injectable backstop, so the rescue can be
/// tested without waiting a real second.
// Only these waits expose a non-consuming readiness check for the specific
// resource behind a global wake. NotReady also covers opaque imports.
fn direct_reprobe(probe: crate::services::threads::WaitProbe) -> bool {
    use crate::services::threads::WaitProbe;
    matches!(
        probe,
        WaitProbe::Section { .. }
            | WaitProbe::Srw { .. }
            | WaitProbe::InitOnce { .. }
            | WaitProbe::Condition { .. }
    )
}

pub(crate) fn park_blocked_slice_with_backstop(
    state: &ServicesState,
    id: u32,
    shutdown: &std::sync::atomic::AtomicBool,
    held_lock: Option<u64>,
    word: Option<WordPark>,
    backstop: std::time::Duration,
) {
    let started = std::time::Instant::now();
    let mut generation = crate::host_threads::wait_park_generation();
    loop {
        if shutdown.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let now = state.clock.performance_count();
        let (probe, deadline, direct, direct_sleep) = {
            let mut table = state.threads.lock().expect("guest thread table");
            let Some(thread) = table.threads.get(&id) else {
                return;
            };
            if !matches!(thread.run, RunState::Blocked(_)) {
                return;
            }
            // A rescue requested by another parked slice's backstop: wake
            // this slice for its recheck instead of trusting a park that
            // was already sampled as tried at this wake generation.
            let direct = table.direct_bodies();
            if direct && (thread.exit.is_some() || thread.suspend != 0) {
                return;
            }
            let probe = table.wait_probe_snapshot(id, now);
            // Consume a pending rescue even when the probe is already ready.
            if table.take_park_rescue(id)
                || (direct && matches!(probe, crate::services::threads::WaitProbe::Ready))
            {
                return;
            }
            let deadline = table.pending_deadline(id);
            // Only an unexpired finite Sleep can bypass the wake queue.
            let direct_sleep = direct
                && deadline.is_some()
                && matches!(probe, crate::services::threads::WaitProbe::NotReady)
                && table.cix_defer_sleep(id, now);
            (probe, deadline, direct, direct_sleep)
        };
        // Same readiness resolution as `Scheduler::probe_wait_ready`: the
        // snapshot names the waitable, and the owner check decides whether
        // the retry could acquire it now.
        let ready = match probe {
            crate::services::threads::WaitProbe::Ready => true,
            crate::services::threads::WaitProbe::Section { lock, teb } => {
                crate::services::section_owner_is_free(state, lock, teb)
            }
            crate::services::threads::WaitProbe::Srw {
                lock,
                teb,
                mode,
                ticket,
            } => crate::services::srw_can_acquire(state, lock, teb, mode, ticket),
            crate::services::threads::WaitProbe::InitOnce { once } => {
                crate::services::init_once_owner(state, once).is_none()
            }
            crate::services::threads::WaitProbe::Condition { deadline, .. } => {
                deadline.is_some_and(|deadline| now >= deadline)
            }
            // Address waits need guest memory to probe; a parked slice has
            // none. With a word to wait on the park below is exact; without
            // one, wake and let the scheduler's retry read it.
            crate::services::threads::WaitProbe::Address { .. } => word.is_none(),
            // Object waits still pending, or an opaque NotReady.
            crate::services::threads::WaitProbe::NotReady => false,
        };
        if ready {
            return;
        }
        // Never sleep past the wait's own deadline: an expired timed wait is
        // completion (WAIT_TIMEOUT) and the next probe reports it Ready.
        let timeout = deadline.map_or(backstop, |deadline| {
            state
                .clock
                .park_duration(deadline.saturating_sub(now))
                .min(backstop)
        });
        // A finite, non-alertable Sleep cannot complete on another
        // thread's event. Keep the pump/shutdown bound, but don't join
        // the process-wide wake queue and replay the import on each signal.
        if direct_sleep {
            std::thread::sleep(timeout);
            return;
        }
        match &word {
            Some(word) => {
                if crate::host_threads::park_on_word(
                    word.watch,
                    word.address,
                    word.host,
                    word.expected,
                    Some(timeout),
                ) {
                    // The word changed: let the scheduler re-read it and
                    // resume (or re-park) the wait authoritatively.
                    return;
                }
            }
            None => {
                // An object wait blocks on the object's own condition, which
                // the signal path notifies under the object lock, so a release
                // reaches this worker without a scheduler turn. Other wait
                // shapes keep the process-wide park.
                if direct && direct_reprobe(probe) {
                    // These probes exclude object sets. Keep the generation
                    // sampled before the probe across enqueue, then recheck
                    // ownership, ticket order or condition phase before
                    // replaying the import. Noise cannot renew the pump bound.
                    let left = timeout.min(backstop.saturating_sub(started.elapsed()));
                    if left.is_zero() {
                        return;
                    }
                    let observed = crate::host_threads::park_wait(generation, Some(left));
                    if observed != generation && started.elapsed() < backstop {
                        generation = observed;
                        continue;
                    }
                    return;
                }
                if !crate::services::park_on_object_wait(state, id, shutdown, timeout) {
                    generation = crate::host_threads::park_wait(generation, Some(timeout));
                }
            }
        }
        // A direct body owns the retry itself. Return after one bounded park
        // so the main body can pump services even for an infinite wait.
        // DirectBodiesGuard outlives all worker joins. Reuse the locked
        // snapshot on direct wakes; resume_direct_thread locks again to
        // check the current exit and run state. Keep the cooperative recheck.
        if direct || state.direct_bodies() {
            return;
        }
        // Owner rescue, once per backstop: the slice itself parked owning a
        // guest lock, or it waits behind a lock owner the existing probes can
        // name. Dispatching the owner for a recheck is what lets it run its
        // release instead of both sides parking forever.
        if started.elapsed() >= backstop
            && let Some(target) = park_rescue_target(state, id, held_lock)
        {
            if target == id {
                return;
            }
            let fresh = {
                let mut table = state.threads.lock().expect("guest thread table");
                table.request_park_rescue(target)
            };
            if fresh {
                // A parked target reads its rescue only on its next park
                // iteration; advance the generation so it wakes now instead
                // of after its own backstop. Once per new request (the set
                // dedupes) and only on the backstop path, never in the hot
                // slice or park path.
                crate::host_threads::notify_wait_park();
            }
        }
    }
}

/// What a parked slice's backstop dispatches for a recheck: the terminal
/// owner of the chain it waits behind, so the owner can run its release
/// instead of every waiter re-parking forever. The chain is followed through
/// the same owner edges the deadlock-cycle alarm builds from
/// `WaitProbe::Section`/`Condition`/`InitOnce` (see [`rescue_chain_head`]).
/// `None` keeps the slice parked: no owner is resolvable, or the chain closes
/// into a waits-for cycle no dispatch can release (the alarm names it).
pub(crate) fn park_rescue_target(
    state: &ServicesState,
    id: u32,
    held_lock: Option<u64>,
) -> Option<u32> {
    let chain = rescue_chain_head(id, |current| {
        let wait = {
            let table = state.threads.lock().expect("guest thread table");
            table.park_rescue_wait(current)
        }?;
        match wait {
            crate::services::threads::ParkRescueWait::Section(lock) => {
                crate::services::section_owner_thread(state, lock)
            }
            crate::services::threads::ParkRescueWait::InitOnce(once) => {
                crate::services::init_once_owner(state, once)
            }
        }
    });
    match chain {
        RescueChain::Head(head) => Some(head),
        // A true cycle: every member is parked on the next, so dispatching
        // one only re-parks it on the same lock. Leave it to the
        // deadlock-cycle alarm instead of ping-ponging rescues forever.
        RescueChain::Cycle => None,
        // No wait edge resolves: a slice that parked owning a guest lock is
        // dispatched once so it can run its own release.
        RescueChain::NoEdge => held_lock.map(|_| id),
    }
}

/// Most owner edges one park backstop follows before the rescue stops:
/// bounded so a long or growing chain cannot scan the whole thread table.
const PARK_RESCUE_CHAIN_MAX: usize = 8;

/// Outcome of following owner edges from a parked slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RescueChain {
    /// The acyclic chain's terminal owner (no outgoing edge), whose progress
    /// releases every waiter behind it.
    Head(u32),
    /// The chain closes into a waits-for cycle: dispatch cannot release it.
    Cycle,
    /// The starting thread has no resolvable owner edge.
    NoEdge,
}

/// Follow `owner_of` from `start`, bounded by [`PARK_RESCUE_CHAIN_MAX`] and
/// cycle-aware, mirroring `waits_for_chain_head` (the transitive-holder walk
/// over the deadlock-edge set). Pure, so the chain rules are testable without
/// a scheduler.
fn rescue_chain_head(start: u32, mut owner_of: impl FnMut(u32) -> Option<u32>) -> RescueChain {
    let mut seen = [0u32; PARK_RESCUE_CHAIN_MAX];
    let mut len = 0;
    let mut current = start;
    loop {
        if seen[..len].contains(&current) {
            return RescueChain::Cycle;
        }
        if len == PARK_RESCUE_CHAIN_MAX {
            // Too long to resolve cheaply: the last known owner is still the
            // best bounded target.
            return RescueChain::Head(current);
        }
        seen[len] = current;
        len += 1;
        match owner_of(current) {
            Some(owner) if owner != current => current = owner,
            _ if current == start => return RescueChain::NoEdge,
            _ => return RescueChain::Head(current),
        }
    }
}

/// `XENORA_GUEST_RIP_HIST=1`: sample the picked guest thread's RIP into a
/// bounded histogram and report the top entries periodically. Diagnostic
/// only; it answers "which guest code is the busy core in" when the host
/// stack shows only scheduler frames. Latched once, off by default.
fn guest_rip_histogram_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var_os("XENORA_GUEST_RIP_HIST").is_some_and(|value| value == "1"))
}

/// One pick in [`GUEST_RIP_SAMPLE_EVERY`] is sampled; a report every
/// [`GUEST_RIP_REPORT_SAMPLES`] samples keeps the line rate bounded.
const GUEST_RIP_SAMPLE_EVERY: u64 = 64;
const GUEST_RIP_REPORT_SAMPLES: u64 = 2000;
/// Cap on distinct RIPs kept, so a wild jump table cannot grow the map.
const GUEST_RIP_HIST_ENTRIES: usize = 4096;

/// Merge one sampled (RIP, RDI) pair into `hist`, capped at `cap` distinct
/// entries. Pure so the counting and the cap are testable without a
/// scheduler.
fn merge_rip_sample(
    hist: &mut std::collections::BTreeMap<(u64, u64, u64), u64>,
    rip: u64,
    rdi: u64,
    ret: u64,
    cap: usize,
) {
    let key = (rip, rdi, ret);
    if let Some(count) = hist.get_mut(&key) {
        *count = count.saturating_add(1);
    } else if hist.len() < cap {
        hist.insert(key, 1);
    }
}

/// Record one guest RIP sample (with RDI, the lock address of a spin) and
/// print the top entries every [`GUEST_RIP_REPORT_SAMPLES`] samples. The map
/// is bounded and the lock is taken once per sampled pick, never per guest
/// instruction.
fn note_guest_rip_sample(rip: u64, rdi: u64, ret: impl FnOnce() -> u64) {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};
    if !guest_rip_histogram_enabled() {
        return;
    }
    static SAMPLES: AtomicU64 = AtomicU64::new(0);
    static HIST: OnceLock<Mutex<std::collections::BTreeMap<(u64, u64, u64), u64>>> =
        OnceLock::new();
    let n = SAMPLES.fetch_add(1, Ordering::Relaxed);
    if n % GUEST_RIP_SAMPLE_EVERY != 0 {
        return;
    }
    let ret = ret();
    let mut hist = HIST
        .get_or_init(|| Mutex::new(std::collections::BTreeMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    merge_rip_sample(&mut hist, rip, rdi, ret, GUEST_RIP_HIST_ENTRIES);
    let sampled = n / GUEST_RIP_SAMPLE_EVERY + 1;
    if sampled % GUEST_RIP_REPORT_SAMPLES == 0 {
        let mut top: Vec<((u64, u64, u64), u64)> =
            hist.iter().map(|(&key, &count)| (key, count)).collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        top.truncate(16);
        eprintln!(
            "[guest-rip-hist] sampled={sampled} distinct={} top={:?}",
            hist.len(),
            top
        );
    }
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

/// Largest slice the adaptive quantum may grant (see
/// `adaptive_quantum`): eight times the 1024-instruction default
/// quantum.
pub const ADAPTIVE_QUANTUM_MAX: usize = 8192;

/// Multiplier the adaptive quantum applies to the configured base
/// quantum for an uncontended pick, before the
/// [`ADAPTIVE_QUANTUM_MAX`] cap.
const ADAPTIVE_QUANTUM_MULTIPLIER: usize = 8;

/// Effective slice length for one pick (`turn`'s quantum):
///
/// - contended (another thread runnable): the
///   configured quantum — or the picked thread's leftover signaling
///   credit when it carries one — exactly as before. The
///   front-streak rotation in `turn` counts front *turns* of any
///   slice size (see `front_yield_streak_next`), so an enlarged
///   uncontended slice neither resets nor advances it differently:
///   with nobody else ready the streak resets at slice end, and by
///   the time contention returns the slice lengths are the
///   configured ones again (modulo preserved leftover credit, below).
/// - uncontended (sole runnable thread; parked waiters do not block
///   the enlargement): the
///   configured quantum enlarged up to [`ADAPTIVE_QUANTUM_MAX`]
///   (8x the default), so the per-turn host costs (pump cadence
///   checks, the wake gate, the pick tiers in `next_ready`) are
///   amortized over eight times the guest instructions. Enlarging
///   starves nobody — there is no other ready thread to delay, and
///   the sole runnable thread is the one that can release parked
///   waiters — and the
///   first service stop bordering a wait still ends the slice
///   immediately, contended or not. The front-streak rotation
///   bounds monopolization once another thread becomes ready.
/// - leftover credit is a floor in both cases: the result is never
///   below the credit `next_ready` handed this pick (a signaling
///   slice's preserved remainder is never clawed back, and an
///   enlarged slice's own leftover carries into the next pick by
///   the same rule), and never below the configured quantum.
///
/// Explicit sub-default quanta (the 1/64-instruction values tests and
/// diagnostics pass to `Scheduler::new`) are honored literally —
/// enlargement only engages at or above [`DEFAULT_QUANTUM`], so a
/// configured diagnostic quantum keeps its exact interleaving.
/// Pure; `turn` is the only caller.
fn adaptive_quantum(base: usize, credit: Option<usize>, uncontended: bool) -> usize {
    let floor = credit.unwrap_or(base);
    if !uncontended || base < DEFAULT_QUANTUM {
        return floor;
    }
    let solo = base
        .saturating_mul(ADAPTIVE_QUANTUM_MULTIPLIER)
        .min(ADAPTIVE_QUANTUM_MAX)
        .max(base);
    floor.max(solo)
}

/// Minimum turns between scheduler graphics pumps while at least one
/// guest thread can run (see `graphics_pump_due`). Equal to
/// [`MAX_CONSECUTIVE_FRONT_YIELDS`] so a front-turning poll loop (the
/// turn shape that paid a pump per micro-slice before) still pumps at
/// least once per rotation window.
const GRAPHICS_PUMP_TURN_INTERVAL: usize = 8;

/// Whether `turn` pays a graphics pump this turn. A pump revalidates
/// every snapshotted fence cell and runs both V33/V36 pumps to
/// quiescence under the graphics lock, so paying it on every turn makes
/// its cost per guest instruction unbounded for poll slices that stop
/// at a service call after a handful of instructions (the `hold_sync`
/// shape: sync work under the host lock dominating the interval it
/// serves; the native reference port's frame-pacing fix for the same opening-shot
/// stall shape paces command-buffer work outside its TITLE lock for
/// the same reason). While threads can run, the pump therefore runs at
/// most once per [`GRAPHICS_PUMP_TURN_INTERVAL`] turns: a guest thread
/// spinning in plain memory on a fence cell sees the published value
/// within that bounded number of intervening slices (the same bounded
/// delay class as the wake probe stagger), never indefinitely, because
/// `turns` advances at every pick. When nothing can run the pump is
/// due every turn (`nothing_ready`): it is the last chance to publish
/// a fence completion or poll a fence event before `wake`'s forced
/// pass and `idle` may sleep or declare deadlock, exactly as before.
fn graphics_pump_due(turns: usize, nothing_ready: bool) -> bool {
    nothing_ready || turns % GRAPHICS_PUMP_TURN_INTERVAL == 0
}

/// Whether `turn` pays a serialized-callback or legacy-threadpool pump
/// this turn (see the call site in `turn`). Same cadence class as
/// [`graphics_pump_due`], plus the pump's own deadline leg, mirroring
/// the audio pump's self-gating in `schedule_audio_pump` (due work runs
/// at its deadline, not a turn later): while guest threads can run,
/// each pump runs at most once per [`GRAPHICS_PUMP_TURN_INTERVAL`]
/// turns unless its deadline (`serialized_deadline` /
/// `legacy_deadline`) is already due, so host-queued callbacks, worker
/// spawns, and due timers are delivered within one bounded interval
/// of slices — never indefinitely, because `turns` advances at every
/// pick. When nothing can run the pumps are due every turn
/// (`nothing_ready`): they are the last chance to deliver a callback,
/// spawn a worker, or queue a due timer before `wake`'s forced pass
/// and `idle` may sleep or declare deadlock, exactly as the
/// pre-gating every-turn pumps did.
fn turn_pump_due(turns: usize, nothing_ready: bool, deadline_due: bool) -> bool {
    nothing_ready || deadline_due || turns % GRAPHICS_PUMP_TURN_INTERVAL == 0
}

/// Turns a thread must have been continuously blocked before the
/// most-recent releaser's one-turn boost is honored (see `next_ready`).
/// Well past the 32-turn wake-retry rate limit, so generation noise
/// alone never qualifies a waiter as long-blocked.
const BLOCKED_BOOST_TURNS: usize = 256;

/// Minimum turns between generation-driven wake passes (see
/// `wake_pass_due`): coalesces signal bursts into one waiter scan.
const WAKE_PASS_MIN_INTERVAL: usize = 8;

/// How many turns elapsed between `parked_turn` and `turns`
/// (saturating: a reused/reset turn counter reads as zero, never a
/// huge bogus duration).
fn blocked_turns(parked_turn: usize, turns: usize) -> usize {
    turns.saturating_sub(parked_turn)
}

fn blocked_exceeds_boost(parked_turn: usize, turns: usize) -> bool {
    blocked_turns(parked_turn, turns) > BLOCKED_BOOST_TURNS
}

/// Ids violating the scheduler's thread bookkeeping outside a dispatched
/// wave: `(ready_not_queued, no_cpu_unparked)`.
///
/// - A thread in `RunState::Ready` with `suspend == 0` must be in the ready
///   queue; nothing else will ever pick it.
/// - A thread with no CPU in the table must be a host-parked slice: its CPU
///   is held by that worker until `drain_host_parked_ready` restores it.
///
/// `threads` is `(id, ready, suspended, cpu_present)`. Pure so the rule is
/// testable without a live scheduler; the CIX snapshot and the
/// [`BookkeepingWatchdog`] are its callers.
fn bookkeeping_violations(
    threads: &[(u32, bool, bool, bool)],
    queued: &[u32],
    parked: &[u32],
) -> (Vec<u32>, Vec<u32>) {
    let mut ready_not_queued = Vec::new();
    let mut no_cpu_unparked = Vec::new();
    for &(id, ready, suspended, cpu_present) in threads {
        if ready && !suspended && !queued.contains(&id) {
            ready_not_queued.push(id);
        }
        if !cpu_present && !parked.contains(&id) {
            no_cpu_unparked.push(id);
        }
    }
    (ready_not_queued, no_cpu_unparked)
}

/// Ids violating the park postcondition: every Ready, non-suspended thread is
/// queued and has a CPU in the table or is host-parked. Returns
/// `(ready_not_queued, ready_no_cpu_unparked)`.
///
/// Narrower than [`bookkeeping_violations`] on purpose: a Blocked thread may
/// legitimately have its CPU with a wave worker while its completion is being
/// settled, so only Ready threads are judged here.
#[cfg(any(debug_assertions, test))]
fn park_postcondition_violations(
    threads: &[(u32, bool, bool, bool)],
    queued: &[u32],
    parked: &[u32],
) -> (Vec<u32>, Vec<u32>) {
    let mut ready_not_queued = Vec::new();
    let mut ready_no_cpu_unparked = Vec::new();
    for &(id, ready, suspended, cpu_present) in threads {
        if !ready || suspended {
            continue;
        }
        if !queued.contains(&id) {
            ready_not_queued.push(id);
        }
        if !cpu_present && !parked.contains(&id) {
            ready_no_cpu_unparked.push(id);
        }
    }
    (ready_not_queued, ready_no_cpu_unparked)
}

/// One table view of the bookkeeping invariant: `(ready_not_queued,
/// no_cpu_unparked, queued)` from an already-locked thread table and the
/// host-parked ids. The CIX snapshot and the [`BookkeepingWatchdog`] both go
/// through it so the two paths can never disagree about the rule.
fn bookkeeping_violations_at(
    table: &crate::services::threads::ThreadTable,
    parked: &[u32],
) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
    let facts: Vec<(u32, bool, bool, bool)> = table
        .threads
        .iter()
        .map(|(&id, thread)| {
            (
                id,
                thread.run == RunState::Ready,
                thread.suspend != 0,
                thread.cpu.is_some(),
            )
        })
        .collect();
    let queued: Vec<u32> = table.queue.iter().copied().collect();
    let (ready_not_queued, no_cpu_unparked) = bookkeeping_violations(&facts, &queued, parked);
    (ready_not_queued, no_cpu_unparked, queued)
}

/// Independent bookkeeping sampler for a CIX-traced run.
///
/// The between-turns snapshot in [`Scheduler::cix_snapshot`] can only report
/// the invariant while the scheduler returns from a turn. A wedge inside a
/// dispatched wave (the scheduler parked in `SlicePool::dispatch_with` on a
/// completion that never arrives) stops the turn loop for good, so that
/// snapshot never runs and the freeze leaves no `[xenora-invariant]` line
/// behind. This host thread reads the same thread table and the host-parked
/// set on its own cadence instead, so the bookkeeping shape is still named
/// during such a wedge.
///
/// Started only when `XENORA_CIX_SCHED_TRACE` is set (`cix_trace`), and
/// diagnostic only: both locks are taken with `try_lock`, nothing is mutated,
/// and a locked table is reported (once, after it stays locked) rather than
/// waited on.
///
/// A single violating sample is not evidence of anything: while a wave is in
/// flight, its started slices legitimately have no CPU in the table and are
/// not host-parked yet, and they rotate as slices settle. The line is
/// therefore only printed once the violation holds for
/// [`Self::STREAK_SAMPLES`] consecutive samples (a wave that keeps leaving
/// threads in that shape for seconds, i.e. the livelock/wedge), and then
/// every ten samples, naming the current set.
struct BookkeepingWatchdog {
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl BookkeepingWatchdog {
    /// Cadence between samples.
    const INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
    /// Consecutive violating samples before the first line (5 s): a healthy
    /// in-flight wave lasts microseconds, so only a sustained violation is
    /// the wedge shape.
    const STREAK_SAMPLES: u32 = 10;
    /// Consecutive samples with the table locked before that is reported.
    const LOCKED_SAMPLES: u32 = 6;

    fn start(
        state: Arc<ServicesState>,
        host_parked: Arc<Mutex<std::collections::BTreeSet<u32>>>,
    ) -> Self {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("xenora-bookkeeping".into())
            .spawn(move || {
                let mut locked_samples = 0u32;
                let mut locked_reported = false;
                let mut streak = 0u32;
                while !thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Self::INTERVAL);
                    if thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    // Same lock order as the snapshot (table, then parked),
                    // but never blocking: a wedged holder must leave this
                    // sampler alive to report the wedge.
                    let table = match state.threads.try_lock() {
                        Ok(table) => table,
                        Err(_) => {
                            locked_samples += 1;
                            if locked_samples == Self::LOCKED_SAMPLES && !locked_reported {
                                locked_reported = true;
                                eprintln!(
                                    "[xenora-invariant] source=watchdog table=locked after={}s",
                                    locked_samples as u64 * Self::INTERVAL.as_secs()
                                );
                            }
                            continue;
                        }
                    };
                    let parked = match host_parked.try_lock() {
                        Ok(parked) => parked.iter().copied().collect::<Vec<u32>>(),
                        Err(_) => {
                            locked_samples += 1;
                            if locked_samples == Self::LOCKED_SAMPLES && !locked_reported {
                                locked_reported = true;
                                eprintln!(
                                    "[xenora-invariant] source=watchdog host_parked=locked after={}s",
                                    locked_samples as u64 * Self::INTERVAL.as_secs()
                                );
                            }
                            continue;
                        }
                    };
                    locked_samples = 0;
                    locked_reported = false;
                    let (ready_not_queued, no_cpu_unparked, queued) =
                        bookkeeping_violations_at(&table, &parked);
                    drop(table);
                    if ready_not_queued.is_empty() && no_cpu_unparked.is_empty() {
                        streak = 0;
                        continue;
                    }
                    streak += 1;
                    // First line at the streak threshold, then one every ten
                    // samples: the violating set rotates while the wave
                    // livelocks, so each line names the current pair.
                    if streak >= Self::STREAK_SAMPLES
                        && (streak - Self::STREAK_SAMPLES).is_multiple_of(10)
                    {
                        eprintln!(
                            "[xenora-invariant] source=watchdog streak_samples={streak} ready_not_queued={ready_not_queued:?} no_cpu_unparked={no_cpu_unparked:?} queue={queued:?} host_parked={parked:?} qpc={}",
                            state.clock.performance_count()
                        );
                    }
                }
            })
            .ok();
        Self { stop, handle }
    }
}

impl Drop for BookkeepingWatchdog {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Parking bookkeeping for a slice that stopped `GuestBlocked`: mint the
/// thread's blocked sequence, seed the bounded futex recheck, fold the new
/// waiter and earliest deadline into the wake-gate cache, and record the
/// dispatch/retry turns.
///
/// A free function over `&ServicesState` and the scheduler's leaf locks, so a
/// host body that does not hold `&Scheduler` (and must not require `Sync`) can
/// run it. `Scheduler::apply_stop`'s Blocked arm is the other caller; the two
/// must stay byte-for-byte equivalent, pinned by
/// `park_bookkeeping_tests::matches_the_apply_stop_path`.
#[allow(clippy::too_many_arguments)]
fn park_blocked_bookkeeping(
    state: &ServicesState,
    wake_gate_cache: &Mutex<WakeGateCache>,
    wake_last_dispatch_turn: &Mutex<std::collections::BTreeMap<u32, usize>>,
    wake_last_tried: &Mutex<std::collections::BTreeMap<u32, u64>>,
    blocked_since_turn: &Mutex<std::collections::BTreeMap<u32, usize>>,
    futex_rechecks: &Mutex<std::collections::BTreeMap<(u32, u64), FutexRecheck>>,
    futex_recheck_enabled: bool,
    id: u32,
    turns: usize,
    generation_before: u64,
) {
    blocked_since_turn
        .lock()
        .expect("blocked-since turns")
        .entry(id)
        .or_insert(turns);
    wake_last_dispatch_turn
        .lock()
        .expect("wake dispatch turns")
        .insert(id, turns);
    let mut parked = None;
    let next_deadline = {
        let mut table = state.threads.lock().expect("guest thread table");
        let sequence = table.ticket();
        if let Some(thread) = table.threads.get_mut(&id) {
            thread.run = RunState::Blocked(sequence);
            parked = Some((sequence, thread.teb));
        }
        table.next_deadline()
    };
    // Seed the bounded futex-manager recheck for this park episode
    // (opt-in). After the table lock drops: the recheck map stays a leaf
    // lock.
    if let (true, Some((sequence, teb))) = (futex_recheck_enabled, parked) {
        futex_rechecks
            .lock()
            .expect("futex rechecks")
            .entry((id, sequence))
            .or_insert(FutexRecheck {
                teb,
                futex: None,
                last_turn: turns,
                forced: 0,
            });
    }
    // Wake-gate cache: record the new waiter (and fold in the earliest
    // deadline now pending) so the gate's probe/deadline legs see this park
    // without a full `blocked` rebuild. The table lock is already dropped
    // here, keeping the cache a leaf lock.
    {
        let mut cache = wake_gate_cache.lock().expect("wake gate cache");
        cache.probe_mask |= 1u32 << (id % WAKE_PROBE_STAGGER_TURNS as u32);
        cache.next_deadline = match (cache.next_deadline, next_deadline) {
            (Some(current), Some(new)) => Some(current.min(new)),
            (current, new) => current.or(new),
        };
    }
    // Preserve the generation observed before evaluation. Notifications
    // arriving during the slice require a retry.
    wake_last_tried
        .lock()
        .expect("wake generations")
        .insert(id, generation_before);
}

/// Engagement diagnostic: whether the account-picker callback is registered
/// for the picker UI event in the hub of the image placed at `image_base`,
/// gated by `build_hash`. Returns `None` when either input is unknown: an
/// unknown build must not be walked at per-build offsets, and an unmapped
/// image has no hub. Read-only and bounded (`engagement::WALK_LIMIT` per
/// walk); the heartbeat is the only caller.
///
/// `image_base` is the placed image's real base (`memory.main_image.base`),
/// never the reference default: the layout's addresses are RVAs, so a quoted
/// absolute address means nothing without its base (0x142355ef0 and
/// 0x152355ef0 are the same callback under different bases).
fn engagement_engaged(
    memory: &GuestMemory,
    image_base: Option<u64>,
    build_hash: Option<&str>,
) -> Option<bool> {
    let (image_base, build_hash) = (image_base?, build_hash?);
    Some(crate::engagement::detect(memory, image_base, build_hash))
}

/// The build hash the engagement walk uses. `XENORA_BUILD_HASH` is a
/// test/dev override and wins; otherwise the hash `ServicesState` recorded
/// from the main executable at image load is used. Neither present means the
/// walk is skipped.
fn engagement_build_hash(
    state: &crate::services::ServicesState,
    override_hash: Option<String>,
) -> Option<String> {
    override_hash.or_else(|| state.build_hash().map(str::to_owned))
}

fn any_long_blocked_in(parked: &std::collections::BTreeMap<u32, usize>, turns: usize) -> bool {
    parked
        .values()
        .any(|&parked_turn| blocked_exceeds_boost(parked_turn, turns))
}

/// `XENORA_IDLE_DEADLINE_TRACE=1`: name the earliest deadline source when
/// it is within 5 ms of `now`, so a live run can tell a title's short poll
/// (Sleep(1), audio pump) from one stuck source re-arming the same instant.
/// Bounded to 256 lines per process, off by default.
fn trace_idle_deadline(sources: &[(&str, Option<u64>)], now: u64) {
    const TICKS_PER_MILLI: u64 = 10_000;
    const WINDOW_TICKS: u64 = 5 * TICKS_PER_MILLI;
    const MAX_LINES: usize = 256;
    static LINES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_IDLE_DEADLINE_TRACE").is_some_and(|value| value == "1")
    }) {
        return;
    }
    let Some((source, deadline)) = sources
        .iter()
        .filter_map(|&(source, deadline)| deadline.map(|deadline| (source, deadline)))
        .min_by_key(|&(_, deadline)| deadline)
    else {
        return;
    };
    let remaining = deadline.saturating_sub(now);
    if remaining > WINDOW_TICKS {
        return;
    }
    if LINES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= MAX_LINES {
        return;
    }
    eprintln!(
        "[idle-deadline] source={source} remaining_us={} now={now}",
        remaining / 10
    );
}

thread_local! {
    /// Recycled buffer for the per-pick long-blocked snapshot: while any
    /// waiter stays past the boost threshold the snapshot is rebuilt on
    /// every pick, so its allocation is returned here instead of being
    /// freed and re-allocated each time.
    static LONG_BLOCKED_BUFFER: std::cell::RefCell<Vec<(u32, usize)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// One pick's long-blocked snapshot, in the id order of the map it is
/// filtered from. The allocation goes back to the thread-local buffer on
/// drop, on every return path.
struct LongBlockedSnapshot(Vec<(u32, usize)>);

impl std::ops::Deref for LongBlockedSnapshot {
    type Target = [(u32, usize)];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for LongBlockedSnapshot {
    fn drop(&mut self) {
        LONG_BLOCKED_BUFFER.with(|buffer| {
            if let Ok(mut buffer) = buffer.try_borrow_mut()
                && buffer.is_empty()
            {
                buffer.append(&mut self.0);
            }
        });
    }
}

/// The long-blocked subset of `parked` at `turns`, written into `out` in
/// id order: exactly the entries passing `blocked_exceeds_boost`.
/// `transitive_holder_head` skips every other entry through that same
/// predicate, so walking the subset resolves the identical head
/// (smallest long-blocked waiter first) as walking the full map. `out`
/// is empty when nobody is long-blocked, which is also the
/// `any_long_blocked_in` gate. Pure so the subset semantics are testable
/// without a scheduler, and the caller reuses `out`'s allocation.
fn long_blocked_into(
    parked: &std::collections::BTreeMap<u32, usize>,
    turns: usize,
    out: &mut Vec<(u32, usize)>,
) {
    out.clear();
    if !any_long_blocked_in(parked, turns) {
        return;
    }
    out.extend(
        parked
            .iter()
            .filter(|(_, parked_turn)| blocked_exceeds_boost(**parked_turn, turns))
            .map(|(&id, &parked_turn)| (id, parked_turn)),
    );
}

/// Whether a wait-probe snapshot can contribute a waits-for edge in
/// `deadlock_edges`: only critical-section, condition-sleep, and
/// `InitOnce` guard waits name an owner scheduler-side. Every other
/// kind (`Ready`, `NotReady`, slim-lock, address waits) contributes no
/// edge, so a blocked set whose probes are all of those kinds builds
/// an empty edge map — `deadlock_edges` returns that map without the
/// live-id set, guest-mirror reads, owner-accessor locks, or target
/// formatting the edge build would otherwise pay per pick. The probe
/// snapshot itself is the gate: it is non-consuming (see
/// `WaitProbe`), and the gated build already took one per blocked
/// thread, so gating adds no snapshot.
fn probe_has_edge(probe: &WaitProbe) -> bool {
    matches!(
        probe,
        WaitProbe::Section { .. } | WaitProbe::Condition { .. } | WaitProbe::InitOnce { .. }
    )
}

/// The edged wait a probe snapshot describes, or `None` for every
/// probe kind `probe_has_edge` rejects (the same `_ => None` arm the
/// original inline match in `deadlock_edges` had). Pure; shared by
/// the full diagnostic build and the chain-scoped per-pick build.
fn edge_wait_from_probe(probe: WaitProbe) -> Option<EdgeWait> {
    match probe {
        WaitProbe::Section { lock, teb } => Some(EdgeWait::Section { lock, teb }),
        WaitProbe::Condition {
            variable,
            lock,
            teb,
            ..
        } => Some(EdgeWait::Condition {
            variable,
            lock,
            teb,
        }),
        WaitProbe::InitOnce { once } => Some(EdgeWait::InitOnce { once }),
        _ => None,
    }
}

/// Head of the waits-for chain starting at `waiter`: follow owner
/// edges until a thread with no outgoing edge. `None` when the chain
/// closes into a cycle (no head exists to boost — the deadlock-cycle
/// alarm names that case instead) or when `waiter` has no edge at all
/// (nothing is waited on, so there is no holder to prioritize; the
/// waiter itself is blocked and could not be picked anyway).
fn waits_for_chain_head(
    edges: &std::collections::BTreeMap<u32, DeadlockEdge>,
    waiter: u32,
) -> Option<u32> {
    let mut seen: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    let mut current = waiter;
    loop {
        if !seen.insert(current) {
            return None;
        }
        match edges.get(&current) {
            Some(edge) if edge.owner != current => current = edge.owner,
            _ => return (current != waiter).then_some(current),
        }
    }
}

/// Transitive holder to boost: for waiters blocked longer than
/// [`BLOCKED_BOOST_TURNS`] (smallest waiter id first, so the choice is
/// deterministic), the head of their waits-for chain. The head is the
/// thread whose progress unblocks the whole chain — an initializer
/// still running to its footer, or a section owner still holding the
/// lock a chain of waiters queues behind. Unlike the releaser credit
/// this is not consumed by a pick: `next_ready` recomputes it every
/// pick, so the head is picked repeatedly until it parks (the chain
/// then extends to its own owner), the wait completes, or the chain
/// turns out cyclic (no head).
fn transitive_holder_head(
    edges: &std::collections::BTreeMap<u32, DeadlockEdge>,
    parked: &[(u32, usize)],
    turns: usize,
) -> Option<u32> {
    parked.iter().find_map(|&(waiter, parked_turn)| {
        blocked_exceeds_boost(parked_turn, turns)
            .then(|| waits_for_chain_head(edges, waiter))
            .flatten()
    })
}

/// One `next_ready` pick: the thread id, its leftover signaling
/// credit (`None` for a fresh quantum), and whether the pick was
/// uncontended — no other runnable queued thread at pick time
/// (parked waiters do not block the enlargement; see
/// `adaptive_quantum`) — which is the gate for the adaptive quantum
/// enlargement in `turn`.
struct ReadyPick {
    id: u32,
    credit: Option<usize>,
    uncontended: bool,
}

/// Which `next_ready` priority tier produced a pick, in the same
/// precedence the pick itself applies. The string form is the
/// `[phoenix-cix-pick]` tier label, kept identical to the pre-counter
/// sampled log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TierPick {
    FrontWoken,
    Transitive,
    Releaser,
    Fifo,
}

impl TierPick {
    fn as_str(self) -> &'static str {
        match self {
            TierPick::FrontWoken => "front-woken",
            TierPick::Transitive => "transitive",
            TierPick::Releaser => "releaser",
            TierPick::Fifo => "fifo",
        }
    }
}

/// Tier of a successful pick of `id`: front-woken first (a just-woken
/// waiter's recheck outranks every boost), then the transitive holder,
/// then the releaser credit, otherwise plain FIFO. Pure so the
/// classification the counters record is testable without a scheduler.
fn tier_pick_for(
    id: u32,
    front_woken: &[u32],
    transitive: Option<u32>,
    releaser_eff: Option<u32>,
) -> TierPick {
    if front_woken.contains(&id) {
        TierPick::FrontWoken
    } else if transitive == Some(id) {
        TierPick::Transitive
    } else if releaser_eff == Some(id) {
        TierPick::Releaser
    } else {
        TierPick::Fifo
    }
}

/// Default ready-aging cap (`XENORA_READY_AGING_K` unset or invalid):
/// one forced-FIFO pick after this many consecutive non-FIFO picks.
/// Two front-rotation windows (`MAX_CONSECUTIVE_FRONT_YIELDS` = 8), so
/// a front-requeuing transitive head has rotated to the queue back by
/// the time the forced pick lands on the FIFO head behind it.
const DEFAULT_READY_AGING_K: u32 = 16;

/// Ready-aging cap for a raw `XENORA_READY_AGING_K` value: unset or
/// invalid yields [`DEFAULT_READY_AGING_K`], `"0"` disables the guard
/// (the A/B off path), any other parsed value is the cap itself. Pure,
/// so the default-on wiring is pinned without touching the process
/// environment (mirrors `sleep_coalesce_enabled_from`).
fn aging_k_from(raw: Option<&str>) -> u32 {
    raw.and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_READY_AGING_K)
}

/// Ready-aging guard (`XENORA_READY_AGING_K`, see `Scheduler::aging_k`):
/// force one plain-FIFO pick once consecutive non-FIFO picks reach the
/// cap, so no Ready thread waits unbounded behind re-minted tier
/// credits. Pure so the decision is testable without a scheduler.
fn aging_force_fifo(streak: u32, cap: u32) -> bool {
    cap > 0 && streak >= cap
}

/// Next aging streak after a pick: a FIFO pick resets it, any
/// front-woken/boosted pick advances it by one.
fn aging_streak_next(streak: u32, fifo: bool) -> u32 {
    if fifo { 0 } else { streak.saturating_add(1) }
}

/// The releaser credit honored at a pick: the one-turn credit only
/// when no transitive head resolves and it does not name the thread
/// picked via releaser tier on the immediately preceding pick
/// (`last_releaser_pick`, cleared by every non-releaser pick — see
/// `last_releaser_after_pick`). Pure so the no-repeat/re-arm sequence
/// is testable without a scheduler.
fn effective_releaser_credit(
    transitive: Option<u32>,
    releaser: Option<u32>,
    last_releaser_pick: Option<u32>,
) -> Option<u32> {
    if transitive.is_none() && releaser != last_releaser_pick {
        releaser
    } else {
        None
    }
}

/// Releaser-pick record after a successful pick: the picked id only
/// when the pick came via releaser tier, cleared on every other
/// tier (front-woken, transitive, FIFO). Clearing on any non-releaser
/// pick is the re-arm: without it a thread that won the releaser tier
/// once can never win it again while the record survives, even after
/// other threads have run in between. Pure; `next_ready` is the only
/// caller.
fn last_releaser_after_pick(previous: Option<u32>, tier: TierPick, picked: u32) -> Option<u32> {
    // A pick of the same thread through any tier counts as a repeat: the
    // intervening FIFO pick must not re-arm the boost it just consumed, or
    // a thread whose slices signal every time alternates
    // releaser/FIFO picks of itself and starves the ready queue behind it
    // (the SRW reader loop was exactly that shape).
    if matches!(tier, TierPick::Releaser) || previous == Some(picked) {
        Some(picked)
    } else {
        None
    }
}

/// Tier-pick counters: bumped on a successful `next_ready` pick only
/// when `cix_trace` is on (`next_ready` gates the call), and dumped on
/// the milestone line by `cix_snapshot` — whose only call sites are
/// themselves trace-gated, making the milestone line the counters'
/// sole reader. Atomics keep the bump lock-free beside the
/// thread-table lock the pick already holds; nothing in the pick
/// logic ever reads these back, so recording one cannot change
/// scheduling order or behavior, and skipping it with the trace off
/// cannot either.
#[derive(Default)]
struct TierPickCounters {
    front_woken: std::sync::atomic::AtomicU64,
    transitive: std::sync::atomic::AtomicU64,
    releaser: std::sync::atomic::AtomicU64,
    fifo: std::sync::atomic::AtomicU64,
}

/// Point-in-time copy of [`TierPickCounters`] for the milestone line.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct TierPickSnapshot {
    front_woken: u64,
    transitive: u64,
    releaser: u64,
    fifo: u64,
}

impl TierPickCounters {
    fn record(&self, tier: TierPick) {
        let counter = match tier {
            TierPick::FrontWoken => &self.front_woken,
            TierPick::Transitive => &self.transitive,
            TierPick::Releaser => &self.releaser,
            TierPick::Fifo => &self.fifo,
        };
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn snapshot(&self) -> TierPickSnapshot {
        TierPickSnapshot {
            front_woken: self.front_woken.load(std::sync::atomic::Ordering::Relaxed),
            transitive: self.transitive.load(std::sync::atomic::Ordering::Relaxed),
            releaser: self.releaser.load(std::sync::atomic::Ordering::Relaxed),
            fifo: self.fifo.load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    fn reset(&self) {
        for counter in [
            &self.front_woken,
            &self.transitive,
            &self.releaser,
            &self.fifo,
        ] {
            counter.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Ready-queue index pick: a front-woken waiter (completed by `wake` and
/// front-inserted this pass, oldest first) first when queued and
/// runnable, then the boosted thread when it is queued and runnable,
/// otherwise the first runnable thread in queue order (the
/// pre-existing FIFO discipline, suspended entries skipped in every
/// case). Returns the chosen position in `queue` so the caller removes
/// that slot directly instead of re-scanning for the picked id. Pure
/// over the queue snapshot so the boost policy is testable without a
/// scheduler.
///
/// Single pass over the queue: each queued id is tested for runnability
/// at most once, the first runnable slot (FIFO fallback), the boosted
/// slot, and the best front-woken slot (smallest rank in
/// `front_woken`, i.e. oldest completion first) are all tracked in the
/// same walk. `front_woken` is drained by every pick and holds at most
/// the completions of one wake pass, so the per-id rank lookup over it
/// stays trivial beside the queue walk it replaces (previously one
/// `queue.contains` scan per front-woken id, one for the boost, one
/// FIFO scan, and one more position scan in the caller).
///
/// The front-woken tier outranks the boost: a woken lock waiter's
/// post-wait recheck must run before the releaser that freed its lock
/// can re-acquire it (see `wake`'s Preempted arm). Honoring the boost
/// first — which fires whenever any waiter has been blocked past
/// `BLOCKED_BOOST_TURNS`, as graph-latch workers routinely have —
/// deterministically starved the woken waiter: holder re-acquired,
/// signal consumed, recheck re-parked INFINITE, every release.
fn pick_ready(
    queue: &std::collections::VecDeque<u32>,
    boosted: Option<u32>,
    front_woken: &[u32],
    runnable: impl Fn(u32) -> bool,
) -> Option<usize> {
    let mut fifo: Option<usize> = None;
    let mut boosted_at: Option<usize> = None;
    let mut front_best: Option<(usize, usize)> = None;
    for (index, &id) in queue.iter().enumerate() {
        if !runnable(id) {
            continue;
        }
        if fifo.is_none() {
            fifo = Some(index);
        }
        if boosted == Some(id) && boosted_at.is_none() {
            boosted_at = Some(index);
        }
        if let Some(rank) = front_woken.iter().position(|&front| front == id)
            && front_best.is_none_or(|(best_rank, _)| rank < best_rank)
        {
            front_best = Some((rank, index));
        }
    }
    front_best.map(|(_, index)| index).or(boosted_at).or(fifo)
}

/// Whether `queue` holds at least two threads accepted by `runnable`.
/// The transitive-holder boost can only change a pick among at least two
/// runnable threads: with one (or none) `pick_ready` is forced regardless
/// of the boost, so the waits-for walk would be pure overhead. Pure so
/// the gate is testable without a scheduler.
fn two_runnable_queued<'a>(
    queue: impl IntoIterator<Item = &'a u32>,
    runnable: impl Fn(u32) -> bool,
) -> bool {
    let mut accepted = queue.into_iter().filter(|&&id| runnable(id));
    accepted.next().is_some() && accepted.next().is_some()
}

/// Record `id` in a front-inserted list (`wake_front_inserted`),
/// keeping oldest-first order and at most one entry per thread: a
/// waiter whose completion was already recorded from a signal pump
/// (see `Scheduler::note_signal_completed_waiters`) and then completed
/// again by `wake`'s retry in the same turn must not duplicate its
/// front priority. Pure so the recording is testable without a
/// scheduler.
fn front_inserted_push(list: &mut Vec<u32>, id: u32) {
    if !list.contains(&id) {
        list.push(id);
    }
}

/// Merge signal-completed waiter ids (oldest first, from
/// `Scheduler::note_signal_completed_waiters`) into the front-inserted
/// list, skipping ids already recorded this turn. Pure; the scheduler
/// method is the only caller.
fn merge_signal_completed(list: &mut Vec<u32>, completed: &[u32]) {
    for &id in completed {
        front_inserted_push(list, id);
    }
}

/// Whether a wake candidate counts as probe-ready once a signal pump
/// recorded its wait as completed this turn (`id` present in
/// `wake_front_inserted` before `wake` ran): the recorded probe result
/// stands in for the staggered/event probes, so the candidate is
/// eligible and dispatchable even when the event-probe budget is
/// exhausted, it is not its stagger turn, and the 32-turn retry
/// throttle is still active. The 1-instruction retry stays
/// authoritative (a false-positive probe costs one counted
/// instruction, never a wrong completion). Pure so the composition
/// `wake` applies is testable without a scheduler.
fn wake_probe_ready_with_signal(probe_ready: bool, signal_recorded: bool) -> bool {
    probe_ready || signal_recorded
}

/// Generalized probe-confirmed bypass tier (`wake`'s `probe_confirmed`
/// computation): a candidate inside its 32-turn retry-rate-limit
/// window whose pending wait the unstaggered probe snapshot reports
/// ready counts as probe-ready for eligibility and dispatch, whether
/// or not the wake generation moved since its last refused retry and
/// whether or not an unrelated waiter's deadline is due. The caller
/// pays the probe only in exactly that case (`probed_ready` is
/// computed only when rate-limited and no earlier probe tier fired),
/// so a not-ready snapshot costs one probe and changes nothing; a
/// ready snapshot only earns the authoritative 1-instruction retry.
/// Pure so the composition `wake` applies is testable without a
/// scheduler.
fn wake_probe_ready_confirmed(rate_limited: bool, probed_ready: bool) -> bool {
    rate_limited && probed_ready
}

#[cfg(test)]
mod park_lock_tests {
    use super::park_held_locks;
    use crate::cpu::{CpuState, Register};
    use crate::memory::{GuestMemory, MemoryPermissions};

    const TEB: u64 = 0x10_0000;
    const LOCK: u64 = 0x20_0000;
    const STACK: u64 = 0x30_0000;
    const TID: u64 = 0x4128;

    fn setup() -> (GuestMemory, CpuState) {
        let mut memory = GuestMemory::new();
        memory
            .map_region(TEB, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(LOCK, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(STACK, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(TEB + 0x48, &TID.to_le_bytes()).unwrap();
        let mut cpu = CpuState::new(0, STACK + 0x1000);
        cpu.gs_base = TEB;
        (memory, cpu)
    }

    fn write_qword(memory: &mut GuestMemory, address: u64, value: u64) {
        memory.write_bytes(address, &value.to_le_bytes()).unwrap();
    }

    fn write_dword(memory: &mut GuestMemory, address: u64, value: u32) {
        memory.write_bytes(address, &value.to_le_bytes()).unwrap();
    }

    #[test]
    fn detects_the_recursive_mapping_lock_in_a_register() {
        let (mut memory, mut cpu) = setup();
        write_qword(&mut memory, LOCK, (TID << 32) | 1);
        write_dword(&mut memory, LOCK + 0x10, 5);
        cpu.set(Register::R13, LOCK);
        let locks = park_held_locks(&memory, &cpu);
        assert_eq!(locks.len(), 1, "{locks:?}");
        assert_eq!(locks[0].lock, LOCK);
        assert_eq!(locks[0].depth, 5);
        assert_eq!(locks[0].source, "reg:r13");
    }

    #[test]
    fn detects_the_mapping_lock_through_the_tls_cached_thread_id() {
        let (mut memory, mut cpu) = setup();
        // The TEB's ClientId names a different thread than the id the lock
        // actually recorded: the title caches GetCurrentThreadId in its TLS
        // block (gs:0x58 -> slot 0 -> +0x1454) and the mapping lock stores
        // that cached value, so reading only TEB+0x48 misses the held lock.
        const CLIENT_TID: u32 = 0x1111;
        const CACHED_TID: u32 = 0x2222;
        const TLS_SLOTS: u64 = 0x40_0000;
        const TLS_BLOCK: u64 = 0x50_0000;
        write_qword(&mut memory, TEB + 0x48, u64::from(CLIENT_TID));
        memory
            .map_region(TLS_SLOTS, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(TLS_BLOCK, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        write_qword(&mut memory, TEB + 0x58, TLS_SLOTS);
        write_qword(&mut memory, TLS_SLOTS, TLS_BLOCK);
        write_dword(&mut memory, TLS_BLOCK + 0x1454, CACHED_TID);
        write_qword(&mut memory, LOCK, (u64::from(CACHED_TID) << 32) | 1);
        write_dword(&mut memory, LOCK + 0x10, 3);
        cpu.set(Register::R13, LOCK);
        let locks = park_held_locks(&memory, &cpu);
        assert_eq!(locks.len(), 1, "{locks:?}");
        assert_eq!(locks[0].lock, LOCK);
        assert_eq!(locks[0].depth, 3);
        assert_eq!(locks[0].source, "reg:r13");
    }

    #[test]
    fn detects_a_critical_section_owner_on_the_stack() {
        let (mut memory, mut cpu) = setup();
        write_dword(&mut memory, LOCK + 0x0c, 2); // RecursionCount
        write_qword(&mut memory, LOCK + 0x10, TID); // OwningThread
        write_qword(&mut memory, cpu.get(Register::Rsp) + 0x18, LOCK);
        let locks = park_held_locks(&memory, &cpu);
        assert_eq!(locks.len(), 1, "{locks:?}");
        assert_eq!(locks[0].lock, LOCK);
        assert_eq!(locks[0].depth, 2);
        assert_eq!(locks[0].source, "stack+0x18");
    }

    #[test]
    fn free_or_foreign_locks_are_ignored() {
        let (mut memory, mut cpu) = setup();
        // Free mapping lock: high half all ones, stale depth left behind.
        write_qword(&mut memory, LOCK, 0xFFFF_FFFF_0000_0001);
        write_dword(&mut memory, LOCK + 0x10, 3);
        cpu.set(Register::R13, LOCK);
        // A register that is not a lock address at all.
        cpu.set(Register::R14, 0xdead_0000);
        assert!(park_held_locks(&memory, &cpu).is_empty());
        // Owned by another thread.
        write_qword(&mut memory, LOCK, (0x4242u64 << 32) | 1);
        assert!(park_held_locks(&memory, &cpu).is_empty());
    }

    #[test]
    fn only_image_resident_candidates_are_probed() {
        let (mut memory, mut cpu) = setup();
        write_qword(&mut memory, LOCK, (TID << 32) | 1);
        write_dword(&mut memory, LOCK + 0x10, 5);
        cpu.set(Register::R13, LOCK);
        // The held lock lies outside the image: it cannot be the title's
        // global lock, so the prefilter drops it before any lock-word read.
        memory.main_image = Some(crate::memory::MainImage {
            base: LOCK + 0x1000,
            size: 0x1000,
            entry_point: 0,
        });
        assert!(park_held_locks(&memory, &cpu).is_empty());
        // The same held lock inside the image is reported.
        memory.main_image = Some(crate::memory::MainImage {
            base: LOCK,
            size: 0x1000,
            entry_point: 0,
        });
        let locks = park_held_locks(&memory, &cpu);
        assert_eq!(locks.len(), 1, "{locks:?}");
        assert_eq!(locks[0].lock, LOCK);
        assert_eq!(locks[0].source, "reg:r13");
    }
}

#[cfg(test)]
mod park_rescue_tests {
    use super::{
        PARK_RESCUE_CHAIN_MAX, RescueChain, WordPark, park_blocked_slice_with_backstop,
        rescue_chain_head,
    };
    use crate::cpu::CpuState;
    use crate::host_threads::WordWatch;
    use crate::memory::GuestMemory;
    use crate::services::{MockClock, ServicesState};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    /// Guest address of the address wait these tests park on.
    const WAIT_ADDRESS: u64 = 0x40_0000;

    /// One attached guest thread parked in a wait: the thread table entry the
    /// park loop probes, with no pending wait (an opaque not-ready probe).
    fn parked_state() -> (Arc<ServicesState>, u32) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let memory = GuestMemory::default();
        let main = CpuState {
            gs_base: 0x7000,
            ..CpuState::default()
        };
        let id = state.attach_scheduler(&main, &memory).unwrap();
        {
            let mut table = state.threads.lock().unwrap();
            table.threads.get_mut(&id).unwrap().run =
                crate::services::threads::RunState::Blocked(1);
        }
        (state, id)
    }

    /// One attached guest thread parked in a 4-byte address wait.
    fn parked_address_state(deadline: Option<u64>) -> (Arc<ServicesState>, u32, Arc<MockClock>) {
        let clock = Arc::new(MockClock::new(0));
        let state = Arc::new(ServicesState::new(Arc::clone(&clock) as Arc<_>));
        let memory = GuestMemory::default();
        let main = CpuState {
            gs_base: 0x7000,
            ..CpuState::default()
        };
        let id = state.attach_scheduler(&main, &memory).unwrap();
        state
            .threads
            .lock()
            .unwrap()
            .park_address_for_test(id, WAIT_ADDRESS, deadline);
        (state, id, clock)
    }

    /// Run one parked slice in the background; the channel fires when the
    /// park returns.
    fn spawn_park(
        state: &Arc<ServicesState>,
        id: u32,
        word: Option<WordPark>,
        backstop: Duration,
    ) -> (std::sync::mpsc::Receiver<()>, std::thread::JoinHandle<()>) {
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = std::sync::mpsc::channel();
        let parked_state = Arc::clone(state);
        let worker = std::thread::spawn(move || {
            park_blocked_slice_with_backstop(&parked_state, id, &shutdown, None, word, backstop);
            sender.send(()).unwrap();
        });
        (receiver, worker)
    }

    #[test]
    fn word_park_wakes_on_its_own_word_store() {
        let (state, id, _clock) = parked_address_state(None);
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let word = Arc::new(AtomicU32::new(0));
        let word_park = WordPark {
            watch,
            address: WAIT_ADDRESS,
            host: word.as_ptr() as usize,
            expected: 0,
        };
        let (receiver, worker) = spawn_park(&state, id, Some(word_park), Duration::from_secs(5));
        // No signal: the slice must stay parked instead of returning on the
        // first generation sample.
        assert!(
            receiver.recv_timeout(Duration::from_millis(100)).is_err(),
            "the parked slice returned without its word changing"
        );
        word.store(1, Ordering::SeqCst);
        watch.on_store(WAIT_ADDRESS, 4);
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("the guest word store never woke the parked slice");
        worker.join().unwrap();
    }

    /// A parked address wait never sleeps past its deadline: once the clock
    /// passes it, the park returns on its own timeout + probe instead of
    /// waiting out the multi-second backstop.
    #[test]
    fn word_park_honors_the_wait_deadline() {
        let (state, id, clock) = parked_address_state(Some(20_000));
        let watch: &'static WordWatch = Box::leak(Box::new(WordWatch::new()));
        let word = AtomicU32::new(0);
        let word_park = WordPark {
            watch,
            address: WAIT_ADDRESS,
            host: word.as_ptr() as usize,
            expected: 0,
        };
        let (receiver, worker) = spawn_park(&state, id, Some(word_park), Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(50));
        clock.advance(1_000_000);
        receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("the expired address wait never returned");
        worker.join().unwrap();
    }

    #[test]
    fn rescue_chain_prefers_the_terminal_owner_and_stops_at_cycles() {
        // Acyclic chain 1 -> 2 -> 3: the terminal owner is the target.
        let edges = |id| match id {
            1 => Some(2),
            2 => Some(3),
            _ => None,
        };
        assert_eq!(rescue_chain_head(1, edges), RescueChain::Head(3));
        // A thread with no edge has nothing to rescue.
        assert_eq!(rescue_chain_head(9, edges), RescueChain::NoEdge);
        // A self-edge is not a chain.
        assert_eq!(
            rescue_chain_head(4, |id| (id == 4).then_some(4)),
            RescueChain::NoEdge
        );
        // Two- and three-thread cycles are refused: no member can release them.
        let pair = |id| match id {
            1 => Some(2),
            2 => Some(1),
            _ => None,
        };
        assert_eq!(rescue_chain_head(1, pair), RescueChain::Cycle);
        let triple = |id| match id {
            1 => Some(2),
            2 => Some(3),
            3 => Some(1),
            _ => None,
        };
        assert_eq!(rescue_chain_head(1, triple), RescueChain::Cycle);
        // The walk is bounded: a chain longer than the cap returns the last
        // owner it saw instead of scanning forever.
        let endless = |id: u32| Some(id + 1);
        assert_eq!(
            rescue_chain_head(0, endless),
            RescueChain::Head(PARK_RESCUE_CHAIN_MAX as u32)
        );
    }

    #[test]
    fn direct_permit_retry_yields_without_changing_cpu() {
        let mut cpu = CpuState::new(0x1000, 0x2000);
        let (count, reason) = super::finish_direct_slice(&mut cpu, None);
        assert_eq!(count, 0);
        assert!(matches!(reason, super::ExitReason::GuestYield));
        assert_eq!(cpu.rip, 0x1000);
    }

    #[test]
    fn direct_slice_keeps_blocked_state_even_without_retirement() {
        for instructions_executed in [0, 17] {
            let mut cpu = CpuState::new(0x1000, 0x2000);
            let result = super::ExecutionResult {
                instructions_executed,
                final_state: CpuState::new(0x1010, 0x2000),
                exit_reason: super::ExitReason::GuestBlocked,
            };
            let (count, reason) = super::finish_direct_slice(&mut cpu, Some(result));
            assert_eq!(count, instructions_executed);
            assert!(matches!(reason, super::ExitReason::GuestBlocked));
            assert_eq!(cpu.rip, 0x1010);
        }
    }

    #[test]
    fn direct_reprobe_requires_a_specific_resource() {
        use crate::services::threads::WaitProbe;
        assert!(super::direct_reprobe(WaitProbe::Section { lock: 1, teb: 2 }));
        assert!(super::direct_reprobe(WaitProbe::InitOnce { once: 1 }));
        assert!(super::direct_reprobe(WaitProbe::Condition {
            variable: 1,
            lock: 2,
            teb: 3,
            deadline: Some(4),
        }));
        // Includes pending wait-any and wait-all sets: keep registration
        // on every member, even if none is currently signaled.
        assert!(!super::direct_reprobe(WaitProbe::NotReady));
        assert!(!super::direct_reprobe(WaitProbe::Ready));
    }

    #[test]
    fn direct_ready_wait_consumes_pending_rescue() {
        let (state, id) = parked_state();
        state.set_direct_bodies(true);
        {
            let mut table = state.threads.lock().unwrap();
            table.park_address_for_test(id, 0x1000, Some(0));
            assert!(table.request_park_rescue(id));
        }
        park_blocked_slice_with_backstop(
            &state,
            id,
            &AtomicBool::new(false),
            None,
            None,
            Duration::ZERO,
        );
        assert!(!state.threads.lock().unwrap().take_park_rescue(id));
    }

    #[test]
    fn direct_park_returns_for_retry_before_resume() {
        let (state, id) = parked_state();
        state.set_direct_bodies(true);
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker_state = Arc::clone(&state);
        let stop = Arc::clone(&shutdown);
        let worker = std::thread::spawn(move || {
            park_blocked_slice_with_backstop(
                &worker_state,
                id,
                &stop,
                None,
                None,
                Duration::from_millis(8),
            );
            sender.send(()).unwrap();
        });
        let returned = receiver.recv_timeout(Duration::from_secs(5));
        shutdown.store(true, Ordering::Release);
        crate::host_threads::notify_wait_park();
        worker.join().unwrap();
        returned.expect("direct park should return without an owner or shutdown");
        assert_eq!(
            state.threads.lock().unwrap().threads[&id].run,
            crate::services::threads::RunState::Blocked(1)
        );
        super::resume_direct_thread(&state, id);
        assert_eq!(
            state.threads.lock().unwrap().threads[&id].run,
            crate::services::threads::RunState::Ready
        );
    }

    #[test]
    fn direct_handoff_keeps_blocked_suspended_and_main_threads_pending() {
        let (state, id) = parked_state();
        let mut table = state.threads.lock().unwrap();
        table.pending_direct.insert(id);
        let worker_main = id.wrapping_add(1);
        let thread = table.threads.get_mut(&id).unwrap();
        thread.cpu = Some(CpuState::new(0x1000, 0x2000));
        thread.attach_cutoff = Some(7);
        assert!(super::take_direct_workers(&mut table, worker_main).is_empty());
        let thread = table.threads.get_mut(&id).unwrap();
        thread.run = crate::services::threads::RunState::Ready;
        thread.suspend = 1;
        assert!(super::take_direct_workers(&mut table, worker_main).is_empty());
        table.threads.get_mut(&id).unwrap().suspend = 0;
        assert!(super::take_direct_workers(&mut table, id).is_empty());
        let ready = super::take_direct_workers(&mut table, worker_main);
        assert_eq!(ready.len(), 1);
        assert_eq!(
            (ready[0].0, ready[0].1.rip, ready[0].2),
            (id, 0x1000, Some(7))
        );
        assert!(!table.pending_direct.contains(&id));
        assert!(table.threads[&id].cpu.is_none());
        assert!(table.threads[&id].attach_cutoff.is_none());
    }

    #[test]
    fn direct_resume_preserves_exit_during_park() {
        let (state, id) = parked_state();
        state.set_direct_bodies(true);
        {
            let mut table = state.threads.lock().unwrap();
            table.threads.get_mut(&id).unwrap().exit = Some(42);
        }
        super::resume_direct_thread(&state, id);
        let table = state.threads.lock().unwrap();
        let thread = &table.threads[&id];
        assert_eq!(thread.exit, Some(42));
        assert_eq!(thread.run, crate::services::threads::RunState::Blocked(1));
    }

    #[test]
    fn parked_owner_is_dispatched_after_the_backstop() {
        let (state, id) = parked_state();
        let shutdown = std::sync::atomic::AtomicBool::new(false);
        let (sender, receiver) = std::sync::mpsc::channel();
        let parked_state = Arc::clone(&state);
        let worker = std::thread::spawn(move || {
            park_blocked_slice_with_backstop(
                &parked_state,
                id,
                &shutdown,
                Some(0x1234_5678),
                None,
                Duration::from_millis(20),
            );
            sender.send(()).unwrap();
        });
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("the parked owner was never dispatched for its recheck");
        worker.join().unwrap();
    }

    #[test]
    fn parked_slice_without_a_named_owner_keeps_parking() {
        let (state, id) = parked_state();
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (sender, receiver) = std::sync::mpsc::channel();
        let parked_state = Arc::clone(&state);
        let parked_shutdown = Arc::clone(&shutdown);
        let worker = std::thread::spawn(move || {
            park_blocked_slice_with_backstop(
                &parked_state,
                id,
                &parked_shutdown,
                None,
                None,
                Duration::from_millis(10),
            );
            sender.send(()).unwrap();
        });
        // Several backstops pass: nothing named an owner, so the slice stays
        // parked instead of being dispatched on age alone.
        assert!(receiver.recv_timeout(Duration::from_millis(150)).is_err());
        shutdown.store(true, std::sync::atomic::Ordering::Release);
        crate::host_threads::notify_wait_park();
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("shutdown never woke the parked slice");
        worker.join().unwrap();
    }
}

#[cfg(test)]
mod wake_gate_tests {
    use super::{
        ADAPTIVE_QUANTUM_MAX, GRAPHICS_PUMP_TURN_INTERVAL, SLEEP_COALESCE_MIN_TICKS,
        adaptive_quantum, fence_values_changed, front_inserted_push, front_yield_rotates,
        front_yield_streak_next, graphics_pump_due, merge_signal_completed, observe_sleep_park,
        pick_ready, ring_head_index, sleep_coalesce_defer, sleep_coalesce_enabled_from,
        sleep_coalesce_until, turn_pump_due, wake_candidate_eligible, wake_event_probe_due,
        wake_gate_open, wake_may_dispatch, wake_probe_mask_due, wake_probe_ready,
        wake_probe_ready_confirmed, wake_probe_ready_with_signal, wake_retry_due,
        wake_retry_rate_limited,
    };
    use std::collections::VecDeque;

    /// Resolve the index `pick_ready` returns to the queued id at that
    /// slot, for assertions phrased in thread ids.
    fn pick_id(
        queue: &VecDeque<u32>,
        boosted: Option<u32>,
        front_woken: &[u32],
        runnable: impl Fn(u32) -> bool,
    ) -> Option<u32> {
        pick_ready(queue, boosted, front_woken, runnable).map(|index| queue[index])
    }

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
    fn event_probe_is_unbounded_for_small_sets_and_budgeted_above_them() {
        // Small blocked sets (at or below the unbounded threshold):
        // every candidate is probed on every pass, so a signaled
        // INFINITE waiter never waits out a rotating window — the
        // live stall shape this raises the budget for.
        for candidates in [0_usize, 1, 8, 9, 20, 32] {
            for index in 0..candidates.max(1) {
                for turns in [0_usize, 1, 31, 123] {
                    assert!(
                        wake_event_probe_due(index, candidates, turns),
                        "index={index} candidates={candidates} turns={turns}"
                    );
                }
            }
        }
        assert!(wake_event_probe_due(0, 0, 0));
        // Above the threshold: at most the budget probed per pass, and
        // the window rotates so every candidate is reached within a
        // bounded number of passes (64 candidates -> 8 passes).
        for turns in 0..64 {
            let due = (0..64)
                .filter(|&index| wake_event_probe_due(index, 64, turns))
                .count();
            assert_eq!(due, 8, "turns={turns}");
        }
        for index in 0..64 {
            assert!(
                (0..8).any(|turns| wake_event_probe_due(index, 64, turns)),
                "index={index} never probed"
            );
        }
        // Wrap-around window: 33 candidates at turn 1 starts at index 8,
        // probing indices 8..=15 only.
        assert!(wake_event_probe_due(8, 33, 1));
        assert!(wake_event_probe_due(15, 33, 1));
        assert!(!wake_event_probe_due(7, 33, 1));
        assert!(!wake_event_probe_due(16, 33, 1));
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
    fn sleep_coalesce_holds_short_sleep_past_deadline_only_while_another_ready() {
        // 8 ms in 100 ns ticks, and the wake tick saturates at the cap
        // instead of wrapping into the past.
        assert_eq!(SLEEP_COALESCE_MIN_TICKS, 80_000);
        assert_eq!(sleep_coalesce_until(10_000), 90_000);
        assert_eq!(sleep_coalesce_until(u64::MAX), u64::MAX);

        // A Sleep(1) parked at tick 0 (original deadline 10_000) with
        // another thread ready: still held at its own deadline, and
        // released exactly at the coalesced tick — never before it.
        assert!(sleep_coalesce_defer(Some(0), 10_000, true, true));
        assert!(sleep_coalesce_defer(Some(0), 79_999, true, true));
        assert!(!sleep_coalesce_defer(Some(0), 80_000, true, true));
        assert!(!sleep_coalesce_defer(Some(0), 800_000, true, true));

        // Nobody ready: the extension lapses, so the exact-deadline
        // path (forced wake + `idle`) is unchanged.
        assert!(!sleep_coalesce_defer(Some(0), 10_000, false, true));

        // Coalescing off, or no recorded finite-sleep park (every
        // signalled / non-sleep timed wait): never held by this rule.
        assert!(!sleep_coalesce_defer(Some(0), 10_000, true, false));
        assert!(!sleep_coalesce_defer(None, 0, true, true));
        assert!(!sleep_coalesce_defer(None, 10_000, true, true));
    }

    #[test]
    fn sleep_park_observation_keeps_first_tick_until_cleared() {
        let mut parks = std::collections::BTreeMap::new();
        // First observation records the park; a refused wake retry
        // re-observing the same sleep must not push the coalesced
        // wake tick out.
        assert_eq!(observe_sleep_park(&mut parks, 7, 1_000), 1_000);
        assert_eq!(observe_sleep_park(&mut parks, 7, 5_000), 1_000);
        assert_eq!(parks.get(&7), Some(&1_000));
        // A different thread parks independently.
        assert_eq!(observe_sleep_park(&mut parks, 9, 2_000), 2_000);
        // Completion clears the entry (`clear_sleep_coalesce` in
        // `wake`), so the next sleep parks fresh.
        parks.remove(&7);
        assert_eq!(observe_sleep_park(&mut parks, 7, 90_000), 90_000);
        assert_eq!(sleep_coalesce_until(90_000), 170_000);
    }

    #[test]
    fn sleep_coalesce_is_default_on_unless_kill_switch_set() {
        // Default-on: unset, "1", empty and any other value enable;
        // only the exact kill switch "0" disables.
        assert!(sleep_coalesce_enabled_from(None));
        assert!(sleep_coalesce_enabled_from(Some("1")));
        assert!(sleep_coalesce_enabled_from(Some("")));
        assert!(sleep_coalesce_enabled_from(Some("00")));
        assert!(!sleep_coalesce_enabled_from(Some("0")));
    }

    #[test]
    fn wake_gate_opens_on_generation_deadline_probe_and_periodic_valve() {
        // Staggered probe helper mirrors `probe_turn` in `wake`
        // (`(turns + id) % 32 == 0`) from the residue mask alone:
        // id 9 (residue 9) is due at turn 23, residue 0 at turn 0/32.
        let mask9 = 1u32 << 9;
        assert!(wake_probe_mask_due(mask9, 23));
        assert!(!wake_probe_mask_due(mask9, 24));
        assert!(!wake_probe_mask_due(0, 23));
        assert!(wake_probe_mask_due(1, 0));
        assert!(wake_probe_mask_due(1, 32));
        assert!(!wake_probe_mask_due(1, 31));

        // Never built: always open (the first pass is a full one).
        assert!(wake_gate_open(None, 7, None, 0, 5, 0));

        // Quiet turn: generation unchanged, deadline not yet due, no
        // probe due, not a periodic valve turn — the full pass would
        // skip every candidate anyway, so the gate stays closed.
        assert!(!wake_gate_open(Some(7), 7, Some(100), 99, 5, mask9));
        assert!(!wake_gate_open(Some(7), 7, None, 99, 5, mask9));
        assert!(!wake_gate_open(Some(7), 7, None, 99, 5, 0));

        // Generation movement opens (signal/pump/thread-end landing).
        assert!(wake_gate_open(Some(7), 8, None, 0, 5, 0));

        // A cached deadline coming due opens exactly at the deadline
        // tick, never before.
        assert!(wake_gate_open(Some(7), 7, Some(100), 100, 5, mask9));
        assert!(wake_gate_open(Some(7), 7, Some(100), 101, 5, mask9));

        // A cached waiter's probe turn opens (the staggered probe
        // cadence is preserved turn-for-turn).
        assert!(wake_gate_open(Some(7), 7, None, 0, 23, mask9));

        // Periodic valve: every 32nd turn opens even with an empty
        // cache, bounding recovery for never-cached waiters to one
        // stagger window.
        assert!(wake_gate_open(Some(7), 7, None, 0, 32, 0));
        assert!(wake_gate_open(Some(7), 7, None, 0, 64, 0));
        assert!(!wake_gate_open(Some(7), 7, None, 0, 33, 0));
    }

    #[test]
    fn adaptive_quantum_enlarges_only_uncontended_picks_and_preserves_credit_floor() {
        assert_eq!(ADAPTIVE_QUANTUM_MAX, 8192);
        // Contended: exactly today's slice — fresh quantum, or the
        // leftover credit untouched.
        assert_eq!(adaptive_quantum(1024, None, false), 1024);
        assert_eq!(adaptive_quantum(1024, Some(37), false), 37);
        assert_eq!(adaptive_quantum(1024, Some(9000), false), 9000);
        // Uncontended at the default quantum: enlarged to the cap;
        // a small leftover credit is a floor, topped up, never
        // exceeded by clawback, and a larger credit is preserved.
        assert_eq!(adaptive_quantum(1024, None, true), 8192);
        assert_eq!(adaptive_quantum(1024, Some(37), true), 8192);
        assert_eq!(adaptive_quantum(1024, Some(9000), true), 9000);
        // Larger configured quanta cap at the max but never shrink
        // below the configured value.
        assert_eq!(adaptive_quantum(2048, None, true), 8192);
        assert_eq!(adaptive_quantum(16384, None, true), 16384);
        // Explicit sub-default diagnostic quanta are honored
        // literally, uncontended or not.
        assert_eq!(adaptive_quantum(64, None, true), 64);
        assert_eq!(adaptive_quantum(1, None, true), 1);
        assert_eq!(adaptive_quantum(64, Some(3), true), 3);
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
    fn graphics_pump_is_amortized_while_runnable_and_forced_when_idle() {
        // While a thread can run, the pump is due only on interval
        // turns (turn 0 of a run included, so a fresh run pumps first,
        // as before): a poll loop's micro-turns between them pay no
        // maximal pump, and a fence-cell spinner still sees a
        // publication within one interval of slices.
        assert_eq!(GRAPHICS_PUMP_TURN_INTERVAL, 8);
        for turns in 0..64 {
            assert_eq!(
                graphics_pump_due(turns, false),
                turns % GRAPHICS_PUMP_TURN_INTERVAL == 0,
                "turns={turns}"
            );
        }
        // Nothing ready: due on every turn, so the forced wake pass
        // and `idle` still see a pump before any deadlock outcome,
        // whatever the turn count.
        for turns in 0..64 {
            assert!(graphics_pump_due(turns, true), "turns={turns}");
        }
    }

    #[test]
    fn callback_pumps_amortize_to_interval_deadline_or_idle() {
        // Serialized-callback and legacy-threadpool pumps share the
        // graphics cadence plus their own deadline leg (see
        // `turn_pump_due`): while a thread can run and no deadline is
        // due, a pump is paid only on interval turns.
        for turns in 0..64 {
            assert_eq!(
                turn_pump_due(turns, false, false),
                turns % GRAPHICS_PUMP_TURN_INTERVAL == 0,
                "turns={turns}"
            );
            // Deadline due (work ready now, audio-pump style): due on
            // every turn, interval or not.
            assert!(turn_pump_due(turns, false, true), "turns={turns}");
            // Nothing ready: due on every turn, so callback/worker
            // delivery still precedes the forced wake pass and any
            // deadlock declaration in `idle`, whatever the turn count.
            assert!(turn_pump_due(turns, true, false), "turns={turns}");
        }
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
        // instruction. (`confirmed_ready` alone never dispatches here:
        // `wake` folds a generalized probe confirmation into
        // `probe_ready` instead — see
        // `infinite_waiter_signaled_while_staggered_dispatches_promptly_when_probe_confirmed`.)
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
    fn signaled_infinite_event_waiter_dispatches_while_spinner_runs_despite_deadline_poison() {
        // The registry-lock freeze shape at the decision level: a
        // spinner thread stays Ready (forced=false every pass), the
        // parked lock waiter is inside its 32-turn rate-limit window
        // and not generation-due, some other waiter's deadline is due
        // (deadline_due=true), and it is not the waiter's staggered
        // probe turn. Its INFINITE lock event was signaled (the holder
        // released and SetEvent'd): the unstaggered event probe
        // confirms readiness, so the retry dispatches on this pass —
        // before a spinner slice can consume/reset the signal, which
        // previously left the waiter parked with nothing left to wake
        // it while spinners ran forever.
        let probe_ready = wake_probe_ready(
            false, // forced: a spinner is Ready
            false, // generation_due
            true,  // deadline_due: another waiter's deadline is due
            false, // probe_turn: not this waiter's stagger turn
            false, // staggered_ready
            true,  // event_ready: INFINITE lock event is signaled
        );
        assert!(probe_ready);
        assert!(wake_candidate_eligible(false, false, true, probe_ready));
        assert!(wake_retry_rate_limited(Some(100), 101));
        assert!(wake_may_dispatch(
            false,
            false,
            probe_ready,
            false,
            false,
            true
        ));
    }

    #[test]
    fn unsignaled_event_waiter_stays_rate_limited_while_spinner_runs() {
        // Negative control: no event confirmation and no staggered
        // readiness — deadline eligibility alone does not beat the
        // rate limit, so parked INFINITE waiters do not burn a
        // trampoline per turn behind spinners.
        for probe_turn in [false, true] {
            let probe_ready = wake_probe_ready(false, false, true, probe_turn, false, false);
            assert!(!probe_ready, "probe_turn={probe_turn}");
            assert!(!wake_may_dispatch(
                false,
                false,
                probe_ready,
                false,
                false,
                true
            ));
        }
        // The staggered probe still confirms on its turn when no
        // deadline is due, and deadline poison suppresses it without
        // event confirmation (the event tier above is the bypass).
        assert!(wake_probe_ready(false, false, false, true, true, false));
        assert!(!wake_probe_ready(false, false, true, true, true, false));
        // Forced and generation-due passes never need a probe.
        assert!(!wake_probe_ready(true, false, false, true, true, true));
        assert!(!wake_probe_ready(false, true, false, true, true, true));
    }

    #[test]
    fn woken_waiter_front_inserted_runs_before_signaler_spinner() {
        // A wake retry that completes a wait front-inserts the waiter
        // ahead of the already-queued threads (the signaler,
        // front-requeued after its signaling slice, foremost), so the
        // very next pick runs the waiter's post-wait guest code — the
        // lock-word recheck — before the signaler can re-acquire the
        // just-freed lock. At the back of the queue it loses that race
        // deterministically every cycle (signal consumed, lock
        // retaken, waiter re-parked INFINITE).
        let mut queue: VecDeque<u32> = VecDeque::from([1, 2, 3]); // signaler, spinners
        queue.insert(0, 9); // woken lock waiter
        // `pick_ready` returns the queue index to remove: the woken
        // waiter sits at the front slot.
        assert_eq!(pick_ready(&queue, None, &[9], |_| true), Some(0));
        assert_eq!(pick_id(&queue, None, &[9], |_| true), Some(9));
        // A second same-pass completion inserts behind the first
        // (oldest-waiter order preserved at the front).
        queue.insert(1, 8);
        assert_eq!(pick_ready(&queue, None, &[9, 8], |_| true), Some(0));
        assert_eq!(pick_id(&queue, None, &[9, 8], |_| true), Some(9));
        queue.pop_front();
        assert_eq!(pick_ready(&queue, None, &[8], |_| true), Some(0));
        assert_eq!(pick_id(&queue, None, &[8], |_| true), Some(8));
    }

    #[test]
    fn fence_signal_completed_waiters_are_recorded_front_oldest_first() {
        // Fence-completion path at the decision level: the graphics
        // pump polls ready fence events (a generation-moving signal),
        // `note_signal_completed_waiters` probe-records the blocked
        // fence-event waiters (9 oldest, then 8) into
        // `wake_front_inserted`, and `wake` completes them there.
        // Recording is deduplicated and oldest-first, so the
        // immediate pick runs the oldest completed waiter's recheck
        // ahead of the signaler/front spinner even under a releaser
        // boost, and exactly one entry per waiter survives the
        // record-then-wake double completion.
        let mut recorded: Vec<u32> = Vec::new();
        merge_signal_completed(&mut recorded, &[9, 8]);
        // `wake` completing 9 (and re-completing the recorded set)
        // must not duplicate its front entry.
        front_inserted_push(&mut recorded, 9);
        merge_signal_completed(&mut recorded, &[9, 8]);
        assert_eq!(recorded, vec![9, 8]);

        // Queue after `wake` front-inserted both ahead of the
        // signaler: the pick takes 9 (index 0), then 8, never the
        // boosted signaler first.
        let queue: VecDeque<u32> = VecDeque::from([9, 8, 1, 2]);
        assert_eq!(pick_ready(&queue, Some(1), &recorded, |_| true), Some(0));
        assert_eq!(pick_id(&queue, Some(1), &recorded, |_| true), Some(9));
        let queue: VecDeque<u32> = VecDeque::from([8, 1, 2]);
        assert_eq!(pick_id(&queue, Some(1), &recorded, |_| true), Some(8));
        // A recorded waiter that ends suspended invents no pick: the
        // next recorded waiter (then the boost) applies.
        let queue: VecDeque<u32> = VecDeque::from([9, 8, 1, 2]);
        assert_eq!(pick_id(&queue, Some(1), &recorded, |id| id != 9), Some(8));
    }

    #[test]
    fn signal_recorded_waiter_dispatches_past_throttle_and_event_budget() {
        // A fence-signaled waiter recorded by the pump scan is
        // dispatched by `wake` on the very next pass even inside its
        // 32-turn retry throttle, with no generation move of its own
        // and the unstaggered event probe denied by the per-pass
        // budget — the recorded probe result stands in for the
        // budget/stagger probes (see
        // `wake_probe_ready_with_signal`), while the unrecorded
        // negative control stays throttled.
        let signal_recorded = true;
        let probe_ready = wake_probe_ready_with_signal(false, signal_recorded);
        assert!(probe_ready);
        assert!(wake_candidate_eligible(false, false, false, probe_ready));
        assert!(wake_retry_rate_limited(Some(100), 101));
        assert!(wake_may_dispatch(
            false,
            false,
            probe_ready,
            false,
            false,
            true
        ));
        // Negative control: not recorded and no probe confirms —
        // eligibility and dispatch both refuse inside the window.
        let probe_ready = wake_probe_ready_with_signal(false, false);
        assert!(!probe_ready);
        assert!(!wake_candidate_eligible(false, false, false, probe_ready));
        assert!(!wake_may_dispatch(
            false,
            false,
            probe_ready,
            false,
            false,
            true
        ));
        // Suspended recorded waiters are still never dispatched.
        assert!(!wake_may_dispatch(
            true,
            false,
            wake_probe_ready_with_signal(false, true),
            false,
            false,
            true
        ));
    }

    #[test]
    fn infinite_waiter_signaled_while_staggered_dispatches_promptly_when_probe_confirmed() {
        // Regression (live INFINITE waiter parked for minutes beside
        // running producers): the waiter was dispatched and refused at
        // turn 100 sampling generation 7, and its producer then
        // signaled its auto-reset object *without* a generation move
        // reaching this waiter (last_tried still equals the current
        // generation, so `generation_due` is false), it is not its
        // staggered probe turn, and an unrelated waiter's deadline is
        // due. Before the generalized confirmation, only the
        // generation-due leg probed unstaggered, so the candidate was
        // skipped (stagger/budget) or throttled (32-turn window) pass
        // after pass. `probed_ready` below stands in for
        // `Scheduler::probe_wait_ready` reading the signaled object.
        let last_dispatch = Some(100);
        // Promptness: dispatchable on the very next pass (turn 101)
        // and on each of the few following passes — not at turn 132,
        // when the rate-limit window would have expired on its own.
        for turns in 101..105 {
            assert!(wake_retry_rate_limited(last_dispatch, turns));
            assert!(!wake_retry_due(Some(7), 7, false));
            // Staggered + event tiers absent (not probe turn, deadline
            // poisoned, event tier not confirming this pass).
            let probe_ready_tiers = wake_probe_ready(
                false, // forced: a producer/spinner is Ready
                false, // generation_due
                true,  // deadline_due: another waiter's deadline
                false, // probe_turn: not this waiter's stagger turn
                false, // staggered_ready
                false, // event_ready
            );
            assert!(!probe_ready_tiers, "turns={turns}");
            // The probe snapshot says the object is ready.
            let probe_confirmed = wake_probe_ready_confirmed(true, true);
            assert!(probe_confirmed);
            let probe_ready = probe_ready_tiers || probe_confirmed;
            assert!(wake_candidate_eligible(false, false, true, probe_ready));
            assert!(wake_may_dispatch(
                false,
                false,
                probe_ready,
                false,
                false,
                true
            ));
        }
        // Same shape with the probe snapshot reading not-ready: no
        // dispatch inside the window (the trampoline does not burn),
        // whether or not an unrelated deadline is due.
        let probe_confirmed = wake_probe_ready_confirmed(true, false);
        assert!(!probe_confirmed);
        let probe_ready = false || probe_confirmed;
        assert!(!wake_candidate_eligible(false, false, false, probe_ready));
        assert!(!wake_may_dispatch(
            false,
            false,
            probe_ready,
            false,
            false,
            true
        ));
        // Suspended probe-confirmed waiters are still never dispatched.
        assert!(!wake_may_dispatch(
            true,
            false,
            wake_probe_ready_confirmed(true, true),
            false,
            false,
            true
        ));
    }

    #[test]
    fn probe_confirmed_bypass_requires_an_active_rate_limit_window() {
        // The generalized tier never fires for a candidate that is not
        // rate-limited (its ordinary paths already dispatch) and never
        // on a not-ready snapshot.
        assert!(!wake_probe_ready_confirmed(false, true));
        assert!(!wake_probe_ready_confirmed(false, false));
        assert!(!wake_probe_ready_confirmed(true, false));
        assert!(wake_probe_ready_confirmed(true, true));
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
        stall_breaker_enabled_from, top_spin_sample,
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
    fn stall_breaker_is_opt_in_only() {
        // Default off (unset, "0", junk): no fabricated semaphore completions
        // in a normal run, so a ring consumer can never be woken past an
        // empty slot by the breaker. Explicit opt-ins turn it on.
        assert!(!stall_breaker_enabled_from(None));
        assert!(!stall_breaker_enabled_from(Some("0")));
        assert!(!stall_breaker_enabled_from(Some("off")));
        assert!(!stall_breaker_enabled_from(Some("junk")));
        assert!(stall_breaker_enabled_from(Some("1")));
        assert!(stall_breaker_enabled_from(Some(" on ")));
        assert!(stall_breaker_enabled_from(Some("TRUE")));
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
    fn build_provenance_time_formats_epoch_and_leap_day() {
        assert_eq!(super::format_unix_utc(0), "1970-01-01 00:00:00 UTC");
        // 2024-02-29 12:34:56 UTC.
        assert_eq!(
            super::format_unix_utc(1_709_210_096),
            "2024-02-29 12:34:56 UTC"
        );
        // Day rollover and a pre-2000 date (2000-01-01 00:00:00 UTC).
        assert_eq!(
            super::format_unix_utc(946_684_800),
            "2000-01-01 00:00:00 UTC"
        );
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
        // Splash read and cleared, with a live manager: picker.
        assert_eq!(
            sample(Some(0), Some(0x50), None).flow_hint(),
            Some("picker")
        );
        // Splash unreadable: unknown, never asserted as cleared.
        assert_eq!(sample(None, Some(0x50), None).flow_hint(), None);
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
mod futex_recheck_tests {
    use super::{
        FUTEX_RECHECK_MAX, FUTEX_RECHECK_MIN_TURNS, FutexRecheck, futex_recheck_classified,
        futex_recheck_dispatched, futex_recheck_due,
    };

    fn parked(teb: u64, turn: usize, futex: Option<bool>) -> FutexRecheck {
        FutexRecheck {
            teb,
            futex,
            last_turn: turn,
            forced: 0,
        }
    }

    #[test]
    fn recheck_is_classified_bounded_and_capped() {
        // Unclassified and non-futex waiters are never rechecked.
        let mut state = parked(0xE000, 100, None);
        assert!(!futex_recheck_due(state, 164, false));
        futex_recheck_classified(&mut state, 164, false);
        assert!(!futex_recheck_due(state, 10_000, false));
        // A futex waiter waits the full interval; the rate limit wins.
        let mut state = parked(0xE000, 164, Some(true));
        assert!(!futex_recheck_due(state, 227, false));
        assert!(futex_recheck_due(state, 228, false));
        assert!(!futex_recheck_due(state, 228, true));
        // Exactly FUTEX_RECHECK_MAX dispatches, then never again.
        for i in 0..FUTEX_RECHECK_MAX {
            let turn = 228 + usize::from(i) * FUTEX_RECHECK_MIN_TURNS;
            assert!(futex_recheck_due(state, turn, false), "recheck {i}");
            futex_recheck_dispatched(&mut state, turn);
        }
        assert_eq!(state.forced, FUTEX_RECHECK_MAX);
        assert!(!futex_recheck_due(state, usize::MAX / 2, false));
    }

    /// Two-thread futex model of the guest's packed lock word. The holder
    /// frees the word at `release_turn` on the positive-word path, which
    /// deliberately posts no semaphore token. The waiter can only run its
    /// post-wait re-CAS through the bounded recheck, and must acquire on
    /// the first recheck after the release.
    #[test]
    fn two_thread_futex_acquires_within_the_bounded_rechecks_after_a_no_post_release() {
        let mut waiter = parked(0xE000, 10, Some(true));
        let mut owner: Option<u32> = Some(1);
        let release_turn = 130;
        let mut acquired = None;
        for turn in 1..=1024 {
            if turn == release_turn {
                owner = None; // positive-word release: no semaphore post
            }
            if futex_recheck_due(waiter, turn, false) {
                if owner.is_none() {
                    acquired = Some(turn);
                    break;
                }
                futex_recheck_dispatched(&mut waiter, turn);
            }
        }
        // Parked at 10: rechecks at 74 (still held) and 138 (acquired).
        assert_eq!(acquired, Some(138));
        assert_eq!(waiter.forced, 1);
    }

    /// The holder parks before release. It is a lock holder, not a
    /// futex-manager waiter, so classification gives it no recheck at all;
    /// the waiter behind it is the only thread that earns bounded
    /// rechecks, and a new park sequence would start it over.
    #[test]
    fn parked_holder_is_not_rechecked_but_its_futex_waiter_is() {
        let mut holder = parked(0xE100, 0, None);
        futex_recheck_classified(&mut holder, 64, false);
        assert!(!futex_recheck_due(holder, 10_000, false));
        let mut waiter = parked(0xE000, 5, Some(true));
        let mut rechecks = 0;
        for turn in 1..=200 {
            if futex_recheck_due(waiter, turn, false) {
                rechecks += 1;
                futex_recheck_dispatched(&mut waiter, turn);
            }
        }
        // Parked at 5: due at 69, 133 and 197 -> three rechecks in 200 turns.
        assert_eq!(rechecks, 3);
        assert_eq!(waiter.forced, 3);
    }
}

#[cfg(test)]
mod holder_boost_tests {
    use super::{
        BLOCKED_BOOST_TURNS, DEFAULT_READY_AGING_K, TierPick, aging_force_fifo, aging_k_from,
        aging_streak_next, any_long_blocked_in, blocked_exceeds_boost, blocked_turns,
        effective_releaser_credit, front_yield_rotates, front_yield_streak_next,
        last_releaser_after_pick, long_blocked_into, pick_ready, tier_pick_for,
        two_runnable_queued,
    };
    use std::collections::{BTreeMap, VecDeque};

    fn queue(ids: &[u32]) -> VecDeque<u32> {
        ids.iter().copied().collect()
    }

    /// Resolve the index `pick_ready` returns to the queued id at that
    /// slot, for assertions phrased in thread ids.
    fn pick_id(
        queue: &VecDeque<u32>,
        boosted: Option<u32>,
        front_woken: &[u32],
        runnable: impl Fn(u32) -> bool,
    ) -> Option<u32> {
        pick_ready(queue, boosted, front_woken, runnable).map(|index| queue[index])
    }

    #[test]
    fn boosted_runnable_thread_is_picked_first_for_one_pick() {
        let ready = queue(&[2, 3, 1]);
        // Releaser 1 sits at the back (its signaling slice ended on a
        // full quantum, so it requeued back): the boost takes it now.
        // `pick_ready` returns its queue index (2), which the caller
        // removes directly with no second position scan.
        assert_eq!(pick_ready(&ready, Some(1), &[], |_| true), Some(2));
        assert_eq!(pick_id(&ready, Some(1), &[], |_| true), Some(1));
        // No boost: plain FIFO, unchanged.
        assert_eq!(pick_id(&ready, None, &[], |_| true), Some(2));
        // Boosted thread not queued (ended/blocked since signaling):
        // FIFO, never an invented pick.
        assert_eq!(pick_id(&ready, Some(9), &[], |_| true), Some(2));
        // Suspended everywhere runnable-filter applies to the boost too.
        assert_eq!(pick_id(&ready, Some(1), &[], |id| id != 1), Some(2));
        // Empty queue stays empty.
        assert_eq!(pick_ready(&queue(&[]), Some(1), &[], |_| true), None);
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
    fn long_blocked_subset_keeps_only_entries_past_the_boost_threshold() {
        // The per-pick snapshot `next_ready` walks: exactly the
        // entries `transitive_holder_head`'s own filter would keep,
        // in id order — so the head over the subset equals the head
        // over the full parked map at every turn count.
        let parked = BTreeMap::from([(3, 600_usize), (5, 500), (7, 400), (9, 650)]);
        let mut out = Vec::new();
        // Turn 656: ages 56/156/256/6 — nobody past 256 (7 waited
        // exactly 256).
        long_blocked_into(&parked, 656, &mut out);
        assert!(out.is_empty());
        // Turn 657: only thread 7 (257 turns) qualifies.
        long_blocked_into(&parked, 657, &mut out);
        assert_eq!(out, vec![(7, 400)]);
        // Turn 1000: ages 400/500/600/350 — all four qualify, so
        // the subset is the full map, id order retained.
        long_blocked_into(&parked, 1000, &mut out);
        assert_eq!(out, vec![(3, 600), (5, 500), (7, 400), (9, 650)]);
        // Turn-counter reset (turns behind every park turn): empty.
        long_blocked_into(&parked, 10, &mut out);
        assert!(out.is_empty());
        long_blocked_into(&BTreeMap::new(), 10_000, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn boost_gate_needs_two_runnable_threads() {
        // The transitive walk is skipped unless a boost can change the pick.
        let ready = queue(&[1, 2, 3]);
        assert!(!two_runnable_queued(ready.iter(), |_| false));
        assert!(!two_runnable_queued(ready.iter(), |id| id == 2));
        assert!(two_runnable_queued(ready.iter(), |id| id != 2));
        assert!(two_runnable_queued(ready.iter(), |id| id <= 2));
        assert!(!two_runnable_queued(queue(&[]).iter(), |_| true));
        assert!(!two_runnable_queued(queue(&[7]).iter(), |_| true));
    }

    #[test]
    fn a_forced_pick_is_independent_of_the_boost() {
        // Premise of the gate: with fewer than two runnable queued threads,
        // `pick_ready` returns the same slot for every boost value, so
        // skipping the walk that computes the boost cannot change the pick.
        let ready = queue(&[5, 6]);
        let runnable = |id: u32| id == 6;
        assert!(!two_runnable_queued(ready.iter(), runnable));
        for boost in [None, Some(5), Some(6)] {
            assert_eq!(pick_ready(&ready, boost, &[], runnable), Some(1));
        }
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
            let id = pick_id(&ready, None, &[], |_| true).expect("a ready thread");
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
        assert_eq!(pick_id(&ready, Some(holder), &[], |_| true), Some(holder));
        ready.retain(|&queued| queued != holder);
        assert_eq!(pick_id(&ready, None, &[], |_| true), Some(spinner));
    }

    #[test]
    fn releaser_no_repeat_rearms_only_after_another_threads_pick() {
        // Mirror of `next_ready`'s releaser composition at the pure
        // level: effective credit (`effective_releaser_credit`), pick
        // (`pick_ready`), tier classification (`tier_pick_for`), and
        // the record update (`last_releaser_after_pick`).
        fn pick(
            last: &mut Option<u32>,
            ready: &VecDeque<u32>,
            front_woken: &[u32],
            transitive: Option<u32>,
            credit: Option<u32>,
        ) -> (u32, TierPick) {
            let effective_credit = effective_releaser_credit(transitive, credit, *last);
            let effective = transitive.or(effective_credit);
            let id = pick_id(ready, effective, front_woken, |_| true).expect("a ready thread");
            let tier = tier_pick_for(id, front_woken, transitive, effective_credit);
            *last = last_releaser_after_pick(*last, tier, id);
            (id, tier)
        }

        let spinner = 1;
        let holder = 2;
        let mut last = None;
        // Holder signals while a waiter is long-blocked: the boost
        // picks it immediately (releaser tier) and records it.
        let ready = queue(&[spinner, holder]);
        assert_eq!(
            pick(&mut last, &ready, &[], None, Some(holder)),
            (holder, TierPick::Releaser)
        );
        assert_eq!(last, Some(holder));
        // Holder signals again on its next slice: the identical credit
        // is dropped by the no-repeat rule, FIFO runs the spinner, and
        // that non-releaser pick clears the record.
        assert_eq!(
            pick(&mut last, &ready, &[], None, Some(holder)),
            (spinner, TierPick::Fifo)
        );
        assert_eq!(last, None);
        // Re-armed: the next identical credit is honored again instead
        // of being dropped against the stale record.
        assert_eq!(
            pick(&mut last, &ready, &[], None, Some(holder)),
            (holder, TierPick::Releaser)
        );
        assert_eq!(last, Some(holder));
        // A front-woken pick of the holder is a non-releaser tier pick of
        // the same thread: it keeps the record (the holder just ran, so
        // re-honoring its credit next would let it alternate picks with
        // itself and starve the queue), and a following credit is dropped.
        assert_eq!(
            pick(
                &mut last,
                &queue(&[holder, spinner]),
                &[holder],
                None,
                Some(holder)
            ),
            (holder, TierPick::FrontWoken)
        );
        assert_eq!(last, Some(holder));
        assert_eq!(effective_releaser_credit(None, Some(holder), last), None);
        // Only a pick of another thread re-arms the boost.
        assert_eq!(
            pick(&mut last, &queue(&[spinner, holder]), &[], None, None),
            (spinner, TierPick::Fifo)
        );
        assert_eq!(last, None);
        assert_eq!(
            effective_releaser_credit(None, Some(holder), last),
            Some(holder)
        );
        // A transitive head still suppresses the credit outright, and
        // a transitive pick clears the record like any non-releaser
        // pick.
        assert_eq!(
            effective_releaser_credit(Some(spinner), Some(holder), None),
            None
        );
        let mut last = Some(holder);
        assert_eq!(
            pick(
                &mut last,
                &queue(&[spinner, holder]),
                &[],
                Some(spinner),
                Some(holder)
            ),
            (spinner, TierPick::Transitive)
        );
        assert_eq!(last, None);
    }

    #[test]
    fn transitive_head_cannot_starve_ready_thread_forever() {
        // Default wiring, pinned pure: unset/invalid -> default cap,
        // `"0"` is the explicit off path, any other value is the cap.
        assert_eq!(aging_k_from(None), DEFAULT_READY_AGING_K);
        assert_eq!(aging_k_from(Some("0")), 0);
        assert_eq!(aging_k_from(Some("24")), 24);
        assert_eq!(aging_k_from(Some("junk")), DEFAULT_READY_AGING_K);

        // Mirror of `next_ready`'s tier composition plus `turn`'s
        // Preempted requeue, for the shape the transitive tier exists
        // for: a waiter stays long-blocked with a waits-for chain to
        // head 1, so `transitive_raw` is `Some(1)` at every pick (the
        // tier is recomputed, never consumed), while victim 2 sits
        // Ready in the queue. Head slices never park, end, or release
        // the chain. `front_slices` selects the slice-end shape:
        // front-requeue with the 8-turn rotation, or full-quantum
        // back-requeue. Returns the pick number that first runs the
        // victim, or `None` if it never runs within the bound.
        fn victim_pick(cap: u32, front_slices: bool) -> Option<usize> {
            let (head, victim) = (1, 2);
            let mut ready = queue(&[head, victim]);
            let mut aging_streak = 0u32;
            let mut front_streak = 0u32;
            for pick in 1..=10_000usize {
                let forced = aging_force_fifo(aging_streak, cap);
                let boosted = if forced { None } else { Some(head) };
                let id = pick_id(&ready, boosted, &[], |_| true).expect("a ready thread");
                let tier = if forced {
                    TierPick::Fifo
                } else {
                    tier_pick_for(id, &[], Some(head), None)
                };
                aging_streak = aging_streak_next(aging_streak, tier == TierPick::Fifo);
                ready.retain(|&queued| queued != id);
                if id == victim {
                    return Some(pick);
                }
                assert_eq!(id, head);
                if front_slices {
                    front_streak = front_yield_streak_next(front_streak, true, true);
                    if front_yield_rotates(front_streak) {
                        front_streak = 0;
                        ready.push_back(id);
                    } else {
                        ready.push_front(id);
                    }
                } else {
                    ready.push_back(id);
                }
            }
            None
        }

        // Pre-fix behaviour (guard off): the re-minted transitive head
        // wins every pick and the victim never runs, in either
        // slice-end shape.
        assert_eq!(victim_pick(0, true), None);
        assert_eq!(victim_pick(0, false), None);
        // Default-on guard: the victim runs within the aging bound —
        // exactly at pick cap+1 in both shapes (the forced-FIFO pick
        // lands after the head's second rotation to the queue back,
        // or behind the victim's head-of-queue back-requeue order).
        for front_slices in [true, false] {
            let bound = victim_pick(DEFAULT_READY_AGING_K, front_slices)
                .expect("victim runs under the default aging guard");
            assert_eq!(bound, DEFAULT_READY_AGING_K as usize + 1);
        }
    }

    #[test]
    fn front_woken_waiter_beats_releaser_boost_on_the_immediate_pick() {
        // The 123/249 graph-freeze shape at the pick level: holder 1
        // released the registry lock (its slice signaled, earning the
        // one-turn boost while graph-latch waiters sit long-blocked),
        // `wake` consumed the waiter's signal and front-inserted
        // waiter 9 ahead of holder 1. The boost used to override that
        // front-insertion, so the holder re-acquired the lock before
        // the waiter's post-wait recheck ran: signal consumed, recheck
        // parked INFINITE again, deterministically, every release.
        let ready = queue(&[9, 1, 2]); // woken waiter, releaser/holder, spinner
        assert_eq!(pick_id(&ready, Some(1), &[9], |_| true), Some(9));
        // Negative control: with no front-woken record the boost keeps
        // its existing effect (releaser first, ahead of FIFO).
        assert_eq!(pick_id(&ready, Some(1), &[], |_| true), Some(1));
        // A front-woken waiter that is suspended (or no longer queued)
        // invents no pick: the boost applies as before.
        assert_eq!(pick_id(&ready, Some(1), &[9], |id| id != 9), Some(1));
        assert_eq!(pick_id(&ready, Some(1), &[7], |_| true), Some(1));
        // Several same-pass completions keep oldest-waiter order.
        let ready = queue(&[9, 8, 1]);
        assert_eq!(pick_id(&ready, Some(1), &[9, 8], |_| true), Some(9));
        assert_eq!(pick_id(&ready, Some(1), &[9, 8], |id| id != 9), Some(8));
    }
}

#[cfg(test)]
mod latch_stall_tests {
    use super::{
        GRAPH_PLATEAU_SNAPSHOTS, LATCH_STALL_GLOBAL_VALUE, LATCH_STALL_SNAPSHOTS, LatchStallKind,
        LatchStallState, graph_latch_armed,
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
                state.observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(3), Some(0), None, None),
                None
            );
        }
        let summary = state
            .observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(3), Some(0), None, None)
            .expect("armed global persisted for 10 snapshots");
        assert_eq!(summary.kind, LatchStallKind::Global);
        assert_eq!(summary.snapshots, LATCH_STALL_SNAPSHOTS);
        assert_eq!(summary.latch_global, Some(LATCH_STALL_GLOBAL_VALUE));
        assert_eq!(summary.graph_outstanding, Some(3));
        assert_eq!(summary.graph_latch48, Some(0));
        // One-shot per episode: still persisted, no second marker.
        assert_eq!(
            state.observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(3), Some(0), None, None),
            None
        );
        // A different counter value ends the episode; a fresh
        // persistence run dumps again.
        assert_eq!(
            state.observe(Some(0x8000_0000), Some(3), Some(0), None, None),
            None
        );
        for _ in 0..LATCH_STALL_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(3), Some(0), None, None),
                None
            );
        }
        assert!(
            state
                .observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(3), Some(0), None, None)
                .is_some()
        );
    }

    #[test]
    fn zero_graph_outstanding_while_armed_dumps_immediately_once() {
        let mut state = LatchStallState::default();
        // Unarmed latch / nonzero outstanding / unreadable: no episode.
        assert_eq!(state.observe(None, Some(0), Some(0), None, None), None);
        assert_eq!(state.observe(None, Some(0), Some(1), None, None), None);
        assert_eq!(state.observe(None, Some(1), Some(ARMED), None, None), None);
        assert_eq!(state.observe(None, None, Some(ARMED), None, None), None);
        assert_eq!(state.observe(None, Some(0), None, None, None), None);
        let summary = state
            .observe(None, Some(0), Some(ARMED), None, None)
            .expect("zero outstanding while the graph latch is armed");
        assert_eq!(summary.kind, LatchStallKind::GraphZero);
        assert_eq!(summary.snapshots, 1);
        assert_eq!(summary.graph_outstanding, Some(0));
        assert_eq!(summary.graph_latch48, Some(ARMED));
        // Still holding: no second marker this episode.
        assert_eq!(state.observe(None, Some(0), Some(ARMED), None, None), None);
        // Work enqueued ends the episode; zero-while-armed again dumps.
        assert_eq!(state.observe(None, Some(2), Some(ARMED), None, None), None);
        assert!(
            state
                .observe(None, Some(0), Some(ARMED), None, None)
                .is_some()
        );
    }

    #[test]
    fn reset_clears_both_episodes() {
        let mut state = LatchStallState::default();
        for _ in 0..LATCH_STALL_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(0), Some(0), None, None),
                None
            );
        }
        state.reset();
        // Counter restarted: the interrupted run no longer counts.
        for _ in 0..LATCH_STALL_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(0), Some(0), None, None),
                None
            );
        }
        assert!(
            state
                .observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(0), Some(0), None, None)
                .is_some()
        );
    }

    #[test]
    fn graph_plateau_dumps_once_after_ten_unchanged_snapshots() {
        let mut state = LatchStallState::default();
        for _ in 0..GRAPH_PLATEAU_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(None, Some(123), Some(ARMED), Some(140), Some(9)),
                None
            );
        }
        let summary = state
            .observe(None, Some(123), Some(ARMED), Some(140), Some(9))
            .expect("nonzero outstanding unchanged while armed for 10 snapshots");
        assert_eq!(summary.kind, LatchStallKind::GraphPlateau);
        assert_eq!(summary.snapshots, GRAPH_PLATEAU_SNAPSHOTS);
        assert_eq!(summary.graph_outstanding, Some(123));
        assert_eq!(summary.graph_latch48, Some(ARMED));
        assert_eq!(summary.graph_nodes_count, Some(140));
        assert_eq!(summary.graph_latch_count, Some(9));
        // One-shot per episode: still unchanged, no second marker.
        assert_eq!(
            state.observe(None, Some(123), Some(ARMED), Some(140), Some(9)),
            None
        );
    }

    #[test]
    fn graph_plateau_resets_when_outstanding_changes() {
        let mut state = LatchStallState::default();
        for _ in 0..GRAPH_PLATEAU_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(None, Some(123), Some(ARMED), None, None),
                None
            );
        }
        // A changed value restarts the run at one, so the interrupted
        // 123 run never reaches the threshold.
        assert_eq!(
            state.observe(None, Some(124), Some(ARMED), None, None),
            None
        );
        for _ in 0..GRAPH_PLATEAU_SNAPSHOTS - 2 {
            assert_eq!(
                state.observe(None, Some(124), Some(ARMED), None, None),
                None
            );
        }
        let summary = state
            .observe(None, Some(124), Some(ARMED), None, None)
            .expect("124 persisted for a fresh 10-snapshot run");
        assert_eq!(summary.kind, LatchStallKind::GraphPlateau);
        assert_eq!(summary.graph_outstanding, Some(124));
        // Changing back re-arms the one-shot for the new value.
        for _ in 0..GRAPH_PLATEAU_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(None, Some(123), Some(ARMED), None, None),
                None
            );
        }
        assert_eq!(
            state
                .observe(None, Some(123), Some(ARMED), None, None)
                .expect("123 persisted again after the change")
                .kind,
            LatchStallKind::GraphPlateau
        );
    }

    #[test]
    fn graph_plateau_never_fires_for_none_unarmed_or_zero() {
        // Unreadable outstanding never satisfies the plateau.
        let mut state = LatchStallState::default();
        for _ in 0..GRAPH_PLATEAU_SNAPSHOTS + 2 {
            assert_eq!(state.observe(None, None, Some(ARMED), None, None), None);
        }
        // A disarmed latch (absent, zero, or any value without the
        // arm bit) never satisfies it either.
        for latch48 in [None, Some(0), Some(1), Some(0x7fff_ffff)] {
            let mut state = LatchStallState::default();
            for _ in 0..GRAPH_PLATEAU_SNAPSHOTS + 2 {
                assert_eq!(state.observe(None, Some(123), latch48, None, None), None);
            }
        }
        // Zero outstanding is GraphZero territory (fires once), never
        // a plateau, however long it persists.
        let mut state = LatchStallState::default();
        let mut kinds = Vec::new();
        for _ in 0..GRAPH_PLATEAU_SNAPSHOTS + 2 {
            if let Some(summary) = state.observe(None, Some(0), Some(ARMED), None, None) {
                kinds.push(summary.kind);
            }
        }
        assert_eq!(kinds, vec![LatchStallKind::GraphZero]);
        // An unreadable snapshot interrupts a plateau run: the count
        // restarts from the next readable value.
        let mut state = LatchStallState::default();
        for _ in 0..GRAPH_PLATEAU_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(None, Some(123), Some(ARMED), None, None),
                None
            );
        }
        assert_eq!(state.observe(None, None, Some(ARMED), None, None), None);
        for _ in 0..GRAPH_PLATEAU_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(None, Some(123), Some(ARMED), None, None),
                None
            );
        }
        assert_eq!(
            state
                .observe(None, Some(123), Some(ARMED), None, None)
                .expect("plateau re-earned after the interruption")
                .kind,
            LatchStallKind::GraphPlateau
        );
    }

    #[test]
    fn graph_zero_keeps_precedence_over_plateau() {
        let mut state = LatchStallState::default();
        for _ in 0..GRAPH_PLATEAU_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(None, Some(123), Some(ARMED), None, None),
                None
            );
        }
        // The tenth snapshot reads zero while armed: GraphZero fires
        // (precedence preserved), and the plateau run resets with it.
        let summary = state
            .observe(None, Some(0), Some(ARMED), None, None)
            .expect("zero outstanding while armed");
        assert_eq!(summary.kind, LatchStallKind::GraphZero);
        for _ in 0..GRAPH_PLATEAU_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(None, Some(123), Some(ARMED), None, None),
                None
            );
        }
        assert_eq!(
            state
                .observe(None, Some(123), Some(ARMED), None, None)
                .expect("plateau only after a fresh full run")
                .kind,
            LatchStallKind::GraphPlateau
        );
    }

    #[test]
    fn graph_plateau_is_diagnostic_only_and_consumes_no_other_episode() {
        // Safety proof: `observe` takes only snapshot scalars — no
        // `&Scheduler`, services, guest memory, or wake generation —
        // so firing cannot signal, consume, or wake anything, and
        // cannot reach the stall-breaker or watchdog feeder. The
        // behavioral half: after a plateau marker, the other
        // conditions still fire on their own episodes (plateau
        // consumed neither one's one-shot credit) and plateau itself
        // does not repeat.
        let mut state = LatchStallState::default();
        for _ in 0..GRAPH_PLATEAU_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(None, Some(123), Some(ARMED), None, None),
                None
            );
        }
        assert_eq!(
            state
                .observe(None, Some(123), Some(ARMED), None, None)
                .expect("plateau fired")
                .kind,
            LatchStallKind::GraphPlateau
        );
        assert_eq!(
            state.observe(None, Some(123), Some(ARMED), None, None),
            None
        );
        // The armed latch was not consumed by the plateau marker:
        // zero-while-armed still dumps GraphZero immediately after.
        assert_eq!(
            state
                .observe(None, Some(0), Some(ARMED), None, None)
                .expect("graph-zero still fires after plateau")
                .kind,
            LatchStallKind::GraphZero
        );
        // Nor was the global condition's credit consumed.
        assert_eq!(state.observe(None, Some(0), Some(0), None, None), None);
        for _ in 0..LATCH_STALL_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(0), Some(0), None, None),
                None
            );
        }
        assert_eq!(
            state
                .observe(Some(LATCH_STALL_GLOBAL_VALUE), Some(0), Some(0), None, None)
                .expect("global still fires after plateau")
                .kind,
            LatchStallKind::Global
        );
    }

    #[test]
    fn reset_clears_plateau_episode() {
        let mut state = LatchStallState::default();
        for _ in 0..GRAPH_PLATEAU_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(None, Some(123), Some(ARMED), None, None),
                None
            );
        }
        state.reset();
        for _ in 0..GRAPH_PLATEAU_SNAPSHOTS - 1 {
            assert_eq!(
                state.observe(None, Some(123), Some(ARMED), None, None),
                None
            );
        }
        assert_eq!(
            state
                .observe(None, Some(123), Some(ARMED), None, None)
                .expect("plateau after a fresh run post-reset")
                .kind,
            LatchStallKind::GraphPlateau
        );
    }
}

#[cfg(test)]
mod tier_pick_counter_tests {
    use super::{
        TierPick, TierPickCounters, TierPickSnapshot, aging_force_fifo, aging_streak_next,
        tier_pick_for,
    };

    #[test]
    fn tier_classification_keeps_pick_precedence() {
        // Front-woken outranks every boost, transitive outranks the
        // releaser credit, and anything else is FIFO — the same order
        // `next_ready`/`pick_ready` apply, so the recorded tier names
        // the tier that actually produced the pick.
        assert_eq!(
            tier_pick_for(9, &[8, 9], Some(9), Some(9)),
            TierPick::FrontWoken
        );
        assert_eq!(
            tier_pick_for(9, &[8], Some(9), Some(9)),
            TierPick::Transitive
        );
        assert_eq!(tier_pick_for(9, &[8], None, Some(9)), TierPick::Releaser);
        assert_eq!(tier_pick_for(9, &[8], None, None), TierPick::Fifo);
        assert_eq!(tier_pick_for(9, &[], Some(8), Some(8)), TierPick::Fifo);
    }

    #[test]
    fn aging_guard_forces_fifo_at_cap_and_resets_on_fifo() {
        // Disabled at cap 0 regardless of streak.
        assert!(!aging_force_fifo(100, 0));
        // Below cap: no forcing; at cap: force exactly one FIFO pick.
        assert!(!aging_force_fifo(7, 8));
        assert!(aging_force_fifo(8, 8));
        assert!(aging_force_fifo(9, 8));
        // Non-FIFO picks advance the streak, FIFO resets it.
        assert_eq!(aging_streak_next(0, false), 1);
        assert_eq!(aging_streak_next(7, false), 8);
        assert_eq!(aging_streak_next(8, true), 0);
        assert_eq!(aging_streak_next(u32::MAX, false), u32::MAX);
    }

    #[test]
    fn tier_labels_match_the_existing_pick_log() {
        assert_eq!(TierPick::FrontWoken.as_str(), "front-woken");
        assert_eq!(TierPick::Transitive.as_str(), "transitive");
        assert_eq!(TierPick::Releaser.as_str(), "releaser");
        assert_eq!(TierPick::Fifo.as_str(), "fifo");
    }

    #[test]
    fn counters_record_each_tier_independently_and_reset() {
        // The counter type carries no trace flag: the `cix_trace`
        // gate lives at the `next_ready` call site (the milestone
        // line in trace-only `cix_snapshot` is the sole reader), so
        // recording here is unconditional by construction, and a
        // reset run starts from zero.
        let counters = TierPickCounters::default();
        assert_eq!(counters.snapshot(), TierPickSnapshot::default());
        counters.record(TierPick::FrontWoken);
        counters.record(TierPick::FrontWoken);
        counters.record(TierPick::Transitive);
        counters.record(TierPick::Releaser);
        counters.record(TierPick::Fifo);
        counters.record(TierPick::Fifo);
        counters.record(TierPick::Fifo);
        assert_eq!(
            counters.snapshot(),
            TierPickSnapshot {
                front_woken: 2,
                transitive: 1,
                releaser: 1,
                fifo: 3,
            }
        );
        counters.reset();
        assert_eq!(counters.snapshot(), TierPickSnapshot::default());
    }
}

#[cfg(test)]
mod deadlock_cycle_tests {
    use super::{
        DEADLOCK_CYCLE_SNAPSHOTS, DeadlockCycleState, DeadlockEdge, EdgeWait, edge_wait_from_probe,
        find_waits_for_cycle, pick_ready, probe_has_edge, transitive_holder_head,
        waits_for_chain_head,
    };
    use crate::services::threads::{SrwMode, WaitProbe};
    use std::collections::{BTreeMap, VecDeque};

    /// Resolve the index `pick_ready` returns to the queued id at that
    /// slot, for assertions phrased in thread ids.
    fn pick_id(
        queue: &VecDeque<u32>,
        boosted: Option<u32>,
        front_woken: &[u32],
        runnable: impl Fn(u32) -> bool,
    ) -> Option<u32> {
        pick_ready(queue, boosted, front_woken, runnable).map(|index| queue[index])
    }

    fn edge(owner: u32, lock: u64) -> DeadlockEdge {
        DeadlockEdge {
            owner,
            target: format!("section@{lock:#x}"),
        }
    }

    /// Thread 1 parked on a section thread 2 owns; thread 2 parked on a
    /// section thread 1 owns: the circular wait no wakeup can break.
    fn two_thread_cycle() -> BTreeMap<u32, DeadlockEdge> {
        BTreeMap::from([(1, edge(2, 0x1000)), (2, edge(1, 0x2000))])
    }

    #[test]
    fn two_thread_cs_cycle_detected_after_persistence() {
        let edges = two_thread_cycle();
        assert_eq!(find_waits_for_cycle(&edges), Some(vec![1, 2]));
        let mut state = DeadlockCycleState::default();
        for _ in 0..DEADLOCK_CYCLE_SNAPSHOTS - 1 {
            assert_eq!(state.observe(&edges, false), None);
        }
        let summary = state
            .observe(&edges, false)
            .expect("cycle persisted for the snapshot threshold");
        assert_eq!(summary.threads, vec![1, 2]);
        assert_eq!(summary.snapshots, DEADLOCK_CYCLE_SNAPSHOTS);
        assert_eq!(
            summary.waits,
            vec![
                (1, 2, "section@0x1000".to_owned()),
                (2, 1, "section@0x2000".to_owned()),
            ]
        );
        // One-shot per episode: still cycling, no second marker.
        assert_eq!(state.observe(&edges, false), None);
        // The cycle breaks (one owner released): the episode ends and a
        // later identical cycle is a new episode that dumps again.
        let broken = BTreeMap::from([(1, edge(2, 0x1000))]);
        assert_eq!(state.observe(&broken, false), None);
        for _ in 0..DEADLOCK_CYCLE_SNAPSHOTS - 1 {
            assert_eq!(state.observe(&edges, false), None);
        }
        assert!(state.observe(&edges, false).is_some());
    }

    #[test]
    fn two_thread_cs_cycle_detected_immediately_on_forced_wake() {
        // The forced wake pass observes with `immediate`: every member
        // is blocked and no ready thread remains to break the cycle.
        let mut state = DeadlockCycleState::default();
        let summary = state
            .observe(&two_thread_cycle(), true)
            .expect("forced observation dumps on the first pass");
        assert_eq!(summary.threads, vec![1, 2]);
        assert_eq!(summary.snapshots, 1);
        assert_eq!(state.observe(&two_thread_cycle(), true), None);
    }

    #[test]
    fn acyclic_long_wait_chain_is_not_flagged() {
        // 1 waits on 2, 2 waits on 3, 3 waits on an event (no edge):
        // a long-blocked chain, not a cycle, however long it persists.
        let edges = BTreeMap::from([(1, edge(2, 0x1000)), (2, edge(3, 0x2000))]);
        assert_eq!(find_waits_for_cycle(&edges), None);
        let mut state = DeadlockCycleState::default();
        for _ in 0..20 {
            assert_eq!(state.observe(&edges, false), None);
            assert_eq!(state.observe(&edges, true), None);
        }
    }

    #[test]
    fn chain_into_cycle_reports_only_the_cycle() {
        // 1 waits on 2, but only 2 and 3 wait on each other.
        let edges = BTreeMap::from([
            (1, edge(2, 0x3000)),
            (2, edge(3, 0x1000)),
            (3, edge(2, 0x2000)),
        ]);
        assert_eq!(find_waits_for_cycle(&edges), Some(vec![2, 3]));
        let mut state = DeadlockCycleState::default();
        let summary = state
            .observe(&edges, true)
            .expect("forced observation dumps the cycle subset");
        assert_eq!(summary.threads, vec![2, 3]);
        assert_eq!(summary.waits.len(), 2);
    }

    #[test]
    fn self_wait_is_not_a_cycle() {
        let edges = BTreeMap::from([(1, edge(1, 0x1000))]);
        assert_eq!(find_waits_for_cycle(&edges), None);
        let mut state = DeadlockCycleState::default();
        assert_eq!(state.observe(&edges, true), None);
    }

    #[test]
    fn reset_clears_the_episode() {
        let mut state = DeadlockCycleState::default();
        assert!(state.observe(&two_thread_cycle(), true).is_some());
        state.reset();
        for _ in 0..DEADLOCK_CYCLE_SNAPSHOTS - 1 {
            assert_eq!(state.observe(&two_thread_cycle(), false), None);
        }
        assert!(state.observe(&two_thread_cycle(), false).is_some());
    }

    /// InitOnce-flavored edge: `waiter` parked on the guard at `once`,
    /// owned (being initialized) by `owner`.
    fn init_once_edge(owner: u32, once: u64) -> DeadlockEdge {
        DeadlockEdge {
            owner,
            target: format!("initonce@{once:#x}"),
        }
    }

    #[test]
    fn ab_ba_section_initonce_cycle_found_and_dumped() {
        // Codex case (ii): A (1) holds the InitOnce and parks on B's
        // section; B (2) parks on A's guard. Mixed edge kinds in one
        // union graph still form the circular wait.
        let edges = BTreeMap::from([(1, edge(2, 0x2000)), (2, init_once_edge(1, 0x9000))]);
        assert_eq!(find_waits_for_cycle(&edges), Some(vec![1, 2]));
        // No chain head exists in a cycle: transitive boost stands
        // down (the alarm, not the boost, owns this case).
        assert_eq!(waits_for_chain_head(&edges, 1), None);
        assert_eq!(waits_for_chain_head(&edges, 2), None);
        let mut state = DeadlockCycleState::default();
        let summary = state
            .observe(&edges, true)
            .expect("forced observation dumps the mixed-kind cycle");
        assert_eq!(summary.threads, vec![1, 2]);
        assert_eq!(
            summary.waits,
            vec![
                (1, 2, "section@0x2000".to_owned()),
                (2, 1, "initonce@0x9000".to_owned()),
            ]
        );
        assert_eq!(state.observe(&edges, true), None);
    }

    #[test]
    fn initializer_ready_is_picked_consecutively_while_contender_long_blocked() {
        // Codex case (i): contender 3 parked >256 turns on thread 2's
        // InitOnce guard; initializer 2 is Ready behind spinner 1.
        // The transitive head is recomputed per pick (not consumed),
        // so 2 is picked turn after turn until it parks or finishes.
        let initializer = 2;
        let contender = 3;
        let edges = BTreeMap::from([(contender, init_once_edge(initializer, 0x9000))]);
        let parked = vec![(contender, 0_usize)];
        let turns = 300;
        assert_eq!(
            transitive_holder_head(&edges, &parked, turns),
            Some(initializer)
        );
        let mut ready: VecDeque<u32> = VecDeque::from([1, initializer]);
        for _ in 0..3 {
            let head = transitive_holder_head(&edges, &parked, turns)
                .expect("contender still long-blocked behind the guard");
            let id = pick_id(&ready, Some(head), &[], |_| true).expect("a ready thread");
            assert_eq!(id, initializer);
            ready.retain(|&queued| queued != id);
            ready.push_back(id);
        }
        // Below the long-blocked threshold there is no transitive
        // boost and the pick is plain FIFO.
        for _ in 0..3 {
            assert_eq!(transitive_holder_head(&edges, &parked, 256), None);
        }
        assert_eq!(pick_id(&ready, None, &[], |_| true), Some(1));
    }

    #[test]
    fn non_edged_probe_kinds_build_no_edges_and_no_transitive_head() {
        // The `deadlock_edges` gate: only Section/Condition/InitOnce
        // probes can contribute an edge. A blocked set of every other
        // kind (ready, opaque not-ready, slim-lock, address) takes the
        // no-edge path — empty map, no live-id set or owner build —
        // which is behaviour-identical to the ungated build for such a
        // set: no edges, so no chain head and no cycle.
        let non_edged = [
            WaitProbe::Ready,
            WaitProbe::NotReady,
            WaitProbe::Srw {
                lock: 0x1000,
                teb: 0x2000,
                mode: SrwMode::Exclusive,
                ticket: 1,
            },
            WaitProbe::Address {
                address: 0x3000,
                compare: [0; 8],
                size: 4,
            },
        ];
        for probe in &non_edged {
            assert!(!probe_has_edge(probe), "probe={probe:?}");
        }
        let parked = vec![(1, 0_usize), (2, 0_usize)];
        assert_eq!(
            transitive_holder_head(&BTreeMap::new(), &parked, 300),
            None,
            "the empty edge map the gated build returns resolves no head"
        );
        // Each edged kind passes the gate, so sets containing one still
        // build edges exactly as before.
        for probe in [
            WaitProbe::Section {
                lock: 0x1000,
                teb: 0x2000,
            },
            WaitProbe::Condition {
                variable: 0x4000,
                lock: 0x1000,
                teb: 0x2000,
                deadline: None,
            },
            WaitProbe::InitOnce { once: 0x9000 },
        ] {
            assert!(probe_has_edge(&probe), "probe={probe:?}");
        }
    }

    #[test]
    fn edge_wait_from_probe_maps_only_edged_kinds() {
        // The scoped per-pick build and the full diagnostic build
        // share this mapping: edged kinds carry their lock/teb/once
        // fields through verbatim; every other probe kind (ready,
        // not-ready, SRW, address) contributes no wait and no edge —
        // the same `_ => None` arm the original inline match had.
        assert_eq!(
            edge_wait_from_probe(WaitProbe::Section {
                lock: 0x1000,
                teb: 0x2000,
            }),
            Some(EdgeWait::Section {
                lock: 0x1000,
                teb: 0x2000,
            })
        );
        assert_eq!(
            edge_wait_from_probe(WaitProbe::Condition {
                variable: 0x4000,
                lock: 0x1000,
                teb: 0x2000,
                deadline: Some(42),
            }),
            Some(EdgeWait::Condition {
                variable: 0x4000,
                lock: 0x1000,
                teb: 0x2000,
            })
        );
        assert_eq!(
            edge_wait_from_probe(WaitProbe::InitOnce { once: 0x9000 }),
            Some(EdgeWait::InitOnce { once: 0x9000 })
        );
        for probe in [
            WaitProbe::Ready,
            WaitProbe::NotReady,
            WaitProbe::Srw {
                lock: 0x1000,
                teb: 0x2000,
                mode: SrwMode::Exclusive,
                ticket: 1,
            },
            WaitProbe::Address {
                address: 0x3000,
                compare: [0; 8],
                size: 4,
            },
        ] {
            assert_eq!(edge_wait_from_probe(probe), None, "probe={probe:?}");
        }
    }

    #[test]
    fn acyclic_chain_head_is_the_terminal_owner_and_never_a_cycle() {
        // Codex case (iii) negative control: 1 -> 2 -> 3 (3 Ready, no
        // edge) resolves head 3 for the boost and no cycle for the
        // alarm, however long the wait persists.
        let edges = BTreeMap::from([(1, edge(2, 0x1000)), (2, edge(3, 0x2000))]);
        let parked = vec![(1, 0_usize), (2, 10_usize)];
        assert_eq!(find_waits_for_cycle(&edges), None);
        assert_eq!(waits_for_chain_head(&edges, 1), Some(3));
        assert_eq!(waits_for_chain_head(&edges, 2), Some(3));
        // 3 has no edge: no self-boost.
        assert_eq!(waits_for_chain_head(&edges, 3), None);
        assert_eq!(transitive_holder_head(&edges, &parked, 300), Some(3));
        // A waiter with no edge at all resolves no head.
        let bare = vec![(9, 0_usize)];
        assert_eq!(transitive_holder_head(&edges, &bare, 300), None);
    }
}

#[cfg(test)]
mod guest_watch_words_tests {
    use super::{
        GUEST_WATCH_WORDS_MAX, GuestWatchWord, GuestWatchWordKind, parse_guest_watch_words,
    };

    fn word(address: u64, kind: GuestWatchWordKind) -> GuestWatchWord {
        GuestWatchWord { address, kind }
    }

    #[test]
    fn parses_valid_entries() {
        use GuestWatchWordKind::{U8, U16, U32, U64};
        assert_eq!(
            parse_guest_watch_words(Some("0x1000:u32, 0X2000:u64,0x3000:u8,4000:U16")),
            vec![
                word(0x1000, U32),
                word(0x2000, U64),
                word(0x3000, U8),
                word(0x4000, U16),
            ]
        );
    }

    #[test]
    fn unset_or_empty_env_yields_no_watches() {
        assert_eq!(parse_guest_watch_words(None), vec![]);
        assert_eq!(parse_guest_watch_words(Some("")), vec![]);
        assert_eq!(parse_guest_watch_words(Some("  ")), vec![]);
        assert_eq!(parse_guest_watch_words(Some(", ,")), vec![]);
    }

    #[test]
    fn invalid_entries_are_skipped_individually() {
        use GuestWatchWordKind::U64;
        assert_eq!(
            parse_guest_watch_words(Some(
                "garbage,0x1000:u33,0xzz:u32,0x2000:,0x3000:u32:extra,0x4000:u64"
            )),
            vec![word(0x4000, U64)]
        );
    }

    #[test]
    fn overflowing_addresses_are_skipped() {
        use GuestWatchWordKind::U32;
        // 0x1_0000_0000_0000_0000 == 2^64, one past the largest u64.
        assert_eq!(
            parse_guest_watch_words(Some("0x10000000000000000:u64,0x1000:u32")),
            vec![word(0x1000, U32)]
        );
    }

    #[test]
    fn keeps_at_most_max_entries() {
        let raw = (0..30)
            .map(|i| format!("{:#x}:u32", 0x1000 + i * 8))
            .collect::<Vec<_>>()
            .join(",");
        let words = parse_guest_watch_words(Some(&raw));
        assert_eq!(words.len(), GUEST_WATCH_WORDS_MAX);
        assert_eq!(
            words.last().unwrap().address,
            0x1000 + (GUEST_WATCH_WORDS_MAX as u64 - 1) * 8
        );
    }
}

#[cfg(test)]
mod guest_frame_rate_tests {
    use super::{
        DEFAULT_GUEST_FRAME_RATE_HZ, GUEST_FRAME_INTERVAL, GUEST_FRAME_INTERVAL_TICKS_100NS,
        GUEST_FRAME_INTERVAL_US, GUEST_FRAME_RATE_HZ, GUEST_FRAME_RATE_HZ_MAX,
        GUEST_FRAME_RATE_HZ_MIN, guest_frame_interval_ticks_100ns_for_rate,
        guest_frame_interval_us_for_rate, parse_guest_frame_rate_hz,
    };

    #[test]
    fn unset_or_empty_selects_the_default_30hz() {
        assert_eq!(DEFAULT_GUEST_FRAME_RATE_HZ, 30);
        assert_eq!(parse_guest_frame_rate_hz(None), DEFAULT_GUEST_FRAME_RATE_HZ);
        assert_eq!(parse_guest_frame_rate_hz(Some("")), 30);
        assert_eq!(parse_guest_frame_rate_hz(Some("  ")), 30);
        // The default derivation is the historical constant set, so the
        // env-unset behaviour is byte-identical to before the override.
        assert_eq!(
            guest_frame_interval_us_for_rate(30),
            GUEST_FRAME_INTERVAL_US
        );
        assert_eq!(guest_frame_interval_us_for_rate(30), 33_333);
        assert_eq!(
            guest_frame_interval_ticks_100ns_for_rate(30),
            GUEST_FRAME_INTERVAL_TICKS_100NS
        );
        assert_eq!(guest_frame_interval_ticks_100ns_for_rate(30), 333_330);
        assert_eq!(
            std::time::Duration::from_micros(u64::from(guest_frame_interval_us_for_rate(30))),
            GUEST_FRAME_INTERVAL
        );
    }

    #[test]
    fn valid_values_in_range_are_selected() {
        assert_eq!(
            parse_guest_frame_rate_hz(Some("1")),
            GUEST_FRAME_RATE_HZ_MIN
        );
        assert_eq!(parse_guest_frame_rate_hz(Some("30")), GUEST_FRAME_RATE_HZ);
        assert_eq!(parse_guest_frame_rate_hz(Some("60")), 60);
        assert_eq!(parse_guest_frame_rate_hz(Some(" 120 ")), 120);
        assert_eq!(
            parse_guest_frame_rate_hz(Some("240")),
            GUEST_FRAME_RATE_HZ_MAX
        );
        // Truncated title-table derivation, same convention as 30 Hz.
        assert_eq!(guest_frame_interval_us_for_rate(60), 16_666);
        assert_eq!(guest_frame_interval_ticks_100ns_for_rate(60), 166_660);
        assert_eq!(guest_frame_interval_us_for_rate(1), 1_000_000);
        assert_eq!(guest_frame_interval_us_for_rate(240), 4_166);
    }

    #[test]
    fn invalid_values_fall_back_to_the_default() {
        for raw in [
            "0",
            "241",
            "-30",
            "30.0",
            "60hz",
            "abc",
            "999999999999999999999",
        ] {
            assert_eq!(
                parse_guest_frame_rate_hz(Some(raw)),
                DEFAULT_GUEST_FRAME_RATE_HZ,
                "raw={raw:?}"
            );
        }
        // Zero never reaches the division through the parser, and the
        // derivation helper guards it explicitly.
        assert_eq!(
            guest_frame_interval_us_for_rate(0),
            guest_frame_interval_us_for_rate(DEFAULT_GUEST_FRAME_RATE_HZ)
        );
    }
}

#[cfg(test)]
mod shared_finish_tests {
    use super::{Outcome, RunState, ScheduleReport, Scheduler, Stop};
    use crate::cpu::{CpuState, ExecutionResult, ExitReason};
    use crate::memory::GuestMemory;
    use crate::services::{MockClock, ServicesState};
    use std::sync::Arc;

    /// Observable state after one fold: the classified stop, the thread's run
    /// state, its saved CPU, the charged instructions and the ready queue.
    #[derive(Debug, PartialEq, Eq)]
    struct Settled {
        stop: &'static str,
        run: RunState,
        cpu: Option<CpuState>,
        instructions: usize,
        queue: Vec<u32>,
    }

    fn stop_tag(stop: &Stop) -> &'static str {
        match stop {
            Stop::Notification => "notification",
            Stop::Blocked => "blocked",
            Stop::Ended => "ended",
            Stop::Preempted { front: true } => "preempted-front",
            Stop::Preempted { front: false } => "preempted",
            Stop::Outcome(_) => "outcome",
        }
    }

    fn setup() -> (Arc<ServicesState>, Scheduler, GuestMemory, u32) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        let scheduler = Scheduler::new(Arc::clone(&state), 1);
        (state, scheduler, memory, main_id)
    }

    fn take(state: &ServicesState, id: u32) -> CpuState {
        state
            .threads
            .lock()
            .unwrap()
            .threads
            .get_mut(&id)
            .unwrap()
            .cpu
            .take()
            .unwrap()
    }

    fn result(cpu: &CpuState, exit_reason: ExitReason) -> ExecutionResult {
        ExecutionResult {
            instructions_executed: 1,
            final_state: cpu.clone(),
            exit_reason,
        }
    }

    fn snapshot(state: &ServicesState, id: u32, report: &ScheduleReport, stop: &Stop) -> Settled {
        let table = state.threads.lock().unwrap();
        let thread = &table.threads[&id];
        Settled {
            stop: stop_tag(stop),
            run: thread.run,
            cpu: thread.cpu.clone(),
            instructions: report.instructions,
            queue: table.queue.iter().copied().collect(),
        }
    }

    fn report() -> ScheduleReport {
        ScheduleReport {
            outcome: Outcome::BudgetExhausted,
            instructions: 0,
            turns: 0,
            peak_threads: 0,
            main: CpuState::new(0x1000, 0x2000),
        }
    }

    /// The incremental fold must leave exactly the state the serial fold does
    /// for every completion shape it settles itself.
    #[test]
    fn shared_wave_fold_matches_the_full_path() {
        for reason in [
            ExitReason::StepLimitExceeded,
            ExitReason::GuestBlocked,
            ExitReason::GuestYield,
        ] {
            let (state, scheduler, mut memory, id) = setup();
            let mut shared_report = report();
            let cpu = take(&state, id);
            if reason == ExitReason::GuestYield {
                state.hooks.yield_turn();
            }
            let stop = scheduler
                .finish_thread_shared(
                    &memory,
                    id,
                    id,
                    &cpu,
                    &result(&cpu, reason),
                    &mut shared_report,
                )
                .expect("a simple completion must settle in the shared fold");
            let shared = snapshot(&state, id, &shared_report, &stop);

            let cpu = take(&state, id);
            let mut full_report = report();
            if reason == ExitReason::GuestYield {
                state.hooks.yield_turn();
            }
            let full_result = result(&cpu, reason);
            let stop = scheduler.finish_thread(
                None,
                &mut memory,
                id,
                id,
                cpu,
                full_result,
                &mut full_report,
                false,
            );
            let full = snapshot(&state, id, &full_report, &stop);
            assert_eq!(shared, full, "exit reason {reason:?}");
        }
    }

    /// A completion that needs the exclusive view is handed back untouched:
    /// no accounting, no table change, so the serial fold charges it once.
    #[test]
    fn shared_wave_fold_defers_an_exit() {
        let (state, scheduler, memory, id) = setup();
        state
            .threads
            .lock()
            .unwrap()
            .threads
            .get_mut(&id)
            .unwrap()
            .exit = Some(7);
        let cpu = take(&state, id);
        let mut report = report();
        assert!(
            scheduler
                .finish_thread_shared(
                    &memory,
                    id,
                    id,
                    &cpu,
                    &result(&cpu, ExitReason::StepLimitExceeded),
                    &mut report,
                )
                .is_none(),
            "an exit needs the exclusive fold"
        );
        assert_eq!(report.instructions, 0, "a deferred slice was charged");
        assert!(
            state.threads.lock().unwrap().threads[&id].cpu.is_none(),
            "a deferred slice put its CPU back"
        );
    }

    /// A woken host park must put its thread back in the ready queue even
    /// when the thread is already `Ready`: the worker only returns after the
    /// wait ended, and the CPU it carries is the thread's only copy. The old
    /// Blocked-only queue restored the CPU and left the thread unpickable.
    #[test]
    fn a_woken_park_requeues_an_already_ready_thread() {
        let (state, scheduler, _memory, id) = setup();
        {
            let mut table = state.threads.lock().unwrap();
            table.queue.clear();
            let thread = table.threads.get_mut(&id).unwrap();
            thread.run = RunState::Ready;
            thread.cpu = None; // held by the parked wave worker
        }
        scheduler.host_parked.lock().unwrap().insert(id);
        let engine = crate::dbt::DbtEngine::new(1024 * 1024).unwrap();
        scheduler
            .wave_pool
            .lock()
            .unwrap()
            .ready_tx
            .send(super::ParkedReady {
                id,
                cpu: CpuState::new(0x1000, 0x2000),
                engine,
            })
            .unwrap();
        scheduler.drain_host_parked_ready();
        let table = state.threads.lock().unwrap();
        assert!(
            table.threads[&id].cpu.is_some(),
            "the woken park did not restore the thread's CPU"
        );
        assert!(
            table.queue.contains(&id),
            "a woken park left the Ready thread out of the ready queue"
        );
    }
}

#[cfg(test)]
mod take_thread_tests {
    use super::{Scheduler, Stop};
    use crate::cpu::CpuState;
    use crate::imports::ImportRegistry;
    use crate::memory::GuestMemory;
    use crate::services::modules::{
        DetachInit, DynamicModuleRegistration, register_dynamic_module,
    };
    use crate::services::{MockClock, ServicesState, register_standard_services};
    use std::sync::Arc;

    /// A take that cannot start its DLL notification because another one is
    /// in flight must not keep the CPU: it is deferred with the CPU and the
    /// unconsumed attach cutoff back in the thread table, and `take_thread`
    /// must not queue it (the `Preempted` stop is what requeues it once).
    #[test]
    fn a_deferred_notification_start_returns_the_cpu_and_cutoff() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let modules = registry.module_catalog.get().expect("module catalog");
        register_dynamic_module(
            &registry,
            DynamicModuleRegistration {
                name: "notify.dll".into(),
                base: 0x40_0000,
                size: 0x1000,
                exports: None,
                detach: Some(DetachInit {
                    tls_callbacks: Vec::new(),
                    dll_main: 0x40_0100,
                }),
                batch_members: Vec::new(),
            },
        )
        .unwrap();
        // A notification already in flight: the next start is refused.
        assert_eq!(
            modules
                .begin_thread_notification(Some(u64::MAX))
                .unwrap()
                .len(),
            1
        );
        assert!(modules.notifying());
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let id = state.attach_scheduler(&main, &memory).unwrap();
        state
            .threads
            .lock()
            .unwrap()
            .threads
            .get_mut(&id)
            .unwrap()
            .attach_cutoff = Some(u64::MAX);
        let scheduler = Scheduler::new(Arc::clone(&state), 1);
        // Model the pick: `next_ready` removes the thread before `take_thread`.
        state.threads.lock().unwrap().queue.clear();
        let taken = scheduler.take_thread(&mut memory, Some(&registry), id);
        assert!(
            matches!(taken, Err(Stop::Preempted { front: false })),
            "a notifying catalog must defer the attach, not fault it"
        );
        let table = state.threads.lock().unwrap();
        assert!(
            table.threads[&id].cpu.is_some(),
            "a deferred notification start took the thread's CPU out of the table"
        );
        assert_eq!(
            table.threads[&id].attach_cutoff,
            Some(u64::MAX),
            "a take that never started consumed the attach cutoff"
        );
        assert!(
            !table.queue.contains(&id),
            "take_thread queued a deferred thread: apply_stop would queue it twice"
        );
    }
}

#[cfg(test)]
mod thread_notification_tests {
    use super::{ATTACH_DEFERRAL_LIMIT, Outcome, ScheduleReport, Scheduler, Stop, Turn};
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::{ImportRegistry, Win64Args};
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::modules::{
        DetachInit, DynamicModuleRegistration, register_dynamic_module,
    };
    use crate::services::{MockClock, ServicesState, register_standard_services};
    use std::sync::Arc;

    /// Model a pick: `next_ready` removes exactly one queue entry before the
    /// take, so a take that queued its thread again would be caught.
    fn pick(state: &ServicesState, id: u32) {
        let mut table = state.threads.lock().unwrap();
        let position = table
            .queue
            .iter()
            .position(|&queued| queued == id)
            .expect("picked thread is queued");
        table.queue.remove(position);
        assert_eq!(
            table.queue.iter().filter(|&&queued| queued == id).count(),
            0,
            "a pick left a duplicate queue entry"
        );
    }

    fn queued_count(state: &ServicesState, id: u32) -> usize {
        state
            .threads
            .lock()
            .unwrap()
            .queue
            .iter()
            .filter(|&&queued| queued == id)
            .count()
    }

    /// Two threads with pending attach cutoffs while the first is still
    /// notifying: each defers for a bounded number of takes, then starts its
    /// attach alongside the owner instead of faulting. The deferred thread is
    /// requeued exactly once per deferral (no duplicates), and both attaches
    /// complete.
    #[test]
    fn two_attach_threads_complete_around_a_blocked_notifier() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let modules = registry.module_catalog.get().expect("module catalog");
        register_dynamic_module(
            &registry,
            DynamicModuleRegistration {
                name: "notify.dll".into(),
                base: 0x40_0000,
                size: 0x1000,
                exports: None,
                detach: Some(DetachInit {
                    tls_callbacks: Vec::new(),
                    dll_main: 0x40_0100,
                }),
                batch_members: Vec::new(),
            },
        )
        .unwrap();

        let mut memory = GuestMemory::new();
        // The attach notification writes its callback return address below
        // RSP, so the main thread's stack must be mapped.
        memory
            .map_region(0x1000, 0x3000, MemoryPermissions::READ_WRITE)
            .unwrap();
        // `_Thrd_t` descriptor: thread handle then thread id.
        memory
            .map_region(0x5000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let main = CpuState::new(0x1000, 0x3000);
        let main_id = state.attach_scheduler(&main, &memory).unwrap();

        // Start a second guest thread through the ordinary CRT service so it
        // carries the same pending attach cutoff a real worker gets.
        const DESCRIPTOR: u64 = 0x5000;
        let mut creator = main.clone();
        creator.gs_base = 0x9000; // not a guest thread TEB
        creator.set(Register::Rcx, DESCRIPTOR);
        creator.set(Register::Rdx, 0x1000);
        creator.set(Register::R8, 0);
        let args = Win64Args::new(&creator);
        let handler = registry
            .resolve("msvcp140.dll", &ImportName::Name("_Thrd_create".into()))
            .expect("_Thrd_create is a standard service")
            .handler
            .clone();
        assert_eq!(
            (handler)(&args, &mut creator, &mut memory).expect("_Thrd_create"),
            0
        );
        let worker_id = memory.read_u32(DESCRIPTOR + 8).unwrap();
        {
            let mut table = state.threads.lock().unwrap();
            table.threads.get_mut(&main_id).unwrap().attach_cutoff = Some(u64::MAX);
        }
        let scheduler = Scheduler::new(Arc::clone(&state), 1);

        // Main starts its attach, then is rescheduled while the notification
        // is still in flight: it is the notifying owner the worker waits on.
        pick(&state, main_id);
        let main_cpu = match scheduler.take_thread(&mut memory, Some(&registry), main_id) {
            Ok(cpu) => cpu,
            Err(_) => panic!("main attach starts with no notification in flight"),
        };
        assert!(modules.notifying());
        {
            let mut table = state.threads.lock().unwrap();
            table.threads.get_mut(&main_id).unwrap().cpu = Some(main_cpu);
            table.queue.push_back(main_id);
        }

        let mut takes = 0usize;
        loop {
            pick(&state, worker_id);
            takes += 1;
            match scheduler.take_thread(&mut memory, Some(&registry), worker_id) {
                Ok(_) => break,
                Err(Stop::Preempted { front: false }) => {
                    assert!(
                        takes <= ATTACH_DEFERRAL_LIMIT as usize,
                        "the attach retried past its bound without overlapping"
                    );
                    {
                        let table = state.threads.lock().unwrap();
                        assert!(
                            table.threads[&worker_id].cpu.is_some(),
                            "a deferred take dropped the CPU"
                        );
                        assert!(
                            table.threads[&worker_id].attach_cutoff.is_some(),
                            "a deferred take consumed the attach cutoff"
                        );
                        assert!(
                            !table.queue.contains(&worker_id),
                            "take_thread queued the deferred thread: apply_stop would queue it twice"
                        );
                        assert_eq!(
                            table.queue.front().copied(),
                            Some(main_id),
                            "the notifying owner was not front-queued"
                        );
                    }
                    let mut report = ScheduleReport {
                        outcome: Outcome::BudgetExhausted,
                        instructions: 0,
                        turns: 0,
                        peak_threads: 0,
                        main: main.clone(),
                    };
                    let turn = scheduler.apply_stop(
                        worker_id,
                        main_id,
                        Stop::Preempted { front: false },
                        100,
                        0,
                        None,
                        0,
                        &mut report,
                    );
                    assert!(matches!(turn, Turn::Continue));
                    assert_eq!(
                        queued_count(&state, worker_id),
                        1,
                        "a deferral left the thread queued more than once"
                    );
                }
                Err(other) => panic!(
                    "the attach faulted instead of deferring or overlapping: {}",
                    match other {
                        Stop::Outcome(Outcome::Fault { reason, .. }) => format!("{reason:?}"),
                        _ => "non-fault stop".to_owned(),
                    }
                ),
            }
        }
        assert_eq!(
            takes,
            ATTACH_DEFERRAL_LIMIT as usize + 1,
            "the overlapping attach must start exactly when the budget is spent"
        );
        assert!(modules.notifying());
        let table = state.threads.lock().unwrap();
        assert!(
            table.threads[&worker_id].notification.is_some(),
            "the overlapping attach did not start"
        );
        let mut seen = std::collections::BTreeSet::new();
        for &id in &table.queue {
            assert!(seen.insert(id), "duplicate queue entry for thread {id}");
        }
    }
}

#[cfg(test)]
mod wave_pool_tests {
    use super::{SlicePool, WaveCompletion, WaveDone, WaveJob};
    use crate::cpu::{CpuState, ExitReason};
    use crate::dbt::DbtEngine;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::{MockClock, ServicesState};
    use std::sync::Arc;

    /// Two one-instruction slices over a `hlt` at `0x1000`, addressed through
    /// the same raw-memory contract `run_parallel_wave` uses (the caller keeps
    /// `memory` alive across the dispatch).
    fn jobs(memory: &GuestMemory) -> Vec<WaveJob> {
        (0..2).map(|id| job(memory, id, 0x1000, 1)).collect()
    }

    /// One slice of `limit` instructions starting at `rip`, over the raw
    /// memory contract (the caller keeps `memory` alive across the dispatch).
    fn job(memory: &GuestMemory, id: u32, rip: u64, limit: usize) -> WaveJob {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let (ready, _ready_rx) = std::sync::mpsc::channel();
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        WaveJob {
            id,
            cpu: CpuState::new(rip, 0x2000),
            engine: DbtEngine::new(1024 * 1024).unwrap(),
            quantum: limit,
            limit,
            memory: memory as *const GuestMemory as usize,
            state,
            shutdown,
            ready,
            preemptive: false,
            word_parked: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    /// Every slice of these waves must complete normally: the fixtures only
    /// execute `hlt`, never block, so a `Parked` completion would be a bug (a
    /// word park is possible only for a blocked address wait).
    fn completed(completions: Vec<WaveCompletion>) -> Vec<WaveDone> {
        completions
            .into_iter()
            .map(|completion| match completion {
                WaveCompletion::Done(done) => done,
                WaveCompletion::Parked { id, .. } => {
                    panic!("slice {id} parked with preemptive waits off")
                }
                WaveCompletion::Skipped(job) => {
                    panic!("slice {} was skipped with a free worker", job.id)
                }
                WaveCompletion::Panicked(_) => {
                    panic!("slice panicked on a hlt fixture")
                }
            })
            .collect()
    }

    #[test]
    fn second_wave_reuses_the_same_workers() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        memory.write_bytes(0x1000, &[0xF4]).unwrap(); // hlt
        let mut pool = SlicePool::default();
        pool.ensure(2);
        let ids = pool.thread_ids();
        let first = completed(pool.dispatch(jobs(&memory)));
        assert_eq!(first.len(), 2);
        assert!(
            first
                .iter()
                .all(|done| done.result.exit_reason == ExitReason::Halt),
            "a slice did not run the guest hlt: {:?}",
            first
                .iter()
                .map(|done| done.result.exit_reason)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            pool.thread_ids(),
            ids,
            "the first wave replaced its workers"
        );
        assert_eq!(pool.worker_count(), 2);

        let second = completed(pool.dispatch(jobs(&memory)));
        assert_eq!(second.len(), 2);
        assert_eq!(
            pool.thread_ids(),
            ids,
            "the second wave spawned new workers instead of reusing the pool"
        );
        assert_eq!(
            pool.worker_count(),
            2,
            "the worker count grew after the first wave"
        );
        assert_eq!(pool.waves(), 2);
    }

    /// A parked slice is waiting, not runnable: its worker must not shrink
    /// the number of runnable slices the wave can start. The pool grows one
    /// worker for the parked slot, so two jobs still run with one worker
    /// parked.
    #[test]
    fn a_parked_slice_does_not_shrink_the_wave_width() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        memory.write_bytes(0x1000, &[0xF4]).unwrap(); // hlt
        let mut pool = SlicePool::default();
        pool.ensure(2);
        // One worker parked on a long wait, as a Parked completion leaves it.
        pool.workers[0]
            .parked
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let done = completed(pool.dispatch(jobs(&memory)));
        assert_eq!(done.len(), 2, "a parked worker shrank the wave");
        assert_eq!(
            pool.worker_count(),
            3,
            "the pool did not grow for the parked slot"
        );
    }

    /// The pool is bounded by runnable demand and the stack budget, not by a
    /// per-turn wave width: with 32 workers parked (the old wave cap),
    /// 100 runnable jobs still start instead of being handed back.
    #[test]
    fn parked_workers_past_the_old_wave_cap_do_not_starve_runnable_jobs() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        memory.write_bytes(0x1000, &[0xF4]).unwrap(); // hlt
        let mut pool = SlicePool::default();
        // The old per-turn cap, now only a parked-worker count.
        let parked = 32;
        pool.ensure(parked);
        for worker in &pool.workers {
            worker
                .parked
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let runnable = 100;
        let jobs: Vec<WaveJob> = (0..runnable as u32)
            .map(|id| job(&memory, id, 0x1000, 1))
            .collect();
        let done = completed(pool.dispatch(jobs));
        assert_eq!(done.len(), runnable, "runnable jobs were handed back");
        assert_eq!(
            pool.worker_count(),
            parked + runnable,
            "the pool did not grow by runnable demand over the parked workers"
        );
    }

    /// The wave hands each slice to `settle` the moment it arrives, not after
    /// every slice finished: the two one-instruction slices settle while the
    /// long loop is still running, so the loop's id is last in the order.
    #[test]
    fn completions_settle_in_arrival_order() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x3000, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
        // mov eax, 500000; dec eax; jnz -4; hlt: about a million instructions.
        let mut long = vec![0xB8];
        long.extend_from_slice(&500_000u32.to_le_bytes());
        long.extend_from_slice(&[0xFF, 0xC8, 0x75, 0xFC, 0xF4]);
        memory.write_bytes(0x1000, &long).unwrap();
        memory.write_bytes(0x2000, &[0xF4]).unwrap(); // hlt
        memory.write_bytes(0x3000, &[0xF4]).unwrap(); // hlt
        let mut pool = SlicePool::default();
        pool.ensure(3);
        let mut order = Vec::new();
        let skipped = pool.dispatch_with(
            vec![
                job(&memory, 0, 0x1000, 2_000_000),
                job(&memory, 1, 0x2000, 1),
                job(&memory, 2, 0x3000, 1),
            ],
            |completion| {
                let WaveCompletion::Done(done) = completion else {
                    panic!("hlt fixtures never park")
                };
                order.push(done.id);
            },
        );
        assert!(skipped.is_empty());
        assert_eq!(order.len(), 3);
        assert_eq!(
            order.last(),
            Some(&0),
            "the long slice settled before the short ones finished: {order:?}"
        );
    }
}

#[cfg(test)]
mod retry_finish_tests {
    use super::{Outcome, RunState, ScheduleReport, Scheduler, Stop};
    use crate::cpu::{CpuState, ExecutionResult, ExitReason};
    use crate::memory::GuestMemory;
    use crate::services::{MockClock, ServicesState};
    use std::sync::Arc;

    fn stop_tag(stop: &Stop) -> &'static str {
        match stop {
            Stop::Notification => "notification",
            Stop::Blocked => "blocked",
            Stop::Ended => "ended",
            Stop::Preempted { front: true } => "preempted-front",
            Stop::Preempted { front: false } => "preempted",
            Stop::Outcome(_) => "outcome",
        }
    }

    /// Settle one parked slice through the full (`retry == false`) or slim
    /// (`retry == true`) finish path and return the observable thread state:
    /// stop tag, `RunState`, saved CPU, the table's deadline view (the
    /// registration the scheduler reads) and the charged instructions.
    fn settle(
        retry: bool,
        exit_reason: ExitReason,
    ) -> (&'static str, RunState, Option<CpuState>, Option<u64>, usize) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        let mut scheduler = Scheduler::new(Arc::clone(&state), 1);
        // Pinned off so the slim path is taken regardless of the host's
        // diagnostic environment; both flags only change skipped work.
        scheduler.cix_trace = false;
        scheduler.cx_wait_trace = false;
        // A parked thread whose CPU is out of the table, as `wake` has it
        // when dispatching the one-instruction retry.
        let cpu = {
            let mut table = state.threads.lock().unwrap();
            let thread = table.threads.get_mut(&main_id).unwrap();
            thread.run = RunState::Blocked(7);
            thread.cpu.take().unwrap()
        };
        let result = ExecutionResult {
            instructions_executed: 1,
            final_state: cpu.clone(),
            exit_reason,
        };
        let mut report = ScheduleReport {
            outcome: Outcome::BudgetExhausted,
            instructions: 0,
            turns: 0,
            peak_threads: 0,
            main: cpu.clone(),
        };
        let stop = scheduler.finish_thread(
            None,
            &mut memory,
            main_id,
            main_id,
            cpu,
            result,
            &mut report,
            retry,
        );
        let table = state.threads.lock().unwrap();
        let thread = &table.threads[&main_id];
        (
            stop_tag(&stop),
            thread.run,
            thread.cpu.clone(),
            table.next_deadline(),
            report.instructions,
        )
    }

    #[test]
    fn slim_retry_leaves_the_same_thread_state_as_the_full_path() {
        // Re-park: the retry shape the slim path is for.
        let full = settle(false, ExitReason::GuestBlocked);
        let slim = settle(true, ExitReason::GuestBlocked);
        assert_eq!(full, slim);
        assert_eq!(full.0, "blocked");
        assert!(matches!(full.1, RunState::Blocked(7)));
        // Completed instruction: the other shape a 1-instruction retry
        // produces, also settled identically.
        let full = settle(false, ExitReason::StepLimitExceeded);
        let slim = settle(true, ExitReason::StepLimitExceeded);
        assert_eq!(full, slim);
        assert_eq!(full.0, "preempted");
    }
}

#[cfg(test)]
mod guest_rip_hist_tests {
    use super::merge_rip_sample;
    use std::collections::BTreeMap;

    #[test]
    fn samples_count_repeated_triples_and_the_cap_bounds_distinct_ones() {
        let mut hist = BTreeMap::new();
        // RIP, RDI (lock address) and return address are all part of the
        // sample identity: the caller of a shared helper must be visible.
        merge_rip_sample(&mut hist, 0x1000, 0xaa, 0xc0, 3);
        merge_rip_sample(&mut hist, 0x1000, 0xaa, 0xc0, 3);
        merge_rip_sample(&mut hist, 0x1000, 0xbb, 0xc0, 3);
        merge_rip_sample(&mut hist, 0x2000, 0xaa, 0xc0, 3);
        assert_eq!(hist.get(&(0x1000, 0xaa, 0xc0)), Some(&2));
        assert_eq!(hist.get(&(0x1000, 0xbb, 0xc0)), Some(&1));
        assert_eq!(hist.get(&(0x2000, 0xaa, 0xc0)), Some(&1));
        assert_eq!(hist.len(), 3);
        // A new triple at the cap is dropped, but an existing one still counts.
        merge_rip_sample(&mut hist, 0x3000, 0xaa, 0xc0, 3);
        assert_eq!(hist.len(), 3);
        assert_eq!(hist.get(&(0x3000, 0xaa, 0xc0)), None);
        merge_rip_sample(&mut hist, 0x1000, 0xaa, 0xc0, 3);
        assert_eq!(hist.get(&(0x1000, 0xaa, 0xc0)), Some(&3));
    }
}

#[cfg(test)]
mod clock_plumbing_tests {
    use super::{Outcome, ScheduleReport, Scheduler, SliceEngine};
    use crate::cpu::CpuState;
    use crate::imports::ImportRegistry;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::{Clock, MockClock, ServicesState};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// `MockClock` with a read counter: a turn may consume exactly one
    /// `performance_count`, so any helper that re-reads the clock shows up
    /// as a read above the turn count.
    struct CountingClock {
        inner: MockClock,
        reads: AtomicUsize,
    }

    impl CountingClock {
        fn new() -> Self {
            Self {
                inner: MockClock::new(0),
                reads: AtomicUsize::new(0),
            }
        }

        fn reads(&self) -> usize {
            self.reads.load(Ordering::Relaxed)
        }
    }

    impl Clock for CountingClock {
        fn now_filetime(&self) -> u64 {
            self.inner.now_filetime()
        }

        fn performance_count(&self) -> u64 {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.inner.performance_count()
        }

        fn sleep(&self, intervals: u64) {
            self.inner.sleep(intervals);
        }
    }

    fn report() -> ScheduleReport {
        ScheduleReport {
            outcome: Outcome::BudgetExhausted,
            instructions: 0,
            turns: 0,
            peak_threads: 0,
            main: CpuState::new(0x10_0000, 0x20_1000),
        }
    }

    /// Run `turns` one-instruction turns of NOPs through the real turn loop.
    fn run(clock: Arc<dyn Clock>, turns: usize) -> ScheduleReport {
        let state = Arc::new(ServicesState::new(clock));
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x10_0000,
                0x1000,
                MemoryPermissions::READ_EXECUTE,
                &[0x90; 0x1000],
            )
            .unwrap();
        memory
            .map_region(0x20_0000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut main = CpuState::new(0x10_0000, 0x20_1000);
        main.gs_base = 0x20_0000;
        let registry = ImportRegistry::new();
        let exit_latch = std::sync::Mutex::new(None);
        let mut engine = SliceEngine::Interpreter {
            registry: &registry,
            state: &state,
            exit_latch: &exit_latch,
        };
        let scheduler = Scheduler::new(Arc::clone(&state), 1);
        scheduler
            .run_with_engine(&mut engine, &mut memory, &main, turns)
            .unwrap()
    }

    #[test]
    fn one_clock_read_per_turn_over_many_turns() {
        let counted = Arc::new(CountingClock::new());
        let counted_report = run(Arc::clone(&counted) as Arc<dyn Clock>, 300);
        assert_eq!(counted_report.turns, 300, "{counted_report:?}");
        // Exactly the origin read at state construction plus one read for
        // each turn: any turn helper that re-reads the clock exceeds this.
        assert_eq!(
            counted.reads(),
            1 + counted_report.turns,
            "clock reads for {} turns",
            counted_report.turns
        );
        // A fixed mock clock hands every deadline decision the same value
        // whether or not the reads are counted: the run is unchanged.
        let reference = run(Arc::new(MockClock::new(0)), 300);
        assert_eq!(counted_report, reference);
    }

    #[test]
    fn helpers_consume_the_turn_clock_instead_of_reading() {
        let clock = Arc::new(CountingClock::new());
        let state = Arc::new(ServicesState::new(Arc::clone(&clock) as Arc<dyn Clock>));
        let scheduler = Scheduler::new(state, 1);
        let memory = GuestMemory::new();
        let mut report = report();
        let before = clock.reads();
        let _ = scheduler.blocked(&mut report, 1234);
        let _ = scheduler.transitive_edges(&memory, &[], 1234);
        let _ = scheduler.deadlock_edges(&memory, true, 1234);
        let _ = scheduler.note_signal_completed_waiters(&memory, 1234);
        let _ = scheduler.note_infinite_object_waiters(1234);
        let _ = scheduler.probe_wait_ready(&memory, 1, 1234);
        let _ = scheduler.event_wait_ready(1, 1234);
        let _ = scheduler.infinite_object_wait_ready(1, 1234);
        assert_eq!(clock.reads(), before, "a helper re-read the clock");
    }
}

#[cfg(test)]
mod idle_park_tests {
    use super::{Scheduler, Turn};
    use crate::cpu::CpuState;
    use crate::memory::GuestMemory;
    use crate::services::{MockClock, ServicesState};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// `idle` must hand `HostParker::park_for` the parker's own generation.
    /// The parker counter and the service wake generation are independent
    /// atomics: the parker only starts counting wakes when it is attached,
    /// so any signal before the first attach leaves a constant offset. With
    /// the service generation passed instead, `park_for` sees `expected`
    /// ahead of its own counter, believes a wake already happened and
    /// returns at once: idle then busy-spins instead of parking for the
    /// deadline it was given.
    #[test]
    fn idle_parks_on_the_host_parkers_generation() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        // Move the service generation before the parker exists, as any
        // pre-scheduler signal does in a real run.
        state.hooks.bump_wake_generation();
        assert!(state.hooks.attach_parker());
        assert_ne!(
            state.hooks.wake_generation(),
            state.hooks.parker().expect("parker").generation(),
        );
        let memory = GuestMemory::new();
        let main = CpuState::new(0x1000, 0x2000);
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        // One parked thread with a 100 ms deadline: `idle` has a deadline to
        // sleep for, so it takes its park branch (10,000 ticks = 1 ms, so the
        // deadline is 1,000,000 ticks = 100 ms).
        state
            .threads
            .lock()
            .unwrap()
            .park_address_for_test(main_id, 0x40_0000, Some(1_000_000));
        let scheduler = Scheduler::new(Arc::clone(&state), 1);
        let started = Instant::now();
        let turn = scheduler.idle(0);
        let elapsed = started.elapsed();
        assert!(matches!(turn, Turn::Continue));
        assert!(
            elapsed >= Duration::from_millis(50),
            "idle returned after {elapsed:?}: it compared the service wake \
             generation against the parker's own counter instead of parking"
        );
    }
}

#[cfg(test)]
mod host_executor_tests {
    use super::HostSliceWorker;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// Set in the re-executed child so it runs the probe instead of starting
    /// two children of its own.
    const CHILD: &str = "XENORA_HOST_EXECUTOR_PROBE_CHILD";
    /// The switch under test; the parent sets or removes it per child.
    const FREE: &str = "XENORA_HOST_FREE_THREADS";
    /// Exact libtest name of this test, for `--exact` in the children.
    const TEST: &str = "scheduler::host_executor_tests::free_switch_controls_slice_overlap";

    /// Two guest-slice bodies rendezvous on the executor the host worker
    /// actually uses. Each records how many bodies are in flight at once and
    /// holds until its peer joins, or until a deadline passes when the token
    /// keeps the peer out. Returns the peak in flight.
    fn probe() -> usize {
        let worker = HostSliceWorker::new();
        let executor = worker.executor.clone();
        let inside = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let executor = executor.clone();
            let inside = Arc::clone(&inside);
            let peak = Arc::clone(&peak);
            handles.push(executor.spawn(move |_guard| {
                let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                // In free mode the peer joins and both leave at once; under
                // the token the peer cannot start until this body returns,
                // so the bounded wait only keeps the test from hanging.
                let start = Instant::now();
                while inside.load(Ordering::SeqCst) < 2
                    && start.elapsed() < Duration::from_millis(200)
                {
                    std::thread::yield_now();
                }
                inside.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        drop(worker);
        peak.load(Ordering::SeqCst)
    }

    /// Runs the probe in a fresh process with `XENORA_HOST_FREE_THREADS` set
    /// to `free` (or removed for `None`). A child is required because the
    /// switch is latched once per process; the parent never mutates its own
    /// environment.
    fn probe_in_child(free: Option<&str>) -> usize {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1");
        match free {
            Some(value) => {
                command.env(FREE, value);
            }
            None => {
                command.env_remove(FREE);
            }
        }
        let output = command.output().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "probe child (free={free:?}) failed:\n{stdout}\n{stderr}"
        );
        stdout
            .lines()
            .find_map(|line| line.strip_prefix("[host-executor-probe] peak="))
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or_else(|| panic!("probe child printed no peak:\n{stdout}\n{stderr}"))
    }

    /// The host path routes slice bodies through `HostExecutor`: free
    /// threads are the default (two slices run at once without ever
    /// acquiring the token), and `XENORA_HOST_FREE_THREADS=0` restores the
    /// token so they serialize. `=1` still selects free explicitly.
    #[test]
    fn free_switch_controls_slice_overlap() {
        if std::env::var_os(CHILD).is_some() {
            println!("[host-executor-probe] peak={}", probe());
            return;
        }
        assert_eq!(
            probe_in_child(None),
            2,
            "without the switch two guest slices never ran at once: free threads are not the default"
        );
        assert_eq!(
            probe_in_child(Some("0")),
            1,
            "with XENORA_HOST_FREE_THREADS=0 two guest slices ran at once: the token no longer serializes them"
        );
        assert_eq!(
            probe_in_child(Some("1")),
            2,
            "with XENORA_HOST_FREE_THREADS=1 two guest slices never ran at once: the free executor is not wired in"
        );
    }
}

#[cfg(test)]
mod notification_wake_tests {
    use super::{Outcome, ScheduleReport, Scheduler, SliceEngine, Turn};
    use crate::cpu::CpuState;
    use crate::imports::ImportRegistry;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::modules::{DetachInit, DynamicModuleRegistration};
    use crate::services::{MockClock, ServicesState, register_standard_services};
    use std::sync::{Arc, Mutex};

    const CODE: u64 = 0x10_0000;
    const STACK: u64 = 0x20_0000;
    const TEB: u64 = 0x30_0000;

    /// A notifying module catalog, one attached main thread parked on an
    /// already-due address wait, and an empty ready queue: the shape where a
    /// thread notification is in flight and every guest thread is blocked.
    fn due_waiter_while_notifying() -> (
        Arc<ServicesState>,
        ImportRegistry,
        Mutex<Option<u32>>,
        GuestMemory,
        CpuState,
        u32,
    ) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let modules = registry.module_catalog.get().expect("module catalog");
        crate::services::modules::register_dynamic_module(
            &registry,
            DynamicModuleRegistration {
                name: "notify.dll".into(),
                base: 0x40_0000,
                size: 0x1000,
                exports: None,
                detach: Some(DetachInit {
                    tls_callbacks: Vec::new(),
                    dll_main: 0x40_0100,
                }),
                batch_members: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(
            modules
                .begin_thread_notification(Some(u64::MAX))
                .unwrap()
                .len(),
            1
        );
        assert!(modules.notifying());
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                CODE,
                0x1000,
                MemoryPermissions::READ_EXECUTE,
                &[0xF4; 0x1000],
            )
            .unwrap();
        memory
            .map_region(STACK, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(TEB, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut main = CpuState::new(CODE, STACK + 0x1000);
        main.gs_base = TEB + 0x1000;
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        {
            let mut table = state.threads.lock().unwrap();
            table.queue.clear();
            // Deadline 0 is already due: the forced wake pass must dispatch it.
            table.park_address_for_test(main_id, 0x50_0000, Some(0));
        }
        (state, registry, Mutex::new(None), memory, main, main_id)
    }

    fn report(main: &CpuState) -> ScheduleReport {
        ScheduleReport {
            outcome: Outcome::BudgetExhausted,
            instructions: 0,
            turns: 0,
            peak_threads: 0,
            main: main.clone(),
        }
    }

    /// The suppressor: while `modules.notifying()` is true, `turn` used to skip
    /// the wake pass entirely. With an empty ready queue that pass is the only
    /// path that can retry a blocked thread (here a due address wait), so a
    /// notification in flight could freeze every blocked thread forever.
    #[test]
    fn a_notifying_catalog_does_not_stop_the_forced_wake_pass() {
        let (state, registry, exit_latch, mut memory, main, main_id) = due_waiter_while_notifying();
        let scheduler = Scheduler::new(Arc::clone(&state), 1);
        let mut engine = SliceEngine::Interpreter {
            registry: &registry,
            state: &state,
            exit_latch: &exit_latch,
        };
        let mut report = report(&main);
        let turn = scheduler.turn(&mut engine, &mut memory, main_id, 10_000, &mut report);
        assert!(
            matches!(turn, Turn::Stop(Outcome::Halted)),
            "the due waiter was not retried while a notification was in flight"
        );
    }

    /// The safety half of the same change: a retry must never start a second
    /// DLL notification while one is in flight (`begin_thread_notification`
    /// refuses it and `take_thread` turns that into an ABI fault), so a
    /// thread that has not consumed its attach cutoff is not dispatched.
    #[test]
    fn a_notifying_catalog_skips_threads_that_would_start_a_second_notification() {
        let (state, registry, exit_latch, mut memory, main, main_id) = due_waiter_while_notifying();
        state
            .threads
            .lock()
            .unwrap()
            .threads
            .get_mut(&main_id)
            .unwrap()
            .attach_cutoff = Some(u64::MAX);
        let scheduler = Scheduler::new(Arc::clone(&state), 1);
        let mut engine = SliceEngine::Interpreter {
            registry: &registry,
            state: &state,
            exit_latch: &exit_latch,
        };
        let mut report = report(&main);
        let turn = scheduler.turn(&mut engine, &mut memory, main_id, 10_000, &mut report);
        assert!(matches!(turn, Turn::Continue));
        let table = state.threads.lock().unwrap();
        assert!(matches!(
            table.threads[&main_id].run,
            crate::services::threads::RunState::Blocked(_)
        ));
    }
}

#[cfg(test)]
mod word_park_default_tests {
    use super::blocked_slice_park;

    /// A kernel-object wait parks on its object condition with the preemptive
    /// switch unset (no scheduler retry); the Mach word park is selected for
    /// an addressable guest word; guest-lock waits still follow the switch;
    /// and a pending notification forbids every park. The park machinery
    /// itself is covered by
    /// `park_rescue_tests::word_park_wakes_on_its_own_word_store`.
    #[test]
    fn an_object_wait_parks_with_the_preemptive_switch_unset() {
        // Object wait, switch unset: the object condition is the park.
        assert_eq!(
            blocked_slice_park(false, true, true, None::<u32>, false),
            (true, None)
        );
        // Guest-lock wait (host-parkable only with its own switch),
        // preemptive switch unset: cooperative retry, no word.
        assert_eq!(
            blocked_slice_park(false, false, true, None::<u32>, false),
            (false, None)
        );
        // Address wait with a resolved word, switch unset: Mach word park.
        assert_eq!(
            blocked_slice_park(false, false, false, Some(7u32), false),
            (false, Some(7))
        );
        // Switch set: a guest-lock park wins when the wait is parkable, and
        // the word is used otherwise.
        assert_eq!(
            blocked_slice_park(true, false, true, Some(7u32), false),
            (true, None)
        );
        assert_eq!(
            blocked_slice_park(true, false, false, Some(7u32), false),
            (false, Some(7))
        );
        // A pending DLL notification forbids every park.
        assert_eq!(
            blocked_slice_park(false, false, false, Some(7u32), true),
            (false, None)
        );
        assert_eq!(
            blocked_slice_park(true, true, true, Some(7u32), true),
            (false, None)
        );
    }
}

#[cfg(test)]
mod bookkeeping_invariant_tests {
    use super::bookkeeping_violations;

    /// The CIX snapshot's invariant check: a Ready, unsuspended thread that
    /// is not queued (it would never run again) and a thread whose CPU left
    /// the table without a host park (its CPU would be lost) are named;
    /// suspended Ready threads and host-parked slices are not.
    #[test]
    fn flags_ready_threads_missing_from_the_queue_and_threads_without_a_cpu() {
        // (id, ready, suspended, cpu_present)
        let facts = [
            (1, true, false, true),   // ready and queued: fine
            (2, true, false, true),   // ready but not queued: flagged
            (3, true, true, true),    // suspended ready: may be out, not flagged
            (4, false, false, false), // no CPU, host-parked: fine
            (5, false, false, false), // no CPU, not parked: flagged
            (6, false, false, true),  // blocked with its CPU: fine
        ];
        let queued = [1u32, 4];
        let parked = [4u32];
        assert_eq!(
            bookkeeping_violations(&facts, &queued, &parked),
            (vec![2], vec![5])
        );
        // A consistent state reports nothing.
        assert_eq!(
            bookkeeping_violations(&[(1, true, false, true)], &[1], &[]),
            (Vec::new(), Vec::new())
        );
    }
}

#[cfg(test)]
mod engagement_diagnostic_tests {
    use super::{engagement_build_hash, engagement_engaged};
    use crate::engagement::{
        self, DEFAULT_IMAGE_BASE, GuestWords, KNOWN_LAYOUTS, SERIES_X_1_0_2_1,
    };
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::{MockClock, ServicesState};
    use std::sync::Arc;

    /// A non-default mapping base, as a placed image can have.
    const BASE: u64 = 0x1_4000_0000;

    /// Guest memory holding the picker hub for the known layout at `BASE`,
    /// with `callback` in the listener list of the layout's event.
    fn memory_with_hub(callback: u64) -> GuestMemory {
        let layout = KNOWN_LAYOUTS[0];
        let target = layout.resolve(BASE);
        let mut memory = GuestMemory::new();
        memory
            .map_region(target.hub & !0xfff, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let hub = target.hub + 0x100;
        let buckets = hub + 0x200;
        let node = hub + 0x300;
        let listener = hub + 0x400;
        memory.write_u64(target.hub, hub).unwrap();
        memory.write_u64(hub + 0x20, buckets).unwrap();
        memory.write_u64(hub + 0x28, 4).unwrap();
        memory
            .write_u64(buckets + u64::from(layout.event % 4) * 8, node)
            .unwrap();
        memory.write_u32(node, layout.event).unwrap();
        memory.write_u64(node + 8, listener).unwrap();
        memory.write_u64(listener + 8, callback).unwrap();
        memory
    }

    /// The detector resolves the layout against the image's real base: the
    /// same RVA is quoted as 0x142355ef0 under 0x140000000 and 0x152355ef0
    /// under 0x150000000, and a hub placed at the former is found there.
    #[test]
    fn detects_the_picker_listener_at_a_non_default_image_base() {
        let layout = KNOWN_LAYOUTS[0];
        let callback = layout.resolve(BASE).callback;
        assert_eq!(callback, 0x1_4235_5ef0);
        assert_eq!(layout.resolve(DEFAULT_IMAGE_BASE).callback, 0x1_5235_5ef0);
        let memory = memory_with_hub(callback);
        assert_eq!(
            engagement_engaged(&memory, Some(BASE), Some(SERIES_X_1_0_2_1.prefix)),
            Some(true),
            "the hub at {BASE:#x} was not walked"
        );
        // The reference default base is a different address space: reading
        // there finds no hub, so it can never report the listener engaged.
        assert_eq!(
            engagement_engaged(
                &memory,
                Some(DEFAULT_IMAGE_BASE),
                Some(SERIES_X_1_0_2_1.prefix)
            ),
            Some(false)
        );
    }

    /// An unknown build hash is never walked: every guest read would panic.
    /// Missing image base or hash degrade to `None` instead of a guess.
    #[test]
    fn an_unknown_build_hash_or_missing_input_never_reads() {
        struct PanicOnRead;
        impl GuestWords for PanicOnRead {
            fn read_u32(&self, _: u64) -> Option<u32> {
                panic!("an unknown build was walked")
            }
            fn read_u64(&self, _: u64) -> Option<u64> {
                panic!("an unknown build was walked")
            }
        }
        assert!(!engagement::detect(&PanicOnRead, BASE, "0000000000000000"));
        let memory = GuestMemory::new();
        assert_eq!(
            engagement_engaged(&memory, None, Some("b99f876b74d4a77f")),
            None
        );
        assert_eq!(engagement_engaged(&memory, Some(BASE), None), None);
    }

    /// ServicesState carries the executable hash recorded at image load:
    /// with it the hub is walked and the matching listener found; without
    /// it the walk is skipped. `XENORA_BUILD_HASH` remains an override.
    #[test]
    fn services_build_hash_gates_the_walk() {
        let layout = KNOWN_LAYOUTS[0];
        let memory = memory_with_hub(layout.resolve(BASE).callback);
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        assert_eq!(state.build_hash(), None);
        assert_eq!(
            engagement_engaged(
                &memory,
                Some(BASE),
                engagement_build_hash(&state, None).as_deref()
            ),
            None
        );
        state.set_build_hash(SERIES_X_1_0_2_1.prefix.to_owned());
        assert_eq!(state.build_hash(), Some(SERIES_X_1_0_2_1.prefix));
        assert_eq!(
            engagement_engaged(
                &memory,
                Some(BASE),
                engagement_build_hash(&state, None).as_deref()
            ),
            Some(true)
        );
        // The environment-style override wins over the executable hash.
        assert_eq!(
            engagement_build_hash(&state, Some("0000000000000000".to_owned())).as_deref(),
            Some("0000000000000000")
        );
    }
}

#[cfg(test)]
mod wave_take_hardening_tests {
    use super::{Outcome, Scheduler, SliceEngine, Stop, Turn};
    use crate::cpu::CpuState;
    use crate::imports::ImportRegistry;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::modules::{DetachInit, DynamicModuleRegistration};
    use crate::services::threads::RunState;
    use crate::services::{MockClock, ServicesState, register_standard_services};
    use std::sync::{Arc, Mutex};

    /// A wave slice whose attach is deferred by the module catalog (another
    /// DLL notification is in flight) must not lose its CPU: the take restores
    /// it and `apply_stop` requeues the thread exactly once, so the next pick
    /// can run it instead of reporting `Ended` and stranding it Ready/CPU-less.
    #[test]
    fn a_deferred_notification_keeps_the_threads_cpu_and_queue_slot() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let modules = registry.module_catalog.get().expect("module catalog");
        crate::services::modules::register_dynamic_module(
            &registry,
            DynamicModuleRegistration {
                name: "notify.dll".into(),
                base: 0x40_0000,
                size: 0x1000,
                exports: None,
                detach: Some(DetachInit {
                    tls_callbacks: Vec::new(),
                    dll_main: 0x40_0100,
                }),
                batch_members: Vec::new(),
            },
        )
        .unwrap();
        // Another slice is already notifying: the attach is deferred.
        assert_eq!(
            modules
                .begin_thread_notification(Some(u64::MAX))
                .unwrap()
                .len(),
            1
        );
        assert!(modules.notifying());
        let mut memory = GuestMemory::new();
        let main = CpuState::new(0x1000, 0x2000);
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        {
            let mut table = state.threads.lock().unwrap();
            // Model the pick: `next_ready` removes the thread before the take.
            table.queue.clear();
            table.threads.get_mut(&main_id).unwrap().attach_cutoff = Some(u64::MAX);
        }
        let scheduler = Scheduler::new(Arc::clone(&state), 1);
        let stop = scheduler
            .take_thread(&mut memory, Some(&registry), main_id)
            .expect_err("the deferred notification must not start the take");
        assert!(matches!(stop, Stop::Preempted { front: false }));
        {
            let table = state.threads.lock().unwrap();
            let thread = &table.threads[&main_id];
            assert!(
                thread.cpu.is_some(),
                "the deferred take dropped the CPU: the thread would be stranded Ready/unqueued"
            );
            assert_eq!(
                thread.attach_cutoff,
                Some(u64::MAX),
                "the unconsumed attach cutoff was lost"
            );
            assert_eq!(thread.run, RunState::Ready);
            assert!(
                !table.queue.contains(&main_id),
                "take_thread queued the deferred thread: apply_stop would queue it twice"
            );
        }
        let mut report = super::ScheduleReport {
            outcome: Outcome::BudgetExhausted,
            instructions: 0,
            turns: 0,
            peak_threads: 0,
            main,
        };
        let turn = scheduler.apply_stop(main_id, main_id, stop, 100, 0, None, 0, &mut report);
        assert!(matches!(turn, Turn::Continue));
        let table = state.threads.lock().unwrap();
        assert_eq!(
            table.queue.iter().filter(|&&id| id == main_id).count(),
            1,
            "apply_stop must requeue the deferred thread exactly once"
        );
    }

    /// The forced wake pass still serves an already-due wait when the ready
    /// queue is momentarily empty (the deadline path a finite `Sleep` takes:
    /// `Pending::deadline` -> `deadline_due` -> unconditional forced retry).
    #[test]
    fn a_due_wait_runs_when_the_ready_queue_is_empty() {
        const CODE: u64 = 0x10_0000;
        const STACK: u64 = 0x20_0000;
        const TEB: u64 = 0x30_0000;
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let registry = ImportRegistry::new();
        let exit_latch = Mutex::new(None);
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                CODE,
                0x1000,
                MemoryPermissions::READ_EXECUTE,
                &[0xF4; 0x1000],
            )
            .unwrap();
        memory
            .map_region(STACK, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(TEB, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut main = CpuState::new(CODE, STACK + 0x1000);
        main.gs_base = TEB + 0x1000;
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        {
            let mut table = state.threads.lock().unwrap();
            table.queue.clear();
            // Deadline 0: already due, like a finite sleep whose deadline has
            // passed.
            table.park_address_for_test(main_id, 0x50_0000, Some(0));
        }
        let scheduler = Scheduler::new(Arc::clone(&state), 1);
        let mut engine = SliceEngine::Interpreter {
            registry: &registry,
            state: &state,
            exit_latch: &exit_latch,
        };
        let mut report = super::ScheduleReport {
            outcome: Outcome::BudgetExhausted,
            instructions: 0,
            turns: 0,
            peak_threads: 0,
            main: main.clone(),
        };
        let turn = scheduler.turn(&mut engine, &mut memory, main_id, 10_000, &mut report);
        assert!(
            matches!(turn, Turn::Stop(Outcome::Halted)),
            "the due waiter was not serviced with an empty ready queue"
        );
    }

    /// A deferred DLL notification inside a real turn is not a fault: the
    /// thread keeps its CPU, `apply_stop` requeues it exactly once, and the run
    /// boundary sees a consistent table.
    #[test]
    fn a_deferred_notification_is_not_a_fault_and_the_thread_stays_queued() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let modules = registry.module_catalog.get().expect("module catalog");
        crate::services::modules::register_dynamic_module(
            &registry,
            DynamicModuleRegistration {
                name: "notify.dll".into(),
                base: 0x40_0000,
                size: 0x1000,
                exports: None,
                detach: Some(DetachInit {
                    tls_callbacks: Vec::new(),
                    dll_main: 0x40_0100,
                }),
                batch_members: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(
            modules
                .begin_thread_notification(Some(u64::MAX))
                .unwrap()
                .len(),
            1
        );
        let mut memory = GuestMemory::new();
        let main = CpuState::new(0x1000, 0x2000);
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        state
            .threads
            .lock()
            .unwrap()
            .threads
            .get_mut(&main_id)
            .unwrap()
            .attach_cutoff = Some(u64::MAX);
        let scheduler = Scheduler::new(Arc::clone(&state), 1);
        let exit_latch = Mutex::new(None);
        let mut engine = SliceEngine::Interpreter {
            registry: &registry,
            state: &state,
            exit_latch: &exit_latch,
        };
        let mut report = super::ScheduleReport {
            outcome: Outcome::BudgetExhausted,
            instructions: 0,
            turns: 0,
            peak_threads: 0,
            main: main.clone(),
        };
        let turn = scheduler.turn(&mut engine, &mut memory, main_id, 10_000, &mut report);
        assert!(
            matches!(turn, Turn::Continue),
            "a deferred notification must continue the turn, not fault it"
        );
        let table = state.threads.lock().unwrap();
        let thread = &table.threads[&main_id];
        assert_eq!(thread.run, RunState::Ready);
        assert!(thread.cpu.is_some(), "the deferred take dropped the CPU");
        assert_eq!(
            table.queue.iter().filter(|&&id| id == main_id).count(),
            1,
            "the deferred thread must be queued exactly once"
        );
        let facts: Vec<(u32, bool, bool, bool)> = table
            .threads
            .iter()
            .map(|(&id, thread)| {
                (
                    id,
                    thread.run == RunState::Ready,
                    thread.suspend != 0,
                    thread.cpu.is_some(),
                )
            })
            .collect();
        let queued: Vec<u32> = table.queue.iter().copied().collect();
        let parked: Vec<u32> = scheduler
            .host_parked
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect();
        assert_eq!(
            super::bookkeeping_violations(&facts, &queued, &parked),
            (Vec::new(), Vec::new())
        );
    }
}

#[cfg(test)]
mod host_slice_worker_tests {
    use super::{HostSliceWorker, SliceEngine};
    use crate::cpu::{CpuState, ExitReason};
    use crate::imports::ImportRegistry;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::{MockClock, ServicesState};
    use std::sync::{Arc, Mutex};

    /// The worker body owns the CPU it runs (and with it the TEB in
    /// `gs_base`) and returns it on completion: the caller's context advances
    /// by exactly the executed instructions, with no shared raw pointer.
    #[test]
    fn the_host_slice_worker_owns_and_returns_the_cpu() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x1000,
                0x1000,
                MemoryPermissions::READ_EXECUTE,
                &[0x90; 0x1000],
            )
            .unwrap();
        let registry = ImportRegistry::new();
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let exit_latch = Mutex::new(None);
        let mut engine = SliceEngine::Interpreter {
            registry: &registry,
            state: &state,
            exit_latch: &exit_latch,
        };
        let mut cpu = CpuState::new(0x1000, 0x2000);
        let worker = HostSliceWorker::new();
        let result = worker.run(&mut engine, &mut memory, &mut cpu, &state.graphics, 2);
        assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
        assert_eq!(result.instructions_executed, 2);
        assert_eq!(
            cpu.rip, 0x1002,
            "the CPU the worker owned was not returned to the caller"
        );
    }
}

#[cfg(test)]
mod park_bookkeeping_tests {
    use super::{
        FutexRecheck, Outcome, ScheduleReport, Scheduler, Stop, Turn, park_blocked_bookkeeping,
        park_postcondition_violations,
    };
    use crate::cpu::CpuState;
    use crate::memory::GuestMemory;
    use crate::services::threads::RunState;
    use crate::services::{MockClock, ServicesState};
    use std::sync::Arc;

    /// Everything the Blocked-arm bookkeeping may touch, so the two callers
    /// can be compared exactly.
    #[derive(Debug, PartialEq)]
    struct ParkSnapshot {
        id: u32,
        run: RunState,
        queue: Vec<u32>,
        cpu_present: bool,
        suspended: bool,
        host_parked: Vec<u32>,
        gate_generation: Option<u64>,
        gate_probe_mask: u32,
        gate_next_deadline: Option<u64>,
        dispatch_turn: std::collections::BTreeMap<u32, usize>,
        tried: std::collections::BTreeMap<u32, u64>,
        blocked_since: std::collections::BTreeMap<u32, usize>,
        futex: std::collections::BTreeMap<(u32, u64), FutexRecheck>,
    }

    /// Run one park through `apply_stop` or through the extracted function on
    /// an identical fresh scheduler, then snapshot all touched state.
    fn park_once(via_apply_stop: bool) -> ParkSnapshot {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x7000;
        let id = state.attach_scheduler(&main, &memory).unwrap();
        // A representative parked wait with a finite deadline.
        state
            .threads
            .lock()
            .unwrap()
            .park_address_for_test(id, 0x40_0000, Some(1_000));
        let mut scheduler = Scheduler::new(Arc::clone(&state), 1);
        scheduler.futex_recheck_enabled = true;
        // An earlier cached deadline must be kept as the minimum.
        scheduler.wake_gate_cache.lock().unwrap().next_deadline = Some(500);
        let mut report = ScheduleReport {
            outcome: Outcome::BudgetExhausted,
            instructions: 0,
            turns: 7,
            peak_threads: 0,
            main: main.clone(),
        };
        if via_apply_stop {
            let turn = scheduler.apply_stop(id, id, Stop::Blocked, 0, 0, None, 3, &mut report);
            assert!(matches!(turn, Turn::Continue));
        } else {
            park_blocked_bookkeeping(
                &state,
                &scheduler.wake_gate_cache,
                &scheduler.wake_last_dispatch_turn,
                &scheduler.wake_last_tried,
                &scheduler.blocked_since_turn,
                &scheduler.futex_rechecks,
                scheduler.futex_recheck_enabled,
                id,
                report.turns,
                3,
            );
        }
        let host_parked: Vec<u32> = scheduler
            .host_parked
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect();
        let table = state.threads.lock().unwrap();
        let cache = scheduler.wake_gate_cache.lock().unwrap();
        ParkSnapshot {
            id,
            run: table.threads[&id].run,
            queue: table.queue.iter().copied().collect(),
            cpu_present: table.threads[&id].cpu.is_some(),
            suspended: table.threads[&id].suspend != 0,
            host_parked,
            gate_generation: cache.generation,
            gate_probe_mask: cache.probe_mask,
            gate_next_deadline: cache.next_deadline,
            dispatch_turn: scheduler.wake_last_dispatch_turn.lock().unwrap().clone(),
            tried: scheduler.wake_last_tried.lock().unwrap().clone(),
            blocked_since: scheduler.blocked_since_turn.lock().unwrap().clone(),
            futex: scheduler.futex_rechecks.lock().unwrap().clone(),
        }
    }

    /// The extracted function must produce exactly the table, queue, gate and
    /// wake-counter state of today's `apply_stop` Blocked arm.
    #[test]
    fn matches_the_apply_stop_path() {
        let from_apply_stop = park_once(true);
        let from_function = park_once(false);
        assert_eq!(from_apply_stop, from_function);
        // The state is representative, not trivially empty.
        assert!(matches!(from_function.run, RunState::Blocked(1)));
        assert_eq!(from_function.queue, vec![from_function.id]);
        assert_eq!(from_function.gate_next_deadline, Some(500));
        assert_eq!(from_function.dispatch_turn.get(&from_function.id), Some(&7));
        assert_eq!(from_function.tried.get(&from_function.id), Some(&3));
        assert!(from_function.futex.contains_key(&(from_function.id, 1)));
    }

    /// Ending every thread must leave no minted engine behind: the `Ended`
    /// fold drops the thread's entry, and a wave hand-back for a thread that
    /// already ended is discarded instead of re-inserting it.
    #[test]
    fn ended_threads_drop_their_engines() {
        use crate::dbt::DbtEngine;
        use crate::services::threads::GuestThread;

        const N: usize = 4;
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        let main = CpuState::new(0x1000, 0x2000);
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        // Mint N live table entries on the one state: detach re-arms attach,
        // so each cycle renames the entries set aside and attaches one more.
        let mut next_id = main_id + 4;
        for _ in 1..N {
            let saved: Vec<(u32, GuestThread)> = {
                let mut table = state.threads.lock().unwrap();
                let ids: Vec<u32> = table.threads.keys().copied().collect();
                let saved = ids
                    .into_iter()
                    .map(|id| (id, table.threads.remove(&id).unwrap()))
                    .collect();
                table.queue.clear();
                saved
            };
            state.detach_scheduler(&mut memory, None);
            {
                let mut table = state.threads.lock().unwrap();
                for (_, thread) in saved {
                    table.threads.insert(next_id, thread);
                    table.queue.push_back(next_id);
                    next_id += 4;
                }
            }
            state.attach_scheduler(&main, &memory).unwrap();
        }
        let ids: Vec<u32> = state
            .threads
            .lock()
            .unwrap()
            .threads
            .keys()
            .copied()
            .collect();
        assert_eq!(ids.len(), N, "test setup must model N live threads");
        let scheduler = Scheduler::new(Arc::clone(&state), 1);
        for &id in &ids {
            scheduler
                .thread_engines
                .lock()
                .unwrap()
                .insert(id, DbtEngine::new(1024 * 1024).unwrap());
        }
        // A hand-back for a live thread keeps its engine...
        let live = ids[0];
        {
            let mut engines = scheduler.thread_engines.lock().unwrap();
            scheduler.hand_back_engine(&mut engines, live, DbtEngine::new(1024 * 1024).unwrap());
            assert!(engines.contains_key(&live));
        }
        // ...and one for a thread that already ended is dropped.
        let gone = next_id;
        {
            let mut engines = scheduler.thread_engines.lock().unwrap();
            scheduler.hand_back_engine(&mut engines, gone, DbtEngine::new(1024 * 1024).unwrap());
            assert!(
                !engines.contains_key(&gone),
                "hand-back resurrected an ended thread's engine"
            );
        }
        // End every thread: the exit path reclaims the table entry first
        // (`reclaim_thread`), then the scheduler folds the `Ended` stop.
        for &id in &ids {
            state.threads.lock().unwrap().threads.remove(&id);
            let mut report = ScheduleReport {
                outcome: Outcome::BudgetExhausted,
                instructions: 0,
                turns: 0,
                peak_threads: 0,
                main: main.clone(),
            };
            let turn = scheduler.apply_stop(id, main_id, Stop::Ended, 100, 0, None, 0, &mut report);
            assert!(matches!(turn, Turn::Continue));
        }
        assert!(
            scheduler.thread_engines.lock().unwrap().is_empty(),
            "an ended thread left its engine behind"
        );
    }

    /// Forced interleaving: put the one live thread into every table-state
    /// combination (Blocked vs Ready, CPU present vs absent, queued vs not)
    /// and fold a matching stop. A missing CPU is paired with a host park,
    /// the only legitimate reason it is out of the table outside a wave. The
    /// postcondition must hold afterwards: every Ready, non-suspended thread
    /// is queued and has a CPU or is in host_parked.
    #[test]
    fn every_park_interleaving_keeps_ready_threads_queued_and_owned() {
        for run in [RunState::Ready, RunState::Blocked(1)] {
            for cpu_present in [false, true] {
                for was_queued in [false, true] {
                    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
                    let memory = GuestMemory::new();
                    let mut main = CpuState::new(0x1000, 0x2000);
                    main.gs_base = 0x7000;
                    let id = state.attach_scheduler(&main, &memory).unwrap();
                    let mut scheduler = Scheduler::new(Arc::clone(&state), 1);
                    scheduler.futex_recheck_enabled = true;
                    {
                        let mut table = state.threads.lock().unwrap();
                        let thread = table.threads.get_mut(&id).unwrap();
                        thread.run = run;
                        if !cpu_present {
                            thread.cpu = None;
                        }
                        table.queue.clear();
                        if was_queued {
                            table.queue.push_back(id);
                        }
                    }
                    if !cpu_present {
                        scheduler.host_parked.lock().unwrap().insert(id);
                    }
                    // Both stops leave the run state as it was: an outcome
                    // requeues only if unqueued, and a park blocks.
                    let stop = if run == RunState::Ready {
                        Stop::Outcome(Outcome::BudgetExhausted)
                    } else {
                        Stop::Blocked
                    };
                    let mut report = ScheduleReport {
                        outcome: Outcome::BudgetExhausted,
                        instructions: 0,
                        turns: 0,
                        peak_threads: 0,
                        main: main.clone(),
                    };
                    let _ = scheduler.apply_stop(id, id, stop, 100, 0, None, 0, &mut report);
                    let parked: Vec<u32> = scheduler
                        .host_parked
                        .lock()
                        .unwrap()
                        .iter()
                        .copied()
                        .collect();
                    let table = state.threads.lock().unwrap();
                    let facts: Vec<(u32, bool, bool, bool)> = table
                        .threads
                        .iter()
                        .map(|(&id, thread)| {
                            (
                                id,
                                thread.run == RunState::Ready,
                                thread.suspend != 0,
                                thread.cpu.is_some(),
                            )
                        })
                        .collect();
                    let queued: Vec<u32> = table.queue.iter().copied().collect();
                    assert_eq!(
                        park_postcondition_violations(&facts, &queued, &parked),
                        (Vec::new(), Vec::new()),
                        "run={run:?} cpu_present={cpu_present} was_queued={was_queued} \
                         queue={queued:?} host_parked={parked:?}"
                    );
                }
            }
        }
    }

    /// The postcondition is not vacuous: it names a Ready thread that left the
    /// queue or lost its CPU without a host park, and ignores a suspended one.
    #[test]
    fn the_park_postcondition_flags_lost_ready_threads() {
        // (id, ready, suspended, cpu_present)
        let facts = [
            (1, true, false, true),   // ready, queued, owned: fine
            (2, true, false, true),   // ready but not queued: flagged
            (3, true, false, false),  // ready, no CPU, not parked: flagged
            (4, true, false, false),  // ready, no CPU, host-parked: fine
            (5, true, true, false),   // suspended: not judged
            (6, false, false, false), // blocked: not judged here
        ];
        assert_eq!(
            park_postcondition_violations(&facts, &[1, 3, 4, 5], &[4]),
            (vec![2], vec![3])
        );
    }
}

#[cfg(test)]
mod shared_gate_tests {
    use crate::dbt::GuestAccess;
    use crate::memory::GuestMemory;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A block in progress holds the quiescence gate: an exclusive service
    /// window cannot overlap it (it gives up after its bounded wait), and it
    /// succeeds once the block ends.
    #[test]
    fn an_exclusive_window_cannot_overlap_a_shared_block() {
        let memory = GuestMemory::new();
        let mut access = GuestAccess::shared(&memory).expect("shared access");
        let block = access.enter_block().expect("a shared handle enters a block");
        assert_eq!(
            access.with_exclusive(|_| ()),
            None,
            "an exclusive window ran beside a shared block"
        );
        drop(block);
        assert_eq!(
            access.with_exclusive(|_| ()),
            Some(()),
            "the exclusive window was refused with no block running"
        );
    }

    /// Two shared bodies plus the main thread's shared slice all get blocks:
    /// the gate serializes only exclusive windows, not shared work.
    #[test]
    fn two_shared_bodies_and_a_main_slice_all_make_progress() {
        let memory = GuestMemory::new();
        let counter = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let access = GuestAccess::shared(&memory).expect("shared access");
                    for _ in 0..64 {
                        let block = access.enter_block().expect("shared enters a block");
                        counter.fetch_add(1, Ordering::Relaxed);
                        drop(block);
                    }
                });
            }
            // The scheduler's own slice, same shared discipline.
            let access = GuestAccess::shared(&memory).expect("shared access");
            for _ in 0..64 {
                let block = access.enter_block().expect("shared enters a block");
                counter.fetch_add(1, Ordering::Relaxed);
                drop(block);
            }
        });
        assert_eq!(counter.load(Ordering::Relaxed), 3 * 64);
    }
}

#[cfg(test)]
mod parked_handback_tests {
    use super::{ParkedHandback, ParkedReady};
    use crate::cpu::CpuState;
    use crate::dbt::DbtEngine;

    /// A panic after the Parked completion must still return the CPU and
    /// engine through the ready channel: the worker's Err arm swallows it
    /// (`completed` is already true), so this guard is the only hand-back.
    #[test]
    fn a_panicking_park_still_hands_the_cpu_back() {
        let (ready, ready_rx) = std::sync::mpsc::channel();
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _handback = ParkedHandback {
                ready,
                id: 57,
                cpu: Some(CpuState::new(0x1000, 0x2000)),
                engine: Some(DbtEngine::new(1024 * 1024).unwrap()),
            };
            panic!("park panic");
        }));
        assert!(unwind.is_err(), "the park did not unwind");
        let ParkedReady { id, .. } = ready_rx
            .recv()
            .expect("the panicking park dropped the CPU instead of handing it back");
        assert_eq!(id, 57);
    }
}
