/// Compute dispatches dropped at execution because no compute program
/// exists to run them (see `phoenix_v36_apply_dispatch`). Process-wide,
/// like larp's `DROPPED` counter in `State::dispatch`: the drop is
/// counted here and logged per dispatch, never silent.
static DROPPED_COMPUTE_DISPATCHES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Sum of the requested group counts of those dropped dispatches,
/// saturating at `u64::MAX`.
static DROPPED_COMPUTE_GROUPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Guest dispatches dropped at *record* time because no pipeline was
/// bound on the list (`cmd_dispatch_with_bound_pipeline`
/// `Unbound` outcome; a bound pipeline is required before anything is
/// recorded — the an earlier emulator `bx_console_dispatch_bound` lesson: an
/// unbound dispatch must never vanish without lineage). Counted
/// separately from the execution drops above because these never
/// reach execution: the guest call succeeds, nothing is recorded, and
/// submission continues. See `note_record_time_unbound_dispatch`.
static UNBOUND_COMPUTE_DISPATCHES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Sum of the requested group counts of those unbound-at-record
/// dispatches, saturating at `u64::MAX`.
static UNBOUND_COMPUTE_GROUPS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// `ExecuteIndirect` records expanded into draw/dispatch commands at
/// execution (`phoenix_v36_apply_execute_indirect`). Counted per
/// record submitted to the existing apply paths, never silent.
static EXECUTE_INDIRECT_EXPANDED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// `ExecuteIndirect` calls counted-dropped whole at execution
/// (unbound/mismatched pipeline snapshot, nonzero flags, mesh or
/// unknown kind, unreadable buffers). Each is logged sampled with
/// its reason; the counters are the per-call evidence record.
static EXECUTE_INDIRECT_DROPPED_CALLS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Indirect records not expanded because the effective count exceeded
/// [`EXECUTE_INDIRECT_MAX_EXPANSIONS`]. Counted and logged (first
/// truncation always prints), never a silent truncation.
static EXECUTE_INDIRECT_TRUNCATED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

static EXECUTE_INDIRECT_LOG_COUNT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Kind-2/105 indirect records whose group counts were materialized
/// (owned snapshot taken from the fenced CPU readback in
/// `phoenix_v36_apply_execute_indirect`, before any expansion applies)
/// and ask for work: every axis nonzero, mirroring the dispatch arm's
/// zero-group no-op rule. Materialization is not execution: each such
/// record still enters `phoenix_v36_apply_dispatch` and is
/// counted-dropped there today (see its missing-ABI inventory).
/// Counts only work-bearing records, so a zero-group indirect record
/// (which asks for no work and is not counted anywhere else either)
/// does not move it.
static INDIRECT_DISPATCH_ARGS_MATERIALIZED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Most indirect records one `ExecuteIndirect` expands at execution.
/// Beyond this the excess is counted-truncated (loud, sampled log),
/// not expanded and not silently dropped.
pub(crate) const EXECUTE_INDIRECT_MAX_EXPANSIONS: usize = 4096;

/// Dropped dispatches *attributable to the guest `XboxBvhBuilder.dll`
/// builder compute*, counted separately from the generic compute drops
/// above, with the reason recorded in the `[compute-dispatch-dropped]`
/// line (`bvh_builder_origin=...`).
///
/// Precisely why the generic counted-drop arm in
/// `phoenix_v36_apply_dispatch` does **not** increment these today: no
/// dispatch reaching that arm carries builder provenance to attribute.
/// `GraphicsCommand::Dispatch` records only `(pipeline, groups)` and
/// `Rdna2PipelineEntry` has no stage or origin field, so a builder
/// dispatch would be indistinguishable from any other dropped compute
/// dispatch (e.g. a temporal-resolve dispatch) at execution — counting
/// it here would misattribute every generic drop to the BVH builder.
/// Two further facts keep the true value at zero in the current
/// architecture: `XboxBvhBuilder.dll` is host-provided (the CLI runner
/// lists it in `host_provided_module`, so it is never auto-packaged as
/// a guest module), and its host service methods in
/// `bvh_fixture_bridge` record no `Dispatch` command at all (the
/// fixture path builds a CPU `XBVH` blob; the CLXIX opaque-constructor
/// path stores a builder sidecar and its build-family methods reject
/// that object before any dispatch exists) — while the guest
/// `ListDispatch` entry point now records through
/// `cmd_dispatch_with_bound_pipeline` against the bound pipeline
/// (unbound dispatches counted separately at record time, see
/// `UNBOUND_COMPUTE_DISPATCHES`) and still carries no builder
/// provenance. A reading of 0 therefore means "no
/// builder-originated dispatch reached execution", not "builder work
/// ran". The only correct increment site is a future provenance tag
/// recorded with the dispatch at record time (`cmd_dispatch` in
/// `recording.rs`); until that exists these counters stay 0 by
/// construction and the drop log line says so per dispatch.
static DROPPED_BVH_BUILDER_DISPATCHES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Sum of the requested group counts of those builder-attributable
/// dropped dispatches, saturating at `u64::MAX`.
static DROPPED_BVH_BUILDER_GROUPS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Per-tag occurrence counters for the formerly ungated per-command
/// `eprintln!` diagnostics in this file. Each site counts every
/// occurrence (the counter is the evidence record) but emits its line
/// only for the first occurrence and every 120th thereafter — the
/// sampling shape the presentation frame-evidence line already uses
/// (`seq == 1 || seq % 120 == 0` in presentation.rs) — so a hot draw
/// loop no longer pays for formatting and writing a line per command.
static DSV_BIND_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static V30_WAIT_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static V30_WRITE_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static MRT_DRAW_DROP_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DRAW_DROP_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RAW_CLEAR_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DESCRIPTOR_SPAN_LOG_COUNT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static DESCRIPTOR_REMIRROR_LOG_COUNT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static EMPTY_LIST_LOG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static HELD_SUBMISSION_LOG_COUNT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Long dispatch runs classified concurrent-eligible so far (see
/// `classify_concurrent_dispatch_run`): one increment per eligible run,
/// recorded at the run's first dispatch (or at an indirect expansion's
/// start), never per dispatch. Classification only — no compute
/// executor exists in-tree, so the counted-drop execution below is
/// unchanged; this counter is the evidence record for how often the
/// lookahead threshold was met.
static CONCURRENT_DISPATCH_RUNS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static CONCURRENT_DISPATCH_RUN_LOG_COUNT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Advance `counter` and return `Some(n)` when the caller should emit
/// its sampled log line (first occurrence and every 120th), else `None`.
fn submit_sync_log_sample(counter: &'static std::sync::atomic::AtomicU64) -> Option<u64> {
    let n = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    (n == 1 || n % 120 == 0).then_some(n)
}

/// Whether a TABLE-BIND trace index wrapped: `cur` dropped below the
/// previous traced/sampled index `prev`.
fn table_bind_wrap_detected(prev: usize, cur: usize) -> bool {
    cur < prev
}

/// Whether the V36.4 display-clear scope is enabled by the launch-time
/// `XENORA_PHOENIX_V36_4_DISPLAY_CLEAR=1` toggle, read once per process.
/// A per-command `var_os` locks the process environment and allocates on
/// every clear — the same hot-path cost the `XENORA_CMD_CENSUS` singleton
/// in `phoenix_v36_apply_command_at` already removes. The toggle is a
/// launch-time diagnostic switch, so caching its first read changes no
/// steady-state behaviour.
fn phoenix_v36_4_display_clear_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_PHOENIX_V36_4_DISPLAY_CLEAR").is_some_and(|v| v == "1")
    })
}

/// Whether the launch-time `XENORA_GUEST_COMPUTE=1` guest-compute
/// attempt switch is on, read once per process (same singleton shape
/// as the display-clear toggle above). Default off.
///
/// Honest scope of the switch today: there is still no compute
/// executor, so enabling it does NOT run any guest dispatch. It only
/// changes the dispatch arm's counted-drop reason (and log field) to
/// `guest-compute-env-on-no-executor-missing-abi` when the dispatch
/// is otherwise bound/root-compatible, making an env-on run's log a
/// discriminator for "attempt requested, blocked on the missing ABI
/// inventory in `phoenix_v36_apply_dispatch`". Work stays dropped and
/// counted exactly as with the switch off; nothing is executed or
/// fabricated behind it.
fn guest_compute_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_GUEST_COMPUTE").is_some_and(|v| v == "1")
    })
}

/// Counted-drop reason for a work-bearing dispatch, pure so the
/// precedence is unit-testable without touching the process env
/// singleton or the process-wide counters. Bound/root lineage faults
/// outrank the env-on missing-ABI reason, which outranks the generic
/// no-compiled-program reasons: with `XENORA_GUEST_COMPUTE=1` a
/// bound, root-compatible dispatch names the missing executor ABI
/// instead of the compiled-program state it would never reach.
/// Materialize kind-2/105 indirect dispatch group counts from
/// already-read records into owned `[u32; 3]` snapshots (first three
/// words per record); empty for draw kinds. Pure: the caller reads
/// every record before expansion (the fence argument in
/// `phoenix_v36_apply_execute_indirect`), so the snapshot never
/// re-reads the arg buffer.
fn materialize_indirect_dispatch_args(kind: u32, records: &[[u32; 5]]) -> Vec<[u32; 3]> {
    match kind {
        2 | 105 => records.iter().map(|words| [words[0], words[1], words[2]]).collect(),
        _ => Vec::new(),
    }
}

/// Whether materialized group counts ask for work: every axis
/// nonzero, mirroring the dispatch arm's zero-group no-op rule
/// (a zero product asks for no work and is not counted anywhere).
fn dispatch_args_ask_for_work(groups: &[u32; 3]) -> bool {
    groups.iter().all(|&n| n != 0)
}

fn guest_compute_dispatch_drop_reason(
    guest_compute_env: bool,
    bound_matches: bool,
    root_kinds_ok: bool,
    has_compiled: bool,
) -> &'static str {
    if !bound_matches {
        "unbound-pipeline"
    } else if !root_kinds_ok {
        "root-param-kind-mismatch"
    } else if guest_compute_env {
        "guest-compute-env-on-no-executor-missing-abi"
    } else if !has_compiled {
        "no-compiled-program"
    } else {
        "pipeline-has-no-compute-program"
    }
}

/// Default consecutive-dispatch run length at or above which a run is
/// classified concurrent-eligible (the shape the Wine reference launcher uses: lookahead of
/// at least this many dispatches picks the concurrent dispatch type,
/// shorter runs stay serial). Tunable via
/// `XENORA_CONCURRENT_DISPATCH_THRESHOLD` (see
/// [`parse_concurrent_dispatch_threshold`]).
pub(crate) const DEFAULT_CONCURRENT_DISPATCH_THRESHOLD: usize = 128;

/// Furthest a run-start probe scans back over transparent commands
/// (barriers and zero-group dispatches) before giving up and treating
/// the dispatch as mid-run. Bounds the backward probe; in practice the
/// probe stops at the first non-transparent predecessor within a step
/// or two.
const DISPATCH_RUN_BACKSCAN_CAP: usize = 1024;

/// Encoding decision for one dispatch run. `Concurrent` means the run
/// met the lookahead threshold and a future Metal compute encoder
/// (missing-ABI item 4 in `phoenix_v36_apply_dispatch`) should encode
/// it with the concurrent dispatch type (`MTLDispatchTypeConcurrent`)
/// instead of a serial encoder, keeping the recorded barriers between
/// its dispatches applied in order. `Serial` is every other run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DispatchRunEncoding {
    Serial,
    Concurrent,
}

/// Parse the `XENORA_CONCURRENT_DISPATCH_THRESHOLD` value: a decimal
/// run length. Absent, empty or unparseable values keep the default;
/// `0` is a deliberate always-concurrent A/B setting (every
/// work-bearing run qualifies). Pure, so the parsing rules are
/// unit-testable without touching the process environment singleton.
fn parse_concurrent_dispatch_threshold(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_CONCURRENT_DISPATCH_THRESHOLD)
}

/// The lookahead threshold for this process, read once from
/// `XENORA_CONCURRENT_DISPATCH_THRESHOLD` (launch-time A/B switch,
/// same singleton shape as [`guest_compute_enabled`]).
fn concurrent_dispatch_threshold() -> usize {
    static THRESHOLD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        parse_concurrent_dispatch_threshold(
            std::env::var_os("XENORA_CONCURRENT_DISPATCH_THRESHOLD")
                .as_deref()
                .and_then(|value| value.to_str()),
        )
    })
}

/// Whether a lookahead count met `threshold`: a run qualifies when it
/// holds at least `threshold` work-bearing dispatches (with threshold
/// 0, any single work-bearing dispatch qualifies). A zero lookahead
/// never qualifies.
fn dispatch_run_encoding(lookahead: usize, threshold: usize) -> DispatchRunEncoding {
    if lookahead > 0 && lookahead >= threshold {
        DispatchRunEncoding::Concurrent
    } else {
        DispatchRunEncoding::Serial
    }
}

/// Whether `command` is a dispatch asking for work (every group axis
/// nonzero — the dispatch arm's zero-product no-op rule).
fn dispatch_command_asks_for_work(command: &GraphicsCommand) -> bool {
    match command {
        GraphicsCommand::Dispatch {
            pipeline: _,
            group_count_x,
            group_count_y,
            group_count_z,
        } => *group_count_x != 0 && *group_count_y != 0 && *group_count_z != 0,
        _ => false,
    }
}

/// Whether `command` neither asks for work nor breaks a dispatch run:
/// a recorded barrier (`ResourceBarrier`/`UavBarrier`, still applied
/// in order between dispatches — classification never removes or
/// reorders them) or a zero-group dispatch, which encodes nothing and
/// changes no state used here.
fn dispatch_run_transparent(command: &GraphicsCommand) -> bool {
    match command {
        GraphicsCommand::ResourceBarrier { .. } | GraphicsCommand::UavBarrier { .. } => true,
        GraphicsCommand::Dispatch { .. } => !dispatch_command_asks_for_work(command),
        _ => false,
    }
}

/// Count work-bearing dispatches in the run starting at `start`:
/// forward from `start`, transparent commands (barriers, zero-group
/// dispatches) are skipped, the first other command (draw, bind,
/// copy, wait, indirect, …) ends the run. The count stops as soon as
/// it reaches the threshold (at least 1), so the scan is bounded by
/// the threshold in dispatches plus the transparent commands inside
/// the recorded run, allocates nothing, and never looks past a run
/// breaker. A start past the end, or at a run breaker, counts 0.
fn dispatch_run_lookahead(commands: &[GraphicsCommand], start: usize, threshold: usize) -> usize {
    let cap = threshold.max(1);
    let mut count = 0usize;
    for command in commands.iter().skip(start) {
        if dispatch_command_asks_for_work(command) {
            count += 1;
            if count >= cap {
                return count;
            }
        } else if dispatch_run_transparent(command) {
            continue;
        } else {
            break;
        }
    }
    count
}

/// Whether the dispatch at `index` starts a run: scanning back over
/// transparent commands (bounded by [`DISPATCH_RUN_BACKSCAN_CAP`]),
/// no earlier work-bearing dispatch of the same run precedes it. Past
/// the cap the answer is conservatively "not the start", so an
/// eligible run is still noted once, at its first dispatch, and never
/// re-noted mid-run.
fn dispatch_run_starts_at(commands: &[GraphicsCommand], index: usize) -> bool {
    let mut examined = 0usize;
    let mut cursor = index;
    while cursor > 0 {
        cursor -= 1;
        examined += 1;
        if examined > DISPATCH_RUN_BACKSCAN_CAP {
            return false;
        }
        let Some(command) = commands.get(cursor) else {
            return true;
        };
        if dispatch_command_asks_for_work(command) {
            return false;
        }
        if dispatch_run_transparent(command) {
            continue;
        }
        return true;
    }
    true
}

/// Classify the recorded dispatch at `index` and return its encoding
/// decision with the capped lookahead that produced it. Only a
/// run-start work-bearing dispatch can classify `Concurrent`; every
/// other position (mid-run, zero-group, non-dispatch, out of range)
/// is `Serial` with lookahead 0. Pure: no counter or log side effect
/// (see [`note_concurrent_dispatch_run`]).
fn classify_concurrent_dispatch_run(
    commands: &[GraphicsCommand],
    index: usize,
    threshold: usize,
) -> (DispatchRunEncoding, usize) {
    let Some(command) = commands.get(index) else {
        return (DispatchRunEncoding::Serial, 0);
    };
    if !dispatch_command_asks_for_work(command) || !dispatch_run_starts_at(commands, index) {
        return (DispatchRunEncoding::Serial, 0);
    }
    let lookahead = dispatch_run_lookahead(commands, index, threshold);
    (dispatch_run_encoding(lookahead, threshold), lookahead)
}

/// Count work-bearing dispatches in one indirect expansion's
/// materialized args, capped at the threshold (at least 1). Expanded
/// records are consecutive by construction — no recorded command can
/// intervene — and zero-group records are transparent, mirroring
/// [`dispatch_run_lookahead`] with no run breaker inside the call.
fn indirect_dispatch_run_lookahead(args: &[[u32; 3]], threshold: usize) -> usize {
    let cap = threshold.max(1);
    let mut count = 0usize;
    for groups in args {
        if dispatch_args_ask_for_work(groups) {
            count += 1;
            if count >= cap {
                return count;
            }
        }
    }
    count
}

/// Record one concurrent-eligible run: bump the process counter (the
/// per-run evidence record) and emit its sampled line (first eligible
/// run and every 120th, the `submit_sync_log_sample` shape). The line
/// states plainly that execution is unchanged: classification selects
/// the encoding a future executor must use; it runs no dispatch.
fn note_concurrent_dispatch_run(list: GraphicsHandle, lookahead: usize, threshold: usize) {
    let total = CONCURRENT_DISPATCH_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if let Some(n) = submit_sync_log_sample(&CONCURRENT_DISPATCH_RUN_LOG_COUNT) {
        eprintln!(
            "[compute-dispatch-concurrent-run] count={n} list={list:?} lookahead={lookahead} threshold={threshold} encoding=concurrent-eligible total_runs={total}; recorded barriers still apply in order and counted-drop execution is unchanged (no compute executor in-tree)"
        );
    }
}

