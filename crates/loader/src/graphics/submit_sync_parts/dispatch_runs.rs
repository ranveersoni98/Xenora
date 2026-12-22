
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

