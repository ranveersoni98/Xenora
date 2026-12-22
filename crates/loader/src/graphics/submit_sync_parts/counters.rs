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
}