impl GraphicsContext {
    /// How many recorded compute dispatches execution has counted-dropped
    /// so far in this process (no compute executor exists yet; see
    /// `phoenix_v36_apply_dispatch`).
    #[allow(dead_code)] // reporting/test API; no production caller yet
    pub(crate) fn dropped_compute_dispatch_count() -> u64 {
        DROPPED_COMPUTE_DISPATCHES.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Total requested groups across those counted-dropped dispatches,
    /// saturating at `u64::MAX`.
    #[allow(dead_code)] // reporting/test API; no production caller yet
    pub(crate) fn dropped_compute_group_count() -> u64 {
        DROPPED_COMPUTE_GROUPS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many guest dispatches were counted-dropped at record time
    /// because no pipeline was bound on their list (see
    /// `UNBOUND_COMPUTE_DISPATCHES`).
    #[allow(dead_code)] // reporting/test API; no production caller yet
    pub(crate) fn dropped_unbound_compute_dispatch_count() -> u64 {
        UNBOUND_COMPUTE_DISPATCHES.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Total requested groups across those unbound-at-record
    /// dispatches, saturating at `u64::MAX`.
    #[allow(dead_code)] // reporting/test API; no production caller yet
    pub(crate) fn dropped_unbound_compute_group_count() -> u64 {
        UNBOUND_COMPUTE_GROUPS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Count and sampled-log one record-time unbound dispatch drop:
    /// the guest `Dispatch` named no pipeline because none was bound
    /// on the list, so `cmd_dispatch_with_bound_pipeline` recorded
    /// nothing. The counters are the per-dispatch evidence record;
    /// the `[compute-dispatch-unbound]` line prints on the first drop
    /// and every 120th thereafter (the `submit_sync_log_sample`
    /// shape), carrying the running totals. Callers pass only
    /// nonzero-work dispatches (a zero dimension asks for no work and
    /// is not counted, mirroring the execution arm).
    /// Indirect records expanded at execution so far.
    #[allow(dead_code)]
    pub(crate) fn execute_indirect_expanded_count() -> u64 {
        EXECUTE_INDIRECT_EXPANDED.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// `ExecuteIndirect` calls counted-dropped whole at execution.
    #[allow(dead_code)]
    pub(crate) fn execute_indirect_dropped_count() -> u64 {
        EXECUTE_INDIRECT_DROPPED_CALLS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Indirect records counted-truncated by the expansion cap.
    #[allow(dead_code)]
    pub(crate) fn execute_indirect_truncated_count() -> u64 {
        EXECUTE_INDIRECT_TRUNCATED.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Work-bearing kind-2/105 indirect dispatch records whose group
    /// counts were materialized from the fenced CPU readback (see
    /// `INDIRECT_DISPATCH_ARGS_MATERIALIZED`). Materialized, not
    /// executed: each entered the dispatch arm's counted drop.
    #[allow(dead_code)]
    pub(crate) fn indirect_dispatch_args_materialized_count() -> u64 {
        INDIRECT_DISPATCH_ARGS_MATERIALIZED.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn note_execute_indirect_dropped(list: GraphicsHandle, reason: &str, detail: &str) {
        let total =
            EXECUTE_INDIRECT_DROPPED_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if total == 1 || total % 120 == 0 {
            eprintln!(
                "[execute-indirect-dropped] list={list:?} reason={reason} {detail} total_dropped={total} total_expanded={} total_truncated={}",
                EXECUTE_INDIRECT_EXPANDED.load(std::sync::atomic::Ordering::Relaxed),
                EXECUTE_INDIRECT_TRUNCATED.load(std::sync::atomic::Ordering::Relaxed),
            );
        }
    }

    pub(crate) fn note_record_time_unbound_dispatch(
        list: GraphicsHandle,
        group_counts: [u32; 3],
    ) {
        let total = UNBOUND_COMPUTE_DISPATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let requested_groups = group_counts
            .iter()
            .map(|&n| u128::from(n))
            .product::<u128>();
        let groups_added = u64::try_from(requested_groups).unwrap_or(u64::MAX);
        let _ = UNBOUND_COMPUTE_GROUPS.try_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |current| Some(current.saturating_add(groups_added)),
        );
        if total == 1 || total % 120 == 0 {
            eprintln!(
                "[compute-dispatch-unbound] list={list:?} groups={group_counts:?} requested_groups={requested_groups} total_unbound={total} total_groups_unbound={} reason=no-bound-pipeline; nothing recorded, guest call succeeds, submission continues",
                UNBOUND_COMPUTE_GROUPS.load(std::sync::atomic::Ordering::Relaxed),
            );
        }
    }

    /// How many *builder-attributable* dispatches execution has
    /// counted-dropped separately from the generic compute drops.
    /// Zero by construction until a dispatch can carry builder
    /// provenance at record time (see `DROPPED_BVH_BUILDER_DISPATCHES`):
    /// the generic arm must not increment this, or every dropped
    /// compute dispatch would be misreported as BVH-builder work.
    #[allow(dead_code)] // reporting/test API; no production caller yet
    pub(crate) fn dropped_bvh_builder_dispatch_count() -> u64 {
        DROPPED_BVH_BUILDER_DISPATCHES.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Total requested groups across those builder-attributable
    /// dropped dispatches, saturating at `u64::MAX`.
    #[allow(dead_code)] // reporting/test API; no production caller yet
    pub(crate) fn dropped_bvh_builder_group_count() -> u64 {
        DROPPED_BVH_BUILDER_GROUPS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many dispatch runs classification has found
    /// concurrent-eligible (>= the lookahead threshold, see
    /// `classify_concurrent_dispatch_run`) so far in this process.
    /// Eligibility only: dispatches remain counted drops until a
    /// compute executor exists.
    #[allow(dead_code)] // reporting/test API; no production caller yet
    pub(crate) fn concurrent_dispatch_run_count() -> u64 {
        CONCURRENT_DISPATCH_RUNS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Source resource a filled descriptor views, if any. Null, sampler and
    /// address-backed descriptors own no resource handle.
    fn descriptor_view_resource(descriptor: Descriptor) -> Option<GraphicsHandle> {
        match descriptor {
            Descriptor::Srv { resource, .. }
            | Descriptor::Cbv { resource, .. }
            | Descriptor::Uav { resource, .. }
            | Descriptor::RawBufferSrv { resource, .. }
            | Descriptor::RawBufferUav { resource, .. }
            | Descriptor::R16UintBufferSrv { resource, .. }
            | Descriptor::R32UintBufferSrv { resource, .. }
            | Descriptor::R8UintBufferSrv { resource, .. }
            | Descriptor::StructuredBufferSrv { resource, .. }
            | Descriptor::LargeTextureSrv { resource, .. }
            | Descriptor::PhoenixV17MsaaSrv { resource, .. } => Some(resource),
            _ => None,
        }
    }

    /// Exclusive byte end of a buffer-form view's span within its
    /// resource, when the variant proves one; `None` for texture/null
    /// views, whose span this check does not second-guess. Overflow
    /// saturates to `u64::MAX` so an unrepresentable end reads as
    /// spanning past any real backing instead of wrapping in-bounds.
    /// Element sizes and semantics mirror the creation-side validators
    /// in recording.rs (raw/R32 4-byte elements, R16 2, R8 1, structured
    /// `first`/`count` in elements of `stride` bytes, UAV
    /// `element_count * stride_bytes` from offset 0).
    fn descriptor_view_byte_end(descriptor: Descriptor) -> Option<u64> {
        fn end(offset: u64, bytes: u64) -> u64 {
            offset.checked_add(bytes).unwrap_or(u64::MAX)
        }
        fn scaled(count: u32, unit: u64) -> u64 {
            u64::from(count).checked_mul(unit).unwrap_or(u64::MAX)
        }
        match descriptor {
            Descriptor::Cbv { offset, size, .. } => Some(end(offset, u64::from(size))),
            Descriptor::RawBufferSrv {
                _offset,
                _element_count,
                ..
            }
            | Descriptor::RawBufferUav {
                _offset,
                _element_count,
                ..
            }
            | Descriptor::R32UintBufferSrv {
                _offset,
                _element_count,
                ..
            } => Some(end(_offset, scaled(_element_count, 4))),
            Descriptor::R16UintBufferSrv {
                _offset,
                _element_count,
                ..
            } => Some(end(_offset, scaled(_element_count, 2))),
            Descriptor::R8UintBufferSrv {
                _offset,
                _element_count,
                ..
            } => Some(end(_offset, scaled(_element_count, 1))),
            Descriptor::StructuredBufferSrv {
                first,
                count,
                stride,
                ..
            } => Some(end(
                first.checked_mul(u64::from(stride)).unwrap_or(u64::MAX),
                scaled(count, u64::from(stride)),
            )),
            Descriptor::Uav {
                _element_count,
                _stride_bytes,
                ..
            } => Some(scaled(_element_count, u64::from(_stride_bytes))),
            _ => None,
        }
    }

    fn descriptor_resource_live(&self, resource: GraphicsHandle) -> bool {
        // Handles carry a monotonic id at a fixed generation (creation.rs),
        // so map membership is the generation check: a destroyed resource's
        // id is never recycled for a new resource in this context.
        self.resources.contains_key(&resource) || self.phoenix_v16_msaa.contains_key(&resource)
    }

    /// Distinct resources remembered as live by one
    /// `check_table_descriptors_live` call. A fixed stack bound, not a
    /// growing cache: past it, later slots simply probe again.
    const DESCRIPTOR_LIVE_CACHE_SLOTS: usize = 32;

    /// Liveness of `resource`, reusing positives already proven live
    /// during this check. A table can name the same resource from many
    /// slots (repeated SRV/CBV views), and `descriptor_resource_live`
    /// hash-probes one or two maps per call; proving a handle once per
    /// check instead of once per slot is the batching the reference
    /// host applies when it resolves a whole table's views under one
    /// lock acquisition (`views_for_records` / `CheckedTables` in
    /// the Rust reference port) rather than per record. Sound here because the
    /// check runs under `&self` with no callback or mutation between
    /// slots, so a handle live at its first slot is live at every
    /// later slot of the same call. Only positives are cached: a dead
    /// handle fails the check at its first slot, so a cached negative
    /// would never be read and must not outlive the call. A full
    /// cache caches nothing further (correctness over hit rate); the
    /// scratch is a stack array, so the check still allocates nothing.
    fn descriptor_resource_live_cached(
        resource: GraphicsHandle,
        cache: &mut [Option<GraphicsHandle>],
        mut is_live: impl FnMut(GraphicsHandle) -> bool,
    ) -> bool {
        if cache.contains(&Some(resource)) {
            return true;
        }
        if !is_live(resource) {
            return false;
        }
        if let Some(slot) = cache.iter_mut().find(|entry| entry.is_none()) {
            *slot = Some(resource);
        }
        true
    }

    /// Entries in the per-check span-capacity memo (see
    /// `descriptor_span_capacity_cached`).
    const DESCRIPTOR_SPAN_CACHE_SLOTS: usize = 8;

    /// Proven capacity of `resource`, reusing positives already proven
    /// during this check. The previous single-entry memo thrashed on
    /// alternating resources (A,B,A,B re-probed every slot): an
    /// 8-entry associative memo — first-empty insertion, then a
    /// round-robin overwrite once full — keeps the working set of a
    /// table's distinct buffers resident while staying a fixed stack
    /// array. Only positives are cached, matching the live cache
    /// above: an absent/MSAA-only resource probes again on its next
    /// sighting instead of caching a guess. Sound for the same reason
    /// as the live cache: the check runs under `&self` with no
    /// mutation between slots.
    fn descriptor_span_capacity_cached(
        cache: &mut [Option<(GraphicsHandle, u64)>],
        next: &mut usize,
        resource: GraphicsHandle,
        capacity_of: impl FnOnce(GraphicsHandle) -> Option<u64>,
    ) -> Option<u64> {
        if let Some(&(_, capacity)) = cache
            .iter()
            .flatten()
            .find(|(cached, _)| *cached == resource)
        {
            return Some(capacity);
        }
        let capacity = capacity_of(resource)?;
        if cache.is_empty() {
            return Some(capacity);
        }
        let slot = match cache.iter().position(|entry| entry.is_none()) {
            Some(slot) => slot,
            None => {
                let slot = *next % cache.len();
                *next = slot + 1;
                slot
            }
        };
        cache[slot] = Some((resource, capacity));
        Some(capacity)
    }

    /// Fail closed when any filled descriptor named by a root table views a
    /// resource that no longer exists (larp F16/#4810: staged views outliving
    /// their textures), or when a buffer-form view's span runs past its
    /// resource's proven capacity — the spanning-view shape behind the
    /// the GDK reference #278/#254 page faults (a view crossing its backing's end
    /// must fault here on the CPU, not as a GPU address fault downstream;
    /// cf. #258/#295 making spanning lazy sections resident before use).
    /// Empty and null slots pass; their contents are still
    /// read at the draw. APPEND offsets resolve in declaration order,
    /// matching `validate_table_capacity`. Resources proven live are
    /// remembered for the rest of this call only (see
    /// `descriptor_resource_live_cached`), so a handle repeated across
    /// slots/ranges is hash-probed once, not once per slot.
    fn check_table_descriptors_live(
        &self,
        heap: &DescriptorHeap,
        ranges: &[Rts0Range],
        base_index: usize,
    ) -> Result<(), GraphicsError> {
        let mut live_cache = [None; Self::DESCRIPTOR_LIVE_CACHE_SLOTS];
        // Small associative memo for span-checked resources' proven
        // capacities (see the spanning-view check below): repeated views
        // of one resource across slots reuse it instead of re-probing.
        let mut span_cache = [None; Self::DESCRIPTOR_SPAN_CACHE_SLOTS];
        let mut span_cache_next = 0usize;
        let mut cursor = 0u32;
        for range in ranges {
            let start = if range.offset == DESCRIPTOR_RANGE_OFFSET_APPEND {
                cursor
            } else {
                range.offset
            };
            let end = start
                .checked_add(range.count)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            cursor = end;
            let first = base_index
                .checked_add(start as usize)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            let last = first
                .checked_add(range.count as usize)
                .ok_or(GraphicsError::InvalidDescriptor)?;
            for slot in first..last {
                let Some(descriptor) = heap.slots.get(slot) else {
                    continue;
                };
                let Some(resource) = Self::descriptor_view_resource(descriptor) else {
                    continue;
                };
                if !Self::descriptor_resource_live_cached(resource, &mut live_cache, |candidate| {
                    self.descriptor_resource_live(candidate)
                }) {
                    eprintln!(
                        "[descriptor-lifetime] stale view heap={} slot={slot} resource={resource:?}",
                        heap.handle.id
                    );
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                // Spanning-view guard: a live resource is not enough —
                // the view's own byte span must fit the backing creation
                // proved (`desc.width` for buffers, as the recording.rs
                // validators bound), the bytes present (`data.len()`),
                // or the logical shadow capacity (`shadow_len`). The
                // shadow term is load-bearing for guest-backed textures:
                // `bind_proven_guest_backing` drops the shadow bytes
                // (`data` empty) while keeping the proven span in
                // `shadow_len`, so a texture raw view over such backing
                // (created with no span check of its own) would otherwise
                // measure capacity 0 and fault every legit in-span view.
                // Only the larger proven bound is used, and only for
                // generic-map resources: MSAA-registry views carry no
                // capacity here and are not guessed at.
                if let Some(view_end) = Self::descriptor_view_byte_end(descriptor) {
                    let capacity = Self::descriptor_span_capacity_cached(
                        &mut span_cache,
                        &mut span_cache_next,
                        resource,
                        |candidate| {
                            self.resources.get(&candidate).map(|res| {
                                let declared = if res.desc.dimension == ResourceDimension::Buffer {
                                    res.desc.width
                                } else {
                                    0
                                };
                                (res.data.len() as u64).max(declared).max(res.shadow_len)
                            })
                        },
                    );
                    if let Some(capacity) = capacity
                        && view_end > capacity
                    {
                        if let Some(n) = submit_sync_log_sample(&DESCRIPTOR_SPAN_LOG_COUNT) {
                            eprintln!(
                                "[descriptor-span] count={n} heap={} slot={slot} resource={resource:?} view_end={view_end} capacity={capacity}",
                                heap.handle.id
                            );
                        }
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                }
            }
        }
        Ok(())
    }

    /// Record `(heap_id, slot)` as a holder of guest `record` bytes in
    /// the reverse mirror index. Re-inserting the same slot under the
    /// same bytes (a re-learn) is a no-op, so candidates never duplicate.
    fn mirror_index_insert(
        index: &mut HashMap<[u8; 32], Vec<(u32, usize)>>,
        record: &[u8; 32],
        heap_id: u32,
        slot: usize,
    ) {
        let candidates = index.entry(*record).or_default();
        if !candidates.contains(&(heap_id, slot)) {
            candidates.push((heap_id, slot));
        }
    }

    /// Drop `(heap_id, slot)` from `record`'s candidate list in the
    /// reverse mirror index, removing the key when its last candidate
    /// goes. Records are only ever forgotten under the exact bytes the
    /// slot held, so other slots sharing those bytes keep their entry.
    fn mirror_index_forget(
        index: &mut HashMap<[u8; 32], Vec<(u32, usize)>>,
        record: &[u8; 32],
        heap_id: u32,
        slot: usize,
    ) {
        let now_empty = match index.get_mut(record) {
            Some(candidates) => {
                candidates.retain(|&candidate| candidate != (heap_id, slot));
                candidates.is_empty()
            }
            None => false,
        };
        if now_empty {
            index.remove(record);
        }
    }

    /// Re-mirror bound descriptor-heap guest records before a draw or
    /// dispatch resolves them.
    ///
    /// Console guests copy view records into their heaps with plain
    /// stores that no device call reports (the NVM native-host finding).
    /// Xenora's host slot mirror (`DescriptorHeap::slots`) only advances
    /// on `Create*View` / `CopyDescriptors`, so a plain-store update
    /// between binds would otherwise resolve stale (or, for a slot
    /// never device-written, empty) descriptors at the draw. The bound
    /// heaps' guest records are therefore re-read here, at draw/dispatch
    /// resolution, and compared with the per-slot records the mirror
    /// last observed (`mirror_records`):
    ///
    /// - unchanged: host slot stands (the common case; one 32-byte read
    ///   per checked slot);
    /// - first observation: the live record is learned against the
    ///   slot's current host descriptor;
    /// - changed and resolved: the heap's `revision` and
    ///   `guest_write_epoch` advance (invalidating revision/epoch-keyed
    ///   caches and syncing `bindings.table_revisions`), the mirror
    ///   record is replaced,
    ///   and the slot is re-resolved by verbatim copy: when the new
    ///   bytes exactly match a mirrored record of another slot (in
    ///   this heap or any other) whose guest bytes still read back
    ///   equal, this slot adopts that slot's host descriptor — the
    ///   memcpy semantics the title relies on, with no guest record
    ///   format assumed. The source is
    ///   found through `descriptor_mirror_index` (guest bytes ->
    ///   `(heap, slot)` candidates), maintained at every mirror
    ///   insert/remove site, so resolution is one hash lookup plus
    ///   verification of the identical-record candidates rather than a
    ///   scan of every heap's mirrored slots. A changed record matching
    ///   no mirrored source keeps its host descriptor (only the
    ///   invalidation lands): decoding title-constructed hardware
    ///   records needs a format decoder Xenora does not have in-tree,
    ///   which stays a documented research task, not a silent guess.
    ///   An unresolved change does not advance revision/epoch: the
    ///   host slot is unchanged, so a per-draw bump would only churn
    ///   caches that re-resolve the identical stale slot, and the
    ///   unsettled mirror record would re-report the same change at
    ///   every draw. Resolution is still retried at the next draw.
    ///
    /// Cost is bounded: per bound heap, the first 16 slots plus the
    /// first 16 slots of every bound table into that heap, deduplicated
    /// and capped at 256 slots per heap per call, one 32-byte guest read
    /// each. The table-base and checked-slot scratch are fixed stack
    /// arrays (64 tables, at most 16 + 64*16 candidates), so this
    /// per-draw path allocates nothing; hoisting that scratch into the
    /// per-list exec state instead would need a proof that bindings
    /// cannot mutate mid-list, which this change deliberately does not
    /// claim. Heaps whose guest range is unmapped (synthetic ranges the
    /// service did not map) are skipped — host slots stay authoritative
    /// there. All-zero records are unwritten slots and are neither
    /// learned nor adopted from.
    fn remirror_bound_descriptor_tables(
        &mut self,
        bindings: &mut TableBindings,
        memory: &GuestMemory,
    ) {
        /// Slots checked at a heap head and at each bound-table base.
        const HEAD_SLOTS: usize = 16;
        /// Hard cap on slots checked per heap per call.
        const MAX_CHECKED_SLOTS: usize = 256;
        /// Mirrored slots retained per heap; beyond this, new slots are
        /// change-checked against nothing (first-observation learn is
        /// skipped) rather than growing the map without bound.
        const MAX_MIRRORED_SLOTS: usize = 4096;

        let bound_heaps: [Option<u32>; 2] = [bindings.srv_heap, bindings.sampler_heap];
        // Bound table bases per heap, decoded once: (parameter, heap_id,
        // base_index). `bindings.tables` is a fixed [Option; 64], so the
        // decoded bases fit a stack array of the same size; entries past
        // `table_base_count` are unused padding.
        let mut table_bases: [(usize, u32, usize); 64] = [(0, 0, 0); 64];
        let mut table_base_count = 0usize;
        for (parameter, base) in bindings.tables.iter().enumerate() {
            let Some(base) = base else { continue };
            if let Some((handle, index)) = self.decode_gpu_descriptor_handle(base.0) {
                table_bases[table_base_count] = (parameter, handle.id, index as usize);
                table_base_count += 1;
            }
        }
        let table_bases = &table_bases[..table_base_count];

        for heap_id in bound_heaps.into_iter().flatten() {
            let Some(heap) = self.descriptor_heaps.get(&heap_id) else {
                continue;
            };
            let heap_len = heap.slots.len();
            let guest_base = heap.effective_cpu_base();
            // Slots to check (deduped below), on the stack: the head
            // range plus at most HEAD_SLOTS per bound table (at most 64
            // tables), so the candidate count is fixed at
            // HEAD_SLOTS * 65 before dedup/cap.
            const MAX_CANDIDATE_SLOTS: usize = HEAD_SLOTS * 65;
            let mut checked: [usize; MAX_CANDIDATE_SLOTS] = [0; MAX_CANDIDATE_SLOTS];
            let mut checked_count = heap_len.min(HEAD_SLOTS);
            for (offset, slot) in checked[..checked_count].iter_mut().enumerate() {
                *slot = offset;
            }
            for &(_, table_heap, base_index) in table_bases {
                if table_heap == heap_id {
                    let end = base_index.saturating_add(HEAD_SLOTS).min(heap_len);
                    for slot in base_index.min(heap_len)..end {
                        checked[checked_count] = slot;
                        checked_count += 1;
                    }
                }
            }
            let checked_slice = &mut checked[..checked_count];
            checked_slice.sort_unstable();
            let mut write = 0usize;
            for read in 0..checked_slice.len() {
                let value = checked_slice[read];
                if write == 0 || value != checked_slice[write - 1] {
                    checked_slice[write] = value;
                    write += 1;
                }
            }
            let checked_slice = &checked_slice[..write.min(MAX_CHECKED_SLOTS)];

            let mut heap_changed = false;
            for &slot in checked_slice {
                let Some(address) =
                    guest_base.checked_add(slot as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT))
                else {
                    continue;
                };
                let mut record = [0u8; 32];
                if memory.read_bytes(address, &mut record).is_err() {
                    // Unmapped guest range (synthetic heap the service
                    // never mapped): host slots stay authoritative.
                    continue;
                }
                if record.iter().all(|byte| *byte == 0) {
                    // A bound-table base slot that is host-empty and reads
                    // all-zero is the splash failure shape (wr102): the
                    // guest record copy never landed, or landed at a VA
                    // this read does not model. Trace the VA and its
                    // allocation owner so the next run can tell a missing
                    // record write from a wrong-VA read. No adoption is
                    // attempted: zero bytes name no source slot.
                    if std::env::var_os("XENORA_SLOT86_TRACE").is_some()
                        && table_bases
                            .iter()
                            .any(|&(_, th, bi)| th == heap_id && slot == bi)
                        && self
                            .descriptor_heaps
                            .get(&heap_id)
                            .is_some_and(|h| h.slots.get(slot).is_none())
                    {
                        static ZERO_RECORD_TRACE: std::sync::atomic::AtomicUsize =
                            std::sync::atomic::AtomicUsize::new(0);
                        if ZERO_RECORD_TRACE
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                            < 32
                        {
                            eprintln!(
                                "[PHOENIX-V44-RECORD-ZERO] heap={heap_id} slot={slot} va={address:#x} regions={:?}",
                                memory.overlapping_region_summaries(
                                    address,
                                    address + 32,
                                )
                            );
                        }
                    }
                    continue;
                }
                let mirrored = self
                    .descriptor_heaps
                    .get(&heap_id)
                    .and_then(|heap| heap.mirror_records.get(&slot))
                    .copied();
                match mirrored {
                    None => {
                        // First observation: learn live bytes against the
                        // slot's current host descriptor.
                        // PHOENIX_V44_GUEST_RECORD_PARSE: a guest-store-only
                        // descriptor (Xbox heap span, no device write) leaves
                        // the host slot empty, and learn-only would never
                        // fill it. Parse console CBV records (dword3 ==
                        // CONSTANT_DWORD3 0x2403C; address in dwords 0-1,
                        // 16-byte records in dword2) into a host CBV so the
                        // draw resolves the live slot. Unrecognized records
                        // keep the learn-only behavior below.
                        // Verbatim-copy adoption first (the wr104 shape: a
                        // shim-pattern record copied from a seeded source
                        // slot parses as neither CBV nor SRV, but exactly
                        // matches a source whose live guest bytes still
                        // read back equal — `descriptor_copy_source`
                        // verifies both, so no aliasing is invented).
                        // Tag-parse fills second for records no source
                        // slot lends (guest-store-only descriptors).
                        let host_empty = self
                            .descriptor_heaps
                            .get(&heap_id)
                            .is_some_and(|h| h.slots.get(slot).is_none());
                        let mut resolved = false;
                        if host_empty
                            && let Some(descriptor) =
                                self.descriptor_copy_source(&record, heap_id, slot, memory)
                        {
                            if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                                static COPY_FILL_TRACE: std::sync::atomic::AtomicUsize =
                                    std::sync::atomic::AtomicUsize::new(0);
                                if COPY_FILL_TRACE
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                    < 64
                                {
                                    eprintln!(
                                        "[PHOENIX-V44-RECORD-FILLED] branch=first-copy heap={heap_id} slot={slot} kind={descriptor:?}"
                                    );
                                }
                            }
                            if let Some(heap) = self.descriptor_heaps.get_mut(&heap_id) {
                                let _ = heap.slots.set(slot, Some(descriptor));
                                heap.revision = heap.revision.saturating_add(1);
                                heap.guest_write_epoch =
                                    heap.guest_write_epoch.saturating_add(1);
                            }
                            heap_changed = true;
                            resolved = true;
                        }
                        if !resolved
                            && self.phoenix_try_fill_guest_record(
                                heap_id,
                                slot,
                                &record,
                                table_bases
                                    .iter()
                                    .any(|&(_, th, bi)| th == heap_id && slot == bi),
                                "first",
                            )
                        {
                            heap_changed = true;
                            resolved = true;
                        }
                        if std::env::var_os("XENORA_SLOT86_TRACE").is_some()
                            && self
                                .descriptor_heaps
                                .get(&heap_id)
                                .is_some_and(|h| h.slots.get(slot).is_none())
                            && table_bases
                                .iter()
                                .any(|&(_, th, bi)| th == heap_id && slot == bi)
                        {
                            static RECORD_TRACE: std::sync::atomic::AtomicUsize =
                                std::sync::atomic::AtomicUsize::new(0);
                            if RECORD_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                < 32
                            {
                                eprintln!(
                                    "[PHOENIX-V44-RECORD] heap={heap_id} slot={slot} record={record:02x?}"
                                );
                            }
                        }
                        // Learn against the slot's host descriptor, or
                        // settle a record this pass resolved. A host-empty
                        // record neither adoption nor parse resolved stays
                        // unlearned: the next draw re-enters first
                        // observation and retries (a source slot may be
                        // seeded, or the backing resource created, by
                        // then) instead of settling on the unchanged-retry
                        // path alone.
                        if (!host_empty || resolved)
                            && let Some(heap) = self.descriptor_heaps.get_mut(&heap_id)
                            && (heap.mirror_records.len() < MAX_MIRRORED_SLOTS
                                || heap.mirror_records.contains_key(&slot))
                        {
                            heap.mirror_records.insert(slot, record);
                            Self::mirror_index_insert(
                                &mut self.descriptor_mirror_index,
                                &record,
                                heap_id,
                                slot,
                            );
                        }
                    }
                    Some(previous) if previous == record => {
                        // Unchanged since learn, but the host slot may
                        // still be empty: the record was learned before
                        // its backing resource existed, so the first-
                        // observation parse failed then. Retry the fill.
                        if self.phoenix_try_fill_guest_record(
                            heap_id,
                            slot,
                            &record,
                            table_bases
                                .iter()
                                .any(|&(_, th, bi)| th == heap_id && slot == bi),
                            "unchanged",
                        ) {
                            heap_changed = true;
                        }
                    }
                    Some(previous) => {
                        // Changed by a plain store no device call reported.
                        // Re-resolve by verbatim copy from a mirrored
                        // source slot whose guest bytes still match.
                        let adopted = self
                            .descriptor_copy_source(&record, heap_id, slot, memory)
                            .or_else(|| self.phoenix_guest_record_cbv(&record, heap_id))
                            .or_else(|| {
                                if self.descriptor_heaps.get(&heap_id).is_some_and(|h| {
                                    h.heap_type != DescriptorHeapType::Sampler
                                }) {
                                    self.phoenix_guest_record_srv(&record, heap_id).or_else(
                                        || {
                                            self.phoenix_guest_record_buffer_srv(
                                                &record, heap_id,
                                            )
                                        },
                                    )
                                } else {
                                    None
                                }
                            });
                        if adopted.is_none() {
                            // Unresolved change: do not settle the new
                            // bytes as the mirror record. The previous
                            // mirror entry (and its index entry) stays, so
                            // the next draw re-enters this branch and
                            // retries resolution even if the bytes are
                            // unchanged since — a source slot may be
                            // seeded, or the backing resource created, by
                            // then. The stale host slot is kept (never
                            // cleared on failure); only the invalidation
                            // below lands, via revision/epoch.
                            Self::phoenix_trace_unparsed(
                                heap_id,
                                slot,
                                &record,
                                "changed",
                                table_bases
                                    .iter()
                                    .any(|&(_, th, bi)| th == heap_id && slot == bi),
                            );
                        }
                        let heap = self
                            .descriptor_heaps
                            .get_mut(&heap_id)
                            .expect("heap checked above still lives");
                        if let Some(descriptor) = adopted {
                            heap.mirror_records.insert(slot, record);
                            // The slot's bytes changed under the old index
                            // entry: forget the previous record, index the
                            // new. Only a resolved record settles.
                            Self::mirror_index_forget(
                                &mut self.descriptor_mirror_index,
                                &previous,
                                heap_id,
                                slot,
                            );
                            Self::mirror_index_insert(
                                &mut self.descriptor_mirror_index,
                                &record,
                                heap_id,
                                slot,
                            );
                            let _ = heap.slots.set(slot, Some(descriptor));
                            heap.revision = heap.revision.saturating_add(1);
                            heap.guest_write_epoch = heap.guest_write_epoch.saturating_add(1);
                            heap_changed = true;
                        }
                        // Unresolved (`adopted.is_none()`): the mirror
                        // record is deliberately not settled (above), so
                        // the same guest bytes re-enter this branch at
                        // every draw. The host slot did not change, so
                        // revision/epoch must not advance here: per-draw
                        // bumps only forced `table_revisions` re-syncs
                        // and cache re-validation that re-resolve the
                        // identical stale host descriptor. Resolution
                        // above still runs every draw, so a source
                        // seeded later with these same bytes adopts on
                        // a later draw exactly as before.
                    }
                }
            }
            if heap_changed {
                let revision = self
                    .descriptor_heaps
                    .get(&heap_id)
                    .map_or(0, |heap| heap.revision);
                for &(parameter, table_heap, _) in table_bases {
                    if table_heap == heap_id {
                        bindings.table_revisions[parameter] = Some(revision);
                    }
                }
                if let Some(n) = submit_sync_log_sample(&DESCRIPTOR_REMIRROR_LOG_COUNT) {
                    eprintln!(
                        "[descriptor-remirror] count={n} heap={heap_id} guest records changed by plain stores; re-mirrored at draw/dispatch (revision={revision})"
                    );
                }
            }
        }
    }

    /// The host descriptor of a mirrored slot whose current guest
    /// record still exactly equals `record`, if any. The changed slot
    /// itself (`exclude_heap`, `exclude_slot`) is the only candidate
    /// excluded — a copy from another slot of the same heap is the
    /// common plain-store shape (a title building its bound table by
    /// copying records within its shader-visible heap), so same-heap
    /// sources are candidates like any other heap's.
    ///
    /// Resolution is one reverse-index hash lookup
    /// (`descriptor_mirror_index`): only slots whose mirrored bytes are
    /// exactly `record` are candidates, instead of scanning every heap's
    /// mirrored slots (up to the 4096-per-heap cap each) and re-reading
    /// guest memory per byte-match. Each candidate is still verified
    /// before adopting — its heap must still mirror `record` at that
    /// slot, and the live guest bytes must still read back equal — so a
    /// stale candidate whose guest record changed by a plain store
    /// since it was learned cannot lend its descriptor. Verification
    /// work is bounded by the number of slots holding these exact bytes
    /// (the duplicate set), never by the total mirror population. The
    /// changed slot cannot be its own source in any case (its new
    /// bytes are indexed only after this lookup), but excluding it
    /// explicitly keeps that invariant local, mirroring the reference
    /// model's per-slot key check at publish time.
    /// PHOENIX_V44_GUEST_RECORD_PARSE: parse a console constant-buffer
    /// descriptor record (32 bytes in a guest heap span) into a host CBV.
    /// Layout (GDK reference, cross-checked in the the native reference port oracle's
    /// `guest_descriptor::buffer_words`): dword0 = address low, dword1 =
    /// address high (low 16 bits) | stride (16) << 16, dword2 = record
    /// count (16-byte units), dword3 = 0x0002_403C for constant buffers.
    /// Returns None for any other record shape.
    fn phoenix_guest_record_cbv(
        &self,
        record: &[u8; 32],
        heap_id: u32,
    ) -> Option<Descriptor> {
        let word = |i: usize| u32::from_le_bytes(record[i * 4..i * 4 + 4].try_into().unwrap());
        if word(3) != 0x0002_403C {
            return None;
        }
        let addr = u64::from(word(0)) | u64::from(word(1) & 0xffff) << 32;
        let size = u64::from(word(2)) * 16;
        if addr == 0 || size == 0 || size > 65536 {
            return None;
        }
        let device = self.descriptor_heaps.get(&heap_id)?.device;
        let (resource, offset) = self.translate_gpu_address(device, addr, size).ok()?;
        Some(Descriptor::Cbv {
            resource,
            offset: offset as u64,
            size: size as u32,
        })
    }

    /// PHOENIX_V44_GUEST_RECORD_PARSE: parse a console image SRV record
    /// (T# dwords 0-3 of a 32-byte guest heap record; dwords 4-7 are the
    /// S# sampler quad, ignored here). Layout per the RDNA2 reference
    /// validator in xenora-ref (`texture_sampling.rs`, guide Table 45):
    /// the four dwords pack into a little-endian u128 with the base
    /// address in bits 39:0 (address bits 47:8, so byte address = field
    /// << 8), data format in bits 60:52 (56 = 8_8_8_8_UNORM), width-1 in
    /// bits 77:62, height-1 in bits 93:78, channel select in bits 107:96
    /// (identity = 0xFAC), and type in bits 127:124 (9 = 2D). v1 admits
    /// only the linear RGBA8 2D shape (format code 56 is the sole
    /// Table-45 code in-tree; the ref crate defines no others) and
    /// resolves the resource by guest backing identity (same
    /// device/VA/extent/format) over both `resources` and placed
    /// `phoenix_v16_msaa` entries (wr114 slot100: placed 3840x2160
    /// DXGI28, resolved to the highest handle id like
    /// `phoenix_v79_resolve_placed_texture_base`). Anything else
    /// returns None (learn-only).
    fn phoenix_guest_record_srv(
        &self,
        record: &[u8; 32],
        heap_id: u32,
    ) -> Option<Descriptor> {
        let packed = u128::from_le_bytes(record[0..16].try_into().unwrap());
        let field = |lo: u32, hi: u32| -> u128 {
            (packed >> lo) & ((1u128 << (hi - lo + 1)) - 1)
        };
        if field(124, 127) != 9 || field(52, 60) != 56 {
            return None;
        }
        if field(40, 51) != 0
            || field(61, 61) != 0
            || field(94, 94) != 0
            || field(95, 95) != 1
            || field(96, 107) != 0xFAC
            || field(108, 111) != 0
            || field(116, 120) != 0
            || field(121, 123) != 0
        {
            return None;
        }
        let addr = field(0, 39) << 8;
        if addr == 0 || addr >= 1 << 64 {
            return None;
        }
        let base = addr as u64;
        let width = (field(62, 77) + 1) as u32;
        let height = (field(78, 93) + 1) as u32;
        let device = self.descriptor_heaps.get(&heap_id)?.device;
        let resource = self
            .resources
            .values()
            .find(|r| {
                r.device == device
                    && r.guest_backing_addr == Some(base)
                    && r.desc.dimension == ResourceDimension::Texture2D
                    && r.desc.width == u64::from(width)
                    && r.desc.height == height
                    && r.texture_format == Some(TextureFormat::Rgba8Unorm)
            })
            .map(|r| r.handle)
            .or_else(|| {
                // Placed single-sample entries (wr114 slot100): same
                // backing/extent/format identity over
                // `phoenix_v16_msaa`; ambiguity (identical re-placement
                // at one VA) takes the highest handle id, mirroring
                // `phoenix_v79_resolve_placed_texture_base`.
                self.phoenix_v16_msaa
                    .iter()
                    .filter(|(_handle, e)| {
                        e.device == device
                            && e.desc.base == base
                            && !e.desc.depth
                            && e.desc.samples == 1
                            && e.desc.width == width as usize
                            && e.desc.height == height as usize
                            && u32::from_le_bytes(e.desc.clear[..4].try_into().unwrap()) == 28
                    })
                    .max_by_key(|(handle, _)| handle.id)
                    .map(|(handle, _)| *handle)
            })?;
        Some(Descriptor::Srv {
            resource,
            format: TextureFormat::Rgba8Unorm,
            level: 0,
        })
    }

    /// Parse a Xenora-private buffer-SRV guest record (32 bytes) into a
    /// host buffer-view descriptor. This is the exact inverse of
    /// `encode_xenora_buffer_srv_record` in `handles.rs`: dword0 =
    /// resource backing address bits 31:0, dword1 = address bits
    /// 32..48 in bits 0..16 | stride in bits 16..30, dword2 = view
    /// offset (byte offset for codes 0-3; first element for
    /// structured; encoder refuses code 4), dword3 = `PRIVATE_BUFFER_SRV_TAG` **plus**
    /// `format_code << 16` (addition, not OR — see the encoder's
    /// collision analysis; the inverse checks low16 `0x4531` and top
    /// byte `0x58`, then `format_code = ((dword3 >> 16) & 0xFF)
    /// .wrapping_sub(0x42)`), dword4 = byte extent for raw, element
    /// count for the typed kinds,
    /// dword5 = flags (exactly 1 for raw, else 0), dwords 6-7 zero.
    /// Format codes are the `BUFFER_SRV_FORMAT_*` constants in
    /// `handles.rs`: RAW=0, R16_UINT=1, R32_UINT=2, R8_UINT=3,
    /// STRUCTURED=4. This format is Xenora-private, NOT a console V#
    /// record (the console layout in-tree is a marked guess); the guest
    /// only copies these bytes opaquely. The resource is resolved by
    /// guest backing identity (same search style as
    /// `phoenix_guest_record_srv`: same device,
    /// `guest_backing_addr == Some(base)`, Buffer dimension, view
    /// extent within the resource). Fail-closed `None` otherwise.
    fn phoenix_guest_record_buffer_srv(
        &self,
        record: &[u8; 32],
        heap_id: u32,
    ) -> Option<Descriptor> {
        let word = |i: usize| u32::from_le_bytes(record[i * 4..i * 4 + 4].try_into().unwrap());
        let tag_word = word(3);
        if tag_word & 0xffff != PRIVATE_BUFFER_SRV_TAG & 0xffff || tag_word >> 24 != 0x58 {
            return None;
        }
        let format_code = ((tag_word >> 16) & 0xff).wrapping_sub(0x42);
        if format_code > BUFFER_SRV_FORMAT_R8_UINT || word(6) != 0 || word(7) != 0 {
            return None;
        }
        let is_raw = format_code == BUFFER_SRV_FORMAT_RAW;
        if word(5) != u32::from(is_raw) {
            return None;
        }
        let stride = (word(1) >> 16) & 0x3fff;
        let addr = u64::from(word(0)) | u64::from(word(1) & 0xffff) << 32;
        let offset = u64::from(word(2));
        if addr == 0 || word(4) == 0 {
            return None;
        }
        let element_bytes: u64 = match format_code {
            BUFFER_SRV_FORMAT_RAW | BUFFER_SRV_FORMAT_R32_UINT => 4,
            BUFFER_SRV_FORMAT_R16_UINT => 2,
            _ => 1, // BUFFER_SRV_FORMAT_R8_UINT (range checked above)
        };
        if u64::from(stride) != element_bytes || offset % element_bytes != 0 {
            return None;
        }
        // Landed encoder semantics: raw dword4 is a BYTE extent (the
        // descriptor stores 4-byte element counts), typed kinds carry
        // an element count. Structured (code 4) is refused above — the
        // encoder refuses it too (`format_code > R8` in handles.rs).
        let (element_count, extent_bytes) = if is_raw {
            if word(4) % 4 != 0 {
                return None;
            }
            (word(4) / 4, u64::from(word(4)))
        } else {
            (
                word(4),
                u64::from(word(4)).checked_mul(element_bytes)?,
            )
        };
        let end = offset.checked_add(extent_bytes)?;
        let device = self.descriptor_heaps.get(&heap_id)?.device;
        let resource = self
            .resources
            .values()
            .find(|r| {
                r.device == device
                    && r.guest_backing_addr == Some(addr)
                    && r.desc.dimension == ResourceDimension::Buffer
                    && end <= r.desc.width
            })
            .map(|r| r.handle)?;
        Some(match format_code {
            BUFFER_SRV_FORMAT_RAW => Descriptor::RawBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            BUFFER_SRV_FORMAT_R16_UINT => Descriptor::R16UintBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            BUFFER_SRV_FORMAT_R32_UINT => Descriptor::R32UintBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
            _ => Descriptor::R8UintBufferSrv {
                resource,
                _offset: offset,
                _element_count: element_count,
            },
        })
    }

    /// PHOENIX_V44_GUEST_RECORD_PARSE: fill an empty host slot from a
    /// guest-store record when it parses as a console CBV or image SRV.
    /// Returns true when the slot was filled (revision/epoch bumped).
    /// Used on first observation and on unchanged records — a record
    /// learned before its backing resource existed parses only later.
    /// `[PHOENIX-V44-RECORD-UNPARSED]` trace for a resolution failure,
    /// labelled by the remirror branch that failed (`first`, `unchanged`,
    /// or `changed`) so a run distinguishes a first-observation miss from
    /// a changed-record miss. Capped like the other record traces.
    fn phoenix_trace_unparsed(
        heap_id: u32,
        slot: usize,
        record: &[u8; 32],
        branch: &str,
        trace_record: bool,
    ) {
        if trace_record && std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            static RECORD_FAIL_TRACE: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            if RECORD_FAIL_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
                eprintln!(
                    "[PHOENIX-V44-RECORD-UNPARSED] branch={branch} heap={heap_id} slot={slot} record={record:02x?}"
                );
            }
        }
    }

    fn phoenix_try_fill_guest_record(
        &mut self,
        heap_id: u32,
        slot: usize,
        record: &[u8; 32],
        trace_record: bool,
        branch: &str,
    ) -> bool {
        let Some(heap) = self.descriptor_heaps.get(&heap_id) else {
            return false;
        };
        if heap.slots.get(slot).is_some() {
            return false;
        }
        let is_sampler_heap = heap.heap_type == DescriptorHeapType::Sampler;
        let descriptor = self
            .phoenix_guest_record_cbv(record, heap_id)
            .or_else(|| {
                if is_sampler_heap {
                    None
                } else {
                    self.phoenix_guest_record_srv(record, heap_id)
                        .or_else(|| self.phoenix_guest_record_buffer_srv(record, heap_id))
                }
            });
        let Some(descriptor) = descriptor else {
            Self::phoenix_trace_unparsed(heap_id, slot, record, branch, trace_record);
            return false;
        };
        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
            static FILL_TRACE: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            if FILL_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                let kind = match &descriptor {
                    Descriptor::Cbv { .. } => "Cbv",
                    Descriptor::Srv { .. } => "Srv",
                    Descriptor::RawBufferSrv { .. } => "RawBufferSrv",
                    Descriptor::R32UintBufferSrv { .. } => "R32UintBufferSrv",
                    Descriptor::R16UintBufferSrv { .. } => "R16UintBufferSrv",
                    Descriptor::R8UintBufferSrv { .. } => "R8UintBufferSrv",
                    _ => "other",
                };
                eprintln!("[PHOENIX-V44-RECORD-FILLED] heap={heap_id} slot={slot} kind={kind}");
            }
        }
        let Some(heap) = self.descriptor_heaps.get_mut(&heap_id) else {
            return false;
        };
        let _ = heap.slots.set(slot, Some(descriptor));
        heap.revision = heap.revision.saturating_add(1);
        heap.guest_write_epoch = heap.guest_write_epoch.saturating_add(1);
        true
    }

    fn descriptor_copy_source(
        &self,
        record: &[u8; 32],
        exclude_heap: u32,
        exclude_slot: usize,
        memory: &GuestMemory,
    ) -> Option<Descriptor> {
        let candidates = self.descriptor_mirror_index.get(record)?;
        for &(heap_id, slot) in candidates {
            if heap_id == exclude_heap && slot == exclude_slot {
                continue;
            }
            let Some(source) = self.descriptor_heaps.get(&heap_id) else {
                continue;
            };
            if source.mirror_records.get(&slot) != Some(record) {
                continue;
            }
            let Some(descriptor) = source.slots.get(slot) else {
                continue;
            };
            let base = source.effective_cpu_base();
            let Some(address) =
                base.checked_add(slot as u64 * u64::from(DESCRIPTOR_HANDLE_INCREMENT))
            else {
                continue;
            };
            let mut current = [0u8; 32];
            if memory.read_bytes(address, &mut current).is_ok() && &current == record {
                return Some(descriptor);
            }
        }
        None
    }

    /// Decode a root-table base in either handle space a guest can hold,
    /// returning the heap id, slot index and the canonical GPU-space handle
    /// draw-time resolution (`resolve_binding`) expects.
    ///
    /// Xenora's minted GPU handles carry `GPU_DESCRIPTOR_SPACE` over
    /// `heap_id << 32`, but a console heap created at a guest address
    /// (`create_com_descriptor_heap_at` with `cpu_base`) is addressed by
    /// that guest base plus `slot * increment` — the shape the console
    /// `ListSetRootTable` slot passes through raw, and the shape larp's
    /// heap model uses (`start + index * step`, range-checked against the
    /// heap end). The CPU-space decode already bounds-checks against the
    /// heap's slots, and heap creation refuses ranges that would alias the
    /// synthetic space, so the two forms cannot name different live heaps.
    /// Normalizing here keeps a console-form bind resolvable at the draw
    /// without touching the draw-time decoder.
    fn decode_root_table_base(&self, value: u64) -> Option<(u32, usize, GpuDescriptorHandle)> {
        // Shared-pool GPU handles carry only the shared slot index; resolve
        // them through the live heap ranges first (the stateless decode
        // below cannot map them back to an owning heap).
        if let Some((handle, index)) = self.decode_gpu_descriptor_handle(value) {
            return Some((handle.id, index as usize, GpuDescriptorHandle(value)));
        }
        let (heap_id, index) = match Self::decode_descriptor_handle(value, true) {
            Some(decoded) => decoded,
            None => {
                let (handle, index) = self.decode_cpu_descriptor_handle(value)?;
                // Only explicitly addressed console heaps accept CPU-space
                // bases. A synthetic CPU descriptor is never a GPU table.
                self.descriptor_heaps.get(&handle.id)?.cpu_base?;
                (handle.id, index as usize)
            }
        };
        let offset = u64::try_from(index)
            .ok()?
            .checked_mul(u64::from(DESCRIPTOR_HANDLE_INCREMENT))?;
        if offset > u32::MAX as u64 {
            return None;
        }
        // The canonical handle must use the heap's minted GPU byte base:
        // pooled heaps carry `shared_byte_base()` (the shared slot index),
        // not `heap_id << 32`. Minting the own-space form for a pooled
        // heap stored a handle `decode_gpu_descriptor_handle` refuses at
        // the draw (its own-space branch requires `range_base.is_none()`),
        // so a console CPU-form bind to a pooled heap never resolved.
        let byte_base = self
            .descriptor_heaps
            .get(&heap_id)
            .and_then(|heap| heap.shared_byte_base())
            .unwrap_or(u64::from(heap_id) << 32);
        Some((
            heap_id,
            index,
            GpuDescriptorHandle(
                GPU_DESCRIPTOR_SPACE | byte_base.checked_add(offset)?,
            ),
        ))
    }

    /// Whether a recorded command names a resource.
    fn command_references_resource(command: &GraphicsCommand, resource: GraphicsHandle) -> bool {
        match command {
            GraphicsCommand::PhoenixV368DepthTarget { depth } => *depth == Some(resource),
            GraphicsCommand::PhoenixV368Resolve { dst, src } => {
                *dst == resource || *src == resource
            }
            GraphicsCommand::SetProvisionedDxilTarget { target } => *target == resource,
            GraphicsCommand::ResourceBarrier {
                resource: named, ..
            } => *named == resource,
            GraphicsCommand::UavBarrier {
                resource: Some(named),
            } => *named == resource,
            GraphicsCommand::SetRenderTargets {
                color_target,
                additional,
                ..
            } => color_target == &Some(resource) || additional.contains(&Some(resource)),
            GraphicsCommand::ClearRenderTarget { target, .. }
            | GraphicsCommand::PhoenixV18AttachmentClear { target, .. }
            | GraphicsCommand::PhoenixV366ColorClear { target, .. } => *target == resource,
            GraphicsCommand::SetVertexBuffer {
                resource: named, ..
            } => *named == resource,
            GraphicsCommand::SetIndexBuffer {
                resource: named, ..
            } => *named == resource,
            GraphicsCommand::CopyBufferRegion { dst, src, .. } => {
                *dst == resource || *src == resource
            }
            GraphicsCommand::CopyResource { dst, src } => *dst == resource || *src == resource,
            GraphicsCommand::CopyBufferToTextureMip { dst, src, .. } => {
                *dst == resource || *src == resource
            }
            GraphicsCommand::ExecuteIndirect {
                arg_buffer,
                count_buffer,
                ..
            } => {
                *arg_buffer == resource
                    || count_buffer.is_some_and(|(buffer, _)| buffer == resource)
            }
            _ => false,
        }
    }

    /// Append every resource a recorded command names.
    fn collect_command_resources(command: &GraphicsCommand, out: &mut Vec<GraphicsHandle>) {
        let mut push = |handle: GraphicsHandle| out.push(handle);
        match command {
            GraphicsCommand::PhoenixV368DepthTarget { depth: Some(h) } => push(*h),
            GraphicsCommand::PhoenixV368Resolve { dst, src } => {
                push(*dst);
                push(*src);
            }
            GraphicsCommand::SetProvisionedDxilTarget { target } => push(*target),
            GraphicsCommand::ResourceBarrier { resource, .. } => push(*resource),
            GraphicsCommand::UavBarrier {
                resource: Some(resource),
            } => push(*resource),
            GraphicsCommand::SetRenderTargets {
                color_target: Some(target),
                additional,
                ..
            } => {
                push(*target);
                out.extend(additional.iter().flatten().copied());
            }
            GraphicsCommand::ClearRenderTarget { target, .. }
            | GraphicsCommand::PhoenixV18AttachmentClear { target, .. }
            | GraphicsCommand::PhoenixV366ColorClear { target, .. } => push(*target),
            GraphicsCommand::SetVertexBuffer { resource, .. } => push(*resource),
            GraphicsCommand::SetIndexBuffer { resource, .. } => push(*resource),
            GraphicsCommand::CopyBufferRegion { dst, src, .. } => {
                push(*dst);
                push(*src);
            }
            GraphicsCommand::CopyResource { dst, src }
            | GraphicsCommand::CopyBufferToTextureMip { dst, src, .. } => {
                push(*dst);
                push(*src);
            }
            GraphicsCommand::ExecuteIndirect {
                arg_buffer,
                count_buffer,
                ..
            } => {
                push(*arg_buffer);
                if let Some((buffer, _)) = count_buffer {
                    push(*buffer);
                }
            }
            _ => {}
        }
    }

    /// Execute command list on command queue using the configured backend.
    pub fn execute_command_list(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory: &GuestMemory,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        let backend_closure = self.backend.clone();
        let backend_id = self.backend_id;
        let renderer_ref: Option<&BackendRenderer<'_>> = match &backend_closure {
            Some(arc) => {
                let r: &BackendRenderer<'_> = arc.as_ref();
                Some(r)
            }
            None => None,
        };
        self.execute_command_list_internal(
            queue,
            list,
            PhoenixV27Memory::ReadOnly(memory),
            renderer_ref,
            backend_id,
        )
    }

    /// Execute command list strictly using native Metal. Fails with `GraphicsError::NativeMetalRequired`
    /// if a native Metal backend is not attached.
    pub fn execute_command_list_native_metal(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory: &GuestMemory,
        metal_renderer: &BackendRenderer<'_>,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        self.execute_command_list_internal(
            queue,
            list,
            PhoenixV27Memory::ReadOnly(memory),
            Some(metal_renderer),
            GraphicsBackendId::MetalNative,
        )
    }

    // PHOENIX XII: batch submission preflight. No GPU or guest-memory mutation.
    fn preflight_command_submission(
        &self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        self.preflight_command_submission_with_in_flight(queue, list, None)
    }

    /// Snapshot of every list currently in flight on any queue, taken
    /// once per batch submission. Steady state this is empty (the
    /// synchronous executor retires an entry on success; only a failed
    /// submission stays in flight until its list is reset), so building
    /// it is one pass over the queues instead of one all-queues scan per
    /// list per preflight pass.
    fn in_flight_list_snapshot(&self) -> std::collections::HashSet<GraphicsHandle> {
        let capacity = self
            .queues
            .values()
            .fold(0usize, |total, queue| total.saturating_add(queue.in_flight.len()));
        let mut snapshot = std::collections::HashSet::with_capacity(capacity);
        for queue in self.queues.values() {
            for submission in &queue.in_flight {
                snapshot.insert(submission.list);
            }
        }
        snapshot
    }

    /// `preflight_command_submission` with the in-flight membership test
    /// answered from `in_flight` when a caller supplies a snapshot taken
    /// at the start of the same batch. Every other check (queue/list
    /// lookup, device, list type, recording state, empty-list sample)
    /// still runs against live state on every call, so a snapshot only
    /// replaces the repeated all-queues scan, never a validation. With
    /// `None` the membership test is the original all-queues scan.
    /// A supplied snapshot is sound only for the batch that took it:
    /// `execute_command_lists` aborts on the first execution failure,
    /// and a successful execution retires its entry before the next
    /// occurrence is checked (a repeated list re-runs the same
    /// preflight against the same snapshot), so the snapshot never
    /// misses an in-flight list of this batch.
    fn preflight_command_submission_with_in_flight(
        &self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        in_flight: Option<&std::collections::HashSet<GraphicsHandle>>,
    ) -> Result<(), GraphicsError> {
        let queue = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        let cmd = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if queue.device != cmd.device {
            return Err(GraphicsError::Unsupported(
                "command list belongs to another device",
            ));
        }
        if queue.list_type != cmd.list_type || cmd.list_type == CommandListType::Bundle {
            return Err(GraphicsError::Unsupported(
                "command list type incompatible with queue",
            ));
        }
        if cmd.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if cmd.commands.is_empty() {
            // A closed list the title opened but recorded nothing into is a
            // no-op submission, not an error (upstream titles submit empty
            // lists routinely). The recording-state check above still
            // rejects lists that are not closed.
            if let Some(n) = submit_sync_log_sample(&EMPTY_LIST_LOG_COUNT) {
                eprintln!(
                    "[PHOENIX-EMPTY-LIST] count={n} list={:#x} closed empty list submitted as no-op",
                    list.to_u64()
                );
            }
        }
        let already_in_flight = match in_flight {
            Some(snapshot) => snapshot.contains(&list),
            None => self
                .queues
                .values()
                .any(|q| q.in_flight.iter().any(|s| s.list == list)),
        };
        if already_in_flight {
            return Err(GraphicsError::SubmissionFailed);
        }
        Ok(())
    }

    /// Synchronous bounded batch. Validate the whole list array before any work.
    /// Backend errors can occur after earlier lists have completed; do not roll
    /// back or replay completed work. Duplicate lists are outside this subset.
    pub fn execute_command_lists(
        &mut self,
        queue: GraphicsHandle,
        lists: &[GraphicsHandle],
        memory: &GuestMemory,
    ) -> Result<(), GraphicsError> {
        if lists.len() > MAX_SUBMISSION_LISTS {
            return Err(GraphicsError::Unsupported(
                "more than 4096 command lists per submission",
            ));
        }
        if !self.queues.contains_key(&queue) {
            return Err(GraphicsError::InvalidQueueHandle);
        }
        // One in-flight snapshot for the whole batch: the preflight pass
        // below and the per-list preflight inside execution then answer
        // membership in O(1) instead of rescanning every queue's
        // in-flight vec for every list, twice (batch pass + execution).
        let in_flight_snapshot = self.in_flight_list_snapshot();
        // A repeated list is not an error: D3D12 runs it once per
        // occurrence, in order (the title submits [list, list] batches).
        // Each occurrence is still preflighted against the same snapshot.
        for &list in lists {
            self.preflight_command_submission_with_in_flight(
                queue,
                list,
                Some(&in_flight_snapshot),
            )?;
        }
        // Resolve the backend once for the batch (previously re-cloned
        // per list via `execute_command_list`, whose ReadOnly-memory
        // wrapper this reproduces) and thread the same snapshot into
        // each list's execution preflight.
        let backend_closure = self.backend.clone();
        let backend_id = self.backend_id;
        let renderer_ref: Option<&BackendRenderer<'_>> = match &backend_closure {
            Some(arc) => {
                let renderer: &BackendRenderer<'_> = arc.as_ref();
                Some(renderer)
            }
            None => None,
        };
        for &list in lists {
            self.execute_command_list_internal_with_in_flight(
                queue,
                list,
                PhoenixV27Memory::ReadOnly(memory),
                renderer_ref,
                backend_id,
                Some(&in_flight_snapshot),
            )?;
        }
        Ok(())
    }

    /// Internal execution state machine.
    ///
    /// PHOENIX_V36_MIXED_QUEUE: every command application moved into
    /// `phoenix_v36_apply_command` with its renderer-local state in a
    /// `PhoenixV36ExecState`, so the cooperative scheduler can suspend a list
    /// on an unmet wait and resume from a persistent cursor with all bound
    /// state intact. The synchronous path runs the same state machine to
    /// completion and converts a suspended wait back into the historical
    /// unsupported-scheduling error.
    fn execute_command_list_internal(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory_access: PhoenixV27Memory<'_>,
        backend_renderer: Option<&BackendRenderer<'_>>,
        backend_id: GraphicsBackendId,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        self.execute_command_list_internal_with_in_flight(
            queue,
            list,
            memory_access,
            backend_renderer,
            backend_id,
            None,
        )
    }

    /// Whether a synchronous submission on `queue` must be held for the
    /// cooperative queues instead of running now: recorded fence waits
    /// that are not yet satisfied, or pending V33/V36 jobs ahead of it on
    /// this queue. A peek error (unknown fence, or a backend mismatch
    /// judged under this context's backend) is not a hold: the
    /// synchronous `apply_queue_waits` path reports it with the caller's
    /// backend exactly as before.
    fn queue_must_hold_for_cooperative(&self, queue: GraphicsHandle) -> bool {
        self.phoenix_v33_pending(queue)
            || self.phoenix_v36_pending(queue)
            || matches!(self.queue_waits_satisfied(queue), Ok(false))
    }

    /// Hold `list` on `queue`'s cooperative V36 tail instead of running
    /// it synchronously. Nothing runs early: the V36 step applies the
    /// queue's recorded fence waits before its front job and stops at
    /// the first unmet wait (FIFO drain), and a pending V33 prefix owns
    /// the queue until its cursor retires, so this list runs only once
    /// every wait ahead of it is satisfied and in submission order.
    /// Enqueueing needs no guest memory (the pump supplies it later),
    /// so a read-only synchronous caller can hold as well as a live
    /// guest caller. Returns the empty outcome: work that the
    /// best-effort pump below does retire during this call publishes
    /// through the usual presentation accounting, not this outcome.
    fn hold_submission_for_cooperative(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory_access: &mut PhoenixV27Memory<'_>,
        backend_id: GraphicsBackendId,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        self.phoenix_v36_enqueue(queue, &[list])?;
        if let Some(n) = submit_sync_log_sample(&HELD_SUBMISSION_LOG_COUNT) {
            eprintln!(
                "[queue-hold] count={n} queue={queue:?} list={list:?} held for cooperative queue (unmet fence wait or pending jobs ahead); not run early"
            );
        }
        if let PhoenixV27Memory::Live(memory) = memory_access {
            let _ = self.phoenix_v36_pump(&mut **memory);
        }
        Ok(ExecutionOutcome {
            backend: backend_id,
            pixels: Vec::new(),
            width: 0,
            height: 0,
            draw_count: 0,
        })
    }

    /// `execute_command_list_internal` with the preflight in-flight test
    /// answered from a batch snapshot (see
    /// `preflight_command_submission_with_in_flight`); `None` keeps the
    /// original all-queues scan for single-list callers.
    #[allow(clippy::too_many_arguments)]
    fn execute_command_list_internal_with_in_flight(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        mut memory_access: PhoenixV27Memory<'_>,
        backend_renderer: Option<&BackendRenderer<'_>>,
        backend_id: GraphicsBackendId,
        in_flight: Option<&std::collections::HashSet<GraphicsHandle>>,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        let submission_started_ns = monotonic_nanos();
        let textured_backend = self.textured_backend.clone();
        self.preflight_command_submission_with_in_flight(queue, list, in_flight)?;

        // Fence-wait region: a synchronous list's queue waits may name a
        // fence whose signal is queued behind a suspended list on another
        // queue (cross-queue wait). Pump the cooperative queues first, as
        // the service-boundary pumps do, so a producer that can run signals
        // before this queue's waits are applied; larp drains every queue's
        // held work after each submission and signal for the same reason.
        // Best-effort: a producer queue that still cannot run leaves its
        // fence unreached, and a failed producer queue surfaces at its own
        // pump boundaries as before. Read-only memory cannot pump, so the
        // hold check below is the only path there.
        if let PhoenixV27Memory::Live(memory) = &mut memory_access {
            let _ = self.phoenix_v33_pump(&mut **memory);
            let _ = self.phoenix_v36_pump(&mut **memory);
        }
        // Held queue: unsatisfied fence waits or pending V33/V36 jobs
        // ahead of this list on its queue. Holding is not an error: the
        // guest thread may submit the producer later, so this submission
        // joins the cooperative tail (in order, nothing runs early)
        // instead of faulting the whole submission on an unmet wait.
        if self.queue_must_hold_for_cooperative(queue) {
            return self.hold_submission_for_cooperative(
                queue,
                list,
                &mut memory_access,
                backend_id,
            );
        }
        match self.apply_queue_waits(queue, backend_id) {
            Ok(()) => {}
            // A native fence still lagging its CPU timeline (or a signal
            // that lost the race with the peek above) surfaces here as a
            // timeout with the waits still recorded: hold the same way
            // instead of propagating `FenceTimeout` to the caller.
            Err(GraphicsError::FenceTimeout { .. }) => {
                return self.hold_submission_for_cooperative(
                    queue,
                    list,
                    &mut memory_access,
                    backend_id,
                );
            }
            Err(e) => return Err(e),
        }
        let (device, list_type, command_count) = {
            let cmd_list = self.command_lists.get(&list).unwrap();
            (cmd_list.device, cmd_list.list_type, cmd_list.commands.len())
        };
        self.queues
            .get_mut(&queue)
            .unwrap()
            .submitted_lists
            .push(list);
        // One map lookup for the whole scan instead of one per command.
        // Borrowed in place: nothing here needs `&mut self`, so the
        // historical clone only copied each command to walk it.
        let mut in_flight_resources = Vec::with_capacity(command_count.min(32));
        let cmd_list = self.command_lists.get(&list).unwrap();
        for cmd in &cmd_list.commands {
            Self::collect_command_resources(cmd, &mut in_flight_resources);
        }
        in_flight_resources.sort_by_key(|handle| handle.id);
        in_flight_resources.dedup();
        let q = self.queues.get_mut(&queue).unwrap();
        q.in_flight.push(InFlightSubmission {
            list,
            resources: in_flight_resources,
        });
        q.submitted_submissions = q.submitted_submissions.saturating_add(1);

        let live_memory = matches!(&memory_access, PhoenixV27Memory::Live(_));
        let mut ctx = PhoenixV36ExecCtx {
            queue,
            list,
            device,
            list_type,
            memory_access,
            backend_renderer,
            textured_renderer: match &textured_backend {
                Some(arc) => Some(arc.as_ref()),
                None => None,
            },
            backend_id,
            rdna2_backend: self.rdna2_renderer.clone(),
            rdna2_geometry_backend: self.rdna2_geometry_renderer.clone(),
            rdna2_pipelines_snapshot: self.rdna2_pipelines_snapshot_arc(),
        };
        let mut st = PhoenixV36ExecState::new();
        for command_index in 0..command_count {
            // An unmet wait in the synchronous executor has no producer to
            // pump, so it stays the historical hard error. The cooperative
            // V36 queue suspends instead.
            let failure =
                match self.phoenix_v36_apply_command_at(&mut ctx, &mut st, list, command_index) {
                    Ok(true) => None,
                    Ok(false) => Some((
                        GraphicsError::Unsupported(
                            "V30 pending memory wait requires asynchronous queue scheduling",
                        ),
                        true,
                    )),
                    Err(e) => Some((e, false)),
                };
            if let Some((e, unmet_wait)) = failure {
                // Only an unmet wait drops this submission's in-flight entry
                // (preflight made it unique for this list): no work ran for
                // the wait itself, so nothing is poisoned. Real apply errors
                // keep the historical contract — the failed submission stays
                // in flight until list reset and a retry reports
                // SubmissionFailed instead of re-running partial work.
                if unmet_wait {
                    if let Some(q) = self.queues.get_mut(&queue) {
                        if let Some(position) = q
                            .in_flight
                            .iter()
                            .position(|submission| submission.list == list)
                        {
                            q.in_flight.remove(position);
                        }
                    }
                }
                return Err(e);
            }
        }
        self.phoenix_v36_finish_list(
            queue,
            list,
            &mut st,
            backend_id,
            live_memory,
            submission_started_ns,
        )
    }

    /// Apply the command recorded at `command_index` in `list` without
    /// cloning the `GraphicsCommand` for the variants handled here.
    ///
    /// The variants in `CopyPayload` have entirely `Copy` payloads and
    /// arm bodies that, after payload extraction, need no borrow of the
    /// recorded command: statebind assignments to the execution state,
    /// the pipeline-presence check, and the two barrier arms' resource
    /// state checks. The payload is extracted under a shared borrow of
    /// `self.command_lists`, that borrow ends, and the (moved, unchanged)
    /// arm body runs on the owned payload — the same borrow split the
    /// callers' clone bought, without copying the whole command enum.
    /// Every other variant keeps the historical clone-and-apply path in
    /// `phoenix_v36_apply_command`: memory waits/writes, clears, copies
    /// and resolves (their bodies interleave `ctx`, `self` and live
    /// guest-memory access), root-signature/table binds, every draw,
    /// and the `Vec`-carrying variants (`DrawAbiGeometry`,
    /// `SetDescriptorHeaps`, `SetGraphicsRoot32BitConstants`), whose
    /// clone allocates and is left exactly as it was.
    fn phoenix_v36_apply_command_at(
        &mut self,
        ctx: &mut PhoenixV36ExecCtx<'_>,
        st: &mut PhoenixV36ExecState,
        list: GraphicsHandle,
        command_index: usize,
    ) -> Result<bool, GraphicsError> {
        // Cached: a per-command `var_os` locks the process environment and
        // allocates on every command. The census is a launch-time
        // diagnostic toggle, so reading it once per process is equivalent.
        static CMD_CENSUS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let cmd_census = *CMD_CENSUS
            .get_or_init(|| std::env::var_os("XENORA_CMD_CENSUS").is_some_and(|v| v == "1"));
        if cmd_census {
            if let Some(cmd0) = self
                .command_lists
                .get(&list)
                .and_then(|l| l.commands.get(command_index))
            {
                eprintln!("[CMD-CENSUS] list={list:?} idx={command_index} cmd={cmd0:?}");
            }
        }
        enum CopyPayload {
            SetProvisionedDxilPipeline {
                id: u32,
            },
            SetRdna2Pipeline {
                pipeline: GraphicsHandle,
            },
            SetProvisionedDxilRoot,
            SetProvisionedDxilTarget {
                target: GraphicsHandle,
            },
            SetProvisionedDxilTopology,
            ResourceBarrier {
                resource: GraphicsHandle,
                before: ResourceStates,
                after: ResourceStates,
            },
            UavBarrier {
                resource: Option<GraphicsHandle>,
            },
            SetRenderTargets {
                additional: [Option<GraphicsHandle>; 7],
                color_target: Option<GraphicsHandle>,
                clear_color: [u8; 4],
            },
            PhoenixV371StencilRef {
                reference: u32,
            },
            PhoenixV372BlendFactor {
                factor: [f32; 4],
            },
            PhoenixV373QuadMask {
                mask: u64,
            },
            PhoenixV374DepthBounds {
                min: f32,
                max: f32,
            },
            PhoenixV368DepthTarget {
                depth: Option<GraphicsHandle>,
            },
            SetViewport {
                width: usize,
                height: usize,
            },
            SetPrimitiveTopology {
                topology: u32,
            },
            SetScissorRect {
                left: i32,
                top: i32,
                right: i32,
                bottom: i32,
            },
            SetVertexBuffer {
                resource: GraphicsHandle,
                offset: usize,
                stride: usize,
            },
            SetIndexBuffer {
                resource: GraphicsHandle,
                offset: usize,
                format: IndexFormat,
            },
            ClearIndexBuffer,
            SetGraphicsRootConstantBufferView {
                root_parameter_index: u32,
                buffer_location: u64,
            },
            SetGraphicsRootShaderResourceView {
                root_parameter_index: u32,
                buffer_location: u64,
            },
            ExecuteIndirect {
                signature: [u32; 3],
                max_count: u32,
                arg_buffer: GraphicsHandle,
                arg_offset: u64,
                count_buffer: Option<(GraphicsHandle, u64)>,
                flags: u32,
                bound_pipeline_snapshot: Option<GraphicsHandle>,
            },
        }
        // One lookup for the length, the payload extraction and — only on
        // a payload miss — the owned clone the tail path below applies:
        // three hash probes of the same list became one per command. The
        // payload is `Copy` data (and the clone is owned), so the borrow
        // ends before the arm bodies run under `&mut self`.
        let (command_count, payload, cloned_command) = {
            let commands = &self.command_lists.get(&list).unwrap().commands;
            let cmd = &commands[command_index];
            let payload = match cmd {
                GraphicsCommand::SetProvisionedDxilPipeline { id } => {
                    Some(CopyPayload::SetProvisionedDxilPipeline { id: *id })
                }
                GraphicsCommand::SetRdna2Pipeline { pipeline } => {
                    Some(CopyPayload::SetRdna2Pipeline {
                        pipeline: *pipeline,
                    })
                }
                GraphicsCommand::SetProvisionedDxilRoot => {
                    Some(CopyPayload::SetProvisionedDxilRoot)
                }
                GraphicsCommand::SetProvisionedDxilTarget { target } => {
                    Some(CopyPayload::SetProvisionedDxilTarget { target: *target })
                }
                GraphicsCommand::SetProvisionedDxilTopology => {
                    Some(CopyPayload::SetProvisionedDxilTopology)
                }
                GraphicsCommand::ResourceBarrier {
                    resource,
                    before,
                    after,
                } => Some(CopyPayload::ResourceBarrier {
                    resource: *resource,
                    before: *before,
                    after: *after,
                }),
                GraphicsCommand::UavBarrier { resource } => Some(CopyPayload::UavBarrier {
                    resource: *resource,
                }),
                GraphicsCommand::SetRenderTargets {
                    additional,
                    color_target,
                    clear_color,
                } => Some(CopyPayload::SetRenderTargets {
                    additional: *additional,
                    color_target: *color_target,
                    clear_color: *clear_color,
                }),
                GraphicsCommand::PhoenixV371StencilRef { reference } => {
                    Some(CopyPayload::PhoenixV371StencilRef {
                        reference: *reference,
                    })
                }
                GraphicsCommand::PhoenixV372BlendFactor { factor } => {
                    Some(CopyPayload::PhoenixV372BlendFactor { factor: *factor })
                }
                GraphicsCommand::PhoenixV373QuadMask { mask } => {
                    Some(CopyPayload::PhoenixV373QuadMask { mask: *mask })
                }
                GraphicsCommand::PhoenixV374DepthBounds { min, max } => {
                    Some(CopyPayload::PhoenixV374DepthBounds {
                        min: *min,
                        max: *max,
                    })
                }
                GraphicsCommand::PhoenixV368DepthTarget { depth } => {
                    Some(CopyPayload::PhoenixV368DepthTarget { depth: *depth })
                }
                GraphicsCommand::SetViewport { width, height } => Some(CopyPayload::SetViewport {
                    width: *width,
                    height: *height,
                }),
                GraphicsCommand::SetPrimitiveTopology { topology } => {
                    Some(CopyPayload::SetPrimitiveTopology { topology: *topology })
                }
                GraphicsCommand::SetScissorRect {
                    left,
                    top,
                    right,
                    bottom,
                } => Some(CopyPayload::SetScissorRect {
                    left: *left,
                    top: *top,
                    right: *right,
                    bottom: *bottom,
                }),
                GraphicsCommand::SetVertexBuffer {
                    resource,
                    offset,
                    stride,
                } => Some(CopyPayload::SetVertexBuffer {
                    resource: *resource,
                    offset: *offset,
                    stride: *stride,
                }),
                GraphicsCommand::SetIndexBuffer {
                    resource,
                    offset,
                    format,
                } => Some(CopyPayload::SetIndexBuffer {
                    resource: *resource,
                    offset: *offset,
                    format: *format,
                }),
                GraphicsCommand::ClearIndexBuffer => Some(CopyPayload::ClearIndexBuffer),
                GraphicsCommand::SetGraphicsRootConstantBufferView {
                    root_parameter_index,
                    buffer_location,
                } => Some(CopyPayload::SetGraphicsRootConstantBufferView {
                    root_parameter_index: *root_parameter_index,
                    buffer_location: *buffer_location,
                }),
                GraphicsCommand::SetGraphicsRootShaderResourceView {
                    root_parameter_index,
                    buffer_location,
                } => Some(CopyPayload::SetGraphicsRootShaderResourceView {
                    root_parameter_index: *root_parameter_index,
                    buffer_location: *buffer_location,
                }),
                GraphicsCommand::ExecuteIndirect {
                    signature,
                    max_count,
                    arg_buffer,
                    arg_offset,
                    count_buffer,
                    flags,
                    bound_pipeline_snapshot,
                } => Some(CopyPayload::ExecuteIndirect {
                    signature: *signature,
                    max_count: *max_count,
                    arg_buffer: *arg_buffer,
                    arg_offset: *arg_offset,
                    count_buffer: *count_buffer,
                    flags: *flags,
                    bound_pipeline_snapshot: *bound_pipeline_snapshot,
                }),
                _ => None,
            };
            let cloned_command = payload.is_none().then(|| cmd.clone());
            (commands.len(), payload, cloned_command)
        };
        if let Some(payload) = payload {
            match payload {
                CopyPayload::SetProvisionedDxilPipeline { id } => {
                    st.dxil_id = Some(id);
                }
                CopyPayload::SetRdna2Pipeline { pipeline } => {
                    if !self.rdna2_pipelines.contains_key(&pipeline) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    st.active_rdna2_pipeline = Some(pipeline);
                }
                CopyPayload::SetProvisionedDxilRoot => {
                    st.dxil_root = true;
                }
                CopyPayload::SetProvisionedDxilTarget { target } => {
                    st.dxil_target = Some(target);
                    st.additional = [None; 7];
                    st.target_handle = Some(target);
                    st.pending_clear = false;
                }
                CopyPayload::SetProvisionedDxilTopology => {
                    st.dxil_triangle = true;
                }
                CopyPayload::ResourceBarrier {
                    resource,
                    before,
                    after,
                } => {
                    if let Some(r) = self.phoenix_v16_msaa.get_mut(&resource) {
                        if r.state != before {
                            // Never abort the list (and its trailing fence
                            // signal) over a shadow-state mismatch: adopt
                            // the guest-asserted after-state, loudly.
                            eprintln!(
                                "[barrier-widen] msaa resource={resource:?} state {:?} != before {before:?}; adopting after {after:?}",
                                r.state
                            );
                        }
                        r.state = after;
                        st.phoenix_v18_attachment_work = true;
                        // Timestamp deferral: an MSAA barrier can be a
                        // list's last command; flush before this exit too.
                        if command_index + 1 == command_count {
                            self.phoenix_v36_flush_pending_timestamps(ctx, list)?;
                        }
                        return Ok(true);
                    }
                    match self.resources.get_mut(&resource) {
                        Some(res) => {
                            if res.state != before && before != ResourceStates::COMMON {
                                // Shadow drift: adopt the guest-asserted
                                // after-state and continue — aborting here
                                // strands the list's trailing fence signal.
                                eprintln!(
                                    "[barrier-widen] resource={resource:?} state {:?} != before {before:?}; adopting after {after:?}",
                                    res.state
                                );
                            }
                            res.state = after;
                        }
                        None => {
                            eprintln!(
                                "[barrier-drop] resource={resource:?} not found at execution; transition {before:?}->{after:?} dropped, execution continues"
                            );
                        }
                    }
                }
                CopyPayload::UavBarrier { resource } => {
                    if let Some(handle) = resource
                        && !self.resources.contains_key(&handle)
                    {
                        // Refuse the name, keep the ordering: widen scoped
                        // to global (a no-op check at execution today) and
                        // never abort the list over a barrier refusal.
                        eprintln!(
                            "[uav-barrier-widen] scoped resource={handle:?} not found at execution; widened to global UAV barrier"
                        );
                    }
                }
                CopyPayload::SetRenderTargets {
                    additional,
                    color_target,
                    clear_color,
                } => {
                    st.additional = additional;
                    st.target_handle = color_target;
                    st.depth_target = None;
                    st.clear_color = clear_color;
                    st.pending_clear = true;
                }
                CopyPayload::PhoenixV371StencilRef { reference } => {
                    st.stencil_reference = reference;
                }
                CopyPayload::PhoenixV372BlendFactor { factor } => {
                    st.blend_factor = factor;
                }
                CopyPayload::PhoenixV373QuadMask { mask } => {
                    st.quad_mask = mask;
                }
                CopyPayload::PhoenixV374DepthBounds { min, max } => {
                    st.depth_bounds = (min, max);
                }
                CopyPayload::PhoenixV368DepthTarget { depth } => {
                    st.depth_target = depth;
                    st.pending_clear = false;
                    if let Some(n) = submit_sync_log_sample(&DSV_BIND_LOG_COUNT) {
                        eprintln!("[PHOENIX-V36.8-DSV-BIND] count={n} {depth:?}");
                    }
                }
                CopyPayload::SetViewport { width, height } => {
                    st.viewport = (width, height);
                }
                CopyPayload::SetPrimitiveTopology { topology } => {
                    st.primitive_topology = topology;
                }
                CopyPayload::SetScissorRect {
                    left,
                    top,
                    right,
                    bottom,
                } => {
                    st.scissor = Some((left, top, right, bottom));
                }
                CopyPayload::SetVertexBuffer {
                    resource,
                    offset,
                    stride,
                } => {
                    st.vertex_resource = Some(resource);
                    st.vertex_offset = offset;
                    st.vertex_stride = stride;
                }
                CopyPayload::SetIndexBuffer {
                    resource,
                    offset,
                    format,
                } => st.index_buffer = Some((resource, offset, format)),
                CopyPayload::ClearIndexBuffer => st.index_buffer = None,
                CopyPayload::SetGraphicsRootConstantBufferView {
                    root_parameter_index,
                    buffer_location,
                } => {
                    let (_, layout) = st
                        .bindings
                        .root_signature
                        .as_ref()
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let parameter = layout
                        .model
                        .parameters
                        .get(root_parameter_index as usize)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let Binding::Descriptor { kind: 2, .. } = parameter.binding else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    st.bindings
                        .root_cbvs
                        .insert(root_parameter_index as usize, buffer_location);
                }
                CopyPayload::SetGraphicsRootShaderResourceView {
                    root_parameter_index,
                    buffer_location,
                } => {
                    let (_, layout) = st
                        .bindings
                        .root_signature
                        .as_ref()
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let parameter = layout
                        .model
                        .parameters
                        .get(root_parameter_index as usize)
                        .ok_or(GraphicsError::InvalidDescriptor)?;
                    let Binding::Descriptor { kind: 3, .. } = parameter.binding else {
                        return Err(GraphicsError::InvalidDescriptor);
                    };
                    st.bindings
                        .root_srvs
                        .insert(root_parameter_index as usize, buffer_location);
                }
                CopyPayload::ExecuteIndirect {
                    signature,
                    max_count,
                    arg_buffer,
                    arg_offset,
                    count_buffer,
                    flags,
                    bound_pipeline_snapshot,
                } => {
                    self.phoenix_v36_apply_execute_indirect(
                        ctx,
                        st,
                        signature,
                        max_count,
                        arg_buffer,
                        arg_offset,
                        count_buffer,
                        flags,
                        bound_pipeline_snapshot,
                        command_index,
                    )?;
                }
            }
            // Timestamp deferral: a state-bind can be the last command
            // after a deferred timestamp; flush on completion here.
            if command_index + 1 == command_count {
                self.phoenix_v36_flush_pending_timestamps(ctx, list)?;
            }
            return Ok(true);
        }
        let cmd = cloned_command.expect("payload miss clones under the single lookup above");
        let applied = self.phoenix_v36_apply_command(ctx, st, &cmd, command_index)?;
        // Timestamp deferral: only a fully applied last command completes
        // the flight; an unmet wait (`applied == false`) never flushes.
        if applied && command_index + 1 == command_count {
            self.phoenix_v36_flush_pending_timestamps(ctx, list)?;
        }
        Ok(applied)
    }

    /// Store every `PhoenixV33bTimestamp` recorded in `list`, in recorded
    /// order, sampling the 100 MHz virtual clock at store time.
    ///
    /// Called exactly when the list's last command has applied, which is
    /// immediately before both callers retire the submission
    /// (`phoenix_v36_finish_list`: counters, presentation, in-flight
    /// removal) with no guest-visible point in between. The pending set
    /// is derived from the recording itself: the cooperative cursor
    /// advances monotonically and never replays a completed command, so
    /// by the last command every timestamp has applied exactly once and
    /// none is stored twice. A list that suspends or fails before its
    /// last command stores nothing. This mirrors larp's `defer_write` /
    /// `Late::Write` landing only after the flight has run.
    fn phoenix_v36_flush_pending_timestamps(
        &mut self,
        ctx: &mut PhoenixV36ExecCtx<'_>,
        list: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let Some(recorded) = self.command_lists.get(&list) else {
            return Ok(());
        };
        // Store in place rather than staging every address in a fresh
        // Vec: `recorded` borrows `command_lists` while the store mutates
        // the disjoint `resources` field. The pre-scan keeps the
        // live-memory demand (and its error) conditional on a timestamp
        // actually being recorded, exactly as the staging version did.
        if !recorded
            .commands
            .iter()
            .any(|command| matches!(command, GraphicsCommand::PhoenixV33bTimestamp { .. }))
        {
            return Ok(());
        }
        let PhoenixV27Memory::Live(m) = &mut ctx.memory_access else {
            return Err(GraphicsError::Unsupported(
                "V33B timestamp requires live memory",
            ));
        };
        for command in &recorded.commands {
            if let GraphicsCommand::PhoenixV33bTimestamp { address, width } = command {
                Self::phoenix_v33_store(
                    &mut self.resources,
                    m,
                    *address,
                    *width,
                    Self::guest_timestamp(*width),
                )?;
            }
        }
        Ok(())
    }

    /// Whether every used root parameter in `bindings` holds the kind
    /// of view its root-signature parameter declares: bound tables
    /// only on `Binding::Table` parameters, root constants only on
    /// `Binding::Constants`, CBVs only on descriptor kind 2 and SRVs
    /// only on descriptor kind 3 (the kind codes the root-bind arms
    /// in `phoenix_v36_apply_command_at` enforce). Any root binding
    /// held without a bound root signature is incompatible. This is
    /// a structural lineage guard for the dispatch bound-check (the
    /// an earlier emulator `bx_console_dispatch_bound` lesson: a wrong-kind
    /// view must never let a dispatch vanish silently); descriptor
    /// *contents* inside bound tables are not re-resolved here — the
    /// bind-time liveness check (`check_table_descriptors_live`)
    /// still owns that, and no compute executor resolves dispatch
    /// roots yet.
    fn dispatch_root_kinds_compatible(bindings: &TableBindings) -> bool {
        let parameter = |index: usize| {
            bindings
                .root_signature
                .as_ref()
                .and_then(|(_, layout)| layout.model.parameters.get(index))
                .map(|parameter| &parameter.binding)
        };
        bindings
            .tables
            .iter()
            .enumerate()
            .all(|(index, table)| {
                table.is_none()
                    || matches!(parameter(index), Some(Binding::Table(_)))
            })
            && bindings
                .root_constants
                .keys()
                .all(|&index| matches!(parameter(index), Some(Binding::Constants { .. })))
            && bindings.root_cbvs.keys().all(|&index| {
                matches!(
                    parameter(index),
                    Some(Binding::Descriptor { kind: 2, .. })
                )
            })
            && bindings.root_srvs.keys().all(|&index| {
                matches!(
                    parameter(index),
                    Some(Binding::Descriptor { kind: 3, .. })
                )
            })
    }

    /// Execution arm for a recorded `GraphicsCommand::ExecuteIndirect`:
    /// fenced readback expansion.
    ///
    /// Fence argument (why reading guest bytes here is safe in this
    /// architecture, and its exact scope): lists execute strictly in
    /// order on this path. The synchronous executor pumps the
    /// cooperative queues, holds the submission while fence waits are
    /// unmet, and applies queue waits (native waits block on the
    /// shared event) before the first command; the cooperative pump
    /// likewise applies waits before its front job and suspends at an
    /// unmet memory wait. Every preceding command in this list has
    /// already applied when this arm runs, so a prior copy into the
    /// argument/count buffer is visible in its shadow and, for
    /// guest-backed buffers, in live guest memory. No async GPU
    /// producer exists in-tree today: compute dispatch is a counted
    /// drop and draws/copies complete synchronously on this path, so
    /// there is no outstanding GPU write to fence against beyond the
    /// queue/memory waits above. Non-goal (named): a future async
    /// compute executor must complete its fence before this read;
    /// GPU-side clamp/indirect encoding is also future work.
    /// Dispatch-arg materialization: for kinds 2/105 the group counts
    /// are snapshotted into owned `[u32; 3]` values after every record
    /// is read and before any expansion applies (below), so no
    /// expanded dispatch re-reads the arg buffer; work-bearing
    /// snapshots are counted in `INDIRECT_DISPATCH_ARGS_MATERIALIZED`.
    /// That snapshot is faithful to the buffer's current bytes only —
    /// args an earlier dropped compute dispatch would have produced
    /// stay pre-dispatch bytes, and their dispatches stay counted
    /// drops in `phoenix_v36_apply_dispatch` (never fabricated work).
    ///
    /// Expansion reuses the existing apply paths verbatim by
    /// recursion: each record becomes `DrawInstanced`,
    /// `DrawIndexedInstanced`, or (kinds 2 and 105) `Dispatch` naming
    /// the snapshot pipeline, applied with this command's index so
    /// draw-constant resolution sees the constants bound before the
    /// indirect call. The snapshot must equal the executing bound
    /// pipeline or the whole call is a loud counted drop, mirroring
    /// `phoenix_v36_apply_dispatch`'s bound check. Kind 10 (mesh) has
    /// no executor here and type 105's flags are unknown: both are
    /// counted drops (flags whenever nonzero, any kind), never
    /// silently reinterpreted. Effective count is
    /// `min(max_count, count_buffer)` when a count buffer is present,
    /// capped at [`EXECUTE_INDIRECT_MAX_EXPANSIONS`] with counted
    /// truncation. All records are read before any expands, so an
    /// unreadable buffer drops the whole call with nothing partial.
    /// Errors from the expanded draws themselves propagate exactly as
    /// direct draws do.
    #[allow(clippy::too_many_arguments)]
    fn phoenix_v36_apply_execute_indirect(
        &mut self,
        ctx: &mut PhoenixV36ExecCtx<'_>,
        st: &mut PhoenixV36ExecState,
        signature: [u32; 3],
        max_count: u32,
        arg_buffer: GraphicsHandle,
        arg_offset: u64,
        count_buffer: Option<(GraphicsHandle, u64)>,
        flags: u32,
        bound_pipeline_snapshot: Option<GraphicsHandle>,
        command_index: usize,
    ) -> Result<(), GraphicsError> {
        let list = ctx.list;
        let [stride, kind, _node] = signature;
        let record_bytes: usize = match kind {
            0 => 16,
            1 => 20,
            2 | 10 | 105 => 12,
            _ => {
                Self::note_execute_indirect_dropped(
                    list,
                    "unknown-signature-kind",
                    &format!("kind={kind} signature={signature:?}"),
                );
                return Ok(());
            }
        };
        if flags != 0 {
            Self::note_execute_indirect_dropped(
                list,
                "indirect-flags-nonzero",
                &format!("kind={kind} flags={flags:#x}; flags semantics unknown, work not run"),
            );
            return Ok(());
        }
        let Some(pipeline) = bound_pipeline_snapshot else {
            Self::note_execute_indirect_dropped(
                list,
                "no-bound-pipeline-snapshot",
                &format!("kind={kind} max={max_count}"),
            );
            return Ok(());
        };
        if st.active_rdna2_pipeline != Some(pipeline) {
            Self::note_execute_indirect_dropped(
                list,
                "bound-pipeline-mismatch",
                &format!(
                    "kind={kind} snapshot={pipeline:?} active={:?}",
                    st.active_rdna2_pipeline
                ),
            );
            return Ok(());
        }
        if kind == 10 {
            Self::note_execute_indirect_dropped(
                list,
                "dispatch-mesh-no-executor",
                &format!("kind=10 max={max_count}; mesh indirect has no V36 executor"),
            );
            return Ok(());
        }
        if stride < record_bytes as u32 || stride % 4 != 0 {
            Self::note_execute_indirect_dropped(
                list,
                "invalid-stride",
                &format!("kind={kind} stride={stride}"),
            );
            return Ok(());
        }
        // Fenced readback: live guest memory for guest-backed buffers
        // (effective backing), else the shadow prior commands wrote.
        let memory = ctx.memory_access.read();
        let read_u32s = |this: &Self,
                         buffer: GraphicsHandle,
                         offset: u64,
                         words: &mut [u8]|
         -> Result<(), GraphicsError> {
            let res = this
                .resources
                .get(&buffer)
                .ok_or(GraphicsError::InvalidResourceHandle)?;
            if res.device != ctx.device || res.desc.dimension != ResourceDimension::Buffer {
                return Err(GraphicsError::InvalidDescriptor);
            }
            let at = usize::try_from(offset).map_err(|_| GraphicsError::IndexOutOfRange)?;
            Self::read_resource_with_backing(
                res,
                memory,
                at,
                words,
                this.effective_guest_backing_addr(buffer),
            )
        };
        let mut effective = u64::from(max_count);
        if let Some((buffer, offset)) = count_buffer {
            let mut raw = [0u8; 4];
            if let Err(error) = read_u32s(self, buffer, offset, &mut raw) {
                Self::note_execute_indirect_dropped(
                    list,
                    "count-buffer-unreadable",
                    &format!("buffer={buffer:?} offset={offset:#x} error={error:?}"),
                );
                return Ok(());
            }
            effective = effective.min(u64::from(u32::from_le_bytes(raw)));
        }
        let to_expand = effective.min(EXECUTE_INDIRECT_MAX_EXPANSIONS as u64) as usize;
        let truncated = effective.saturating_sub(to_expand as u64);
        if truncated > 0 {
            let kept = EXECUTE_INDIRECT_TRUNCATED.fetch_add(
                truncated,
                std::sync::atomic::Ordering::Relaxed,
            ) + truncated;
            if let Some(n) = submit_sync_log_sample(&EXECUTE_INDIRECT_LOG_COUNT) {
                eprintln!(
                    "[execute-indirect-truncated] count={n} list={list:?} kind={kind} effective={effective} expanded={to_expand} truncated_this_call={truncated} total_truncated={kept} cap={EXECUTE_INDIRECT_MAX_EXPANSIONS}; excess not expanded"
                );
            }
        }
        if to_expand == 0 {
            return Ok(());
        }
        self.remirror_bound_descriptor_tables(&mut st.bindings, memory);
        let stride = stride as usize;
        let mut records: Vec<[u32; 5]> = Vec::with_capacity(to_expand);
        let mut raw = vec![0u8; stride];
        for i in 0..to_expand {
            let at = arg_offset
                .checked_add((i as u64).checked_mul(stride as u64).ok_or(GraphicsError::IndexOutOfRange)?)
                .ok_or(GraphicsError::IndexOutOfRange)?;
            if let Err(error) = read_u32s(self, arg_buffer, at, &mut raw) {
                Self::note_execute_indirect_dropped(
                    list,
                    "arg-buffer-unreadable",
                    &format!("record={i} buffer={arg_buffer:?} offset={at:#x} error={error:?}; nothing expanded"),
                );
                return Ok(());
            }
            let mut words = [0u32; 5];
            for (slot, chunk) in words.iter_mut().zip(raw.chunks_exact(4)) {
                *slot = u32::from_le_bytes(chunk.try_into().expect("4-byte chunk"));
            }
            records.push(words);
        }
        // Dispatch-arg materialization (fence argument above): every
        // record is already read, so snapshot kind-2/105 group counts
        // into owned values before any expansion applies. The
        // expansion loop consumes only this snapshot for dispatches —
        // it never re-reads the arg buffer mid-expansion, so a later
        // record cannot observe bytes an earlier expansion changed.
        // Work-bearing snapshots (every axis nonzero) are counted;
        // zero-group snapshots keep the dispatch arm's no-op rule.
        let dispatch_args = materialize_indirect_dispatch_args(kind, &records);
        for groups in &dispatch_args {
            if dispatch_args_ask_for_work(groups) {
                INDIRECT_DISPATCH_ARGS_MATERIALIZED
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        // Concurrent-run classification for the expansion as one run
        // (see `indirect_dispatch_run_lookahead`): noted once here,
        // because the per-record recursion into the direct dispatch
        // arm sees the `ExecuteIndirect` command at `command_index`
        // and cannot classify the expansion there. Bounded and
        // allocation-free over the already-materialized snapshot;
        // expansion order, barriers outside the call, and the
        // counted-drop execution are unchanged.
        if matches!(kind, 2 | 105) {
            let threshold = concurrent_dispatch_threshold();
            let lookahead = indirect_dispatch_run_lookahead(&dispatch_args, threshold);
            if dispatch_run_encoding(lookahead, threshold) == DispatchRunEncoding::Concurrent {
                note_concurrent_dispatch_run(list, lookahead, threshold);
            }
        }
        for (index, words) in records.iter().enumerate() {
            let expanded = match kind {
                0 => GraphicsCommand::DrawInstanced {
                    vertex_count_per_instance: words[0],
                    instance_count: words[1],
                    start_vertex_location: words[2],
                    start_instance_location: words[3],
                },
                1 => GraphicsCommand::DrawIndexedInstanced {
                    index_count_per_instance: words[0],
                    instance_count: words[1],
                    start_index_location: words[2],
                    base_vertex_location: words[3] as i32,
                    start_instance_location: words[4],
                },
                // Kinds 2 and 105: dispatch arguments from the
                // materialized snapshot only (never a buffer re-read).
                // Type 105 (console DispatchX indirect) is treated as
                // plain group counts; its per-call flags are the
                // recorded `flags` field handled above, never guessed
                // here.
                _ => {
                    let groups = dispatch_args[index];
                    GraphicsCommand::Dispatch {
                        pipeline,
                        group_count_x: groups[0],
                        group_count_y: groups[1],
                        group_count_z: groups[2],
                    }
                }
            };
            self.phoenix_v36_apply_command(ctx, st, &expanded, command_index)?;
            EXECUTE_INDIRECT_EXPANDED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(n) = submit_sync_log_sample(&EXECUTE_INDIRECT_LOG_COUNT) {
            eprintln!(
                "[execute-indirect-expanded] count={n} list={list:?} kind={kind} max={max_count} effective={effective} expanded={to_expand} total_expanded={} total_dropped={} total_dispatch_args_materialized={} reason=fenced-readback-expanded",
                EXECUTE_INDIRECT_EXPANDED.load(std::sync::atomic::Ordering::Relaxed),
                EXECUTE_INDIRECT_DROPPED_CALLS.load(std::sync::atomic::Ordering::Relaxed),
                INDIRECT_DISPATCH_ARGS_MATERIALIZED.load(std::sync::atomic::Ordering::Relaxed),
            );
        }
        Ok(())
    }

    /// Execution arm for a recorded `GraphicsCommand::Dispatch`.
    ///
    /// There is still no compute executor to run: a compute PSO created
    /// through the service layer is deferred there (a pipeline object
    /// wrapping a null graphics handle, its shader bytes never compiled
    /// into an `Rdna2PipelineEntry`), `Rdna2PipelineEntry.compiled` is a
    /// graphics VS/PS program with no stage field, and the Wave64 kernel
    /// (`crates/shader/src/phoenix_v36_wave.rs`) takes an explicit
    /// register/position/vertex ABI (at most 65,536 invocations, no
    /// UAV/SRV roots, no `SV_GroupID`) — none of that is a guest compute
    /// program. So instead of the wildcard arm's misleading
    /// "state-bind command reached clone apply path" error, a dispatch
    /// here is an explicit *counted drop*: the process counters above
    /// are incremented, one `[compute-dispatch-dropped]` line is logged
    /// with the pipeline, the verbatim group counts and the
    /// `split_compute_dispatch` parts a future executor would run, and
    /// execution continues with the rest of the list (later commands,
    /// timestamps and fence work are not poisoned by an un-runnable
    /// dispatch). This mirrors larp's `State::dispatch`, which counts
    /// and logs every drop (`DROPPED`, `0x… dispatch: dropped, …`)
    /// instead of running the work.
    ///
    /// The pipeline must still exist and belong to the executing device:
    /// unknown or foreign pipelines fail closed exactly as a state-bind
    /// would, and are not counted as drops (that error semantics is
    /// preserved unchanged). A dispatch requesting zero groups in any
    /// dimension asks for no work, so it is a true no-op and is not
    /// counted either.
    ///
    /// Bound-check (before the no-executor drop): the replayed bound
    /// pipeline (`st.active_rdna2_pipeline`) must be this dispatch's
    /// recorded pipeline, and the used root parameters must hold
    /// kind-compatible views
    /// ([`Self::dispatch_root_kinds_compatible`]). A dispatch failing
    /// either check is a counted drop (`unbound-pipeline` /
    /// `root-param-kind-mismatch` in the same sampled log line and
    /// counters), never an execution error and never silent:
    /// submission continues exactly as for the generic drop. This
    /// mirrors the record-time bound check in
    /// `cmd_dispatch_with_bound_pipeline`, which drops (and counts)
    /// a guest dispatch with no bound pipeline before recording.
    ///
    /// Env-gated attempt classification (`XENORA_GUEST_COMPUTE=1`,
    /// default off; [`guest_compute_enabled`]): a bound,
    /// root-compatible dispatch then drops with reason
    /// `guest-compute-env-on-no-executor-missing-abi` (pure precedence
    /// in [`guest_compute_dispatch_drop_reason`]) and the log line
    /// carries `guest_compute_env=true`. It executes nothing — there
    /// is no executor behind the switch yet — so the counted drop is
    /// unchanged; the switch only makes env-on runs self-describing.
    ///
    /// Structured TODO — exact missing guest-compute ABI (verified by
    /// grep at this revision; no item below exists in-tree today):
    /// 1. PSO stage + shader retention: `Rdna2PipelineEntry`
    ///    (`handles.rs`) has no stage field and no compute shader
    ///    bytes; its `compiled` is a graphics VS/PS program, and a
    ///    compute PSO from the service layer is deferred there with a
    ///    null graphics handle. Needed: a compute pipeline entry
    ///    carrying stage, numthreads, shader bytes and its compiled
    ///    compute program.
    /// 2. Root UAV binding: `TableBindings` (`handles.rs`) holds
    ///    `root_cbvs`/`root_srvs`/tables/root constants but no
    ///    `root_uavs`, and no `SetGraphicsRootUnorderedAccessView`
    ///    record/apply arm exists here (only CBV kind 2 and SRV
    ///    kind 3 arms). Needed: record + apply + kind check for root
    ///    UAV parameters, with the UAV descriptor kind code proven
    ///    from the root-signature model in-tree, not assumed.
    /// 3. Guest-program ABI in the shader crate: the Wave64 kernel
    ///    (`phoenix_v36_wave::Abi`/`RuntimeWaveAbi`) takes explicit
    ///    per-invocation VGPR rows, uniform SGPR words and immutable
    ///    region snapshots (at most 65,536 invocations; output is a
    ///    register/position/vertex export). Needed: group/thread IDs
    ///    (`SV_GroupID`/`SV_DispatchThreadID` equivalents), a
    ///    numthreads-to-invocations mapping from item 1, and
    ///    CBV/SRV/UAV root-to-register mapping. No guest-program ABI
    ///    for compute exists in `crates/shader` today.
    /// 4. Metal compute encode + completion (lives in `crates/metal`,
    ///    out of scope for this slice): a compute pipeline state and
    ///    `dispatchThreads` encode for the materialized groups, UAV
    ///    writeback into resource shadow/guest backing, and a
    ///    completion token the CPU-side indirect read in
    ///    `phoenix_v36_apply_execute_indirect` must await before
    ///    materializing args a GPU dispatch produced (its fence
    ///    argument today relies on dispatches being dropped).
    /// Until items 1–4 land, every work-bearing dispatch — direct or
    /// materialized from indirect args — stays a counted drop.
    ///
    /// Builder attribution: this arm cannot tell a guest
    /// `XboxBvhBuilder.dll` builder dispatch from any other dropped
    /// compute dispatch (no provenance is recorded with
    /// `GraphicsCommand::Dispatch`), so it does not increment the
    /// separate `dropped_bvh_builder_*` counters; the log line carries
    /// `bvh_builder_origin=unattributable-at-this-layer` with the
    /// builder counter's current value instead of guessing. See
    /// `DROPPED_BVH_BUILDER_DISPATCHES` for the full audit.
    ///
    /// Contract for the future executor (Apple SDK, `MTLComputeCommandEncoder.h`
    /// / `MTLComputePipeline.h`; recorded here because this arm is where a
    /// dispatch first meets execution, the Metal-side changes themselves
    /// live in `crates/metal`): encode with `dispatchThreads` so grids
    /// that are not multiples of the threadgroup size still run their
    /// tail groups (`dispatchThreadgroups` would need exact multiples
    /// plus bounds guards); choose threadgroup widths that are multiples
    /// of `threadExecutionWidth`, except the exact-64 Wave64 kernels;
    /// assert `staticThreadgroupMemoryLength <= maxThreadgroupMemoryLength`
    /// when a pipeline is prepared (Wave64 kernels allocate roughly
    /// 10–20 KB of static threadgroup memory, `lds_stamp` dominating);
    /// pick the encoder by run length: on a serial encoder a
    /// `memoryBarrierWithScope` between dispatches is a documented
    /// no-op, so barriers only order work on the
    /// concurrent-dispatch/`MTLDispatchTypeConcurrent` design, and
    /// there only for aliasing slots. The run-length decision itself
    /// is implemented here, ahead of that encoder:
    /// `classify_concurrent_dispatch_run` looks ahead from a run's
    /// first work-bearing dispatch over the recorded list (recorded
    /// `ResourceBarrier`/`UavBarrier` commands between dispatches stay
    /// applied in order — classification never removes, inserts or
    /// reorders them; any other command ends the run), counts
    /// work-bearing dispatches capped at the threshold
    /// (`XENORA_CONCURRENT_DISPATCH_THRESHOLD`, default 128), and
    /// notes the run concurrent-eligible once
    /// (`[compute-dispatch-concurrent-run]`, `concurrent_dispatch_run_count`);
    /// an indirect expansion is classified the same way over its
    /// materialized args at its expansion site. Shorter runs are
    /// serial. This changes no execution today — dispatches stay
    /// counted drops until item 4 lands — but when it does, a
    /// concurrent-eligible run must be encoded with the concurrent
    /// dispatch type on one reused encoder, keeping those recorded
    /// barriers, and a serial run on a serial encoder; batch
    /// dispatches into as few command buffers as possible instead of
    /// waiting per dispatch; and set
    /// `MTLComputePipelineDescriptor.maxTotalThreadsPerThreadgroup = 64`
    /// for Wave64 pipelines.
    fn phoenix_v36_apply_dispatch(
        ctx: &PhoenixV36ExecCtx<'_>,
        pipeline: GraphicsHandle,
        group_counts: [u32; 3],
        bound_pipeline: Option<GraphicsHandle>,
        bindings: &TableBindings,
    ) -> Result<(), GraphicsError> {
        let entry = ctx
            .rdna2_pipelines_snapshot
            .get(&pipeline)
            .ok_or(GraphicsError::InvalidDescriptor)?;
        if entry.device != ctx.device {
            return Err(GraphicsError::Unsupported(
                "pipeline belongs to another device",
            ));
        }
        let requested_groups = group_counts
            .iter()
            .map(|&n| u128::from(n))
            .product::<u128>();
        if requested_groups == 0 {
            return Ok(());
        }
        let parts = split_compute_dispatch(group_counts[0], group_counts[1], group_counts[2]);
        let runnable_parts = parts
            .iter()
            .filter(|part| part.groups.iter().all(|&n| n != 0))
            .count();
        let root_kinds_ok = Self::dispatch_root_kinds_compatible(bindings);
        // Env-gated attempt classification only: with
        // `XENORA_GUEST_COMPUTE=1` a bound/root-compatible dispatch
        // names the missing executor ABI (see the TODO inventory in
        // this arm's doc comment). Nothing executes either way — the
        // counted drop below is unchanged.
        let guest_compute_env = guest_compute_enabled();
        let reason = guest_compute_dispatch_drop_reason(
            guest_compute_env,
            bound_pipeline == Some(pipeline),
            root_kinds_ok,
            entry.compiled.is_some(),
        );
        let total_dropped =
            DROPPED_COMPUTE_DISPATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let groups_added = u64::try_from(requested_groups).unwrap_or(u64::MAX);
        let _ = DROPPED_COMPUTE_GROUPS.try_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |current| Some(current.saturating_add(groups_added)),
        );
        // Sampled like the other submit_sync diagnostics: the atomic
        // counters above remain the per-dispatch evidence record, and
        // the line prints on the first drop and every 120th thereafter
        // (carrying the running totals) instead of once per dispatch.
        if total_dropped == 1 || total_dropped % 120 == 0 {
            eprintln!(
                "[compute-dispatch-dropped] list={:?} pipeline={pipeline:?} groups={group_counts:?} requested_groups={requested_groups} split_parts={runnable_parts} parts={parts:?} total_dropped={total_dropped} total_groups_dropped={} bound_pipeline={bound_pipeline:?} root_kinds_ok={root_kinds_ok} guest_compute_env={guest_compute_env} reason={reason} bvh_builder_dropped={} bvh_builder_origin=unattributable-at-this-layer; no compute executor exists yet, work not run",
                ctx.list,
                DROPPED_COMPUTE_GROUPS.load(std::sync::atomic::Ordering::Relaxed),
                // Separate builder counter (see DROPPED_BVH_BUILDER_DISPATCHES):
                // deliberately not incremented by this generic arm.
                DROPPED_BVH_BUILDER_DISPATCHES.load(std::sync::atomic::Ordering::Relaxed),
            );
        }
        Ok(())
    }

    /// Apply one recorded command to the executing list state.
    ///
    /// Returns `Ok(false)` only for an unmet `WaitValue`: the caller either
    /// suspends (cooperative V36 queue) or fails (synchronous executor). Any
    /// `Ok(true)` command is fully applied; a resumed cursor never re-runs it.
    /// The `Copy`-payload state-bind and barrier variants handled by
    /// `phoenix_v36_apply_command_at` never reach this clone path.
    fn phoenix_v36_apply_command(
        &mut self,
        ctx: &mut PhoenixV36ExecCtx<'_>,
        st: &mut PhoenixV36ExecState,
        cmd: &GraphicsCommand,
        command_index: usize,
    ) -> Result<bool, GraphicsError> {
        let queue = ctx.queue;
        let list = ctx.list;
        let backend_id = ctx.backend_id;
        let memory = ctx.memory_access.read();
        // Draw/dispatch bind resolution re-reads bound heap guest
        // records first: plain guest stores between binds are invisible
        // to the host slot mirror (and to its revision), so without this
        // the draw resolves the descriptor the slot held at bind time.
        if matches!(
            cmd,
            GraphicsCommand::DrawInstanced { .. }
                | GraphicsCommand::DrawIndexedInstanced { .. }
                | GraphicsCommand::Dispatch { .. }
                | GraphicsCommand::ExecuteIndirect { .. }
                | GraphicsCommand::DrawAbiGeometry { .. }
        ) {
            self.remirror_bound_descriptor_tables(&mut st.bindings, memory);
        }
        match cmd {
            GraphicsCommand::PhoenixV30WaitValue {
                address,
                width,
                comparison,
                value,
                mask,
            } => {
                let satisfied = Self::guest_wait_met(memory, *address, *width, *comparison, *value, *mask)?;
                if let Some(n) = submit_sync_log_sample(&V30_WAIT_LOG_COUNT) {
                    eprintln!(
                        "[PHOENIX-V30-WAIT] count={n} address={address:#x} width={width} op={comparison} reference={value:#x} mask={mask:#x} satisfied={satisfied}"
                    );
                }
                // The current queue is synchronous. Never skip an unmet wait or
                // spin while the guest thread cannot publish its next store.
                // The cooperative V36 queue suspends the list instead.
                if !satisfied {
                    return Ok(false);
                }
            }
            GraphicsCommand::PhoenixV33bTimestamp { address, width } => {
                // Bottom-of-pipe timestamp: never stored at its place. The
                // store is deferred to flight completion
                // (`phoenix_v36_flush_pending_timestamps`, run when the
                // list's last command applies, immediately before
                // `phoenix_v36_finish_list` retires the submission), so a
                // list suspended after this command cannot publish it
                // early to a title CPU polling it without a fence. Only
                // the live-memory and alignment admission stays here;
                // the store arithmetic is rechecked at the flush.
                let PhoenixV27Memory::Live(_) = &ctx.memory_access else {
                    return Err(GraphicsError::Unsupported(
                        "V33B timestamp requires live memory",
                    ));
                };
                if !matches!(*width, 4 | 8) || *address == 0 || !address.is_multiple_of(u64::from(*width)) {
                    return Err(GraphicsError::InvalidDescriptor);
                }
            }
            GraphicsCommand::PhoenixV30WriteValue {
                address,
                width,
                value,
            } => {
                let PhoenixV27Memory::Live(m) = &mut ctx.memory_access else {
                    return Err(GraphicsError::Unsupported(
                        "V30 immediate write requires live guest memory",
                    ));
                };
                Self::phoenix_v33_store(&mut self.resources, m, *address, *width, *value)?;
                if let Some(n) = submit_sync_log_sample(&V30_WRITE_LOG_COUNT) {
                    eprintln!(
                        "[PHOENIX-V30-WRITE] count={n} address={address:#x} width={width} value={value:#x}"
                    );
                }
            }
            GraphicsCommand::Dispatch {
                pipeline,
                group_count_x,
                group_count_y,
                group_count_z,
            } => {
                // Concurrent-run classification (see
                // `classify_concurrent_dispatch_run`): at a run's first
                // work-bearing dispatch, look ahead over the recorded
                // list — barriers between dispatches stay recorded
                // commands applied in order below, this only decides
                // the encoding a future executor must pick and notes
                // eligible runs once. Indirect-expanded dispatches
                // reach this arm with the `ExecuteIndirect` command at
                // `command_index`, so they classify `Serial` here and
                // are noted at their expansion site instead. The scan
                // is bounded (threshold-capped, no allocation) and the
                // borrow ends before the apply call.
                if dispatch_args_ask_for_work(&[*group_count_x, *group_count_y, *group_count_z]) {
                    let threshold = concurrent_dispatch_threshold();
                    let (encoding, lookahead) = self
                        .command_lists
                        .get(&ctx.list)
                        .map_or(
                            (DispatchRunEncoding::Serial, 0),
                            |recorded| {
                                classify_concurrent_dispatch_run(
                                    &recorded.commands,
                                    command_index,
                                    threshold,
                                )
                            },
                        );
                    if encoding == DispatchRunEncoding::Concurrent {
                        note_concurrent_dispatch_run(ctx.list, lookahead, threshold);
                    }
                }
                Self::phoenix_v36_apply_dispatch(
                    ctx,
                    *pipeline,
                    [*group_count_x, *group_count_y, *group_count_z],
                    st.active_rdna2_pipeline,
                    &st.bindings,
                )?;
            }
            GraphicsCommand::ExecuteIndirect {
                signature,
                max_count,
                arg_buffer,
                arg_offset,
                count_buffer,
                flags,
                bound_pipeline_snapshot,
            } => {
                // Production lists reach the helper through the
                // CopyPayload arm in `phoenix_v36_apply_command_at`;
                // this arm is the same helper for direct callers,
                // exactly as `Dispatch` is applied here.
                self.phoenix_v36_apply_execute_indirect(
                    ctx,
                    st,
                    *signature,
                    *max_count,
                    *arg_buffer,
                    *arg_offset,
                    *count_buffer,
                    *flags,
                    *bound_pipeline_snapshot,
                    command_index,
                )?;
            }
            GraphicsCommand::DrawProvisionedDxilTriangle => {
                if !st.dxil_root
                    || !st.dxil_triangle
                    || backend_id != GraphicsBackendId::MetalNative
                    || ctx.list_type != CommandListType::Direct
                    || self.queues[&queue].device != ctx.device
                    || self.queues[&queue].list_type != CommandListType::Direct
                {
                    return Err(GraphicsError::Unsupported("DXIL triangle state or backend"));
                }
                let id = st
                    .dxil_id
                    .ok_or(GraphicsError::Unsupported("no DXIL pipeline"))?;
                let h = st.dxil_target.ok_or(GraphicsError::InvalidResourceHandle)?;
                let provider = self
                    .provisioned_dxil
                    .as_ref()
                    .ok_or(GraphicsError::NativeMetalRequired)?;
                if id as usize >= provider.pairs.len() {
                    return Err(GraphicsError::Unsupported("unprovisioned DXIL pipeline"));
                }
                let renderer = Arc::clone(&provider.render);
                let r = self
                    .resources
                    .get_mut(&h)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let (w, hh) = st.viewport;
                if r.device != ctx.device
                    || r.state != ResourceStates::RENDER_TARGET
                    || r.texture_format != Some(TextureFormat::Rgba8Unorm)
                    || w != r.desc.width as usize
                    || hh != r.desc.height as usize
                    || w == 0
                    || hh == 0
                    || w > 256
                    || hh > 256
                    || r.data.len() != w * hh * 4
                    || st.scissor.is_some_and(|v| v != (0, 0, w as i32, hh as i32))
                {
                    return Err(GraphicsError::Unsupported(
                        "DXIL triangle target or scissor",
                    ));
                }
                let pixels = renderer(id, st.viewport, &r.data)?;
                if pixels.len() != r.data.len() {
                    return Err(GraphicsError::BackendError(
                        "DXIL renderer returned wrong pixel length".into(),
                    ));
                }
                r.data.copy_from_slice(&pixels);
                st.rendered_output = Some((st.viewport, pixels));
                st.pending_clear = false;
                st.draw_count += 1;
            }
            GraphicsCommand::PhoenixV366ColorClear { target, color } => {
                let r = self
                    .resources
                    .get(target)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if r.device != ctx.device
                    || r.state != ResourceStates::RENDER_TARGET
                    || r.guest_backing_addr.is_some()
                    || r.desc.mip_levels != 1
                    || r.desc.depth_or_array_size != 1
                    || self.swizzle_modes.contains_key(target)
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                let callback = self
                    .phoenix_v36_6_color_clear
                    .as_ref()
                    .ok_or(GraphicsError::NativeMetalRequired)?;
                let raw = callback(
                    r.dxgi_format,
                    [r.desc.width as usize, r.desc.height as usize],
                    *color,
                )?;
                if raw.len() != r.data.len() {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let fmt = r.dxgi_format;
                let raw_len = raw.len();
                // Lengths are equal (checked above), so move the owned
                // clear buffer in place of the old contents instead of
                // copying the full frame; the replaced allocation drops here.
                drop(std::mem::replace(
                    &mut self.resources.get_mut(target).unwrap().data,
                    raw,
                ));
                if st.target_handle == Some(*target) {
                    st.pending_clear = false;
                    st.rendered_output = None;
                }
                st.phoenix_v18_attachment_work = true;
                if let Some(n) = submit_sync_log_sample(&RAW_CLEAR_LOG_COUNT) {
                    eprintln!(
                        "[PHOENIX-V36.6-RAW-CLEAR] count={n} target={target:?} format={fmt} bytes={raw_len}"
                    );
                }
            }
            GraphicsCommand::PhoenixV368Resolve { dst, src } => {
                self.phoenix_v368_execute_resolve(*dst, *src, ctx.device, memory)?;
                st.phoenix_v18_attachment_work = true;
                if st.target_handle == Some(*dst) {
                    st.rendered_output = None;
                    st.pending_clear = false;
                }
            }
            GraphicsCommand::PhoenixV18AttachmentClear { target, clear } => {
                self.phoenix_v18_execute_clear(*target, *clear, memory)?;
                st.phoenix_v18_attachment_work = true;
            }
            GraphicsCommand::ClearRenderTarget { target, color } => {
                let scope = ctx.list_type == CommandListType::Direct
                    && phoenix_v36_4_display_clear_enabled()
                    && self.command_lists.get(&list).is_some_and(|l| {
                        phoenix_v36_4_clear_scope(&l.commands, command_index, *target)
                    });
                let resource = self
                    .resources
                    .get_mut(target)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                phoenix_v36_4_clear_pixels(resource, *color, scope, &mut ctx.memory_access)?;
                // ClearRenderTargetView names its target independently of OM.
                // Publish only after the whole list has completed successfully.
                if !self.swapchains.is_empty() {
                    st.explicit_clears.insert(*target);
                }
                // A clear of the bound target replaces the frame the
                // execution reports, and it counts as the clear of that
                // bind, so the bind does not clear the target again.
                if st.target_handle == Some(*target) {
                    st.pending_clear = false;
                    let width = resource.desc.width as usize;
                    let mut frame = st.clear_color.repeat(st.viewport.0 * st.viewport.1);
                    Self::copy_rgba_rows(&resource.data, width, &mut frame, st.viewport.0);
                    st.rendered_output = Some((st.viewport, frame));
                }
            }
            GraphicsCommand::CopyBufferRegion {
                dst,
                dst_offset,
                src,
                src_offset,
                num_bytes,
            } => {
                // The handles are re-checked here: a resource may have
                // been destroyed after the list was recorded.
                let bytes =
                    usize::try_from(*num_bytes).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let src_offset =
                    usize::try_from(*src_offset).map_err(|_| GraphicsError::CopyOutOfRange)?;
                // Live guest-backed copies must observe preceding barriers.
                let destination = self
                    .resources
                    .get(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if matches!(&ctx.memory_access, PhoenixV27Memory::Live(_)) {
                    let source = self
                        .resources
                        .get(src)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let read_states = phoenix_v27_copy_source_read_states();
                    if destination.state != ResourceStates::COPY_DEST
                        || source.state.0 & ResourceStates::COPY_SOURCE.0 == 0
                        || source.state.0 & !read_states != 0
                    {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                }
                let mut buf = vec![0u8; bytes];
                {
                    let src_resource = self
                        .resources
                        .get(src)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    Self::read_resource(src_resource, memory, src_offset, &mut buf)?;
                }
                let dst_resource = self
                    .resources
                    .get_mut(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let dst_offset =
                    usize::try_from(*dst_offset).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let end = dst_offset
                    .checked_add(bytes)
                    .filter(|&end| end <= dst_resource.data.len())
                    .ok_or(GraphicsError::CopyOutOfRange)?;
                ctx.memory_access
                    .write_buffer(dst_resource, dst_offset, &buf)?;
                dst_resource.data[dst_offset..end].copy_from_slice(&buf);
            }
            GraphicsCommand::CopyResource { dst, src } => {
                // The handles are re-checked here: a resource may have
                // been destroyed after the list was recorded.
                let dst_resource = self
                    .resources
                    .get(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let src_resource = self
                    .resources
                    .get(src)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let read_states = phoenix_v27_copy_source_read_states();
                if dst_resource.state != ResourceStates::COPY_DEST
                    || src_resource.state.0 & ResourceStates::COPY_SOURCE.0 == 0
                    || src_resource.state.0 & !read_states != 0
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                let mut buf = vec![0u8; dst_resource.data.len()];
                Self::read_resource(src_resource, memory, 0, &mut buf)?;
                let dst_resource = self
                    .resources
                    .get_mut(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                ctx.memory_access.write_buffer(dst_resource, 0, &buf)?;
                dst_resource.data.copy_from_slice(&buf);
                // Copy-only operations are never genuine rendered frames.
                dst_resource.draw_count_since_present = 0;
                // A copy into the bound target replaces the target's
                // contents, so the reported frame shows the copied
                // texels and a later draw composes over them.
                if st.target_handle == Some(*dst)
                    && dst_resource.texture_format == Some(TextureFormat::Rgba8Unorm)
                {
                    st.pending_clear = false;
                    let width = dst_resource.desc.width as usize;
                    let mut frame = st.clear_color.repeat(st.viewport.0 * st.viewport.1);
                    Self::copy_rgba_rows(&dst_resource.data, width, &mut frame, st.viewport.0);
                    st.rendered_output = Some((st.viewport, frame));
                }
            }
            GraphicsCommand::CopyBufferToTextureMip {
                dst,
                dst_mip,
                src,
                src_offset,
                row_pitch,
            } => {
                let dst_res = self
                    .resources
                    .get(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let src_res = self
                    .resources
                    .get(src)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if dst_res.state != ResourceStates::COPY_DEST
                    || src_res.state.0 & ResourceStates::COPY_SOURCE.0 == 0
                {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                let format = dst_res
                    .texture_format
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let (w, h) = (dst_res.desc.width as u32, dst_res.desc.height);
                let (lw, lh) = TextureFormat::level_extent(w, h, *dst_mip);
                let min_row_bytes = match format {
                    TextureFormat::Rgba8Unorm
                    | TextureFormat::R32Uint
                    | TextureFormat::R11G11B10Float
                    | TextureFormat::Rg16Float
                    | TextureFormat::Rg16Unorm
                    | TextureFormat::R32Float
                    | TextureFormat::Rgb10A2Unorm
                    | TextureFormat::Rgb10A2Uint
                    | TextureFormat::Rgba8UnormSrgb
                    | TextureFormat::Rgba8Uint
                    | TextureFormat::Rgba8Snorm
                    | TextureFormat::Rgba8Sint
                    | TextureFormat::Rg16Uint
                    | TextureFormat::Rg16Snorm
                    | TextureFormat::Rg16Sint
                    | TextureFormat::R32Sint => lw as usize * 4,
                    TextureFormat::Rgba16Float
                    | TextureFormat::Rg32Float
                    | TextureFormat::Rgba16Unorm
                    | TextureFormat::Rgba16Uint
                    | TextureFormat::Rgba16Snorm
                    | TextureFormat::Rgba16Sint
                    | TextureFormat::Rg32Uint
                    | TextureFormat::Rg32Sint
                    | TextureFormat::R32FloatX8X24Typeless
                    | TextureFormat::X32TypelessG8X24Uint => lw as usize * 8,
                    TextureFormat::Rgba32Float
                    | TextureFormat::Rgba32Uint
                    | TextureFormat::Rgba32Sint => lw as usize * 16,
                    TextureFormat::Rg8Unorm
                    | TextureFormat::Rg8Uint
                    | TextureFormat::Rg8Snorm
                    | TextureFormat::Rg8Sint
                    | TextureFormat::R16Float
                    | TextureFormat::R16Unorm
                    | TextureFormat::R16Uint
                    | TextureFormat::R16Snorm
                    | TextureFormat::R16Sint => lw as usize * 2,
                    TextureFormat::R8Unorm
                    | TextureFormat::A8Unorm
                    | TextureFormat::R8Uint
                    | TextureFormat::R8Snorm
                    | TextureFormat::R8Sint => lw as usize,
                    TextureFormat::Bc1Unorm => lw.div_ceil(4) as usize * 8,
                    TextureFormat::Bc3Unorm | TextureFormat::Bc7Unorm => {
                        lw.div_ceil(4) as usize * 16
                    }
                };
                let row_count = match format {
                    TextureFormat::Rgba8Unorm
                    | TextureFormat::R32Uint
                    | TextureFormat::R8Unorm
                    | TextureFormat::A8Unorm
                    | TextureFormat::R8Uint
                    | TextureFormat::Rgba16Float
                    | TextureFormat::Rg16Float
                    | TextureFormat::Rg16Unorm
                    | TextureFormat::Rgba32Float
                    | TextureFormat::Rgba32Uint
                    | TextureFormat::Rgba32Sint
                    | TextureFormat::Rgba16Unorm
                    | TextureFormat::Rgba16Uint
                    | TextureFormat::Rgba16Snorm
                    | TextureFormat::Rgba16Sint
                    | TextureFormat::Rg32Uint
                    | TextureFormat::Rg32Sint
                    | TextureFormat::Rgb10A2Unorm
                    | TextureFormat::Rgb10A2Uint
                    | TextureFormat::Rgba8UnormSrgb
                    | TextureFormat::Rgba8Uint
                    | TextureFormat::Rgba8Snorm
                    | TextureFormat::Rgba8Sint
                    | TextureFormat::Rg16Uint
                    | TextureFormat::Rg16Snorm
                    | TextureFormat::Rg16Sint
                    | TextureFormat::R32Sint
                    | TextureFormat::Rg8Unorm
                    | TextureFormat::Rg8Uint
                    | TextureFormat::Rg8Snorm
                    | TextureFormat::Rg8Sint
                    | TextureFormat::R16Float
                    | TextureFormat::R16Unorm
                    | TextureFormat::R16Uint
                    | TextureFormat::R16Snorm
                    | TextureFormat::R16Sint
                    | TextureFormat::R8Snorm
                    | TextureFormat::R8Sint
                    | TextureFormat::Rg32Float
                    | TextureFormat::R32Float
                    | TextureFormat::R11G11B10Float
                    | TextureFormat::R32FloatX8X24Typeless
                    | TextureFormat::X32TypelessG8X24Uint => lh as usize,
                    TextureFormat::Bc1Unorm => lh.div_ceil(4) as usize,
                    TextureFormat::Bc3Unorm | TextureFormat::Bc7Unorm => {
                        lh.div_ceil(4) as usize
                    }
                };
                let row_pitch = *row_pitch as usize;
                if row_pitch < min_row_bytes || row_count == 0 {
                    return Err(GraphicsError::CopyOutOfRange);
                }
                let dst_off = format.level_offset(w, h, *dst_mip);
                let dst_end = dst_off
                    .checked_add(min_row_bytes * row_count)
                    .filter(|&end| end <= dst_res.data.len())
                    .ok_or(GraphicsError::CopyOutOfRange)?;
                let src_base =
                    usize::try_from(*src_offset).map_err(|_| GraphicsError::CopyOutOfRange)?;
                let mut staged = Vec::with_capacity(min_row_bytes * row_count);
                for row in 0..row_count {
                    let off = src_base
                        .checked_add(row * row_pitch)
                        .ok_or(GraphicsError::CopyOutOfRange)?;
                    let mut line = vec![0u8; min_row_bytes];
                    Self::read_resource(src_res, memory, off, &mut line)?;
                    staged.extend_from_slice(&line);
                }
                let dst_res = self
                    .resources
                    .get_mut(dst)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if let Some(&swizzle) = self.swizzle_modes.get(dst) {
                    if *dst_mip != 0
                        || !matches!(
                            format,
                            TextureFormat::Rgba8Unorm
                                | TextureFormat::R8Unorm
                                | TextureFormat::A8Unorm
                        )
                        || dst_res.desc.mip_levels != 1
                        || dst_res.desc.depth_or_array_size != 1
                        || dst_res.guest_backing_addr.is_some()
                    {
                        return Err(GraphicsError::Unsupported("tiled upload subresource"));
                    }
                    let tiled = xenora_texture::tile_from_linear(
                        &staged,
                        xenora_texture::TiledSurfaceDesc {
                            width: lw as usize,
                            height: lh as usize,
                            element: if matches!(
                                format,
                                TextureFormat::R8Unorm | TextureFormat::A8Unorm
                            ) {
                                xenora_texture::ElementLayout::from_bytes(1)
                                    .map_err(|_| GraphicsError::InvalidDescriptor)?
                            } else {
                                xenora_texture::ElementLayout::Bpp4
                            },
                            swizzle,
                            pipe_bank_xor: 0,
                        },
                    )
                    .map_err(|_| GraphicsError::Unsupported("tiled texture upload"))?;
                    if tiled.len() != dst_res.data.len() {
                        return Err(GraphicsError::CopyOutOfRange);
                    }
                    dst_res.data.copy_from_slice(&tiled);
                } else {
                    dst_res.data[dst_off..dst_end].copy_from_slice(&staged);
                }
            }
            GraphicsCommand::DrawAbiGeometry {
                pipeline,
                vertex_buffers,
                constant_buffers,
                vertex_count,
            } => {
                let entry = ctx
                    .rdna2_pipelines_snapshot
                    .get(pipeline)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let abi = entry
                    .abi
                    .as_ref()
                    .ok_or(GraphicsError::Unsupported("pipeline has no explicit ABI"))?;
                let compiled = entry.compiled.as_ref().ok_or(GraphicsError::Unsupported(
                    "pipeline has no compiled program",
                ))?;
                let renderer = ctx.rdna2_geometry_backend.as_ref().ok_or_else(|| {
                    GraphicsError::BackendError(
                        "no explicit-ABI geometry renderer is configured".to_string(),
                    )
                })?;
                let initial_pixels = if !st.pending_clear {
                    st.rendered_output
                        .as_ref()
                        .filter(|(v, _)| *v == st.viewport)
                        .map(|(_, frame)| frame.as_slice())
                } else {
                    None
                };
                let sampled = self.resolve_explicit_abi_sampled(memory, &st.bindings, abi)?;
                let pixels = renderer(&AbiGeometryDraw {
                    msl: &compiled.msl,
                    abi,
                    prepared: compiled.prepared.as_ref(),
                    vertex_buffers,
                    constant_buffers,
                    vertex_count: *vertex_count,
                    instance_count: 1,
                    viewport: st.viewport,
                    clear_color: st.clear_color,
                    initial_pixels,
                    texture: sampled
                        .as_ref()
                        .map(|(fmt, w, h, bytes, hash, _)| TextureView {
                            format: *fmt,
                            width: *w,
                            height: *h,
                            bytes,
                            content_hash: *hash,
                        }),
                    sampler: sampled.as_ref().map(|(_, _, _, _, _, s)| *s),
                })?;
                st.draw_count += 1;
                Self::phoenix_v36_commit_draw_full(
                    &mut self.resources,
                    st.viewport,
                    st.scissor,
                    st.clear_color,
                    st.target_handle,
                    &mut st.rendered_output,
                    &mut st.pending_clear,
                    pixels,
                )?;
            }
            GraphicsCommand::SetDescriptorHeaps { heaps } => {
                let (mut srv_heap, mut sampler_heap) = (None, None);
                for &heap in heaps {
                    match self.descriptor_heap(heap)?.heap_type {
                        DescriptorHeapType::CbvSrvUav => srv_heap = Some(heap.id),
                        DescriptorHeapType::Sampler => sampler_heap = Some(heap.id),
                    }
                }
                // Changing the heaps invalidates tables bound in the old
                // ones; setting the same heaps again keeps them.
                if (srv_heap, sampler_heap) != (st.bindings.srv_heap, st.bindings.sampler_heap) {
                    st.bindings.clear_tables();
                }
                st.bindings.srv_heap = srv_heap;
                st.bindings.sampler_heap = sampler_heap;
            }
            GraphicsCommand::SetGraphicsRootSignature { root_signature } => {
                let layout = self
                    .root_signatures
                    .get(root_signature)
                    .ok_or(GraphicsError::InvalidDescriptor)?
                    .clone();
                // Static sampler records were validated at creation and stay in
                // the model; a draw that never references one is unaffected.
                if layout.device != ctx.device {
                    return Err(GraphicsError::Unsupported(
                        "root signature belongs to another device",
                    ));
                }
                // Console COM layouts preserve equivalent bindings. The
                // authored texture ABI invalidates tables on identity change.
                if !st
                    .bindings
                    .root_signature
                    .as_ref()
                    .is_some_and(|(handle, bound)| {
                        handle == root_signature
                            || (layout.preserve_equal_com_layout && bound == &layout)
                    })
                {
                    st.bindings.clear_root_bindings();
                }
                st.bindings.root_signature = Some((*root_signature, layout));
            }
            GraphicsCommand::SetGraphicsRootDescriptorTable {
                root_parameter_index,
                base,
            } => {
                let (_, layout) = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let parameter = layout
                    .model
                    .parameters
                    .get(*root_parameter_index as usize)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let Binding::Table(ranges) = &parameter.binding else {
                    return Err(GraphicsError::InvalidDescriptor);
                };
                // The codec rejects empty and mixed-kind tables at creation
                // (root_signature_codec.rs), so the first range decides the
                // heap type; the guard keeps a directly constructed model
                // from panicking here instead of failing closed.
                let Some(first_range) = ranges.first() else {
                    return Err(GraphicsError::InvalidDescriptor);
                };
                let sampler_table = first_range.kind == 3;
                let bound_heap = if sampler_table {
                    st.bindings.sampler_heap
                } else {
                    st.bindings.srv_heap
                };
                // The base must name an aligned slot of the bound heap of
                // the table's type, and every descriptor in every range
                // must fit that heap. Descriptor contents are read at the
                // draw so destroying or rewriting a slot is observed then.
                // Console guests pass the guest-address form of the base
                // (see `decode_root_table_base`); the canonical GPU form is
                // what gets stored, so draw-time resolution decodes it in
                // the one space it expects.
                let (heap_id, index, canonical_base) = self
                    .decode_root_table_base(base.0)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if bound_heap != Some(heap_id) {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let heap = self
                    .descriptor_heaps
                    .get(&heap_id)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                if heap.device != ctx.device || layout.device != ctx.device {
                    return Err(GraphicsError::Unsupported(
                        "descriptor binding belongs to another device",
                    ));
                }
                Self::validate_table_capacity(ranges, index, heap.slots.len())?;
                // Filled descriptors must still view a live resource at bind
                // time; a stale slot faults here instead of at the GPU.
                self.check_table_descriptors_live(heap, ranges, index)?;
                if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                    // First 1024 binds log as before; past the cap, log only
                    // wrap transitions (index below the last traced/sampled
                    // index) and every 216th bind, so bind progression past
                    // ~present 1007 stays visible without flooding. Diagnostic
                    // only: no effect on the bind itself below.
                    static TABLE_BIND_TRACE: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(0);
                    static TABLE_BIND_LAST_INDEX: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(usize::MAX);
                    static TABLE_BIND_WRAP_COUNT: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(0);
                    let bind =
                        TABLE_BIND_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    let prev = TABLE_BIND_LAST_INDEX.load(std::sync::atomic::Ordering::Relaxed);
                    let is_wrap =
                        prev != usize::MAX && table_bind_wrap_detected(prev, index);
                    if is_wrap {
                        let wraps =
                            TABLE_BIND_WRAP_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                + 1;
                        eprintln!(
                            "[PHOENIX-V44-TABLE-BIND-WRAP] bind={bind} from={prev} to={index} wraps={wraps}"
                        );
                    }
                    let sampled = bind % 216 == 0;
                    if bind <= 1024 || sampled {
                        eprintln!(
                            "[PHOENIX-V44-TABLE-BIND] parameter={} raw={:#x} heap={heap_id} index={index} canonical={canonical_base:?} ranges={}",
                            *root_parameter_index as usize,
                            base.0,
                            ranges.len()
                        );
                    }
                    if is_wrap || bind <= 1024 || sampled {
                        TABLE_BIND_LAST_INDEX.store(index, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                let parameter = *root_parameter_index as usize;
                st.bindings.tables[parameter] = Some(canonical_base);
                st.bindings.table_revisions[parameter] = Some(heap.revision);
            }
            GraphicsCommand::SetGraphicsRoot32BitConstants {
                root_parameter_index,
                dest_offset,
                values,
            } => {
                let (_, layout) = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let parameter = layout
                    .model
                    .parameters
                    .get(*root_parameter_index as usize)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let Binding::Constants { count, .. } = parameter.binding else {
                    return Err(GraphicsError::InvalidDescriptor);
                };
                let end = dest_offset
                    .checked_add(values.len() as u32)
                    .filter(|&end| end <= count)
                    .ok_or(GraphicsError::InvalidDescriptor)?;
                let _ = end;
                let slot = st
                    .bindings
                    .root_constants
                    .entry(*root_parameter_index as usize)
                    .or_insert_with(|| vec![0u32; count as usize]);
                let start = *dest_offset as usize;
                slot[start..start + values.len()].copy_from_slice(values);
                st.bindings
                    .phoenix_v44_written
                    .entry(*root_parameter_index as usize)
                    .or_default()
                    .extend(*dest_offset..end);
            }
            GraphicsCommand::DrawIndexedInstanced {
                index_count_per_instance,
                instance_count,
                start_index_location,
                base_vertex_location,
                start_instance_location,
            } => {
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|e| e.phoenix_v44.is_some())
                    .cloned()
                {
                    if *instance_count == 0 || *index_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V44 instance subset"));
                    }
                    // Triangle strips pass their raw index count to
                    // staging, which expands it; lists keep the
                    // complete-triangle truncation.
                    let count = if st.primitive_topology == 5 {
                        *index_count_per_instance
                    } else {
                        *index_count_per_instance / 3 * 3
                    };
                    match &mut ctx.memory_access {
                        PhoenixV27Memory::Live(m) => self.phoenix_v44_draw_explicit(
                            st,
                            &entry,
                            m,
                            ctx.device,
                            count,
                            0,
                            Some((*start_index_location, *base_vertex_location)),
                        )?,
                        PhoenixV27Memory::ReadOnly(m) => self.phoenix_v44_draw_explicit_ro(
                            st,
                            &entry,
                            m,
                            ctx.device,
                            count,
                            0,
                            Some((*start_index_location, *base_vertex_location)),
                        )?,
                    }
                    return Ok(true);
                }
                if st.additional[0].is_some()
                    && !st
                        .active_rdna2_pipeline
                        .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                        .is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    if let Some(n) = submit_sync_log_sample(&MRT_DRAW_DROP_LOG_COUNT) {
                        eprintln!("[PHOENIX-MRT-DRAW-DROP] count={n} no matching native pipeline");
                    }
                    return Ok(true);
                }
                if (st.depth_target.is_some()
                    || st
                        .target_handle
                        .is_some_and(|h| self.phoenix_v16_msaa.contains_key(&h)))
                    && !st
                        .active_rdna2_pipeline
                        .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                        .is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    // The list's pipeline was recorded but never translated to
                    // a native one (its bind is dropped at the service
                    // boundary). Drop the draw, as larp drops draws against
                    // uncompiled pipelines, instead of faulting the guest.
                    if let Some(n) = submit_sync_log_sample(&DRAW_DROP_LOG_COUNT) {
                        eprintln!(
                            "[PHOENIX-V36.8-DRAW-DROP] count={n} depth={} pipeline={:?} reason=untranslated",
                            st.depth_target.is_some(),
                            st.active_rdna2_pipeline
                        );
                    }
                    return Ok(true);
                }
                // Non-V44 executors below draw triangle lists only. A
                // longer strip reaching them must fail loudly instead
                // of being recorded with the wrong triangle order; a
                // null-instance or <3-index draw still draws nothing,
                // and a 3-index strip is the one list triangle.
                if st.primitive_topology == 5
                    && *instance_count != 0
                    && *index_count_per_instance > 3
                {
                    return Err(GraphicsError::Unsupported(
                        "triangle-strip indexed draws are not expanded outside V44",
                    ));
                }
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|p| p.phoenix_v36_graphics.is_some())
                    .cloned()
                {
                    if *instance_count == 0 || *index_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V36 instance ABI"));
                    }
                    let count = *index_count_per_instance / 3 * 3;
                    if count > 65_535 {
                        return Err(GraphicsError::Unsupported("V36 bounded index count"));
                    }
                    let (handle, offset, format) = st
                        .index_buffer
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let res = self
                        .resources
                        .get(&handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    if res.device != ctx.device
                        || res.desc.dimension != ResourceDimension::Buffer
                        || st.target_handle == Some(handle)
                        || (res.state.0 != 0
                            && (res.state.0 & !READ_STATES != 0
                                || res.state.0 & ResourceStates::INDEX_BUFFER.0 == 0))
                    {
                        return Err(GraphicsError::ResourceLifetimeViolation);
                    }
                    let mut indices = Vec::with_capacity(count as usize);
                    for tri in 0..count / 3 {
                        let first = start_index_location
                            .checked_add(tri * 3)
                            .ok_or(GraphicsError::IndexOutOfRange)?;
                        for v in Self::resolve_triangle_indices(
                            memory,
                            (res, offset, format),
                            (first, *base_vertex_location),
                        )? {
                            indices.push(
                                u32::try_from(v).map_err(|_| GraphicsError::IndexOutOfRange)?,
                            );
                        }
                    }
                    self.phoenix_v36_draw_pulling(
                        st,
                        &entry,
                        memory,
                        ctx.device,
                        count,
                        0,
                        Some(&indices),
                    )?;
                    return Ok(true);
                }

                if *instance_count > 1 || *start_instance_location != 0 {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                // A triangle list: every complete group of three indices
                // from the start index is one triangle, drawn in order,
                // and a trailing partial triangle is discarded. Fewer
                // than three indices, or no instance, draws nothing.
                if *index_count_per_instance < 3 || *instance_count == 0 {
                    return Ok(true);
                }
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|e| e.abi.is_some())
                {
                    let abi = entry.abi.as_ref().unwrap();
                    let compiled = entry.compiled.as_ref().ok_or(GraphicsError::Unsupported(
                        "pipeline has no compiled program",
                    ))?;
                    let renderer = ctx.rdna2_geometry_backend.as_ref().ok_or_else(|| {
                        GraphicsError::BackendError(
                            "no explicit-ABI geometry renderer is configured".to_string(),
                        )
                    })?;
                    if abi.vertex_buffers.len() != 1 || abi.vertex_buffers[0].slot != 0 {
                        return Err(GraphicsError::Unsupported(
                            "ordinary indexed draw requires single slot-0 vertex buffer ABI",
                        ));
                    }
                    let vb_stride = abi.vertex_buffers[0].stride as usize;
                    if st.vertex_stride < vb_stride {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let (index_handle, index_offset, format) = st
                        .index_buffer
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let index_resource = self
                        .resources
                        .get(&index_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let vertex_handle = st
                        .vertex_resource
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let vertex_res = self
                        .resources
                        .get(&vertex_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let device = ctx.device;
                    if st.target_handle == Some(vertex_handle)
                        || st.target_handle == Some(index_handle)
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    if index_resource.device != device
                        || vertex_res.device != device
                        || self.queues[&queue].device != device
                    {
                        return Err(GraphicsError::Unsupported(
                            "indexed input belongs to another device",
                        ));
                    }
                    let triangle_count = *index_count_per_instance / 3;
                    let draw_vertices = triangle_count * 3;
                    let mut gathered =
                        Vec::with_capacity(draw_vertices as usize * st.vertex_stride);
                    let mut one_vertex = vec![0u8; st.vertex_stride];
                    for triangle in 0..triangle_count {
                        let first = start_index_location
                            .checked_add(triangle * 3)
                            .ok_or(GraphicsError::IndexOutOfRange)?;
                        let indices = Self::resolve_triangle_indices(
                            memory,
                            (index_resource, index_offset, format),
                            (first, *base_vertex_location),
                        )?;
                        for idx in indices {
                            let v_off = idx
                                .checked_mul(st.vertex_stride)
                                .and_then(|b| b.checked_add(st.vertex_offset))
                                .ok_or(GraphicsError::IndexOutOfRange)?;
                            Self::read_resource(vertex_res, memory, v_off, &mut one_vertex)?;
                            gathered.extend_from_slice(&one_vertex);
                        }
                    }
                    let constant_buffers = if entry.phoenix_v27_roots.is_some() {
                        self.phoenix_v27_draw_constants(list, command_index, entry, memory)?
                    } else {
                        self.resolve_explicit_abi_constants(
                            memory,
                            &st.bindings,
                            device,
                            &abi.constant_buffers,
                        )?
                    };
                    let vertex_buffers = [AbiBufferStream {
                        slot: 0,
                        bytes: gathered,
                    }];
                    let initial_pixels = if !st.pending_clear {
                        st.rendered_output
                            .as_ref()
                            .filter(|(v, _)| *v == st.viewport)
                            .map(|(_, frame)| frame.as_slice())
                    } else {
                        None
                    };
                    let sampled = self.resolve_explicit_abi_sampled(memory, &st.bindings, abi)?;
                    let pixels = renderer(&AbiGeometryDraw {
                        msl: &compiled.msl,
                        abi,
                        prepared: compiled.prepared.as_ref(),
                        vertex_buffers: &vertex_buffers,
                        constant_buffers: &constant_buffers,
                        vertex_count: draw_vertices,
                        instance_count: *instance_count,
                        viewport: st.viewport,
                        clear_color: st.clear_color,
                        initial_pixels,
                        texture: sampled
                            .as_ref()
                            .map(|(fmt, w, h, bytes, hash, _)| TextureView {
                                format: *fmt,
                                width: *w,
                                height: *h,
                                bytes,
                                content_hash: *hash,
                            }),
                        sampler: sampled.as_ref().map(|(_, _, _, _, _, s)| *s),
                    })?;
                    st.draw_count += 1;
                    Self::phoenix_v36_commit_draw_full(
                        &mut self.resources,
                        st.viewport,
                        st.scissor,
                        st.clear_color,
                        st.target_handle,
                        &mut st.rendered_output,
                        &mut st.pending_clear,
                        pixels,
                    )?;
                    return Ok(true);
                }
                let (index_handle, index_offset, format) = st
                    .index_buffer
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let index_resource = self
                    .resources
                    .get(&index_handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let vertex_handle = st
                    .vertex_resource
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let vertex_res = self
                    .resources
                    .get(&vertex_handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                let textured = st
                    .bindings
                    .root_signature
                    .as_ref()
                    .map(|(_, signature)| signature)
                    .filter(|signature| signature.srv.is_some() && signature.sampler.is_some());
                let min_stride = if textured.is_some() { 32 } else { 16 };
                if st.vertex_stride < min_stride
                    || st.target_handle == Some(vertex_handle)
                    || st.target_handle == Some(index_handle)
                {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let device = ctx.device;
                if index_resource.device != device
                    || vertex_res.device != device
                    || self.queues[&queue].device != device
                {
                    return Err(GraphicsError::Unsupported(
                        "indexed input belongs to another device",
                    ));
                }
                if let Some(signature) = textured {
                    self.validate_sampled_texture_binding(
                        &st.bindings,
                        signature,
                        device,
                        st.target_handle,
                    )?;
                }
                let vertex_view = (st.vertex_resource, st.vertex_offset, st.vertex_stride);
                let triangle_count = *index_count_per_instance / 3;
                let index_range = |triangle: u32| {
                    start_index_location
                        .checked_add(triangle * 3)
                        .map(|first| (first, *base_vertex_location))
                        .ok_or(GraphicsError::IndexOutOfRange)
                };
                let (last_start, _) = index_range(triangle_count - 1)?;
                let end = (last_start as usize)
                    .checked_mul(format.size())
                    .and_then(|bytes| bytes.checked_add(index_offset))
                    .and_then(|bytes| bytes.checked_add(3 * format.size()))
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                if end > index_resource.data.len() {
                    return Err(GraphicsError::IndexOutOfRange);
                }

                // Preflight all complete indices and vertex records before
                // drawing, without allocating one entry per triangle. The
                // bound target cannot alias any source used by this draw.
                for triangle in 0..triangle_count {
                    let range = index_range(triangle)?;
                    let view = (index_resource, index_offset, format);
                    if textured.is_some() {
                        let indices = Self::resolve_triangle_indices(memory, view, range)?;
                        self.preflight_textured_vertices(
                            memory,
                            vertex_view,
                            indices,
                            ctx.textured_renderer.is_none()
                                && backend_id != GraphicsBackendId::MetalNative,
                        )?;
                    } else {
                        let positions =
                            self.fetch_indexed_positions(memory, vertex_view, view, range)?;
                        if positions.iter().flatten().any(|value| !value.is_finite()) {
                            return Err(GraphicsError::InvalidDescriptor);
                        }
                    }
                }
                st.draw_count += 1;
                for triangle in 0..triangle_count {
                    let index_resource = self
                        .resources
                        .get(&index_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let view = (index_resource, index_offset, format);
                    let range = index_range(triangle)?;
                    let (pixels, coverage) = if let Some(root_signature) = textured {
                        let indices = Self::resolve_triangle_indices(memory, view, range)?;
                        let custom_msl = st
                            .active_rdna2_pipeline
                            .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                            .and_then(|p| p.compiled.as_ref())
                            .filter(|_| ctx.rdna2_backend.is_some())
                            .map(|c| (&*c.msl, ctx.rdna2_backend.as_ref().unwrap()));
                        self.textured_draw_with_pipeline(
                            memory,
                            &st.bindings,
                            root_signature,
                            vertex_view,
                            indices,
                            (st.viewport, st.clear_color),
                            (ctx.textured_renderer, backend_id),
                            custom_msl,
                        )?
                    } else {
                        let vertices =
                            self.fetch_indexed_positions(memory, vertex_view, view, range)?;
                        let coverage = Self::triangle_coverage(&vertices, st.viewport)?;
                        let custom_msl = st
                            .active_rdna2_pipeline
                            .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                            .and_then(|p| p.compiled.as_ref())
                            .filter(|_| ctx.rdna2_backend.is_some())
                            .map(|c| (&*c.msl, ctx.rdna2_backend.as_ref().unwrap()));
                        let mut pixels = if let Some((msl, r)) = custom_msl {
                            r(&Rdna2Draw {
                                msl,
                                positions: vertices,
                                texcoords: None,
                                viewport: st.viewport,
                                clear_color: st.clear_color,
                                texture: None,
                                sampler: None,
                            })?
                        } else if let Some(renderer) = ctx.backend_renderer {
                            renderer(&vertices, st.viewport, st.clear_color)?
                        } else if backend_id == GraphicsBackendId::MetalNative {
                            return Err(GraphicsError::NativeMetalRequired);
                        } else {
                            Self::execute_software_reference_draw(
                                &vertices,
                                st.viewport,
                                st.clear_color,
                            )?
                        };
                        if let Some(tint) = st.bindings.root_constant_tint() {
                            for (i, covered) in coverage.iter().enumerate() {
                                if *covered {
                                    let off = i * 4;
                                    pixels[off..off + 4].copy_from_slice(&tint);
                                }
                            }
                        }
                        (pixels, coverage)
                    };
                    Self::phoenix_v36_commit_draw(
                        &mut self.resources,
                        st.viewport,
                        st.scissor,
                        st.clear_color,
                        st.target_handle,
                        &mut st.rendered_output,
                        &mut st.pending_clear,
                        &pixels,
                        &coverage,
                    )?;
                }
            }
            GraphicsCommand::DrawInstanced {
                vertex_count_per_instance,
                instance_count,
                start_vertex_location,
                start_instance_location,
            } => {
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|e| e.phoenix_v44.is_some())
                    .cloned()
                {
                    if *instance_count == 0 || *vertex_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V44 instance subset"));
                    }
                    // Triangle strips pass their raw vertex count to
                    // staging, which expands it; lists keep the
                    // complete-triangle truncation.
                    let count = if st.primitive_topology == 5 {
                        *vertex_count_per_instance
                    } else {
                        *vertex_count_per_instance / 3 * 3
                    };
                    match &mut ctx.memory_access {
                        PhoenixV27Memory::Live(m) => self.phoenix_v44_draw_explicit(
                            st,
                            &entry,
                            m,
                            ctx.device,
                            count,
                            *start_vertex_location,
                            None,
                        )?,
                        PhoenixV27Memory::ReadOnly(m) => self.phoenix_v44_draw_explicit_ro(
                            st,
                            &entry,
                            m,
                            ctx.device,
                            count,
                            *start_vertex_location,
                            None,
                        )?,
                    }
                    return Ok(true);
                }
                if st.additional[0].is_some()
                    && !st
                        .active_rdna2_pipeline
                        .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                        .is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    if let Some(n) = submit_sync_log_sample(&MRT_DRAW_DROP_LOG_COUNT) {
                        eprintln!("[PHOENIX-MRT-DRAW-DROP] count={n} no matching native pipeline");
                    }
                    return Ok(true);
                }
                if (st.depth_target.is_some()
                    || st
                        .target_handle
                        .is_some_and(|h| self.phoenix_v16_msaa.contains_key(&h)))
                    && !st
                        .active_rdna2_pipeline
                        .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                        .is_some_and(|e| e.phoenix_v36_graphics.is_some())
                {
                    // The list's pipeline was recorded but never translated to
                    // a native one (its bind is dropped at the service
                    // boundary). Drop the draw, as larp drops draws against
                    // uncompiled pipelines, instead of faulting the guest.
                    if let Some(n) = submit_sync_log_sample(&DRAW_DROP_LOG_COUNT) {
                        eprintln!(
                            "[PHOENIX-V36.8-DRAW-DROP] count={n} depth={} pipeline={:?} reason=untranslated",
                            st.depth_target.is_some(),
                            st.active_rdna2_pipeline
                        );
                    }
                    return Ok(true);
                }
                // Non-V44 executors below draw triangle lists only. A
                // longer strip reaching them must fail loudly instead
                // of being recorded with the wrong triangle order; a
                // null-instance or <3-vertex draw still draws nothing,
                // and a 3-vertex strip is the one list triangle.
                if st.primitive_topology == 5
                    && *instance_count != 0
                    && *vertex_count_per_instance > 3
                {
                    return Err(GraphicsError::Unsupported(
                        "triangle-strip draws are not expanded outside V44",
                    ));
                }
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|p| p.phoenix_v36_graphics.is_some())
                    .cloned()
                {
                    if *instance_count == 0 || *vertex_count_per_instance < 3 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported("V36 instance ABI"));
                    }
                    let count = *vertex_count_per_instance / 3 * 3;
                    if count > 65_535 {
                        return Err(GraphicsError::Unsupported("V36 bounded vertex count"));
                    }
                    self.phoenix_v36_draw_pulling(
                        st,
                        &entry,
                        memory,
                        ctx.device,
                        count,
                        *start_vertex_location,
                        None,
                    )?;
                    return Ok(true);
                }

                if let Some((_, root_signature)) =
                    st.bindings
                        .root_signature
                        .as_ref()
                        .filter(|(_, signature)| {
                            signature.srv.is_some()
                                && signature.sampler.is_some()
                                && !st
                                    .active_rdna2_pipeline
                                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                                    .is_some_and(|e| e.phoenix_v27_roots.is_some())
                        })
                {
                    // A textured triangle list: every complete triangle
                    // from the start vertex is drawn in order, and a
                    // trailing partial triangle is discarded. Fewer than
                    // three vertices, or no instance, draws nothing.
                    if *vertex_count_per_instance < 3 || *instance_count == 0 {
                        return Ok(true);
                    }
                    if *instance_count != 1 || *start_instance_location != 0 {
                        return Err(GraphicsError::Unsupported(
                            "textured draw other than one instance",
                        ));
                    }
                    let vertex_handle = st
                        .vertex_resource
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let vertex_res = self
                        .resources
                        .get(&vertex_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let device = ctx.device;
                    if st.vertex_stride < 32 || st.target_handle == Some(vertex_handle) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    if vertex_res.device != device || self.queues[&queue].device != device {
                        return Err(GraphicsError::Unsupported(
                            "textured vertex buffer belongs to another device",
                        ));
                    }
                    self.validate_sampled_texture_binding(
                        &st.bindings,
                        root_signature,
                        device,
                        st.target_handle,
                    )?;
                    let triangle_count = *vertex_count_per_instance / 3;
                    let first = u64::from(*start_vertex_location);
                    let last = first + u64::from(triangle_count) * 3 - 1;
                    let end = usize::try_from(last)
                        .ok()
                        .and_then(|index| index.checked_mul(st.vertex_stride))
                        .and_then(|bytes| bytes.checked_add(st.vertex_offset))
                        .and_then(|bytes| bytes.checked_add(32))
                        .ok_or(GraphicsError::IndexOutOfRange)?;
                    if end > vertex_res.data.len() {
                        return Err(GraphicsError::IndexOutOfRange);
                    }
                    let indices_for = |triangle: u32| {
                        let first = first + u64::from(triangle) * 3;
                        [first as usize, (first + 1) as usize, (first + 2) as usize]
                    };
                    let vertex_view = (st.vertex_resource, st.vertex_offset, st.vertex_stride);
                    // Check every complete vertex before the first backend call.
                    for triangle in 0..triangle_count {
                        self.preflight_textured_vertices(
                            memory,
                            vertex_view,
                            indices_for(triangle),
                            ctx.textured_renderer.is_none()
                                && backend_id != GraphicsBackendId::MetalNative,
                        )?;
                    }
                    st.draw_count += 1;
                    for triangle in 0..triangle_count {
                        let custom_msl = st
                            .active_rdna2_pipeline
                            .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                            .and_then(|p| p.compiled.as_ref())
                            .filter(|_| ctx.rdna2_backend.is_some())
                            .map(|c| (&*c.msl, ctx.rdna2_backend.as_ref().unwrap()));
                        let (pixels, coverage) = self.textured_draw_with_pipeline(
                            memory,
                            &st.bindings,
                            root_signature,
                            vertex_view,
                            indices_for(triangle),
                            (st.viewport, st.clear_color),
                            (ctx.textured_renderer, backend_id),
                            custom_msl,
                        )?;
                        Self::phoenix_v36_commit_draw(
                            &mut self.resources,
                            st.viewport,
                            st.scissor,
                            st.clear_color,
                            st.target_handle,
                            &mut st.rendered_output,
                            &mut st.pending_clear,
                            &pixels,
                            &coverage,
                        )?;
                    }
                    return Ok(true);
                }
                // Zero instances, or fewer vertices than one triangle,
                // draw nothing. The flat path draws a triangle list: it
                // starts at the start vertex, reads every vertex with the
                // bound view's stride and draws each complete triangle
                // once, in order. A trailing partial triangle is
                // discarded.
                if *vertex_count_per_instance < 3 || *instance_count == 0 {
                    return Ok(true);
                }
                if let Some(entry) = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .filter(|e| e.abi.is_some())
                {
                    let abi = entry.abi.as_ref().unwrap();
                    let compiled = entry.compiled.as_ref().ok_or(GraphicsError::Unsupported(
                        "pipeline has no compiled program",
                    ))?;
                    let renderer = ctx.rdna2_geometry_backend.as_ref().ok_or_else(|| {
                        GraphicsError::BackendError(
                            "no explicit-ABI geometry renderer is configured".to_string(),
                        )
                    })?;
                    if abi.vertex_buffers.len() != 1 || abi.vertex_buffers[0].slot != 0 {
                        return Err(GraphicsError::Unsupported(
                            "ordinary draw requires single slot-0 vertex buffer ABI",
                        ));
                    }
                    let vb_stride = abi.vertex_buffers[0].stride as usize;
                    if st.vertex_stride < vb_stride {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let v_res_handle = st
                        .vertex_resource
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    if st.target_handle == Some(v_res_handle) {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                    let v_res = self
                        .resources
                        .get(&v_res_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    let device = ctx.device;
                    if v_res.device != device || self.queues[&queue].device != device {
                        return Err(GraphicsError::Unsupported(
                            "vertex buffer belongs to another device",
                        ));
                    }
                    let triangle_count = *vertex_count_per_instance / 3;
                    let draw_vertices = triangle_count * 3;
                    let start_off = usize::try_from(*start_vertex_location)
                        .ok()
                        .and_then(|idx| idx.checked_mul(st.vertex_stride))
                        .and_then(|b| b.checked_add(st.vertex_offset))
                        .ok_or(GraphicsError::IndexOutOfRange)?;
                    let byte_len = (draw_vertices as usize)
                        .checked_mul(st.vertex_stride)
                        .ok_or(GraphicsError::IndexOutOfRange)?;
                    let mut vertex_bytes = vec![0u8; byte_len];
                    Self::read_resource(v_res, memory, start_off, &mut vertex_bytes)?;
                    let constant_buffers = if entry.phoenix_v27_roots.is_some() {
                        self.phoenix_v27_draw_constants(list, command_index, entry, memory)?
                    } else {
                        self.resolve_explicit_abi_constants(
                            memory,
                            &st.bindings,
                            device,
                            &abi.constant_buffers,
                        )?
                    };
                    let vertex_buffers = [AbiBufferStream {
                        slot: 0,
                        bytes: vertex_bytes,
                    }];
                    let initial_pixels = if !st.pending_clear {
                        st.rendered_output
                            .as_ref()
                            .filter(|(v, _)| *v == st.viewport)
                            .map(|(_, frame)| frame.as_slice())
                    } else {
                        None
                    };
                    let sampled = self.resolve_explicit_abi_sampled(memory, &st.bindings, abi)?;
                    let pixels = renderer(&AbiGeometryDraw {
                        msl: &compiled.msl,
                        abi,
                        prepared: compiled.prepared.as_ref(),
                        vertex_buffers: &vertex_buffers,
                        constant_buffers: &constant_buffers,
                        vertex_count: draw_vertices,
                        instance_count: *instance_count,
                        viewport: st.viewport,
                        clear_color: st.clear_color,
                        initial_pixels,
                        texture: sampled
                            .as_ref()
                            .map(|(fmt, w, h, bytes, hash, _)| TextureView {
                                format: *fmt,
                                width: *w,
                                height: *h,
                                bytes,
                                content_hash: *hash,
                            }),
                        sampler: sampled.as_ref().map(|(_, _, _, _, _, s)| *s),
                    })?;
                    st.draw_count += 1;
                    Self::phoenix_v36_commit_draw_full(
                        &mut self.resources,
                        st.viewport,
                        st.scissor,
                        st.clear_color,
                        st.target_handle,
                        &mut st.rendered_output,
                        &mut st.pending_clear,
                        pixels,
                    )?;
                    return Ok(true);
                }
                // The bounded flat pipeline has no per-instance inputs or
                // instance-dependent shader behavior. Its opaque writes
                // compose identically for every positive count, so render
                // the list once regardless of the count or start instance.
                st.draw_count += 1;
                let v_res_handle = st
                    .vertex_resource
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                // A target write must not change the preflighted vertices.
                if st.target_handle == Some(v_res_handle) {
                    return Err(GraphicsError::InvalidDescriptor);
                }
                let v_res = self
                    .resources
                    .get(&v_res_handle)
                    .ok_or(GraphicsError::InvalidResourceHandle)?;
                if v_res.device != ctx.device || v_res.device != self.queues[&queue].device {
                    return Err(GraphicsError::Unsupported(
                        "vertex buffer belongs to another device",
                    ));
                }
                if st.vertex_stride < 16 {
                    return Err(GraphicsError::InvalidDescriptor);
                }

                let custom_msl = st
                    .active_rdna2_pipeline
                    .and_then(|h| ctx.rdna2_pipelines_snapshot.get(&h))
                    .and_then(|p| p.compiled.as_ref())
                    .filter(|_| ctx.rdna2_backend.is_some())
                    .map(|c| (&*c.msl, ctx.rdna2_backend.as_ref().unwrap()));
                // The native backend needs its renderer. Without one the
                // draw cannot run at all, so that error is reported
                // before the vertices are read.
                if ctx.backend_renderer.is_none()
                    && custom_msl.is_none()
                    && backend_id == GraphicsBackendId::MetalNative
                {
                    return Err(GraphicsError::NativeMetalRequired);
                }

                // Validate the entire complete-vertex range before changing the target.
                let triangle_count = *vertex_count_per_instance / 3;
                // Copy the bound strides into locals: the closure below
                // must not hold a borrow of the list state across a commit.
                let vertex_stride = st.vertex_stride;
                let vertex_offset = st.vertex_offset;
                let vertex_address = |index: u64| {
                    usize::try_from(index)
                        .ok()
                        .and_then(|index| index.checked_mul(vertex_stride))
                        .and_then(|bytes| bytes.checked_add(vertex_offset))
                        .ok_or(GraphicsError::IndexOutOfRange)
                };
                let first = u64::from(*start_vertex_location);
                let last = first + u64::from(triangle_count) * 3 - 1;
                let end = vertex_address(last)?
                    .checked_add(16)
                    .ok_or(GraphicsError::IndexOutOfRange)?;
                if end > v_res.data.len() {
                    return Err(GraphicsError::IndexOutOfRange);
                }
                // Reject unreadable or non-finite positions before any triangle renders.
                let mut raw = [0u8; 16];
                for index in first..=last {
                    Self::read_resource(v_res, memory, vertex_address(index)?, &mut raw)?;
                    if raw
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|bytes| !f32::from_le_bytes(*bytes).is_finite())
                    {
                        return Err(GraphicsError::InvalidDescriptor);
                    }
                }

                for triangle in 0..triangle_count {
                    let v_res = self
                        .resources
                        .get(&v_res_handle)
                        .ok_or(GraphicsError::InvalidResourceHandle)?;
                    // Three float4 positions, one vertex per stride step
                    // from the start vertex, inside the resource whether
                    // it is backed by guest memory or by its own bytes.
                    let mut vertices = [[0.0f32; 4]; 3];
                    for (corner, row) in vertices.iter_mut().enumerate() {
                        let index = first + u64::from(triangle) * 3 + corner as u64;
                        let at = vertex_address(index)?;
                        let mut raw = [0u8; 16];
                        Self::read_resource(v_res, memory, at, &mut raw)?;
                        for (value, bytes) in row.iter_mut().zip(raw.as_chunks::<4>().0) {
                            *value = f32::from_le_bytes(*bytes);
                        }
                    }

                    let coverage = Self::triangle_coverage(&vertices, st.viewport)?;
                    let mut pixels = if let Some((msl, r)) = custom_msl {
                        r(&Rdna2Draw {
                            msl,
                            positions: vertices,
                            texcoords: None,
                            viewport: st.viewport,
                            clear_color: st.clear_color,
                            texture: None,
                            sampler: None,
                        })?
                    } else if let Some(renderer) = ctx.backend_renderer {
                        renderer(&vertices, st.viewport, st.clear_color)?
                    } else {
                        Self::execute_software_reference_draw(
                            &vertices,
                            st.viewport,
                            st.clear_color,
                        )?
                    };
                    if let Some(tint) = st.bindings.root_constant_tint() {
                        for (i, covered) in coverage.iter().enumerate() {
                            if *covered {
                                let off = i * 4;
                                pixels[off..off + 4].copy_from_slice(&tint);
                            }
                        }
                    }
                    Self::phoenix_v36_commit_draw(
                        &mut self.resources,
                        st.viewport,
                        st.scissor,
                        st.clear_color,
                        st.target_handle,
                        &mut st.rendered_output,
                        &mut st.pending_clear,
                        &pixels,
                        &coverage,
                    )?;
                }
            }
            // The `Copy`-payload state-bind and barrier variants are
            // applied by `phoenix_v36_apply_command_at` and never reach
            // this clone path; every other variant is matched above.
            _ => {
                return Err(GraphicsError::Unsupported(
                    "state-bind command reached clone apply path",
                ));
            }
        }
        Ok(true)
    }

    /// Compose one completed backend draw into the executing list's frame and
    /// the bound render target. Extracted from the historical `commit_draw!`
    /// macro; behavior is unchanged.
    #[allow(clippy::too_many_arguments)]
    fn phoenix_v36_commit_draw(
        resources: &mut HashMap<GraphicsHandle, GraphicsResource>,
        viewport: (usize, usize),
        scissor: Option<(i32, i32, i32, i32)>,
        clear_color: [u8; 4],
        target_handle: Option<GraphicsHandle>,
        rendered_output: &mut Option<((usize, usize), Vec<u8>)>,
        pending_clear: &mut bool,
        pixels: &[u8],
        coverage: &[bool],
    ) -> Result<(), GraphicsError> {
        Self::phoenix_v36_commit_draw_inner(
            resources,
            viewport,
            scissor,
            clear_color,
            target_handle,
            rendered_output,
            pending_clear,
            std::borrow::Cow::Borrowed(pixels),
            Some(coverage),
        )
    }

    /// `phoenix_v36_commit_draw` for backend draws that covered the whole
    /// viewport. Taking no mask spares the caller a viewport-sized
    /// all-true `Vec<bool>` per draw; coverage is conceptually all-true,
    /// so extent validation and the scissor filter are unchanged.
    #[allow(clippy::too_many_arguments)]
    fn phoenix_v36_commit_draw_full(
        resources: &mut HashMap<GraphicsHandle, GraphicsResource>,
        viewport: (usize, usize),
        scissor: Option<(i32, i32, i32, i32)>,
        clear_color: [u8; 4],
        target_handle: Option<GraphicsHandle>,
        rendered_output: &mut Option<((usize, usize), Vec<u8>)>,
        pending_clear: &mut bool,
        pixels: Vec<u8>,
    ) -> Result<(), GraphicsError> {
        Self::phoenix_v36_commit_draw_inner(
            resources,
            viewport,
            scissor,
            clear_color,
            target_handle,
            rendered_output,
            pending_clear,
            std::borrow::Cow::Owned(pixels),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn phoenix_v36_commit_draw_inner(
        resources: &mut HashMap<GraphicsHandle, GraphicsResource>,
        viewport: (usize, usize),
        scissor: Option<(i32, i32, i32, i32)>,
        clear_color: [u8; 4],
        target_handle: Option<GraphicsHandle>,
        rendered_output: &mut Option<((usize, usize), Vec<u8>)>,
        pending_clear: &mut bool,
        pixels: std::borrow::Cow<'_, [u8]>,
        coverage: Option<&[bool]>,
    ) -> Result<(), GraphicsError> {
        let total = viewport
            .0
            .checked_mul(viewport.1)
            .and_then(|count| count.checked_mul(4))
            .ok_or(GraphicsError::InvalidViewport)?;
        if pixels.len() < total || coverage.is_some_and(|c| c.len() != viewport.0 * viewport.1) {
            return Err(GraphicsError::BackendError(
                "backend returned a frame with the wrong extent".to_string(),
            ));
        }
        // Capped commit-source trace: the `pixels` argument is the only
        // byte source this commit copies from (the fast path copies it
        // into the reused frame buffer, the slow path blends covered
        // texels from it) — there is no token or prior-frame re-read.
        // Hashing it (and the shadow after writeback, below) on the
        // first eight targeted commits and every 120th thereafter
        // proves that seam per draw instead of inferring it from the
        // next present's sampled hash. Steady-state commits pay one
        // atomic increment when a target is bound, nothing more.
        static COMMIT_SOURCE_TRACE_SEQ: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let commit_trace_n = target_handle.map(|_| {
            COMMIT_SOURCE_TRACE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
        });
        let commit_trace = commit_trace_n.is_some_and(|n| n <= 8 || n % 120 == 0);
        if commit_trace {
            let (hash, varied, nonblack) = present_plane_content_stats(&pixels[..total]);
            eprintln!(
                "[PHOENIX-COMMIT-SOURCE] seq={} target={:?} hash={hash:016x} varied={varied} nonblack_texels={nonblack} first_texel={:?} pending_clear={} scissor={:?} coverage_all={} source=pixels-arg",
                commit_trace_n.unwrap_or(0),
                target_handle,
                pixels.get(..4),
                *pending_clear,
                scissor,
                coverage.is_none_or(|c| c.iter().all(|covered| *covered)),
            );
        }
        let mut target = target_handle.and_then(|handle| resources.get_mut(&handle));
        let target_extent = target.as_ref().and_then(|resource| {
            let width = resource.desc.width as usize;
            let height = resource.desc.height as usize;
            (resource.texture_format == Some(TextureFormat::Rgba8Unorm)
                && width != 0
                && height != 0)
                .then_some((width, height))
        });
        let target_width = target_extent.map(|(width, _)| width);
        // Fast path: when the effective scissor admits the whole viewport
        // and every texel is covered, the seeded frame contents are dead
        // — every texel is overwritten by `pixels` — so skip the seed
        // copy/fill and the per-texel loop. A pending clear with a live
        // target must keep the seed only when texels outside the
        // writeback intersection still have to become the clear color:
        // when the viewport extent equals the target extent there are
        // no such texels (the scissor admits the whole viewport and
        // coverage is all/none), so the fast path is safe there too.
        let scissor_covers_viewport = match scissor {
            None => true,
            Some((left, top, right, bottom)) => {
                left <= 0
                    && top <= 0
                    && i64::from(right) >= viewport.0 as i64
                    && i64::from(bottom) >= viewport.1 as i64
            }
        };
        let all_covered = scissor_covers_viewport
            && (!*pending_clear || target.is_none() || target_extent == Some(viewport))
            && coverage.is_none_or(|c| c.iter().all(|covered| *covered));
        if all_covered {
            // Native draws return an owned framebuffer. Move it into the
            // result instead of copying a full 4K frame before writeback.
            // Masked draws borrow their pixels, so reuse the previous frame.
            let frame = match pixels {
                std::borrow::Cow::Owned(mut frame) => {
                    frame.truncate(total);
                    frame
                }
                std::borrow::Cow::Borrowed(bytes) => match rendered_output.take() {
                    Some((_, mut frame)) if frame.capacity() >= total => {
                        frame.clear();
                        frame.extend_from_slice(&bytes[..total]);
                        frame
                    }
                    _ => bytes[..total].to_vec(),
                },
            };
            *pending_clear = false;
            if let Some(resource) = target {
                if let Some(width) = target_width {
                    // A bind-dropped shadow (guest-backed plane whose
                    // `data` was cleared at bind, `shadow_len` retained)
                    // must re-materialize before the frame copy:
                    // `copy_rgba_rows` into an empty dst is a no-op and
                    // the drawn pixels would survive only in
                    // `rendered_output`, lost to later shadow reads.
                    if resource.data.len() as u64 != resource.shadow_len {
                        resource.materialize_shadow();
                    }
                    // Equal widths make the row loop a row-per-memcpy of the
                    // same bytes; one contiguous copy is the same pixels.
                    if width == viewport.0 && resource.data.len() >= total {
                        resource.data[..total].copy_from_slice(&frame[..total]);
                    } else {
                        Self::copy_rgba_rows(&frame, viewport.0, &mut resource.data, width);
                    }
                } else if resource.data.len() >= total {
                    resource.data[..total].copy_from_slice(&frame);
                }
                if commit_trace {
                    let written = total.min(resource.data.len());
                    let (hash, varied, nonblack) =
                        present_plane_content_stats(&resource.data[..written]);
                    eprintln!(
                        "[PHOENIX-COMMIT-WRITEBACK] seq={} target={:?} hash={hash:016x} varied={varied} nonblack_texels={nonblack} first_texel={:?} data_len={} shadow_len={} bytes_hashed={written} path=fast",
                        commit_trace_n.unwrap_or(0),
                        target_handle,
                        resource.data.get(..4),
                        resource.data.len(),
                        resource.shadow_len,
                    );
                }
            }
            *rendered_output = Some((viewport, frame));
            return Ok(());
        }
        let mut frame = match rendered_output.take() {
            Some((extent, frame)) if !*pending_clear && extent == viewport => frame,
            // Salvage the discarded frame allocation instead of dropping it
            // and allocating a fresh full-frame clear buffer: refill it with
            // the clear color, byte-identical to `clear_color.repeat(total)`.
            Some((_, mut frame)) if frame.capacity() >= total => {
                frame.resize(total, 0);
                for texel in frame.chunks_exact_mut(4) {
                    texel.copy_from_slice(&clear_color);
                }
                frame
            }
            _ => clear_color.repeat(viewport.0 * viewport.1),
        };
        if let Some(resource) = &mut target {
            if let Some(width) = target_width {
                // Dropped-shadow re-materialization as in the fast-path
                // writeback: the seed read/fill below must see the
                // plane's logical previous contents (zero-fill).
                if resource.data.len() as u64 != resource.shadow_len {
                    resource.materialize_shadow();
                }
                if *pending_clear {
                    for texel in resource.data.chunks_exact_mut(4) {
                        texel.copy_from_slice(&clear_color);
                    }
                } else if width == viewport.0 && resource.data.len() >= total {
                    frame[..total].copy_from_slice(&resource.data[..total]);
                } else {
                    Self::copy_rgba_rows(&resource.data, width, &mut frame, viewport.0);
                }
            } else if !*pending_clear && resource.data.len() >= total {
                frame.copy_from_slice(&resource.data[..total]);
            }
        }
        *pending_clear = false;
        // Row-range form of the historical per-texel walk: intersect the
        // scissor with each viewport row, then copy each contiguous
        // covered run within that intersection in one `copy_from_slice`.
        // The same texels are selected (covered and in-scissor, when the
        // list set a scissor); seed texels outside a run stay untouched.
        for y in 0..viewport.1 {
            let (mut x_start, mut x_end) = (0usize, viewport.0);
            if let Some((left, top, right, bottom)) = scissor {
                let y = y as i64;
                if y < i64::from(top) || y >= i64::from(bottom) {
                    continue;
                }
                x_start = i64::from(left).clamp(0, viewport.0 as i64) as usize;
                x_end = i64::from(right).clamp(0, viewport.0 as i64) as usize;
                if x_start >= x_end {
                    continue;
                }
            }
            let row_offset = y * viewport.0 * 4;
            match coverage {
                None => {
                    let start = row_offset + x_start * 4;
                    let end = row_offset + x_end * 4;
                    frame[start..end].copy_from_slice(&pixels[start..end]);
                }
                Some(covered) => {
                    let mut run_start: Option<usize> = None;
                    for x in x_start..=x_end {
                        let is_covered = x < x_end && covered[y * viewport.0 + x];
                        match (run_start, is_covered) {
                            (None, true) => run_start = Some(x),
                            (Some(start), false) => {
                                let byte_start = row_offset + start * 4;
                                let byte_end = row_offset + x * 4;
                                frame[byte_start..byte_end]
                                    .copy_from_slice(&pixels[byte_start..byte_end]);
                                run_start = None;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if let Some(resource) = target {
            if let Some(width) = target_width {
                // As at the fast-path writeback (no-op when the seed
                // site above already re-materialized).
                if resource.data.len() as u64 != resource.shadow_len {
                    resource.materialize_shadow();
                }
                if width == viewport.0 && resource.data.len() >= total {
                    resource.data[..total].copy_from_slice(&frame[..total]);
                } else {
                    Self::copy_rgba_rows(&frame, viewport.0, &mut resource.data, width);
                }
            } else if resource.data.len() >= total {
                resource.data[..total].copy_from_slice(&frame);
            }
            if commit_trace {
                let written = total.min(resource.data.len());
                let (hash, varied, nonblack) =
                    present_plane_content_stats(&resource.data[..written]);
                eprintln!(
                    "[PHOENIX-COMMIT-WRITEBACK] seq={} target={:?} hash={hash:016x} varied={varied} nonblack_texels={nonblack} first_texel={:?} data_len={} shadow_len={} bytes_hashed={written} path=slow",
                    commit_trace_n.unwrap_or(0),
                    target_handle,
                    resource.data.get(..4),
                    resource.data.len(),
                    resource.shadow_len,
                );
            }
        }
        *rendered_output = Some((viewport, frame));
        Ok(())
    }

    /// Complete one executed (or cooperatively resumed) command list: publish
    /// its frame, update resource progress counters and retire its in-flight
    /// ownership. Shared by the synchronous executor and the V36 scheduler.
    fn phoenix_v36_finish_list(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        st: &mut PhoenixV36ExecState,
        backend_id: GraphicsBackendId,
        live_memory: bool,
        submission_started_ns: u64,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        // Each frame keeps the viewport of the draw that produced its pixels.
        let has_rendered_output = st.rendered_output.is_some();
        let ((width, height), out) = st.rendered_output.take().unwrap_or_else(|| {
            let total = st.viewport.0 * st.viewport.1;
            (st.viewport, st.clear_color.repeat(total))
        });

        // Store into last presentation only for offscreen/non-swapchain contexts;
        // swapchain contexts publish explicitly on SwapChain::Present/Present1.
        let publish_presentation = self.swapchains.is_empty()
            && (!live_memory || has_rendered_output)
            && (!st.phoenix_v18_attachment_work || has_rendered_output);
        if publish_presentation {
            // Refill the retained presentation buffer in place instead of
            // cloning `out` (a fresh full-frame allocation: 33,177,600 bytes
            // at 3840x2160, plus dropping the old buffer's allocation after
            // assignment). Steady state this is one memcpy and no allocation;
            // `out` still moves into the returned outcome below, so the one
            // unavoidable copy into presentation storage remains. The copy
            // runs under the lock (readers still only ever observe a complete
            // old or new frame, exactly as the field-assignment version
            // guaranteed); a poisoned lock leaves the presentation untouched
            // exactly as before.
            if let Ok(mut pres) = self.last_presentation.lock() {
                pres.pixels.resize(out.len(), 0);
                pres.pixels.copy_from_slice(&out);
                pres.width = width;
                pres.height = height;
                pres.frame_index += 1;
                pres.draw_count = st.draw_count;
                pres.backend = Some(backend_id);
            }
        }

        let completed_ns = monotonic_nanos().max(submission_started_ns);
        for handle in st.explicit_clears.drain() {
            if let Some(resource) = self.resources.get_mut(&handle) {
                resource.explicit_clear_since_present = true;
                resource.last_submitted_ns = submission_started_ns;
                resource.last_gpu_completed_ns = completed_ns;
            }
        }
        // A later bind can change the current target. Retire every output
        // against the handle it actually wrote, once per submitted list.
        let single_draws = st.draw_count.saturating_sub(st.multi_draw_count);
        if single_draws > 0
            && has_rendered_output
            && let Some(th) = st.target_handle
        {
            *st.color_draws.entry(th).or_default() += single_draws;
        }
        for (handle, draws) in st.color_draws.drain() {
            let Some(res) = self.resources.get_mut(&handle) else {
                continue;
            };
            res.rendered_epoch = res.rendered_epoch.saturating_add(1);
            res.draw_count_since_present = res.draw_count_since_present.saturating_add(draws);
            res.last_submitted_ns = submission_started_ns;
            res.last_gpu_completed_ns = completed_ns;
        }

        // The synchronous executor has finished this submission's GPU work,
        // so retire its in-flight ownership. The command list keeps its own
        // recorded references until it is reset or destroyed. The cooperative
        // V36 scheduler performs the same retirement at list completion.
        if let Some(q) = self.queues.get_mut(&queue) {
            if let Some(position) = q
                .in_flight
                .iter()
                .position(|submission| submission.list == list)
            {
                q.in_flight.remove(position);
            }
            q.retired_submissions = q.retired_submissions.saturating_add(1);
            q.gpu_completed_submissions = q.gpu_completed_submissions.saturating_add(1);
            q.last_completed_ns = completed_ns;
        }

        self.milestone_draws_total = self
            .milestone_draws_total
            .saturating_add(u64::try_from(st.draw_count).unwrap_or(u64::MAX));
        Ok(ExecutionOutcome {
            backend: backend_id,
            pixels: out,
            width,
            height,
            draw_count: st.draw_count,
        })
    }
}

#[cfg(test)]
mod draw_commit_dropped_shadow_tests {
    use super::*;

    #[test]
    fn commit_draw_full_moves_pixels_only_for_unclipped_output() {
        let mut resources = HashMap::new();
        let mut output = None;
        let mut clear = false;
        let pixels = vec![1, 2, 3, 4, 5, 6, 7, 8];
        let source = pixels.as_ptr();
        GraphicsContext::phoenix_v36_commit_draw_full(
            &mut resources,
            (2, 1),
            None,
            [0; 4],
            None,
            &mut output,
            &mut clear,
            pixels,
        )
        .unwrap();
        assert_eq!(output.as_ref().unwrap().1.as_ptr(), source);
        GraphicsContext::phoenix_v36_commit_draw_full(
            &mut resources,
            (2, 1),
            Some((1, 0, 2, 1)),
            [0; 4],
            None,
            &mut output,
            &mut clear,
            vec![9; 8],
        )
        .unwrap();
        assert_eq!(output.unwrap().1, [1, 2, 3, 4, 9, 9, 9, 9]);
    }

    /// Draw-commit writeback into a bind-dropped shadow (CLXVI display
    /// plane shape): `data` cleared at bind with `shadow_len` retained,
    /// as in wr105 handle 1037 scaled down to 2x2.
    #[test]
    fn commit_draw_materializes_dropped_shadow_before_writeback() {
        // Hand-derived 2x2 RGBA8 frame: red, green / blue, white.
        const QUAD: [u8; 16] = [
            255, 0, 0, 255, //
            0, 255, 0, 255, //
            0, 0, 255, 255, //
            255, 255, 255, 255,
        ];
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let handle = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 2,
                    height: 2,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::UNORDERED_ACCESS,
                None,
            )
            .unwrap();
        g.clxvi_bind_guest_backing(handle, 0x10000).unwrap();
        {
            let r = &g.resources[&handle];
            assert_eq!(r.shadow_len, 16);
            assert!(r.data.is_empty(), "bind drops the shadow");
            assert_eq!(r.dxgi_format, 28);
        }
        let mut rendered_output = None;
        let mut pending_clear = false;
        GraphicsContext::phoenix_v36_commit_draw(
            &mut g.resources,
            (2, 2),
            None,
            [0, 0, 0, 0],
            Some(handle),
            &mut rendered_output,
            &mut pending_clear,
            &QUAD,
            &[true; 4],
        )
        .unwrap();
        // The commit itself re-materialized the shadow and landed the
        // frame there; no present-time recovery is needed afterwards.
        {
            let r = &g.resources[&handle];
            assert_eq!(r.data.len() as u64, r.shadow_len);
            assert_eq!(r.data.as_slice(), QUAD.as_slice());
        }
        assert_eq!(rendered_output, Some(((2, 2), QUAD.to_vec())));
        // `phoenix_v36_finish_list` stamps these fields at list
        // completion; set them as it would, then present: the shadow
        // path must deliver the committed bytes and advance
        // `presented_epoch` as before.
        {
            let r = g.resources.get_mut(&handle).unwrap();
            r.rendered_epoch = 1;
            r.draw_count_since_present = 1;
            r.last_submitted_ns = 1;
            r.last_gpu_completed_ns = 1;
        }
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        g.backend_id = GraphicsBackendId::MetalNative;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = std::sync::Arc::clone(&seen);
        g.set_native_presenter(move |pixels, width, height, sequence| {
            captured
                .lock()
                .unwrap()
                .push((pixels.to_vec(), width, height, sequence));
            Ok(())
        });
        g.present_display_planes(
            queue,
            &[PresentPlane {
                guest_index: 0,
                token: 2,
                count: 1,
                resources_null: false,
                resource: handle,
                colour_space: 0,
            }],
        )
        .unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![(QUAD.to_vec(), 2, 2, 1)]);
        assert_eq!(g.resources[&handle].presented_epoch, 1);
        assert_eq!(g.resources[&handle].data.as_slice(), QUAD.as_slice());
    }

    /// Slow path (scissor admits only the top-left texel): the seed
    /// read must see the dropped plane's logical previous contents
    /// (zero-fill), so uncovered texels stay zero rather than taking
    /// the clear colour, and the writeback still lands full-length.
    #[test]
    fn commit_draw_scissored_materializes_dropped_shadow_seed() {
        const QUAD: [u8; 16] = [
            255, 0, 0, 255, //
            0, 255, 0, 255, //
            0, 0, 255, 255, //
            255, 255, 255, 255,
        ];
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let handle = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 2,
                    height: 2,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::UNORDERED_ACCESS,
                None,
            )
            .unwrap();
        g.clxvi_bind_guest_backing(handle, 0x10000).unwrap();
        assert!(g.resources[&handle].data.is_empty());
        let mut rendered_output = None;
        let mut pending_clear = false;
        GraphicsContext::phoenix_v36_commit_draw(
            &mut g.resources,
            (2, 2),
            Some((0, 0, 1, 1)),
            [9, 9, 9, 9],
            Some(handle),
            &mut rendered_output,
            &mut pending_clear,
            &QUAD,
            &[true; 4],
        )
        .unwrap();
        let r = &g.resources[&handle];
        assert_eq!(r.data.len() as u64, r.shadow_len);
        // Only (0,0) is inside the scissor; the rest keep the plane's
        // previous (zero) contents.
        assert_eq!(
            r.data.as_slice(),
            [255, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].as_slice()
        );
    }
}

#[cfg(test)]
mod root_binding_tests {
    use super::*;

    fn root_table_and_constants_model(constant_count: u32) -> Rts0RootSignature {
        Rts0RootSignature {
            version: 2,
            flags: 0,
            static_samplers: vec![],
            parameters: vec![
                Rts0Parameter {
                    visibility: 5,
                    binding: Binding::Table(vec![Rts0Range {
                        kind: 0,
                        count: 2,
                        register: 0,
                        space: 0,
                        flags: 0,
                        offset: DESCRIPTOR_RANGE_OFFSET_APPEND,
                    }]),
                },
                Rts0Parameter {
                    visibility: 5,
                    binding: Binding::Constants {
                        register: 5,
                        space: 0,
                        count: constant_count,
                    },
                },
            ],
        }
    }

    /// A console heap at a guest address can be named by a root table in
    /// the guest-address form (`cpu_base + slot * increment`, the raw value
    /// the console `ListSetRootTable` slot forwards) and in Xenora's minted
    /// GPU form; both decode to the same canonical GPU handle the draw
    /// resolves. Unaligned and foreign values fail closed.
    #[test]
    fn root_table_base_decodes_console_cpu_and_gpu_forms() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let gpu_start = g.gpu_descriptor_handle_for_heap_start(heap).unwrap();
        assert_eq!(
            g.decode_root_table_base(0x20_000 + 32),
            Some((heap.id, 1, GpuDescriptorHandle(gpu_start.0 + 32)))
        );
        assert_eq!(
            g.decode_root_table_base(gpu_start.0 + 64),
            Some((heap.id, 2, GpuDescriptorHandle(gpu_start.0 + 64)))
        );
        assert_eq!(g.decode_root_table_base(0x20_000 + 16), None);
        // One past the last slot and an address in no heap fail closed.
        assert_eq!(g.decode_root_table_base(0x20_000 + 4 * 32), None);
        assert_eq!(g.decode_root_table_base(0x60_000), None);
    }

    /// End to end through the root-bind arms: a console-form table base is
    /// stored in canonical GPU form, re-setting an equal-layout root
    /// signature object keeps the table and constants, and a signature
    /// with a different layout still clears them.
    #[test]
    fn root_table_console_base_and_equal_signature_keep_bindings() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let gpu_start = g.gpu_descriptor_handle_for_heap_start(heap).unwrap();
        let model = root_table_and_constants_model(4);
        let root_a = g
            .create_com_root_signature_model(device, model.clone())
            .unwrap();
        let root_b = g.create_com_root_signature_model(device, model).unwrap();
        let root_c = g
            .create_com_root_signature_model(device, root_table_and_constants_model(8))
            .unwrap();
        assert_ne!(root_a, root_b);
        let allocator = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, allocator, CommandListType::Direct)
            .unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let snapshot = g.rdna2_pipelines_snapshot_arc();
        let memory = GuestMemory::new();
        let mut ctx = PhoenixV36ExecCtx {
            queue,
            list,
            device,
            list_type: CommandListType::Direct,
            memory_access: PhoenixV27Memory::ReadOnly(&memory),
            backend_renderer: None,
            textured_renderer: None,
            backend_id: GraphicsBackendId::SoftwareReference,
            rdna2_backend: None,
            rdna2_geometry_backend: None,
            rdna2_pipelines_snapshot: snapshot,
        };
        let mut st = PhoenixV36ExecState::new();
        let heaps = GraphicsCommand::SetDescriptorHeaps { heaps: vec![heap] };
        let sig_a = GraphicsCommand::SetGraphicsRootSignature {
            root_signature: root_a,
        };
        let table = GraphicsCommand::SetGraphicsRootDescriptorTable {
            root_parameter_index: 0,
            base: GpuDescriptorHandle(0x20_000),
        };
        let constants = GraphicsCommand::SetGraphicsRoot32BitConstants {
            root_parameter_index: 1,
            dest_offset: 0,
            values: vec![1, 2],
        };
        let sig_b = GraphicsCommand::SetGraphicsRootSignature {
            root_signature: root_b,
        };
        let sig_c = GraphicsCommand::SetGraphicsRootSignature {
            root_signature: root_c,
        };
        for cmd in [&heaps, &sig_a, &table, &constants] {
            assert!(
                g.phoenix_v36_apply_command(&mut ctx, &mut st, cmd, 0)
                    .unwrap()
            );
        }
        // Console-form base normalized to the canonical GPU handle.
        assert_eq!(
            st.bindings.tables[0],
            Some(GpuDescriptorHandle(gpu_start.0))
        );
        assert_eq!(st.bindings.root_constants[&1], vec![1, 2, 0, 0]);
        // Equal layout under a new signature object: bindings survive.
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &sig_b, 0)
                .unwrap()
        );
        assert_eq!(
            st.bindings.tables[0],
            Some(GpuDescriptorHandle(gpu_start.0))
        );
        assert_eq!(st.bindings.root_constants[&1], vec![1, 2, 0, 0]);
        // Different layout: bindings are invalidated as before.
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &sig_c, 0)
                .unwrap()
        );
        assert_eq!(st.bindings.tables[0], None);
        assert!(st.bindings.root_constants.is_empty());
    }

    /// A title copying a view record into a bound heap with plain guest
    /// stores (no device call) must see the copied descriptor at the
    /// next draw resolution: the draw/dispatch re-mirror re-reads the
    /// bound heap's guest records, notices the change against its
    /// mirror, and re-resolves the slot from the mirrored source record
    /// it was copied from.
    #[test]
    fn plain_store_descriptor_update_remirrors_at_draw_resolution() {
        use crate::memory::MemoryPermissions;
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut texture = |g: &mut GraphicsContext| {
            g.create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 64,
                    height: 64,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap()
        };
        let tex_a = texture(&mut g);
        let tex_b = texture(&mut g);
        let src = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let dst = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x21_000))
            .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x20_000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let srv = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };
        // Source heap slot 0: device-created SRV(tex_a); its guest record
        // holds the title's record bytes.
        let record = [0xa5u8; 32];
        memory.write_bytes(0x20_000, &record).unwrap();
        g.create_shader_resource_view(
            tex_a,
            &srv,
            g.cpu_descriptor_handle_for_heap_start(src).unwrap(),
        )
        .unwrap();
        // Destination heap slot 0: device-created SRV(tex_b) (stale), with
        // distinct stale guest bytes.
        memory.write_bytes(0x21_000, &[0x5au8; 32]).unwrap();
        g.create_shader_resource_view(
            tex_b,
            &srv,
            g.cpu_descriptor_handle_for_heap_start(dst).unwrap(),
        )
        .unwrap();

        let mut bindings_for = |g: &GraphicsContext, heap: GraphicsHandle| {
            let mut bindings = TableBindings::default();
            bindings.srv_heap = Some(heap.id);
            bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
            bindings.table_revisions[0] = Some(g.descriptor_heap_revision(heap).unwrap());
            bindings
        };
        // First draw-resolution pass learns each slot's guest record
        // against its host descriptor; nothing changes yet.
        let mut src_bindings = bindings_for(&g, src);
        g.remirror_bound_descriptor_tables(&mut src_bindings, &memory);
        let mut dst_bindings = bindings_for(&g, dst);
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        let resolved_before = g
            .resolve_binding(
                &dst_bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: 0,
                },
                Some(dst.id),
            )
            .unwrap();
        assert!(
            matches!(resolved_before, Descriptor::Srv { resource, .. } if resource == tex_b),
            "precondition: dst resolves its stale SRV before the plain-store copy: {resolved_before:?}"
        );

        // The title copies the source record into the bound heap with a
        // plain store — no device call, no revision advance.
        memory.write_bytes(0x21_000, &record).unwrap();

        // Next draw resolution re-mirrors and picks the copy up.
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        let resolved_after = g
            .resolve_binding(
                &dst_bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: 0,
                },
                Some(dst.id),
            )
            .unwrap();
        assert!(
            matches!(resolved_after, Descriptor::Srv { resource, .. } if resource == tex_a),
            "plain-stored record must resolve the copied SRV at draw: {resolved_after:?}"
        );
        // The change advanced the destination heap's epoch and revision
        // exactly once (device create + re-mirror), and the binding's
        // recorded table revision synced to the re-mirrored revision.
        assert_eq!(g.descriptor_heap_guest_epoch(dst), Some(1));
        assert_eq!(g.descriptor_heap_revision(dst).unwrap(), 2);
        assert_eq!(dst_bindings.table_revisions[0], Some(2));
        // The source heap was only learned from, never changed.
        assert_eq!(g.descriptor_heap_guest_epoch(src), Some(0));
    }

    /// An unresolved plain-store change (bytes matching no mirrored
    /// source and parsing as no console record) must not churn the
    /// heap revision/epoch on every draw: the mirror record is not
    /// settled, so the same bytes re-enter the changed branch each
    /// draw, but the host slot is unchanged and resolution is still
    /// retried each draw — a source seeded later with the same bytes
    /// adopts, with exactly one revision advance at adoption.
    #[test]
    fn unresolved_plain_store_change_does_not_churn_revision() {
        use crate::memory::MemoryPermissions;
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut texture = |g: &mut GraphicsContext| {
            g.create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 64,
                    height: 64,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap()
        };
        let tex_a = texture(&mut g);
        let tex_b = texture(&mut g);
        let src = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let dst = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x21_000))
            .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x20_000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(0x21_000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let srv = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };
        // Destination slot 0: device-created SRV(tex_b) over stale
        // guest bytes, learned against its host descriptor on the
        // first pass.
        memory.write_bytes(0x21_000, &[0x5au8; 32]).unwrap();
        g.create_shader_resource_view(
            tex_b,
            &srv,
            g.cpu_descriptor_handle_for_heap_start(dst).unwrap(),
        )
        .unwrap();
        let mut bindings_for = |g: &GraphicsContext, heap: GraphicsHandle| {
            let mut bindings = TableBindings::default();
            bindings.srv_heap = Some(heap.id);
            bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
            bindings.table_revisions[0] = Some(g.descriptor_heap_revision(heap).unwrap());
            bindings
        };
        let mut dst_bindings = bindings_for(&g, dst);
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        let revision_after_learn = g.descriptor_heap_revision(dst).unwrap();
        let epoch_after_learn = g.descriptor_heap_guest_epoch(dst);
        // Plain-store bytes no mirrored source holds and that parse as
        // neither CBV (dword3 != 0x2403C) nor SRV/buffer-SRV: repeated
        // draws retry resolution but must not advance revision/epoch.
        let junk = [0x6bu8; 32];
        memory.write_bytes(0x21_000, &junk).unwrap();
        for _ in 0..3 {
            g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        }
        assert_eq!(
            g.descriptor_heap_revision(dst).unwrap(),
            revision_after_learn,
            "unresolved change must not churn revision per draw"
        );
        assert_eq!(g.descriptor_heap_guest_epoch(dst), epoch_after_learn);
        let resolved = g
            .resolve_binding(
                &dst_bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: 0,
                },
                Some(dst.id),
            )
            .unwrap();
        assert!(
            matches!(resolved, Descriptor::Srv { resource, .. } if resource == tex_b),
            "stale host slot stands while unresolved: {resolved:?}"
        );
        // Seed a source holding the SAME bytes (correctness guard: the
        // retry above must not have skipped resolution permanently).
        memory.write_bytes(0x20_000, &junk).unwrap();
        g.create_shader_resource_view(
            tex_a,
            &srv,
            g.cpu_descriptor_handle_for_heap_start(src).unwrap(),
        )
        .unwrap();
        let mut src_bindings = bindings_for(&g, src);
        g.remirror_bound_descriptor_tables(&mut src_bindings, &memory);
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        let resolved = g
            .resolve_binding(
                &dst_bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: 0,
                },
                Some(dst.id),
            )
            .unwrap();
        assert!(
            matches!(resolved, Descriptor::Srv { resource, .. } if resource == tex_a),
            "same-bytes retry must adopt once a source exists: {resolved:?}"
        );
        assert_eq!(
            g.descriptor_heap_revision(dst).unwrap(),
            revision_after_learn + 1
        );
        assert_eq!(
            g.descriptor_heap_guest_epoch(dst),
            epoch_after_learn.map(|epoch| epoch + 1)
        );
        // Settled: further draws advance nothing again.
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        assert_eq!(
            g.descriptor_heap_revision(dst).unwrap(),
            revision_after_learn + 1
        );
    }

    /// A plain-store copy of a record *within* one heap must resolve too:
    /// building a bound table by copying a record from another slot
    /// of the same shader-visible heap is the common shape, and the
    /// copy-source lookup must not exclude the destination heap —
    /// only the changed slot itself. (The cross-heap shape is covered
    /// by `plain_store_descriptor_update_remirrors_at_draw_resolution`.)
    #[test]
    fn plain_store_descriptor_copy_within_same_heap_remirrors_at_draw() {
        use crate::memory::MemoryPermissions;
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut texture = |g: &mut GraphicsContext| {
            g.create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 64,
                    height: 64,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap()
        };
        let tex_a = texture(&mut g);
        let tex_b = texture(&mut g);
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x20_000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let srv = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };
        let slot0 = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
        let slot1 = CpuDescriptorHandle(slot0.0 + 32);
        // Slot 0: SRV(tex_a) with record A; slot 1: SRV(tex_b) stale.
        let record_a = [0xa5u8; 32];
        memory.write_bytes(0x20_000, &record_a).unwrap();
        g.create_shader_resource_view(tex_a, &srv, slot0).unwrap();
        memory.write_bytes(0x20_020, &[0x5au8; 32]).unwrap();
        g.create_shader_resource_view(tex_b, &srv, slot1).unwrap();

        let mut bindings = TableBindings::default();
        bindings.srv_heap = Some(heap.id);
        bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
        bindings.table_revisions[0] = Some(g.descriptor_heap_revision(heap).unwrap());
        let resolve = |g: &GraphicsContext, bindings: &TableBindings, offset: u32| {
            g.resolve_binding(
                bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: offset,
                },
                Some(heap.id),
            )
            .unwrap()
        };
        // First pass learns both slots' guest records; nothing changes.
        g.remirror_bound_descriptor_tables(&mut bindings, &memory);
        assert!(
            matches!(resolve(&g, &bindings, 1), Descriptor::Srv { resource, .. } if resource == tex_b),
            "precondition: slot 1 resolves its stale SRV before the copy"
        );

        // Plain-store copy of slot 0's record into slot 1 of the same
        // heap — no device call.
        memory.write_bytes(0x20_020, &record_a).unwrap();
        g.remirror_bound_descriptor_tables(&mut bindings, &memory);

        assert!(
            matches!(resolve(&g, &bindings, 1), Descriptor::Srv { resource, .. } if resource == tex_a),
            "intra-heap plain-store copy must resolve the copied SRV at draw"
        );
        assert!(
            matches!(resolve(&g, &bindings, 0), Descriptor::Srv { resource, .. } if resource == tex_a),
            "the source slot must be untouched"
        );
        // Two device creates + one re-mirror change.
        assert_eq!(g.descriptor_heap_revision(heap).unwrap(), 3);
        assert_eq!(g.descriptor_heap_guest_epoch(heap), Some(1));
        assert_eq!(bindings.table_revisions[0], Some(3));
    }

    /// First observation of a bound slot must try verbatim-copy adoption
    /// before tag-parse: a shim-pattern record (neither console CBV nor
    /// SRV shape) copied from a seeded source slot resolves at the first
    /// draw that binds it, with the source's live bytes verified equal.
    /// (wr104 shape: record at the bound slot is a verbatim copy of a
    /// source slot's guest bytes and parses as nothing.)
    #[test]
    fn first_observation_verbatim_copy_adopts_seeded_source() {
        use crate::memory::MemoryPermissions;
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let tex_a = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 64,
                    height: 64,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let src = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let dst = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x21_000))
            .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x20_000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let srv = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };
        // Unparseable shim-pattern record: word3 is not the CBV tag and
        // the packed SRV type field is not 9, so only verbatim adoption
        // can resolve a copy of it.
        let record = [0xa5u8; 32];
        memory.write_bytes(0x20_000, &record).unwrap();
        g.create_shader_resource_view(
            tex_a,
            &srv,
            g.cpu_descriptor_handle_for_heap_start(src).unwrap(),
        )
        .unwrap();
        // Destination slot 0: host-empty, guest bytes already the copy.
        memory.write_bytes(0x21_000, &record).unwrap();
        assert!(
            g.descriptor_heaps
                .get(&dst.id)
                .is_some_and(|h| h.slots.get(0).is_none()),
            "precondition: dst slot 0 starts host-empty"
        );
        let bindings_for = |g: &GraphicsContext, heap: GraphicsHandle| {
            let mut bindings = TableBindings::default();
            bindings.srv_heap = Some(heap.id);
            bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
            bindings.table_revisions[0] = Some(g.descriptor_heap_revision(heap).unwrap());
            bindings
        };
        // Learn/seed the source slot against its host descriptor.
        let mut src_bindings = bindings_for(&g, src);
        g.remirror_bound_descriptor_tables(&mut src_bindings, &memory);
        // First observation at the destination adopts the seeded source.
        let mut dst_bindings = bindings_for(&g, dst);
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        let resolved = g
            .resolve_binding(
                &dst_bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: 0,
                },
                Some(dst.id),
            )
            .unwrap();
        assert!(
            matches!(resolved, Descriptor::Srv { resource, .. } if resource == tex_a),
            "first-observation verbatim copy must adopt the seeded source: {resolved:?}"
        );
        assert_eq!(g.descriptor_heap_revision(dst).unwrap(), 1);
        assert_eq!(g.descriptor_heap_guest_epoch(dst), Some(1));
    }

    /// An unresolved changed record must not settle: the previous mirror
    /// record stays, the stale host slot is kept (never cleared), and the
    /// next draw retries resolution even though the guest bytes are
    /// unchanged since the failed pass — succeeding once a seeded source
    /// for those exact bytes exists.
    #[test]
    fn unresolved_changed_record_retries_next_draw() {
        use crate::memory::MemoryPermissions;
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let mut texture = |g: &mut GraphicsContext| {
            g.create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 64,
                    height: 64,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: true,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap()
        };
        let tex_a = texture(&mut g);
        let tex_b = texture(&mut g);
        let dst = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x21_000))
            .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x20_000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let srv = ShaderResourceViewDesc {
            format: 28,
            view_dimension: SrvDimension::Texture2D,
            most_detailed_mip: 0,
            mip_levels: 1,
        };
        let record_a = [0x5au8; 32];
        let record_b = [0xa5u8; 32];
        memory.write_bytes(0x21_000, &record_a).unwrap();
        g.create_shader_resource_view(
            tex_b,
            &srv,
            g.cpu_descriptor_handle_for_heap_start(dst).unwrap(),
        )
        .unwrap();
        let bindings_for = |g: &GraphicsContext, heap: GraphicsHandle| {
            let mut bindings = TableBindings::default();
            bindings.srv_heap = Some(heap.id);
            bindings.tables[0] = Some(g.gpu_descriptor_handle_for_heap_start(heap).unwrap());
            bindings.table_revisions[0] = Some(g.descriptor_heap_revision(heap).unwrap());
            bindings
        };
        let resolve_dst = |g: &GraphicsContext, bindings: &TableBindings| {
            g.resolve_binding(
                bindings,
                RequiredBinding::Table {
                    parameter: 0,
                    descriptor_offset: 0,
                },
                Some(dst.id),
            )
            .unwrap()
        };
        let mut dst_bindings = bindings_for(&g, dst);
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        assert_eq!(
            g.descriptor_heaps
                .get(&dst.id)
                .and_then(|h| h.mirror_records.get(&0)),
            Some(&record_a),
            "precondition: record A learned"
        );

        // Plain-store an unresolvable record B (no source, no parse).
        memory.write_bytes(0x21_000, &record_b).unwrap();
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        assert_eq!(
            g.descriptor_heaps
                .get(&dst.id)
                .and_then(|h| h.mirror_records.get(&0)),
            Some(&record_a),
            "unresolved change must not settle: previous mirror record stays"
        );
        assert!(
            matches!(resolve_dst(&g, &dst_bindings), Descriptor::Srv { resource, .. } if resource == tex_b),
            "stale host slot is kept on resolution failure"
        );
        // Unresolved changes do not advance revision (host slot is
        // unchanged); only the initial learn bumped it (0 -> 1).
        assert_eq!(g.descriptor_heap_revision(dst).unwrap(), 1);

        // Seed record B at a source slot (device create + learn pass).
        let src = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        memory.write_bytes(0x20_000, &record_b).unwrap();
        g.create_shader_resource_view(tex_a, &srv, CpuDescriptorHandle(0x20_000))
            .unwrap();
        let mut src_bindings = bindings_for(&g, src);
        g.remirror_bound_descriptor_tables(&mut src_bindings, &memory);

        // Bytes unchanged since the failed pass: retry must re-enter the
        // changed branch (previous mirror A != B) and now adopt.
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        assert!(
            matches!(resolve_dst(&g, &dst_bindings), Descriptor::Srv { resource, .. } if resource == tex_a),
            "retry on the next draw must adopt once a seeded source exists"
        );
        assert_eq!(
            g.descriptor_heaps
                .get(&dst.id)
                .and_then(|h| h.mirror_records.get(&0)),
            Some(&record_b),
            "successful resolution settles record B"
        );
        assert_eq!(g.descriptor_heap_revision(dst).unwrap(), 2);
        // Settled: a further pass over unchanged bytes changes nothing.
        g.remirror_bound_descriptor_tables(&mut dst_bindings, &memory);
        assert_eq!(g.descriptor_heap_revision(dst).unwrap(), 2);
    }

    /// Xenora-private buffer-SRV record parsing (wr107 shape): literal
    /// bytes packed by hand per the agreed encoder spec — deliberately
    /// NOT built by calling any encoder, so a packing change on either
    /// side fails here. Positive raw record resolves by backing
    /// identity; wrong tag and truncated extent fail closed; the CBV
    /// and texture-SRV parsers must reject the same bytes (no collision
    /// in the CBV → SRV → buffer-SRV try order).
    #[test]
    fn guest_record_buffer_srv_parses_private_raw_and_typed_records() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let buf = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 0x10_0000,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                Some(0x1d1d_310000),
            )
            .unwrap();
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        // Raw: backing base 0x1d1d310000, stride 4, offset 0x5de20,
        // code 0, 32 elements, flags raw. Literal packing mirrors
        // `encode_xenora_buffer_srv_record` in handles.rs (tag added,
        // not ORed: dword3 = 0x58424531 for code 0).
        let raw_record: [u8; 32] = [
            0x00, 0x00, 0x31, 0x1d, // dword0: addr low 0x1d310000
            0x1d, 0x00, 0x04, 0x00, // dword1: addr hi 0x1d | stride 4<<16
            0x20, 0xde, 0x05, 0x00, // dword2: offset 0x5de20
            0x31, 0x45, 0x42, 0x58, // dword3: 0x58424531 + 0<<16
            0x80, 0x00, 0x00, 0x00, // dword4: 128-byte extent (= 32 elements)
            0x01, 0x00, 0x00, 0x00, // dword5: raw flag
            0x00, 0x00, 0x00, 0x00, // dword6
            0x00, 0x00, 0x00, 0x00, // dword7
        ];
        assert!(g.phoenix_guest_record_cbv(&raw_record, heap.id).is_none());
        assert!(g.phoenix_guest_record_srv(&raw_record, heap.id).is_none());
        assert!(
            matches!(
                g.phoenix_guest_record_buffer_srv(&raw_record, heap.id),
                Some(Descriptor::RawBufferSrv {
                    resource,
                    _offset: 0x5de20,
                    _element_count: 32,
                }) if resource == buf
            ),
            "raw private record must parse to RawBufferSrv(buf, 0x5de20, 32)"
        );
        // End to end through the try-fill that remirror branches call.
        assert!(g.phoenix_try_fill_guest_record(heap.id, 0, &raw_record, false, "first"));
        assert!(matches!(
            g.descriptor_heaps.get(&heap.id).and_then(|h| h.slots.get(0)),
            Some(Descriptor::RawBufferSrv {
                resource,
                _offset: 0x5de20,
                _element_count: 32,
            }) if resource == buf
        ));

        // Typed R8: code 3 (dword3 = 0x58424531 + 3<<16 = 0x58454531),
        // flags 0, count 64 elements at offset 0x100, stride 1.
        let r8_record: [u8; 32] = [
            0x00, 0x00, 0x31, 0x1d, 0x1d, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x31, 0x45,
            0x45, 0x58, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ];
        assert!(matches!(
            g.phoenix_guest_record_buffer_srv(&r8_record, heap.id),
            Some(Descriptor::R8UintBufferSrv {
                resource,
                _offset: 0x100,
                _element_count: 64,
            }) if resource == buf
        ));

        // Structured code 4: the landed encoder refuses it
        // (`format_code > R8`), so the parser refuses it too.
        let structured_record: [u8; 32] = [
            0x00, 0x00, 0x31, 0x1d, 0x1d, 0x00, 0x20, 0x00, 0x10, 0x00, 0x00, 0x00, 0x31, 0x45,
            0x46, 0x58, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ];
        assert!(g
            .phoenix_guest_record_buffer_srv(&structured_record, heap.id)
            .is_none());

        // Wrong tag (low16 0x4532) fails closed.
        let mut bad_tag = raw_record;
        bad_tag[12] = 0x32;
        assert!(g.phoenix_guest_record_buffer_srv(&bad_tag, heap.id).is_none());

        // Truncated extent: offset 0xffff0 + 128 bytes exceeds the
        // 0x100000-wide backing resource.
        let mut truncated = raw_record;
        truncated[8..12].copy_from_slice(&0xffff0u32.to_le_bytes());
        assert!(g
            .phoenix_guest_record_buffer_srv(&truncated, heap.id)
            .is_none());
    }

    /// One table check probes each distinct live resource once, however
    /// many slots repeat it; dead handles are never cached, and a full
    /// cache falls back to probing (correct, just uncached) instead of
    /// growing or evicting. The probe is a counting stand-in for the
    /// two map lookups in `descriptor_resource_live`, so the counts
    /// are the evidence for the dedup, not a mock of the check itself
    /// (the real maps are exercised by the root-table tests above).
    #[test]
    fn descriptor_live_check_probes_each_resource_once_per_table_check() {
        use std::cell::Cell;
        let handle = |id: u32| GraphicsHandle {
            id,
            generation: 1,
        };
        let (live, other, dead) = (handle(41), handle(42), handle(43));
        let probes = Cell::new(0u32);
        let mut cache = [None; GraphicsContext::DESCRIPTOR_LIVE_CACHE_SLOTS];
        let mut check = |cache: &mut [Option<GraphicsHandle>], resource: GraphicsHandle| {
            GraphicsContext::descriptor_resource_live_cached(resource, cache, |candidate| {
                probes.set(probes.get() + 1);
                candidate != dead
            })
        };
        // Repeated views of one live resource: one probe, then hits.
        assert!(check(&mut cache, live));
        assert!(check(&mut cache, live));
        assert!(check(&mut cache, live));
        assert_eq!(probes.get(), 1, "repeat slots must reuse the proof");
        // A distinct live resource probes once and is then cached too.
        assert!(check(&mut cache, other));
        assert!(check(&mut cache, other));
        assert_eq!(probes.get(), 2);
        // Dead handles fail and are not cached: every sighting probes.
        assert!(!check(&mut cache, dead));
        assert!(!check(&mut cache, dead));
        assert_eq!(probes.get(), 4);
        // Fill the remaining slots, then an uncached distinct resource
        // probes on every sighting while cached ones still hit.
        for id in 100..100 + (GraphicsContext::DESCRIPTOR_LIVE_CACHE_SLOTS as u32 - 2) {
            assert!(check(&mut cache, handle(id)));
        }
        let probes_when_full = probes.get();
        let overflow = handle(999);
        assert!(check(&mut cache, overflow));
        assert!(check(&mut cache, overflow));
        assert_eq!(probes.get(), probes_when_full + 2);
        assert!(check(&mut cache, live));
        assert_eq!(probes.get(), probes_when_full + 2);
    }

    /// Spanning-view guard (the GDK reference #278/#258): a buffer view whose
    /// span runs past its live resource's capacity fails the table check
    /// on the CPU, while an in-span view and a texture SRV (whose span
    /// this check does not second-guess) still pass. The view is written
    /// directly, bypassing creation-side validation, as a plain-store
    /// adopted descriptor can arrive.
    #[test]
    fn descriptor_table_check_rejects_view_spanning_past_backing() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let buffer = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 64,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        let heap = g
            .create_com_descriptor_heap_at(device, 0, 4, true, Some(0x20_000))
            .unwrap();
        let slot0 = g.cpu_descriptor_handle_for_heap_start(heap).unwrap();
        let ranges = [Rts0Range {
            kind: 0,
            count: 1,
            register: 0,
            space: 0,
            flags: 0,
            offset: 0,
        }];
        let write = |g: &mut GraphicsContext, descriptor: Descriptor| {
            g.write_descriptor(
                slot0,
                DescriptorHeapType::CbvSrvUav,
                descriptor,
                Some(device),
            )
            .unwrap();
        };
        // In-span: offset 32 + 8 elements * 4 bytes == capacity 64.
        write(
            &mut g,
            Descriptor::RawBufferSrv {
                resource: buffer,
                _offset: 32,
                _element_count: 8,
            },
        );
        assert!(
            g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &ranges, 0)
                .is_ok()
        );
        // Spanning: one element past the end.
        write(
            &mut g,
            Descriptor::RawBufferSrv {
                resource: buffer,
                _offset: 32,
                _element_count: 9,
            },
        );
        assert_eq!(
            g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &ranges, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
        // Overflow must not wrap in-bounds.
        write(
            &mut g,
            Descriptor::Cbv {
                resource: buffer,
                offset: u64::MAX - 8,
                size: 256,
            },
        );
        assert_eq!(
            g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &ranges, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
        // Texture SRVs carry no buffer span for this guard to judge.
        write(
            &mut g,
            Descriptor::Srv {
                resource: buffer,
                format: TextureFormat::Rgba8Unorm,
                level: 0,
            },
        );
        assert!(
            g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &ranges, 0)
                .is_ok()
        );
        // Guest-backed texture: binding proven backing drops the shadow
        // bytes (`data` empty, `shadow_len` kept). A raw view spanning
        // exactly the proven span must pass on `shadow_len` capacity,
        // and one element past it must still fail — capacity must not
        // collapse to 0, nor become unbounded.
        let texture = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Texture2D,
                    width: 8,
                    height: 2,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        g.bind_proven_guest_backing(texture, 0x10_000, 4096).unwrap();
        assert_eq!(g.resources[&texture].data.len(), 0);
        assert_eq!(g.resources[&texture].shadow_len, 64);
        write(
            &mut g,
            Descriptor::RawBufferSrv {
                resource: texture,
                _offset: 32,
                _element_count: 8,
            },
        );
        assert!(
            g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &ranges, 0)
                .is_ok(),
            "in-span view over dropped-shadow backing must pass on shadow_len"
        );
        write(
            &mut g,
            Descriptor::RawBufferSrv {
                resource: texture,
                _offset: 32,
                _element_count: 9,
            },
        );
        assert_eq!(
            g.check_table_descriptors_live(&g.descriptor_heaps[&heap.id], &ranges, 0),
            Err(GraphicsError::ResourceLifetimeViolation)
        );
    }

    /// The span-capacity memo keeps alternating resources resident: the
    /// former single-entry memo re-probed on every A,B,A,B alternation,
    /// the 8-entry memo probes once per distinct resource. Once full,
    /// insertion overwrites in round-robin order (the first-filled slot
    /// goes first), and absent resources are never cached.
    #[test]
    fn descriptor_span_capacity_cache_reuses_alternating_resources() {
        use std::cell::Cell;
        let handle = |id: u32| GraphicsHandle {
            id,
            generation: 1,
        };
        let probes = Cell::new(0u32);
        let mut cached = |cache: &mut [Option<(GraphicsHandle, u64)>],
                          next: &mut usize,
                          resource: GraphicsHandle| {
            GraphicsContext::descriptor_span_capacity_cached(cache, next, resource, |candidate| {
                probes.set(probes.get() + 1);
                (candidate.id != 999).then_some(u64::from(candidate.id) * 10)
            })
        };
        let mut cache = [None; GraphicsContext::DESCRIPTOR_SPAN_CACHE_SLOTS];
        let mut next = 0usize;
        for resource in [handle(1), handle(2), handle(1), handle(2), handle(1)] {
            assert_eq!(
                cached(&mut cache, &mut next, resource),
                Some(u64::from(resource.id) * 10)
            );
        }
        assert_eq!(probes.get(), 2, "alternating resources must not re-probe");
        // Absent resources return None and are not cached.
        assert_eq!(cached(&mut cache, &mut next, handle(999)), None);
        assert_eq!(cached(&mut cache, &mut next, handle(999)), None);
        assert_eq!(probes.get(), 4);
        // Fill the remaining slots, then one more distinct resource
        // overwrites the first-filled slot in round-robin order.
        for id in 3..3 + (GraphicsContext::DESCRIPTOR_SPAN_CACHE_SLOTS as u32 - 2) {
            assert!(cached(&mut cache, &mut next, handle(id)).is_some());
        }
        let probes_when_full = probes.get();
        assert!(cached(&mut cache, &mut next, handle(500)).is_some());
        assert_eq!(probes.get(), probes_when_full + 1);
        // handle(1) was first-filled and is evicted; handle(2) survives.
        // Check the survivor first: re-inserting handle(1) overwrites the
        // next round-robin slot (handle(2)), which then re-probes too.
        assert!(cached(&mut cache, &mut next, handle(2)).is_some());
        assert_eq!(probes.get(), probes_when_full + 1);
        assert!(cached(&mut cache, &mut next, handle(1)).is_some());
        assert_eq!(probes.get(), probes_when_full + 2);
    }

    /// `descriptor_view_resource` covers every resource-bearing variant,
    /// and the sparse admission-only variants correctly report none:
    /// they carry a guest address/byte span, no `GraphicsHandle`, so
    /// there is no resource whose liveness the table check could probe
    /// (inventing one would misattribute). Their rejection stays with
    /// the downstream binder that faults them by name.
    #[test]
    fn descriptor_view_resource_sparse_variants_have_no_resource() {
        let resource = GraphicsHandle {
            id: 9,
            generation: 1,
        };
        assert_eq!(
            GraphicsContext::descriptor_view_resource(Descriptor::Srv {
                resource,
                format: TextureFormat::Rgba8Unorm,
                level: 0,
            }),
            Some(resource)
        );
        assert_eq!(
            GraphicsContext::descriptor_view_resource(Descriptor::PhoenixV17MsaaSrv {
                resource,
                format: 28,
            }),
            Some(resource)
        );
        assert_eq!(
            GraphicsContext::descriptor_view_resource(Descriptor::SparseTextureSrv {
                _address: 0x1_0000,
                _bytes: 4096,
                _format: 28,
                _dimension: 0,
                _width: 64,
                _height: 64,
            }),
            None
        );
        assert_eq!(
            GraphicsContext::descriptor_view_resource(Descriptor::SparseTypedTextureSrv {
                _format: 28,
                _dimension: 0,
                _address: 0x1_0000,
                _bytes: 4096,
                _width: 64,
                _height: 64,
            }),
            None
        );
        assert_eq!(
            GraphicsContext::descriptor_view_resource(Descriptor::NullSrv {
                dimension: SrvDimension::Texture2D,
                format: 28,
            }),
            None
        );
    }

    /// The sampled-log gate emits exactly the first occurrence and
    /// every 120th thereafter, counting every occurrence in between.
    #[test]
    fn submit_sync_log_sample_emits_first_and_every_120th() {
        let counter: &'static std::sync::atomic::AtomicU64 =
            Box::leak(Box::new(std::sync::atomic::AtomicU64::new(0)));
        assert_eq!(submit_sync_log_sample(counter), Some(1));
        for expected in 2..120u64 {
            assert_eq!(submit_sync_log_sample(counter), None, "n={expected}");
        }
        assert_eq!(submit_sync_log_sample(counter), Some(120));
        assert_eq!(submit_sync_log_sample(counter), None);
    }

    /// Wrap detection fires only on a decrease: rising or equal indices
    /// are progression, a 215 -> 0 step in a 216-cycle is a wrap.
    #[test]
    fn table_bind_wrap_detected_only_on_decrease() {
        assert!(!table_bind_wrap_detected(0, 0));
        assert!(!table_bind_wrap_detected(10, 11));
        assert!(!table_bind_wrap_detected(10, 10));
        assert!(table_bind_wrap_detected(215, 0));
        assert!(table_bind_wrap_detected(1, 0));

        let mut prev = 0usize;
        let mut wraps = 0usize;
        for i in 0..(216 * 3) {
            let cur = i % 216;
            if table_bind_wrap_detected(prev, cur) {
                wraps += 1;
            }
            prev = cur;
        }
        assert_eq!(wraps, 2);
    }

    /// The display-clear toggle is a process singleton: repeated reads
    /// return the cached value instead of re-locking the environment.
    #[test]
    fn display_clear_flag_is_a_stable_singleton_read() {
        assert_eq!(
            phoenix_v36_4_display_clear_enabled(),
            phoenix_v36_4_display_clear_enabled()
        );
    }
}

