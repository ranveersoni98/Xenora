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

/// Largest admitted indirect record stride in bytes.
///
/// The admitted single-argument records are 12, 16 or 20 bytes, so a
/// genuine signature needs only a little padding. A guest-supplied stride
/// is a `u32`: reading a record at an unchecked one allocates up to ~4 GiB
/// for a single record. A stride past this bound is a counted drop.
pub(crate) const EXECUTE_INDIRECT_MAX_STRIDE: u32 = 4096;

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