#[cfg(test)]
mod dispatch_counted_drop_tests {
    use super::*;

    fn dispatch_fixture() -> (GraphicsContext, PhoenixV36ExecCtx<'static>, GraphicsHandle) {
        // The ctx borrows nothing from `g` (snapshot is an Arc, memory is
        // leaked for the fixture's lifetime), so a 'static ctx is sound here.
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let pipeline = g.allocate_handle();
        g.rdna2_pipelines.insert(
            pipeline,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                phoenix_v36_graphics: None,
                phoenix_v27_roots: None,
                device,
                compiled: None,
                abi: None,
            },
        );
        g.bump_rdna2_pipelines_version();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let memory: &'static GuestMemory = Box::leak(Box::new(GuestMemory::new()));
        let ctx = PhoenixV36ExecCtx {
            queue,
            list,
            device,
            list_type: CommandListType::Direct,
            memory_access: PhoenixV27Memory::ReadOnly(memory),
            backend_renderer: None,
            textured_renderer: None,
            backend_id: GraphicsBackendId::SoftwareReference,
            rdna2_backend: None,
            rdna2_geometry_backend: None,
            rdna2_pipelines_snapshot: g.rdna2_pipelines_snapshot_arc(),
        };
        (g, ctx, pipeline)
    }

    #[test]
    fn dispatch_is_counted_drop_not_wildcard_error_and_zero_is_noop() {
        let (mut g, mut ctx, pipeline) = dispatch_fixture();
        let mut st = PhoenixV36ExecState::new();
        let cmd = GraphicsCommand::Dispatch {
            pipeline,
            group_count_x: 129_600,
            group_count_y: 1,
            group_count_z: 1,
        };
        let before = GraphicsContext::dropped_compute_dispatch_count();
        let groups_before = GraphicsContext::dropped_compute_group_count();
        let builder_before = GraphicsContext::dropped_bvh_builder_dispatch_count();
        let builder_groups_before = GraphicsContext::dropped_bvh_builder_group_count();
        // Applied (Ok(true)): counted + logged, list continues — not the
        // wildcard "state-bind command reached clone apply path" error.
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &cmd, 0)
                .unwrap()
        );
        assert_eq!(
            GraphicsContext::dropped_compute_dispatch_count(),
            before + 1
        );
        assert_eq!(
            GraphicsContext::dropped_compute_group_count(),
            groups_before + 129_600
        );
        // A generic counted drop is not builder work: with no builder
        // provenance recorded on the dispatch, the separate BVH-builder
        // counters must not move (see DROPPED_BVH_BUILDER_DISPATCHES).
        assert_eq!(
            GraphicsContext::dropped_bvh_builder_dispatch_count(),
            builder_before
        );
        assert_eq!(
            GraphicsContext::dropped_bvh_builder_group_count(),
            builder_groups_before
        );

        // Zero groups in any dimension: no work requested, not a drop.
        let empty = GraphicsCommand::Dispatch {
            pipeline,
            group_count_x: 0,
            group_count_y: 4,
            group_count_z: 1,
        };
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &empty, 0)
                .unwrap()
        );
        assert_eq!(
            GraphicsContext::dropped_compute_dispatch_count(),
            before + 1
        );
        assert_eq!(
            GraphicsContext::dropped_bvh_builder_dispatch_count(),
            builder_before
        );

        // Unknown pipeline: fails closed, and is not counted as a drop.
        let unknown = GraphicsCommand::Dispatch {
            pipeline: GraphicsHandle {
                id: 1 << 30,
                generation: 7,
            },
            group_count_x: 1,
            group_count_y: 1,
            group_count_z: 1,
        };
        assert_eq!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &unknown, 0),
            Err(GraphicsError::InvalidDescriptor)
        );
        assert_eq!(
            GraphicsContext::dropped_compute_dispatch_count(),
            before + 1
        );

        // Bound-check phases (kept in this one test: the dropped
        // counters are process-wide, so a second test asserting exact
        // deltas on them would race this one). The phases above ran
        // with no pipeline bound on the executing state
        // (`active_rdna2_pipeline == None`), i.e. the unbound case:
        // counted drop, not a fault.
        //
        // Bound pipeline matches, but a used root parameter holds a
        // CBV view with no bound root signature to declare it: a
        // kind-incompatible lineage, still a counted drop.
        let bound_cmd = GraphicsCommand::Dispatch {
            pipeline,
            group_count_x: 2,
            group_count_y: 1,
            group_count_z: 1,
        };
        let mut st = PhoenixV36ExecState::new();
        st.active_rdna2_pipeline = Some(pipeline);
        st.bindings.root_cbvs.insert(0, 0x1000);
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &bound_cmd, 0)
                .unwrap()
        );
        assert_eq!(
            GraphicsContext::dropped_compute_dispatch_count(),
            before + 2
        );

        // Bound pipeline matches and no used root parameters are held:
        // the generic no-compute-executor counted drop.
        let mut st = PhoenixV36ExecState::new();
        st.active_rdna2_pipeline = Some(pipeline);
        assert!(
            g.phoenix_v36_apply_command(&mut ctx, &mut st, &bound_cmd, 0)
                .unwrap()
        );
        assert_eq!(
            GraphicsContext::dropped_compute_dispatch_count(),
            before + 3
        );
    }

    #[test]
    fn indirect_dispatch_args_materialize_as_owned_snapshots() {
        // Pure snapshot semantics (no counters touched, so this
        // cannot race the sole-toucher counter tests above or in
        // `execute_indirect_tests`): kinds 2/105 snapshot the first
        // three words per record; draw kinds snapshot nothing.
        let records = [[2u32, 1, 1, 99, 99], [3, 1, 1, 0, 0], [0, 1, 1, 0, 0]];
        let expected = vec![[2, 1, 1], [3, 1, 1], [0, 1, 1]];
        assert_eq!(materialize_indirect_dispatch_args(2, &records), expected);
        assert_eq!(materialize_indirect_dispatch_args(105, &records), expected);
        assert!(materialize_indirect_dispatch_args(0, &records).is_empty());
        assert!(materialize_indirect_dispatch_args(1, &records).is_empty());
        // Work-bearing = every axis nonzero (the dispatch arm's
        // zero-product no-op rule); the third record asks for none.
        let asked: Vec<bool> = expected.iter().map(|g| dispatch_args_ask_for_work(g)).collect();
        assert_eq!(asked, vec![true, true, false]);
    }

    #[test]
    fn guest_compute_drop_reason_precedence_is_pure() {
        // Bound/root lineage faults outrank the env-on reason; the
        // env-on reason outranks compiled-program state; env-off
        // keeps the historical reasons verbatim.
        assert_eq!(
            guest_compute_dispatch_drop_reason(true, false, false, false),
            "unbound-pipeline"
        );
        assert_eq!(
            guest_compute_dispatch_drop_reason(true, true, false, true),
            "root-param-kind-mismatch"
        );
        assert_eq!(
            guest_compute_dispatch_drop_reason(true, true, true, false),
            "guest-compute-env-on-no-executor-missing-abi"
        );
        assert_eq!(
            guest_compute_dispatch_drop_reason(true, true, true, true),
            "guest-compute-env-on-no-executor-missing-abi"
        );
        assert_eq!(
            guest_compute_dispatch_drop_reason(false, true, true, false),
            "no-compiled-program"
        );
        assert_eq!(
            guest_compute_dispatch_drop_reason(false, true, true, true),
            "pipeline-has-no-compute-program"
        );
    }

    #[test]
    fn guest_compute_flag_is_a_stable_singleton_read() {
        assert_eq!(guest_compute_enabled(), guest_compute_enabled());
    }

    /// Threshold parsing: absent/empty/unparseable keep the default
    /// 128; a decimal value (trimmed) wins, including the deliberate
    /// always-concurrent 0. Pure — no env singleton touched.
    #[test]
    fn concurrent_dispatch_threshold_parse_defaults_and_overrides() {
        assert_eq!(parse_concurrent_dispatch_threshold(None), 128);
        assert_eq!(parse_concurrent_dispatch_threshold(Some("")), 128);
        assert_eq!(parse_concurrent_dispatch_threshold(Some("abc")), 128);
        assert_eq!(parse_concurrent_dispatch_threshold(Some("-1")), 128);
        assert_eq!(
            parse_concurrent_dispatch_threshold(Some("99999999999999999999999999")),
            128
        );
        assert_eq!(parse_concurrent_dispatch_threshold(Some("128")), 128);
        assert_eq!(parse_concurrent_dispatch_threshold(Some(" 64 ")), 64);
        assert_eq!(parse_concurrent_dispatch_threshold(Some("0")), 0);
        assert_eq!(
            DEFAULT_CONCURRENT_DISPATCH_THRESHOLD, 128,
            "pinned default the the Wine reference launcher-shaped lookahead uses"
        );
    }

    #[test]
    fn concurrent_dispatch_threshold_is_a_stable_singleton_read() {
        assert_eq!(
            concurrent_dispatch_threshold(),
            concurrent_dispatch_threshold()
        );
    }

    /// The eligibility boundary: at-or-above threshold qualifies, one
    /// below does not, threshold 0 qualifies any work-bearing run,
    /// and a zero lookahead never qualifies.
    #[test]
    fn dispatch_run_encoding_threshold_boundary() {
        assert_eq!(
            dispatch_run_encoding(128, 128),
            DispatchRunEncoding::Concurrent
        );
        assert_eq!(dispatch_run_encoding(127, 128), DispatchRunEncoding::Serial);
        assert_eq!(
            dispatch_run_encoding(129, 128),
            DispatchRunEncoding::Concurrent
        );
        assert_eq!(dispatch_run_encoding(1, 0), DispatchRunEncoding::Concurrent);
        assert_eq!(dispatch_run_encoding(0, 0), DispatchRunEncoding::Serial);
        assert_eq!(dispatch_run_encoding(0, 128), DispatchRunEncoding::Serial);
        assert_eq!(dispatch_run_encoding(1, 1), DispatchRunEncoding::Concurrent);
    }

    fn lookahead_fixture_commands() -> (GraphicsHandle, Vec<GraphicsCommand>) {
        let pipeline = GraphicsHandle {
            id: 7,
            generation: 0,
        };
        let dispatch = |x: u32, y: u32, z: u32| GraphicsCommand::Dispatch {
            pipeline,
            group_count_x: x,
            group_count_y: y,
            group_count_z: z,
        };
        (
            pipeline,
            vec![
                dispatch(1, 1, 1), // 0: work
                GraphicsCommand::UavBarrier { resource: None }, // 1: transparent
                dispatch(0, 1, 1),                               // 2: zero-group, transparent
                GraphicsCommand::ResourceBarrier {
                    resource: pipeline,
                    before: ResourceStates::COMMON,
                    after: ResourceStates::COMMON,
                }, // 3: transparent
                dispatch(2, 1, 1), // 4: work
                GraphicsCommand::SetViewport {
                    width: 1,
                    height: 1,
                }, // 5: run breaker
                dispatch(3, 1, 1), // 6: work, next run
            ],
        )
    }

    /// Forward lookahead: transparent barriers and zero-group
    /// dispatches are skipped (not counted), the first breaker ends
    /// the run, and the count stops at the threshold cap.
    #[test]
    fn dispatch_run_lookahead_skips_transparent_and_stops_at_breaker() {
        let (_pipeline, commands) = lookahead_fixture_commands();
        assert_eq!(dispatch_run_lookahead(&commands, 0, 128), 2);
        assert_eq!(dispatch_run_lookahead(&commands, 4, 128), 1);
        assert_eq!(dispatch_run_lookahead(&commands, 6, 128), 1);
        // A breaker at the start counts nothing; out of range neither.
        assert_eq!(dispatch_run_lookahead(&commands, 5, 128), 0);
        assert_eq!(dispatch_run_lookahead(&commands, 99, 128), 0);
        // Capped at the threshold: two work dispatches exist, cap 1.
        assert_eq!(dispatch_run_lookahead(&commands, 0, 1), 1);
        // Threshold 0 still caps the scan at one dispatch.
        assert_eq!(dispatch_run_lookahead(&commands, 0, 0), 1);
        // Barrier-only tail after one dispatch.
        let (_p, tail) = lookahead_fixture_commands();
        let tail = &tail[..2];
        assert_eq!(dispatch_run_lookahead(tail, 0, 128), 1);
    }

    /// Run-start detection and the combined classification: only the
    /// first work-bearing dispatch of a run classifies, mid-run and
    /// zero-group positions stay serial with no lookahead.
    #[test]
    fn dispatch_run_start_and_classify_only_at_run_start() {
        let (pipeline, commands) = lookahead_fixture_commands();
        assert!(dispatch_run_starts_at(&commands, 0));
        // Index 2 is a zero-group dispatch after a work dispatch and a
        // barrier: mid-run.
        assert!(!dispatch_run_starts_at(&commands, 2));
        // Index 4 directly follows transparent commands back to the
        // work dispatch at 0: mid-run.
        assert!(!dispatch_run_starts_at(&commands, 4));
        // Index 6 follows a breaker: a new run start.
        assert!(dispatch_run_starts_at(&commands, 6));
        assert_eq!(
            classify_concurrent_dispatch_run(&commands, 0, 2),
            (DispatchRunEncoding::Concurrent, 2)
        );
        assert_eq!(
            classify_concurrent_dispatch_run(&commands, 0, 3),
            (DispatchRunEncoding::Serial, 2)
        );
        assert_eq!(
            classify_concurrent_dispatch_run(&commands, 4, 1),
            (DispatchRunEncoding::Serial, 0),
            "mid-run dispatch never re-classifies the run"
        );
        assert_eq!(
            classify_concurrent_dispatch_run(&commands, 2, 1),
            (DispatchRunEncoding::Serial, 0),
            "zero-group dispatch asks for no work"
        );
        assert_eq!(
            classify_concurrent_dispatch_run(&commands, 5, 1),
            (DispatchRunEncoding::Serial, 0)
        );
        assert_eq!(
            classify_concurrent_dispatch_run(&commands, 99, 1),
            (DispatchRunEncoding::Serial, 0)
        );
        // A barrier before any dispatch does not suppress run start.
        let barrier_first = vec![
            GraphicsCommand::UavBarrier { resource: None },
            GraphicsCommand::Dispatch {
                pipeline,
                group_count_x: 1,
                group_count_y: 1,
                group_count_z: 1,
            },
        ];
        assert!(dispatch_run_starts_at(&barrier_first, 1));
        assert_eq!(
            classify_concurrent_dispatch_run(&barrier_first, 1, 1),
            (DispatchRunEncoding::Concurrent, 1)
        );
    }

    /// The default-threshold boundary over a recorded-shape list:
    /// exactly 128 consecutive work dispatches classify concurrent at
    /// the default; 127 stay serial.
    #[test]
    fn concurrent_run_at_default_threshold_boundary() {
        let pipeline = GraphicsHandle {
            id: 8,
            generation: 0,
        };
        let run = |n: usize| -> Vec<GraphicsCommand> {
            (0..n)
                .map(|_| GraphicsCommand::Dispatch {
                    pipeline,
                    group_count_x: 1,
                    group_count_y: 1,
                    group_count_z: 1,
                })
                .collect()
        };
        let at = run(DEFAULT_CONCURRENT_DISPATCH_THRESHOLD);
        assert_eq!(
            classify_concurrent_dispatch_run(&at, 0, DEFAULT_CONCURRENT_DISPATCH_THRESHOLD),
            (DispatchRunEncoding::Concurrent, 128)
        );
        let below = run(DEFAULT_CONCURRENT_DISPATCH_THRESHOLD - 1);
        assert_eq!(
            classify_concurrent_dispatch_run(&below, 0, DEFAULT_CONCURRENT_DISPATCH_THRESHOLD),
            (DispatchRunEncoding::Serial, 127)
        );
        // The scan stops at the cap even when the run continues past it.
        let above = run(200);
        assert_eq!(dispatch_run_lookahead(&above, 0, 128), 128);
    }

    /// Indirect lookahead over materialized args: zero-group records
    /// are transparent, the count caps at the threshold.
    #[test]
    fn indirect_dispatch_run_lookahead_counts_work_bearing_capped() {
        let args = [[1, 1, 1], [2, 2, 2], [0, 0, 0], [3, 3, 3]];
        assert_eq!(indirect_dispatch_run_lookahead(&args, 128), 3);
        assert_eq!(indirect_dispatch_run_lookahead(&args, 2), 2);
        assert_eq!(indirect_dispatch_run_lookahead(&args, 0), 1);
        assert_eq!(indirect_dispatch_run_lookahead(&[], 128), 0);
        assert_eq!(
            dispatch_run_encoding(
                indirect_dispatch_run_lookahead(&args, 3),
                3
            ),
            DispatchRunEncoding::Concurrent
        );
    }

    /// The note helper is the sole toucher of the concurrent-run
    /// counter in the test suite (kept in this one test so the delta
    /// cannot race another note). It moves only that counter.
    #[test]
    fn concurrent_dispatch_run_note_increments_run_counter() {
        let before = GraphicsContext::concurrent_dispatch_run_count();
        note_concurrent_dispatch_run(
            GraphicsHandle {
                id: 9,
                generation: 0,
            },
            128,
            128,
        );
        assert_eq!(GraphicsContext::concurrent_dispatch_run_count(), before + 1);
    }
}

#[cfg(test)]
mod fence_wait_tests {
    use super::*;

    struct CrossQueueFenceFixture {
        g: GraphicsContext,
        m: GuestMemory,
        device: GraphicsHandle,
        producer_q: GraphicsHandle,
        consumer_q: GraphicsHandle,
        fence: GraphicsHandle,
        consumer: GraphicsHandle,
    }

    /// Producer list suspended at a `WaitValue` on the cell, with its fence
    /// signal queued behind it on its own queue; consumer queue waits on
    /// that fence, then runs a wait-free synchronous list.
    fn cross_queue_fence_fixture(cell: u64) -> CrossQueueFenceFixture {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let pa = g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let ca = g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let producer = g
            .create_command_list(d, pa, CommandListType::Direct)
            .unwrap();
        let consumer = g
            .create_command_list(d, ca, CommandListType::Direct)
            .unwrap();
        let producer_q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let consumer_q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let f = g.create_fence(d, 0).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10000, &cell.to_le_bytes()).unwrap();
        g.phoenix_v30_record_wait(producer, &m, 0x10000, 8, 3, 1, u64::MAX)
            .unwrap();
        g.phoenix_v30_record_write(producer, &m, 0x10008, 4, 42)
            .unwrap();
        g.close_command_list(producer).unwrap();
        g.phoenix_v30_record_write(consumer, &m, 0x1000c, 4, 77)
            .unwrap();
        g.close_command_list(consumer).unwrap();
        g.phoenix_v36_enqueue(producer_q, &[producer]).unwrap();
        g.queue_signal(producer_q, f, 5).unwrap();
        g.queue_wait(consumer_q, f, 5).unwrap();
        CrossQueueFenceFixture {
            g,
            m,
            device: d,
            producer_q,
            consumer_q,
            fence: f,
            consumer,
        }
    }

    #[test]
    fn guest_wait_queues_consumer_until_producer_signals() {
        let mut fx = cross_queue_fence_fixture(0);
        fx.g.phoenix_v27_execute_guest_lists(fx.consumer_q, &[fx.consumer], &mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 0);
        assert!(fx.g.phoenix_v36_pending(fx.consumer_q));
        fx.m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        fx.g.phoenix_v36_pump(&mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 77);
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 1);
    }

    #[test]
    fn guest_batch_accepts_88_lists_and_failed_signal_prevents_reuse() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
        let mut memory = GuestMemory::new();
        let mut lists = Vec::new();
        for _ in 0..88 {
            let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
            g.close_command_list(list).unwrap();
            lists.push(list);
        }
        g.phoenix_v27_execute_guest_lists(q, &lists, &mut memory).unwrap();
        g.note_guest_submission(q, &lists);
        g.note_guest_signal(q, false);
        assert_eq!(g.queue_completion_stats(q).unwrap().submitted, 88);
        assert!(g.reset_command_list(lists[0], a).is_err());
        assert!(g.reset_command_allocator(a).is_err());
    }

    // The guest synchronous route (guest_exec cap site): an 88-list batch
    // whose first list is marker-only (a single write) executes as real
    // work — the write lands and the list retires with the other 87.
    #[test]
    fn submit_88_lists_marker_only_list_is_real_work() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut lists = Vec::new();
        for i in 0..88 {
            let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
            if i == 0 {
                g.phoenix_v30_record_write(list, &memory, 0x10008, 4, 4242)
                    .unwrap();
            }
            g.close_command_list(list).unwrap();
            lists.push(list);
        }
        g.phoenix_v27_execute_guest_lists(q, &lists, &mut memory).unwrap();
        assert_eq!(g.queue_completion_stats(q).unwrap().submitted, 88);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 88);
        assert_eq!(memory.read_u32(0x10008).unwrap(), 4242);
    }

    // The shared bound still rejects before any work: 4097 lists are
    // refused by the synchronous batch entry and nothing is submitted.
    #[test]
    fn submit_rejects_4097_lists_before_any_work() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
        let memory = GuestMemory::new();
        let mut lists = Vec::new();
        for _ in 0..4097 {
            let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
            g.close_command_list(list).unwrap();
            lists.push(list);
        }
        assert!(g.execute_command_lists(q, &lists, &memory).is_err());
        assert_eq!(g.queue_completion_stats(q).unwrap().submitted, 0);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
    }

    #[test]
    fn guest_wait_accepts_unaligned_unknown_and_absent_inputs() {
        let mut fx = cross_queue_fence_fixture(0);
        fx.m.write_u32(0x10001, 91).unwrap();
        assert!(GraphicsContext::guest_wait_met(&fx.m, 0x10001, 4, 3, 91, !0).unwrap());
        assert!(!GraphicsContext::guest_wait_met(&fx.m, 0x10001, 4, 3, 92, !0).unwrap());
        assert!(GraphicsContext::guest_wait_met(&fx.m, 0x10001, 4, 999, 92, !0).unwrap());
        assert!(GraphicsContext::guest_wait_met(&fx.m, 0x20000, 8, 3, 92, !0).unwrap());
    }

    #[test]
    fn fence_wait_sync_execute_pumps_queued_producer_signal() {
        // The producer's wait is already met in memory, so pumping it at
        // the synchronous execute applies its signal (value 5) before the
        // consumer queue's wait is checked, and the consumer list runs.
        let mut fx = cross_queue_fence_fixture(1);
        assert_eq!(fx.g.fence_completed_value(fx.fence).unwrap(), 0);
        fx.g.phoenix_v27_execute_guest_lists_with(fx.consumer_q, &[fx.consumer], &mut fx.m, false)
            .unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 42);
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 77);
        assert_eq!(fx.g.fence_completed_value(fx.fence).unwrap(), 5);
        assert!(!fx.g.phoenix_v36_pending(fx.producer_q));
    }

    #[test]
    fn fence_wait_sync_execute_holds_when_producer_cannot_signal() {
        // The producer's wait is unmet, so no pump can reach its signal:
        // the synchronous execute must not fault on the unmet fence wait.
        // The consumer submission is held on its queue's cooperative
        // tail, nothing runs early, and the producer stays suspended
        // (never a fake pass). Once the producer can run and signal,
        // the held consumer drains in order.
        let mut fx = cross_queue_fence_fixture(0);
        fx.g.phoenix_v27_execute_guest_lists_with(
            fx.consumer_q,
            &[fx.consumer],
            &mut fx.m,
            false,
        )
        .unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 0);
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 0);
        assert_eq!(fx.g.fence_completed_value(fx.fence).unwrap(), 0);
        assert!(fx.g.phoenix_v36_pending(fx.producer_q));
        assert!(fx.g.phoenix_v36_pending(fx.consumer_q));
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 0);
        fx.m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        fx.g.phoenix_v36_pump(&mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 42);
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 77);
        assert_eq!(fx.g.fence_completed_value(fx.fence).unwrap(), 5);
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 1);
    }

    #[test]
    fn fence_wait_readonly_sync_execute_holds_instead_of_faulting() {
        // The public read-only execute path has no live memory to pump
        // with: an unsatisfied queue fence wait holds the submission on
        // the cooperative tail and returns Ok, never FenceTimeout. A
        // later live pump runs producer then consumer in order.
        let mut fx = cross_queue_fence_fixture(0);
        fx.g.execute_command_list(fx.consumer_q, fx.consumer, &fx.m)
            .unwrap();
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 0);
        assert!(fx.g.phoenix_v36_pending(fx.consumer_q));
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 0);
        fx.m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        fx.g.phoenix_v36_pump(&mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 42);
        assert_eq!(fx.m.read_u32(0x1000c).unwrap(), 77);
        assert_eq!(fx.g.queue_retired_submissions(fx.consumer_q).unwrap(), 1);
    }

    #[test]
    fn pending_v36_jobs_hold_sync_submission_behind_them_in_order() {
        // A queue with pending cooperative jobs ahead of a synchronous
        // submission holds that submission behind them (previously an
        // Unsupported error): the suspended producer runs first, then
        // the held wait-free list, each exactly once.
        let mut fx = cross_queue_fence_fixture(0);
        let d = fx.device;
        let a2 = fx
            .g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let second = fx
            .g
            .create_command_list(d, a2, CommandListType::Direct)
            .unwrap();
        fx.g.phoenix_v30_record_write(second, &fx.m, 0x10010, 4, 55)
            .unwrap();
        fx.g.close_command_list(second).unwrap();
        fx.g.execute_command_list(fx.producer_q, second, &fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x10010).unwrap(), 0);
        assert_eq!(fx.g.queue_retired_submissions(fx.producer_q).unwrap(), 0);
        fx.m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        fx.g.phoenix_v36_pump(&mut fx.m).unwrap();
        assert_eq!(fx.m.read_u32(0x10008).unwrap(), 42);
        assert_eq!(fx.m.read_u32(0x10010).unwrap(), 55);
        assert_eq!(fx.g.queue_retired_submissions(fx.producer_q).unwrap(), 2);
    }

    #[test]
    fn guest_successful_signal_allows_list_reuse() {
        // Companion to the failed-signal quarantine: a trailing signal
        // that succeeds clears the sent tracking without quarantining
        // the list, so it can be reset and reused.
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let a = g.create_command_allocator(d, CommandListType::Direct).unwrap();
        let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
        g.close_command_list(list).unwrap();
        let mut memory = GuestMemory::new();
        g.phoenix_v27_execute_guest_lists(q, &[list], &mut memory).unwrap();
        g.note_guest_submission(q, &[list]);
        g.note_guest_signal(q, true);
        assert!(!g.signal_failed_for(list));
        g.reset_command_list(list, a).unwrap();
    }

    #[test]
    fn fence_signal_completed_value_is_monotonic() {
        // A CPU signal publishes its value to the completed value at once;
        // an equal re-signal is admitted, a decreasing one is refused and
        // never rewinds what waiters and fence cells observe.
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let f = g.create_fence(d, 0).unwrap();
        g.fence_signal(f, 5).unwrap();
        assert_eq!(g.fence_completed_value(f).unwrap(), 5);
        g.fence_signal(f, 5).unwrap();
        assert_eq!(g.fence_completed_value(f).unwrap(), 5);
        assert!(g.fence_signal(f, 3).is_err());
        assert_eq!(g.fence_completed_value(f).unwrap(), 5);
    }
}

/// Timestamp-deferral region: `PhoenixV33bTimestamp` stores land only
/// when the flight completes (larp `defer_write` / `Late::Write`), never
/// at the timestamp's place in a list that then suspends.
#[cfg(test)]
mod timestamp_deferred_tests {
    use super::*;

    fn fixture() -> (
        GraphicsContext,
        GuestMemory,
        GraphicsHandle,
        GraphicsHandle,
        GraphicsHandle,
    ) {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let a = g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let l = g
            .create_command_list(d, a, CommandListType::Direct)
            .unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_bytes(0x10008, &u64::MAX.to_le_bytes()).unwrap();
        (g, m, l, q, a)
    }

    #[test]
    fn timestamp_deferred_until_v36_wait_completes() {
        let (mut g, mut m, l, q, _a) = fixture();
        g.phoenix_v33b_record_timestamp(l, &m, 0x10008).unwrap();
        g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 7, 1, u64::MAX)
            .unwrap();
        g.phoenix_v30_record_write(l, &m, 0x10010, 4, 19).unwrap();
        g.close_command_list(l).unwrap();
        g.phoenix_v36_enqueue(q, &[l]).unwrap();
        g.phoenix_v36_pump(&mut m).unwrap();
        // Suspended at the wait after applying the timestamp command:
        // the cell still holds the sentinel, nothing retired.
        assert!(g.phoenix_v36_pending(q));
        assert_eq!(m.read_u64(0x10008).unwrap(), u64::MAX);
        assert_eq!(m.read_u32(0x10010).unwrap(), 0);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
        let before = monotonic_nanos() / 10;
        m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        g.phoenix_v36_pump(&mut m).unwrap();
        let after = monotonic_nanos() / 10;
        assert!(!g.phoenix_v36_pending(q));
        assert!((before..=after).contains(&m.read_u64(0x10008).unwrap()));
        assert_eq!(m.read_u32(0x10010).unwrap(), 19);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    }

    #[test]
    fn timestamp_deferred_until_sync_completion_when_last() {
        let (mut g, mut m, l, q, _a) = fixture();
        g.phoenix_v30_record_write(l, &m, 0x10010, 4, 19).unwrap();
        g.phoenix_v33b_record_timestamp(l, &m, 0x10008).unwrap();
        g.close_command_list(l).unwrap();
        let before = monotonic_nanos() / 10;
        g.phoenix_v27_execute_guest_lists_with(q, &[l], &mut m, false)
            .unwrap();
        let after = monotonic_nanos() / 10;
        assert!((before..=after).contains(&m.read_u64(0x10008).unwrap()));
        assert_eq!(m.read_u32(0x10010).unwrap(), 19);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    }

    #[test]
    fn timestamp_deferred_across_step_budget_to_copy_tail() {
        let (mut g, mut m, l, q, _a) = fixture();
        g.phoenix_v33b_record_timestamp(l, &m, 0x10008).unwrap();
        // 63 writes fill the first step's 64-command budget with the
        // timestamp; the viewport (a copy-payload state-bind) is last.
        for i in 0..63u64 {
            g.phoenix_v30_record_write(l, &m, 0x10010 + i * 4, 4, 1000 + i)
                .unwrap();
        }
        g.cmd_set_viewport(l, 4, 3).unwrap();
        g.close_command_list(l).unwrap();
        g.phoenix_v36_enqueue(q, &[l]).unwrap();
        assert!(g.phoenix_v36_step(q, &mut m, &[]).unwrap());
        assert!(g.phoenix_v36_pending(q));
        assert_eq!(m.read_u64(0x10008).unwrap(), u64::MAX);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 0);
        let before = monotonic_nanos() / 10;
        g.phoenix_v36_pump(&mut m).unwrap();
        let after = monotonic_nanos() / 10;
        assert!(!g.phoenix_v36_pending(q));
        assert!((before..=after).contains(&m.read_u64(0x10008).unwrap()));
        assert_eq!(m.read_u32(0x10010 + 62 * 4).unwrap(), 1062);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    }
}

#[cfg(test)]
mod execute_indirect_tests {
    use super::*;

    const ARG: u64 = 0x10000;
    const COUNT: u64 = 0x30000;

    struct Fx {
        g: GraphicsContext,
        ctx: PhoenixV36ExecCtx<'static>,
        pipeline: GraphicsHandle,
        mem: &'static mut GuestMemory,
    }

    fn fixture() -> Fx {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let pipeline = g.allocate_handle();
        g.rdna2_pipelines.insert(
            pipeline,
            Rdna2PipelineEntry {
                phoenix_v44: None,
                phoenix_v36_graphics: None,
                phoenix_v27_roots: None,
                device,
                compiled: None,
                abi: None,
            },
        );
        g.bump_rdna2_pipelines_version();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let buffer_desc = |width: u64| ResourceDesc {
            dimension: ResourceDimension::Buffer,
            width,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: false,
        };
        let vb = g
            .create_committed_resource(
                device,
                buffer_desc(256),
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                None,
            )
            .unwrap();
        let verts: [[f32; 4]; 3] = [
            [-0.5, -0.5, 0.0, 1.0],
            [0.5, -0.5, 0.0, 1.0],
            [0.0, 0.5, 0.0, 1.0],
        ];
        let mut vb_data = Vec::new();
        for v in verts {
            for x in v {
                vb_data.extend_from_slice(&x.to_le_bytes());
            }
        }
        g.resources.get_mut(&vb).unwrap().data = vb_data;
        let ib = g
            .create_committed_resource(
                device,
                buffer_desc(256),
                ResourceStates::INDEX_BUFFER,
                None,
            )
            .unwrap();
        g.resources.get_mut(&ib).unwrap().data =
            [0u16, 1, 2].iter().flat_map(|i| i.to_le_bytes()).collect();
        let arg = g
            .create_committed_resource(
                device,
                buffer_desc(0x20000),
                ResourceStates::COMMON,
                Some(ARG),
            )
            .unwrap();
        let count = g
            .create_committed_resource(device, buffer_desc(256), ResourceStates::COMMON, Some(COUNT))
            .unwrap();
        let _ = (arg, count);
        let mem: &'static mut GuestMemory = Box::leak(Box::new(GuestMemory::new()));
        mem.map_region(ARG, 0x21000, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        // SAFETY (test fixture): `mem` is leaked for the process and
        // never freed; the shared handle only reads it while the
        // owning `Fx` writes between applies (one fixture per test,
        // no concurrent access to its guest memory).
        let mem_ro: &'static GuestMemory = unsafe { &*std::ptr::from_ref(mem) };
        let ctx = PhoenixV36ExecCtx {
            queue,
            list,
            device,
            list_type: CommandListType::Direct,
            memory_access: PhoenixV27Memory::ReadOnly(mem_ro),
            backend_renderer: None,
            textured_renderer: None,
            backend_id: GraphicsBackendId::SoftwareReference,
            rdna2_backend: None,
            rdna2_geometry_backend: None,
            rdna2_pipelines_snapshot: g.rdna2_pipelines_snapshot_arc(),
        };
        // Stash buffer handles in the list-state factory below via ctx list resources:
        // arg/count/vb/ib are rediscovered by creation order in state().
        Fx { g, ctx, pipeline, mem }
    }

    impl Fx {
        fn buffers(&self) -> (GraphicsHandle, GraphicsHandle, GraphicsHandle, GraphicsHandle) {
            // Resources in creation order: vb, ib, arg, count (device entries filtered).
            let mut vbs: Vec<GraphicsHandle> = self
                .g
                .resources
                .iter()
                .filter(|(_, r)| r.desc.dimension == ResourceDimension::Buffer)
                .map(|(h, _)| *h)
                .collect();
            vbs.sort_by_key(|h| h.id);
            (vbs[0], vbs[1], vbs[2], vbs[3])
        }
        fn state(&self) -> PhoenixV36ExecState {
            let (vb, ib, _, _) = self.buffers();
            let mut st = PhoenixV36ExecState::new();
            st.active_rdna2_pipeline = Some(self.pipeline);
            st.vertex_resource = Some(vb);
            st.vertex_stride = 16;
            st.index_buffer = Some((ib, 0, IndexFormat::R16Uint));
            st
        }
        fn write_words(&mut self, at: u64, words: &[u32]) {
            for (i, w) in words.iter().enumerate() {
                let addr = at + 4 * i as u64;
                let old = self.mem.read_u32(addr).unwrap_or(0);
                let _ = old;
                self.mem.write_u32(addr, *w).unwrap();
            }
        }
        fn apply(&mut self, st: &mut PhoenixV36ExecState, cmd: GraphicsCommand) -> bool {
            self.g
                .phoenix_v36_apply_command(&mut self.ctx, st, &cmd, 0)
                .unwrap()
        }
        fn indirect(
            &self,
            signature: [u32; 3],
            max_count: u32,
            count_buffer: Option<(GraphicsHandle, u64)>,
            flags: u32,
            snapshot: Option<GraphicsHandle>,
        ) -> GraphicsCommand {
            let (_, _, arg, _) = self.buffers();
            GraphicsCommand::ExecuteIndirect {
                signature,
                max_count,
                arg_buffer: arg,
                arg_offset: 0,
                count_buffer,
                flags,
                bound_pipeline_snapshot: snapshot,
            }
        }
    }

    #[test]
    fn indirect_expansion_count_flags_unbound_and_cap() {
        // Single test for the process-wide indirect counters (exact
        // deltas would race a parallel indirect test).
        let mut fx = fixture();
        let (_, _, _, count) = fx.buffers();
        let expanded0 = GraphicsContext::execute_indirect_expanded_count();
        let dropped0 = GraphicsContext::execute_indirect_dropped_count();
        let truncated0 = GraphicsContext::execute_indirect_truncated_count();
        let mut st = fx.state();

        // Hand-derived: two {3 verts, 1 instance, 0, 0} draw records.
        fx.write_words(ARG, &[3, 1, 0, 0, 3, 1, 0, 0]);
        let cmd = fx.indirect([16, 0, 0], 2, None, 0, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 2);
        assert_eq!(
            GraphicsContext::execute_indirect_expanded_count(),
            expanded0 + 2
        );

        // Count buffer clamps max 10 to the written 1.
        fx.write_words(COUNT, &[1]);
        fx.write_words(ARG, &[3, 1, 0, 0]);
        st.draw_count = 0;
        let cmd = fx.indirect([16, 0, 0], 10, Some((count, 0)), 0, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 1);
        assert_eq!(
            GraphicsContext::execute_indirect_expanded_count(),
            expanded0 + 3
        );

        // Nonzero flags: loud counted drop, nothing drawn.
        st.draw_count = 0;
        let cmd = fx.indirect([16, 0, 0], 1, None, 1, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 0);
        assert_eq!(
            GraphicsContext::execute_indirect_dropped_count(),
            dropped0 + 1
        );

        // No bound pipeline snapshot: loud counted drop.
        let cmd = fx.indirect([16, 0, 0], 1, None, 0, None);
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 0);
        assert_eq!(
            GraphicsContext::execute_indirect_dropped_count(),
            dropped0 + 2
        );

        // Cap: 4097 records expand exactly 4096, one counted-truncated.
        let words: Vec<u32> = [3u32, 1, 0, 0].repeat(4097);
        fx.write_words(ARG, &words);
        let cmd = fx.indirect(
            [16, 0, 0],
            4097,
            None,
            0,
            Some(fx.pipeline),
        );
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, EXECUTE_INDIRECT_MAX_EXPANSIONS);
        assert_eq!(
            GraphicsContext::execute_indirect_expanded_count(),
            expanded0 + 3 + EXECUTE_INDIRECT_MAX_EXPANSIONS as u64
        );
        assert_eq!(
            GraphicsContext::execute_indirect_truncated_count(),
            truncated0 + 1
        );
    }

    #[test]
    fn indirect_indexed_and_kind_variants() {
        let mut fx = fixture();
        let mut st = fx.state();
        // One indexed record {3 indices, 1 instance, 0, base 0, 0}.
        fx.write_words(ARG, &[3, 1, 0, 0, 0]);
        let cmd = fx.indirect([20, 1, 0], 1, None, 0, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 1);

        // Type 105 routes to the dispatch arm; zero groups is its no-op.
        st.draw_count = 0;
        fx.write_words(ARG, &[0, 1, 1]);
        let cmd = fx.indirect([12, 105, 0], 1, None, 0, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 0);

        // Mesh kind 10: counted drop at execution, nothing drawn.
        fx.write_words(ARG, &[1, 1, 1]);
        let cmd = fx.indirect([12, 10, 0], 1, None, 0, Some(fx.pipeline));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 0);

        // Snapshot/active mismatch: counted drop, nothing drawn.
        let other = fx.pipeline;
        st.active_rdna2_pipeline = None;
        fx.write_words(ARG, &[3, 1, 0, 0]);
        let cmd = fx.indirect([16, 0, 0], 1, None, 0, Some(other));
        assert!(fx.apply(&mut st, cmd));
        assert_eq!(st.draw_count, 0);
    }
}
