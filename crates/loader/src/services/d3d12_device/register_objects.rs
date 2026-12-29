/// Frame interval clock for device slots 78-81 (`SetFrameIntervalX`,
/// `ScheduleFrameEventX`, `WaitFrameEventX`, `FrameStatisticsX`).
///
/// This mirrors larp's `frame.rs` clock: the title sets an interval and
/// waits for each frame to begin; ticks are absolute from the clock start
/// (lateness never accumulates); a new interval restarts the clock from
/// now, after the last tick handed out, so tick numbers stay absolute
/// across interval changes. Unlike the previous independent atomics, the
/// epoch (start, interval, first tick, per-kind last tick) lives behind
/// one lock, as larp's `CLOCK` mutex does, so a wait never mixes a new
/// interval with the old epoch's start or first tick when an interval
/// change lands mid-frame.
///
/// `FRAME_INTERVAL_DEFAULT_NS` is only the explicit
/// `SetFrameIntervalX(0)` mapping (the sixtieth, larp semantics). It is
/// NOT the lazy-init default: a clock created by a wait before any
/// `SetFrameIntervalX` call uses [`frame_interval_lazy_default_ns`],
/// which derives from the scheduler's selected guest interval
/// (`guest_frame_interval_us()`, default 30 Hz, A/B-overridable via
/// `XENORA_GUEST_FRAME_RATE_HZ`) so guest ticks pace at the same rate
/// the host display link presents at, instead of silently superseding
/// half the frames in the mailbox.
const FRAME_INTERVAL_DEFAULT_NS: u64 = 16_667_000;
/// Lazy-init interval in nanoseconds (no `SetFrameIntervalX` yet): the
/// scheduler's selected guest interval (`guest_frame_interval_us()`,
/// the same OnceLock-latched value the present-window pins read). A
/// runtime function, not a const, because the selected rate is
/// env-gated; at the default 30 Hz this is byte-identical to the
/// historical constant (33,333 us -> 33,333,000 ns).
fn frame_interval_lazy_default_ns() -> u64 {
    u64::from(crate::scheduler::guest_frame_interval_us()) * 1_000
}

/// Claim the single `[frame-interval]` log slot: true for the first
/// caller only, so the handler logs the effective interval once instead
/// of on every call.
fn frame_interval_take_log_slot(logged: &std::sync::atomic::AtomicBool) -> bool {
    !logged.swap(true, std::sync::atomic::Ordering::Relaxed)
}

const FRAME_KIND_ORIGIN: u32 = 0;
/// `flags` bit: make the frame's token even if an origin wait times out
/// (larp `TOKEN_ON_TIMEOUT`, frame.rs:25).
const FRAME_TOKEN_ON_TIMEOUT: u64 = 2;

fn frame_kind_slot(kind: u32) -> usize {
    // Origin, vblank, flip and later kinds (larp `last()`, frame.rs:132).
    (kind as usize).min(2)
}

/// The interval a `SetFrameIntervalX` length asks for: microseconds, with
/// zero selecting the sixtieth (larp `set_interval`, frame.rs:95).
fn frame_interval_ns_from_length_us(length_us: u32) -> u64 {
    if length_us == 0 {
        FRAME_INTERVAL_DEFAULT_NS
    } else {
        (u64::from(length_us) * 1_000).max(1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameWaitDecision {
    tick: u64,
    /// Nanoseconds until `tick`; zero when the tick has already passed.
    wait_ns: u64,
    /// The time-out came first: no tick is consumed (larp frame.rs:191).
    timed_out: bool,
    /// An origin wait (kind 0) hands out the new frame's token, on success
    /// or on a time-out the title asked to token (larp frame.rs:206).
    mint_token: bool,
}

/// A wait's decided outcome, kept from before its park/sleep until that
/// sleep span ends (larp frame.rs:193-245 decides once, sleeps
/// `min(wait, limit)`, then acts on the snapshot: consuming its tick only
/// on `S_OK`, minting a token only for an origin wait that succeeded or
/// timed out with `TOKEN_ON_TIMEOUT`). A parked call re-enters with no
/// local state, so the snapshot lives here keyed by the waiting thread;
/// without it the resumed call would re-decide under a fresh time-out —
/// a time-out flipping to success, or an over-slept success ending on a
/// later tick than the one it paced to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FramePendingWait {
    thread: u64,
    kind: u32,
    timeout_ms: u32,
    flags: u64,
    token_out: u64,
    decision: FrameWaitDecision,
    /// `monotonic_nanos` when the oracle's sleep span ends.
    deadline_ns: u64,
}

struct FrameIntervalClock {
    start_ns: u64,
    interval_ns: u64,
    /// The tick number at `start_ns` (ticks go on across interval changes).
    first_tick: u64,
    /// Per event kind: the last tick a wait for it ended on.
    last_tick: [u64; 3],
    /// Snapshots of waits currently inside their sleep span, one per
    /// waiting guest thread.
    pending: Vec<FramePendingWait>,
}

impl FrameIntervalClock {
    fn started(start_ns: u64, interval_ns: u64) -> Self {
        Self {
            start_ns,
            interval_ns: interval_ns.max(1),
            first_tick: 0,
            last_tick: [0; 3],
            pending: Vec::new(),
        }
    }

    /// A new interval starts from now, after the last tick handed out
    /// (larp `restart`, frame.rs:79).
    fn restart(&mut self, now_ns: u64, interval_ns: u64) {
        self.first_tick = self.last_tick.iter().copied().max().unwrap_or(0);
        self.start_ns = now_ns;
        self.interval_ns = interval_ns.max(1);
    }

    /// Consume `tick` for `kind` (a wait that ended on it, larp
    /// frame.rs:196). Never moves a kind's last tick backwards.
    fn consume(&mut self, kind: u32, tick: u64) {
        let slot = &mut self.last_tick[frame_kind_slot(kind)];
        *slot = (*slot).max(tick);
    }

    /// The snapshot `thread` is inside the sleep span of, for the wait
    /// with these arguments, if it stored one before parking.
    fn pending_wait(
        &self,
        thread: u64,
        kind: u32,
        timeout_ms: u32,
        flags: u64,
        token_out: u64,
    ) -> Option<FramePendingWait> {
        self.pending.iter().copied().find(|pending| {
            pending.thread == thread
                && pending.kind == kind
                && pending.timeout_ms == timeout_ms
                && pending.flags == flags
                && pending.token_out == token_out
        })
    }

    /// Keep `pending` as `thread`'s snapshot, replacing any older one.
    /// Storing a snapshot consumes no tick (larp frame.rs:244-247: a
    /// frame begun on a time-out takes a frame number, not a tick).
    fn store_pending(&mut self, pending: FramePendingWait) {
        self.pending.retain(|p| p.thread != pending.thread);
        self.pending.push(pending);
    }

    fn take_pending(&mut self, thread: u64) -> Option<FramePendingWait> {
        let at = self.pending.iter().position(|p| p.thread == thread)?;
        Some(self.pending.remove(at))
    }

    /// The next tick after `now_ns` and after the last one a wait for
    /// `kind` ended on, how long until it, and whether `timeout_ms`
    /// comes first (larp `next_tick` + the wait body's time-out and
    /// missed-tick rules, frame.rs:139-198). Pure: consuming the tick is
    /// the caller's `consume`, only on a non-timed-out decision.
    fn decision(&self, kind: u32, now_ns: u64, timeout_ms: u32, flags: u64) -> FrameWaitDecision {
        let interval_ns = u128::from(self.interval_ns.max(1));
        let elapsed = u128::from(now_ns.saturating_sub(self.start_ns));
        let last = self.last_tick[frame_kind_slot(kind)];
        let raw_tick =
            (u128::from(self.first_tick) + elapsed / interval_ns + 1).max(u128::from(last) + 1);
        let mut tick = u64::try_from(raw_tick).unwrap_or(u64::MAX);
        let at = u128::from(tick.saturating_sub(self.first_tick)) * interval_ns;
        let mut wait_ns = u64::try_from(at.saturating_sub(elapsed)).unwrap_or(u64::MAX);
        let limit_ns = u64::from(timeout_ms).saturating_mul(1_000_000);
        // A blocking wait for an event that has happened since the last
        // wait for it ended ends at once, on the tick that passed; polls
        // (a time-out shorter than the wait) answer as before
        // (larp frame.rs:181-189).
        if limit_ns >= wait_ns && tick > last.saturating_add(1) {
            tick -= 1;
            wait_ns = 0;
        }
        let timed_out = wait_ns > limit_ns;
        FrameWaitDecision {
            tick,
            wait_ns,
            timed_out,
            mint_token: kind == FRAME_KIND_ORIGIN
                && (!timed_out || flags & FRAME_TOKEN_ON_TIMEOUT != 0),
        }
    }
}

#[cfg(test)]
mod frame_interval_clock_tests {
    use super::*;

    #[test]
    fn frame_wait_decision_paces_to_next_tick() {
        let clock = FrameIntervalClock::started(0, 16_667_000);
        let wait = clock.decision(0, 5_000_000, 1_000, 0);
        assert_eq!(
            wait,
            FrameWaitDecision {
                tick: 1,
                wait_ns: 11_667_000,
                timed_out: false,
                mint_token: true,
            }
        );
    }

    #[test]
    fn frame_wait_missed_tick_snapback_blocking_not_poll() {
        let mut clock = FrameIntervalClock::started(0, 16_667_000);
        clock.consume(0, 1);
        // 5 ms past the tick-3 boundary: the event already happened.
        let now = 55_001_000;
        let blocking = clock.decision(0, now, 1_000, 0);
        assert_eq!(blocking.tick, 3);
        assert_eq!(blocking.wait_ns, 0);
        assert!(!blocking.timed_out);
        assert!(blocking.mint_token);
        // A poll (time-out shorter than the wait) does not snap back.
        let poll = clock.decision(0, now, 0, 2);
        assert_eq!(poll.tick, 4);
        assert_eq!(poll.wait_ns, 11_667_000);
        assert!(poll.timed_out);
        assert!(poll.mint_token, "token-on-timeout mints on a poll");
        let poll_no_flag = clock.decision(0, now, 0, 0);
        assert!(poll_no_flag.timed_out);
        assert!(!poll_no_flag.mint_token);
        // Decisions alone consume nothing.
        assert_eq!(clock.last_tick[0], 1);
    }

    #[test]
    fn frame_timeout_does_not_consume_tick() {
        let clock = FrameIntervalClock::started(0, 16_667_000);
        let first = clock.decision(0, 5_000_000, 0, 0);
        let second = clock.decision(0, 5_000_000, 0, 0);
        assert!(first.timed_out && !first.mint_token);
        assert_eq!(first.tick, second.tick, "a time-out leaves the tick");
        assert_eq!(clock.last_tick[0], 0);
    }

    #[test]
    fn frame_late_waits_stay_on_the_tick_grid() {
        // Each frame runs 2 ms past its tick; the blocking origin wait
        // must land on the tick that passed, not walk one tick ahead
        // of the grid every frame.
        let mut clock = FrameIntervalClock::started(0, 16_667_000);
        let mut ticks = Vec::new();
        for now in [18_667_000, 35_334_000, 52_001_000] {
            let wait = clock.decision(0, now, 1_000, 0);
            assert_eq!(wait.wait_ns, 0, "late blocking wait at {now}");
            clock.consume(0, wait.tick);
            ticks.push(wait.tick);
        }
        assert_eq!(ticks, [1, 2, 3]);
    }

    #[test]
    fn frame_interval_restart_keeps_ticks_absolute() {
        let mut clock = FrameIntervalClock::started(0, 10_000_000);
        clock.consume(0, 2);
        // Mid-frame interval change at 25 ms: ticks are not renumbered.
        clock.restart(25_000_000, 33_333_000);
        assert_eq!(clock.first_tick, 2);
        let wait = clock.decision(0, 35_000_000, 1_000, 0);
        assert_eq!(wait.tick, 3);
        assert_eq!(wait.wait_ns, 23_333_000);
        // Across kinds the new epoch starts after the furthest tick.
        let mut clock = FrameIntervalClock::started(0, 10_000_000);
        clock.consume(0, 5);
        clock.consume(2, 7);
        clock.restart(100_000_000, 20_000_000);
        assert_eq!(clock.first_tick, 7);
        let flip = clock.decision(2, 105_000_000, 1_000, 0);
        assert_eq!(flip.tick, 8);
        assert_eq!(flip.wait_ns, 15_000_000);
    }

    #[test]
    fn frame_wait_kind_clamps_and_only_origin_mints() {
        assert_eq!(frame_kind_slot(99), 2);
        assert_eq!(frame_kind_slot(u32::MAX), 2);
        let mut clock = FrameIntervalClock::started(0, 10_000_000);
        clock.consume(99, 4);
        assert_eq!(clock.last_tick[2], 4);
        let flip = clock.decision(99, 0, 1_000, FRAME_TOKEN_ON_TIMEOUT);
        assert_eq!(flip.tick, 5);
        assert!(!flip.timed_out);
        assert!(!flip.mint_token, "only the origin event makes tokens");
        let origin = clock.decision(0, 0, 1_000, 0);
        assert!(origin.mint_token);
    }

    #[test]
    fn frame_interval_length_zero_is_the_sixtieth() {
        assert_eq!(frame_interval_ns_from_length_us(0), 16_667_000);
        assert_eq!(frame_interval_ns_from_length_us(16_667), 16_667_000);
        assert_eq!(frame_interval_ns_from_length_us(33_333), 33_333_000);
    }

    #[test]
    fn frame_interval_lazy_default_is_the_scheduler_guest_rate() {
        // Lazy init (a wait before any SetFrameIntervalX) paces at the
        // host scheduler's selected guest interval, not the sixtieth.
        // Pure derivation only (no env mutation / OnceLock dependence,
        // mirroring `scheduler::guest_frame_rate_tests`): the parser
        // selects the rate, `guest_frame_interval_us_for_rate` derives
        // the truncated-microsecond interval, x1000 gives nanoseconds.
        let ns_for = |raw: Option<&str>| {
            u64::from(crate::scheduler::guest_frame_interval_us_for_rate(
                crate::scheduler::parse_guest_frame_rate_hz(raw),
            )) * 1_000
        };
        // Env-unset / invalid fall back to the historical default,
        // byte-identical to the former const.
        assert_eq!(ns_for(None), 33_333_000);
        assert_eq!(ns_for(Some("bogus")), 33_333_000);
        assert_eq!(ns_for(Some("30")), 33_333_000);
        // A/B selection at 60 Hz follows the same truncated derivation.
        assert_eq!(ns_for(Some("60")), 16_666_000);
        // Runtime wiring: the lazy default reads the scheduler's latched
        // selection (the same OnceLock value the present pins use), so
        // it equals `guest_frame_interval_us() * 1_000` in this process.
        assert_eq!(
            frame_interval_lazy_default_ns(),
            u64::from(crate::scheduler::guest_frame_interval_us()) * 1_000
        );
        let clock = FrameIntervalClock::started(0, frame_interval_lazy_default_ns());
        assert_eq!(clock.interval_ns, frame_interval_lazy_default_ns());
        // Explicit lengths keep their larp mapping: 0 -> sixtieth,
        // 33333 us -> the scheduler's 30 Hz interval.
        assert_eq!(frame_interval_ns_from_length_us(0), 16_667_000);
        assert_eq!(frame_interval_ns_from_length_us(33_333), 33_333_000);
    }

    #[test]
    fn frame_interval_log_slot_is_first_only() {
        let logged = std::sync::atomic::AtomicBool::new(false);
        assert!(frame_interval_take_log_slot(&logged));
        assert!(!frame_interval_take_log_slot(&logged));
        assert!(!frame_interval_take_log_slot(&logged));
    }

    #[test]
    fn frame_pending_timeout_snapshot_survives_its_sleep_span() {
        // Origin poll at 5 ms: tick 1 is 11.667 ms away, past the 5 ms
        // time-out, so the snapshot times out (S_FALSE) but mints the
        // frame's token (flags bit 2) — and takes no tick (larp
        // frame.rs:222-247).
        let mut clock = FrameIntervalClock::started(0, 16_667_000);
        let decision = clock.decision(0, 5_000_000, 5, FRAME_TOKEN_ON_TIMEOUT);
        assert!(decision.timed_out && decision.mint_token);
        assert_eq!(decision.tick, 1);
        let pending = FramePendingWait {
            thread: 7,
            kind: 0,
            timeout_ms: 5,
            flags: FRAME_TOKEN_ON_TIMEOUT,
            token_out: 0x1000,
            decision,
            deadline_ns: 10_000_000,
        };
        clock.store_pending(pending);
        // Inside the span the snapshot is still sleeping; a wait with
        // different arguments is not this snapshot.
        assert_eq!(
            clock.pending_wait(7, 0, 5, FRAME_TOKEN_ON_TIMEOUT, 0x1000),
            Some(pending)
        );
        assert_eq!(clock.pending_wait(7, 0, 5, 0, 0x1000), None);
        assert_eq!(
            clock.pending_wait(9, 0, 5, FRAME_TOKEN_ON_TIMEOUT, 0x1000),
            None
        );
        // Past the span (tick 1 has since passed; at 46 ms a fresh
        // decision would succeed on tick 2 at once) the snapshot outcome
        // still stands: no tick consumed, token minted, S_FALSE.
        let fresh = clock.decision(0, 46_000_000, 5, FRAME_TOKEN_ON_TIMEOUT);
        assert!(!fresh.timed_out && fresh.tick == 2 && fresh.wait_ns == 0);
        let taken = clock.take_pending(7).expect("snapshot kept");
        assert_eq!(taken.decision, decision);
        assert!(taken.decision.timed_out && taken.decision.mint_token);
        assert_eq!(clock.last_tick[0], 0, "a time-out takes no tick");
        assert_eq!(clock.take_pending(7), None, "snapshot cleared on take");
    }

    #[test]
    fn frame_pending_success_snapshot_keeps_its_tick_after_oversleep() {
        // Blocking origin wait at 5 ms paces to tick 1 in 11.667 ms. If
        // the park overruns by two intervals, a fresh decision would end
        // on a later tick; the snapshot the guest slept to stands.
        let mut clock = FrameIntervalClock::started(0, 16_667_000);
        let decision = clock.decision(0, 5_000_000, 1_000, 0);
        assert!(!decision.timed_out && decision.mint_token);
        clock.store_pending(FramePendingWait {
            thread: 3,
            kind: 0,
            timeout_ms: 1_000,
            flags: 0,
            token_out: 0x2000,
            decision,
            deadline_ns: 16_667_000,
        });
        let fresh = clock.decision(0, 55_001_000, 1_000, 0);
        assert_eq!(fresh.tick, 3, "re-deciding after over-sleep moves ticks");
        let taken = clock.take_pending(3).expect("snapshot kept");
        assert_eq!(taken.decision.tick, 1, "snapshot keeps the paced tick");
        assert!(!taken.decision.timed_out && taken.decision.mint_token);
        clock.consume(0, taken.decision.tick);
        assert_eq!(clock.last_tick[0], 1);
        // The blocked wait's own snapshot does not leak to another thread.
        assert_eq!(clock.pending_wait(4, 0, 1_000, 0, 0x2000), None);
    }
}

/// Command-list query slots 28-30 (`BeginQuery`, `EndQuery`,
/// `ResolveQueryData`).
///
/// Layout evidence (larp): `MORE_METHODS` puts begin/end/resolve at slots
/// 28/29/30 (0xe0/0xe8/0xf0, list.rs:2957-2959) and the newer-console
/// shift only moves slots >= 59 (list.rs:2980-2982), so 28-30 are the
/// same in both console layouts. Xenora before this section: the newer
/// console table cleared 28..55 to unsupported in
/// `phoenix_v33b_console_base` (lists.rs:63-83), so all three trapped;
/// the desktop `list` table is legacy-compressed in 28..52
/// (28=SetDescriptorHeaps there) and is left untouched here. Query-heap
/// creation already existed in query_signature.rs (CLXXI) with the note
/// that execution was outside its contract; this section is that
/// execution recording, kept loader-side as immediate state (no
/// GraphicsCommand variant exists for queries).
///
/// Semantics follow larp's query handling where Xenora can match it:
/// unknown heap / out-of-range index / heap-kind mismatch are ignored
/// with a named log, never a trap (larp query.rs:90-97, 420-468: the
/// layer returns void; boot may poll queries). A non-list `this` still
/// faults, like the marker handlers in this file. Values are larp's
/// fallback answers, not measured GPU results (list.rs:2052-2058):
/// occlusion the host did not count reads `1 << 20` samples visible
/// (larp query.rs:40-42 `OLD`), binary occlusion reads visible (1),
/// pipeline statistics read 0 over 88 bytes, and timestamps read the
/// end stamp in the existing 100 MHz virtual domain
/// (`QueueGetTimestampFrequency` in this file; the same domain
/// `PhoenixV33bTimestamp` samples at execution). Availability is
/// not-ready until retire: `EndQuery` seals a slot as ended-pending on
/// its list, and only the reset of that list (which D3D12 only allows
/// after the previous recording finished) flips it to ready, wired in
/// the `ListReset`/`ListResetX` arms below. `ResolveQueryData` writes
/// ready values only, and only into a destination resource with a
/// CPU-mapped upload backing; unmapped destinations keep their values
/// in this recorder and are logged, never written through the COM
/// pointer.
const QUERY_KIND_OCCLUSION: u32 = 0;
const QUERY_KIND_BINARY_OCCLUSION: u32 = 1;
const QUERY_KIND_TIMESTAMP: u32 = 2;
const QUERY_KIND_PIPELINE_STATISTICS: u32 = 3;
const QUERY_HEAP_TYPE_OCCLUSION: u32 = 0;
const QUERY_HEAP_TYPE_TIMESTAMP: u32 = 1;
const QUERY_HEAP_TYPE_PIPELINE_STATISTICS: u32 = 2;
/// larp query.rs:42 `OLD`: the uncounted-occlusion answer (visible).
const QUERY_UNCOUNTED_OCCLUSION: u64 = 1 << 20;

fn query_kind_matches_heap(heap_type: u32, kind: u32) -> bool {
    match heap_type {
        QUERY_HEAP_TYPE_OCCLUSION => {
            matches!(kind, QUERY_KIND_OCCLUSION | QUERY_KIND_BINARY_OCCLUSION)
        }
        QUERY_HEAP_TYPE_TIMESTAMP => kind == QUERY_KIND_TIMESTAMP,
        QUERY_HEAP_TYPE_PIPELINE_STATISTICS => kind == QUERY_KIND_PIPELINE_STATISTICS,
        _ => false,
    }
}

/// Bytes per resolved query (larp list.rs:2052-2058).
fn query_result_stride(kind: u32) -> u64 {
    match kind {
        QUERY_KIND_OCCLUSION | QUERY_KIND_BINARY_OCCLUSION | QUERY_KIND_TIMESTAMP => 8,
        QUERY_KIND_PIPELINE_STATISTICS => 88,
        _ => 16,
    }
}

/// The fallback value sealed at `EndQuery` (or at close for a query left
/// open, larp query.rs:582-589). Timestamps use the 100 MHz domain.
fn query_fallback_value(kind: u32, stamp_ns: u64) -> u64 {
    match kind {
        QUERY_KIND_OCCLUSION => QUERY_UNCOUNTED_OCCLUSION,
        QUERY_KIND_BINARY_OCCLUSION => 1,
        QUERY_KIND_TIMESTAMP => stamp_ns / 10,
        _ => 0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuerySlotState {
    Idle,
    Open,
    /// Ended on `list`, not yet retired: availability is not-ready.
    Ended,
    /// Retired: the value may be resolved into a destination.
    Ready,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct QuerySlot {
    state: QuerySlotState,
    list: u64,
    kind: u32,
    value: u64,
}

impl Default for QuerySlot {
    fn default() -> Self {
        Self {
            state: QuerySlotState::Idle,
            list: 0,
            kind: 0,
            value: 0,
        }
    }
}

struct QueryHeapRecord {
    /// Creation descriptor `[heap_type, count, node]` (CLXXI).
    desc: [u32; 3],
    slots: Vec<QuerySlot>,
}

#[derive(Default)]
struct QueryRecorder {
    heaps: BTreeMap<u64, QueryHeapRecord>,
}

type QueryRecorderShared = Arc<Mutex<QueryRecorder>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueryBeginOutcome {
    Admitted,
    /// Begun again while open on a list: the prior count is discarded
    /// (larp query.rs:431-435).
    Rebegun,
    IgnoredBadIndex,
    IgnoredKindMismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueryEndOutcome {
    Admitted,
    /// Not open on this list (begun elsewhere or never): sealed with the
    /// fallback value, still pending retire (larp query.rs:472-477).
    EndedWithoutBegin,
    IgnoredBadIndex,
    IgnoredKindMismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueryAvailability {
    Ready(u64),
    NotReady,
    UnknownHeap,
    BadIndex,
    KindMismatch,
}

impl QueryRecorder {
    fn record(&mut self, heap: u64, desc: [u32; 3]) -> &mut QueryHeapRecord {
        self.heaps.entry(heap).or_insert_with(|| QueryHeapRecord {
            desc,
            slots: vec![QuerySlot::default(); (desc[1] as usize).min(CLXXI_MAX_QUERIES as usize)],
        })
    }

    fn begin(
        &mut self,
        list: u64,
        heap: u64,
        desc: [u32; 3],
        kind: u32,
        index: u32,
    ) -> QueryBeginOutcome {
        let record = self.record(heap, desc);
        let heap_type = record.desc[0];
        let Some(slot) = record.slots.get_mut(index as usize) else {
            return QueryBeginOutcome::IgnoredBadIndex;
        };
        if !query_kind_matches_heap(heap_type, kind) {
            return QueryBeginOutcome::IgnoredKindMismatch;
        }
        let rebegun = slot.state == QuerySlotState::Open;
        *slot = QuerySlot {
            state: QuerySlotState::Open,
            list,
            kind,
            value: 0,
        };
        if rebegun {
            QueryBeginOutcome::Rebegun
        } else {
            QueryBeginOutcome::Admitted
        }
    }

    fn end(
        &mut self,
        list: u64,
        heap: u64,
        desc: [u32; 3],
        kind: u32,
        index: u32,
        stamp_ns: u64,
    ) -> QueryEndOutcome {
        let record = self.record(heap, desc);
        let heap_type = record.desc[0];
        let Some(slot) = record.slots.get_mut(index as usize) else {
            return QueryEndOutcome::IgnoredBadIndex;
        };
        if !query_kind_matches_heap(heap_type, kind) {
            return QueryEndOutcome::IgnoredKindMismatch;
        }
        let admitted = slot.state == QuerySlotState::Open && slot.list == list;
        *slot = QuerySlot {
            state: QuerySlotState::Ended,
            list,
            kind,
            value: query_fallback_value(kind, stamp_ns),
        };
        if admitted {
            QueryEndOutcome::Admitted
        } else {
            QueryEndOutcome::EndedWithoutBegin
        }
    }

    /// Still-open queries on `list` end pending retire with the fallback
    /// value (larp query.rs `close`, 574-589). Returns how many ended.
    fn close_list(&mut self, list: u64, stamp_ns: u64) -> usize {
        let mut ended = 0;
        for record in self.heaps.values_mut() {
            for slot in &mut record.slots {
                if slot.state == QuerySlotState::Open && slot.list == list {
                    slot.value = query_fallback_value(slot.kind, stamp_ns);
                    slot.state = QuerySlotState::Ended;
                    ended += 1;
                }
            }
        }
        ended
    }

    /// Ended queries on `list` become ready. Returns how many retired.
    fn retire_list(&mut self, list: u64) -> usize {
        let mut retired = 0;
        for record in self.heaps.values_mut() {
            for slot in &mut record.slots {
                if slot.state == QuerySlotState::Ended && slot.list == list {
                    slot.state = QuerySlotState::Ready;
                    retired += 1;
                }
            }
        }
        retired
    }

    /// Reset of `list`: its previous recording has finished (the
    /// D3D12 reset contract), so ended queries retire; never-ended opens
    /// are dropped (larp query.rs `reset`, 605-614). Returns
    /// `(retired, dropped_open)`.
    fn on_list_reset(&mut self, list: u64) -> (usize, usize) {
        let mut dropped = 0;
        for record in self.heaps.values_mut() {
            for slot in &mut record.slots {
                if slot.state == QuerySlotState::Open && slot.list == list {
                    *slot = QuerySlot::default();
                    dropped += 1;
                }
            }
        }
        let retired = self.retire_list(list);
        (retired, dropped)
    }

    fn availability(&self, heap: u64, kind: u32, index: u32) -> QueryAvailability {
        let Some(record) = self.heaps.get(&heap) else {
            return QueryAvailability::UnknownHeap;
        };
        if !query_kind_matches_heap(record.desc[0], kind) {
            return QueryAvailability::KindMismatch;
        }
        let Some(slot) = record.slots.get(index as usize) else {
            return QueryAvailability::BadIndex;
        };
        if slot.state == QuerySlotState::Ready {
            if slot.kind != kind {
                return QueryAvailability::KindMismatch;
            }
            QueryAvailability::Ready(slot.value)
        } else {
            QueryAvailability::NotReady
        }
    }
}

fn list_object_is_list(objects: &Mutex<Objects>, list: u64) -> Result<bool, ExitReason> {
    let o = objects.lock().map_err(|_| FAULT)?;
    Ok(o.0.get(&list).is_some_and(|x| x.kind == Kind::List))
}

fn list_query_heap_desc(
    objects: &Mutex<Objects>,
    heap: u64,
) -> Result<Option<[u32; 3]>, ExitReason> {
    let o = objects.lock().map_err(|_| FAULT)?;
    Ok(o.0
        .get(&heap)
        .filter(|x| x.kind == Kind::QueryHeap)
        .and_then(|x| x.clxxi_query_heap))
}

/// Slot 28 `BeginQuery(heap, kind, index)`: record the query open on
/// this list (void). Unknown heaps and mismatches are ignored with a
/// named log, as larp's layer does (query.rs:420-460).
fn list_begin_query(
    recorder: &QueryRecorderShared,
    objects: &Mutex<Objects>,
    a: &Win64Args,
) -> Result<u64, ExitReason> {
    if !list_object_is_list(objects, a.rcx)? {
        return Err(FAULT);
    }
    let kind = a.r8 as u32;
    let index = a.r9 as u32;
    let Some(desc) = list_query_heap_desc(objects, a.rdx)? else {
        eprintln!(
            "[query-begin-ignored] list={:#x} heap={:#x} kind={kind} index={index} reason=unknown-query-heap",
            a.rcx, a.rdx
        );
        return Ok(0);
    };
    let outcome = recorder
        .lock()
        .map_err(|_| FAULT)?
        .begin(a.rcx, a.rdx, desc, kind, index);
    eprintln!(
        "[query-begin] list={:#x} heap={:#x} heap_type={} kind={kind} index={index} outcome={outcome:?}",
        a.rcx, a.rdx, desc[0]
    );
    Ok(0)
}

/// Slot 29 `EndQuery(heap, kind, index)`: seal the slot ended-pending on
/// this list with its fallback value (void; see the section comment).
fn list_end_query(
    recorder: &QueryRecorderShared,
    objects: &Mutex<Objects>,
    a: &Win64Args,
) -> Result<u64, ExitReason> {
    if !list_object_is_list(objects, a.rcx)? {
        return Err(FAULT);
    }
    let kind = a.r8 as u32;
    let index = a.r9 as u32;
    let Some(desc) = list_query_heap_desc(objects, a.rdx)? else {
        eprintln!(
            "[query-end-ignored] list={:#x} heap={:#x} kind={kind} index={index} reason=unknown-query-heap",
            a.rcx, a.rdx
        );
        return Ok(0);
    };
    let stamp_ns = crate::graphics::monotonic_nanos();
    let outcome = recorder
        .lock()
        .map_err(|_| FAULT)?
        .end(a.rcx, a.rdx, desc, kind, index, stamp_ns);
    eprintln!(
        "[query-end] list={:#x} heap={:#x} heap_type={} kind={kind} index={index} outcome={outcome:?} value={} availability=ended-pending-retire",
        a.rcx,
        a.rdx,
        desc[0],
        query_fallback_value(kind, stamp_ns)
    );
    Ok(0)
}

/// Slot 30 `ResolveQueryData(heap, kind, first, count, dest, offset)`:
/// write each ready query's value into the destination, in
/// `first..min(first+count, heap count)` (larp query.rs:145-157 clamps
/// the same way). Not-ready slots leave the destination untouched, so a
/// reader gated on its fence never observes a value before retire.
/// Writes go to the destination resource's CPU-mapped upload backing
/// only; a destination without one keeps its values in the recorder.
fn list_resolve_query_data(
    recorder: &QueryRecorderShared,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if !list_object_is_list(objects, a.rcx)? {
        return Err(FAULT);
    }
    let kind = a.r8 as u32;
    let first = a.r9 as u32;
    let count = a.get(4, m).map_err(ExitReason::MemoryFault)? as u32;
    let dest = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let offset = a.get(6, m).map_err(ExitReason::MemoryFault)?;
    let Some(desc) = list_query_heap_desc(objects, a.rdx)? else {
        eprintln!(
            "[query-resolve-ignored] list={:#x} heap={:#x} kind={kind} first={first} count={count} reason=unknown-query-heap",
            a.rcx, a.rdx
        );
        return Ok(0);
    };
    if dest == 0 {
        eprintln!(
            "[query-resolve-ignored] list={:#x} heap={:#x} kind={kind} first={first} count={count} reason=null-destination",
            a.rcx, a.rdx
        );
        return Ok(0);
    }
    let dest_upload = {
        let o = objects.lock().map_err(|_| FAULT)?;
        o.0.get(&dest)
            .filter(|x| x.kind == Kind::Resource)
            .and_then(|x| x.resource.as_ref())
            .and_then(|i| i.upload)
    };
    let stride = query_result_stride(kind);
    let end = first.saturating_add(count);
    let inside = end.min(desc[1]);
    let snapshot: Vec<QueryAvailability> = {
        let rec = recorder.lock().map_err(|_| FAULT)?;
        (first..inside)
            .map(|i| rec.availability(a.rdx, kind, i))
            .collect()
    };
    let mut ready = 0usize;
    let mut pending = 0usize;
    let mut mismatched = 0usize;
    for (rel, avail) in snapshot.iter().enumerate() {
        match avail {
            QueryAvailability::Ready(value) => {
                ready += 1;
                if let Some(base) = dest_upload {
                    let addr = base
                        .checked_add(offset)
                        .and_then(|b| b.checked_add(rel as u64 * stride))
                        .ok_or(FAULT)?;
                    for piece in 0..stride / 8 {
                        let at = addr.checked_add(piece * 8).ok_or(FAULT)?;
                        let word = if piece == 0 { *value } else { 0 };
                        m.write_u64(at, word).map_err(ExitReason::MemoryFault)?;
                    }
                }
            }
            QueryAvailability::KindMismatch => mismatched += 1,
            _ => pending += 1,
        }
    }
    eprintln!(
        "[query-resolve] list={:#x} heap={:#x} kind={kind} first={first} count={count} inside={inside} beyond={} ready={ready} pending={pending} mismatched={mismatched} dest={dest:#x} dest_upload={dest_upload:#x?} offset={offset:#x} stride={stride}",
        a.rcx,
        a.rdx,
        end.saturating_sub(inside)
    );
    Ok(0)
}

/// HRESULT `E_NOTIMPL`: the answer an unwritten D3D12 slot gives in
/// larp, so a guest calling a method Xenora has no handler for sees a
/// failure code in RAX instead of the thread dying on `FAULT`
/// (`IllegalInstruction`). `FAULT` is reserved for a `this` pointer that
/// is not a registered Xenora object at all (a corrupt guest pointer).
const SLOT_E_NOTIMPL: u64 = 0x8000_4001;

/// The default answer for a slot with no handler: `E_NOTIMPL` for a
/// known object, `FAULT` for an unknown (corrupt) `this` pointer.
fn unsupported_slot_answer(known_object: bool) -> Result<u64, ExitReason> {
    if known_object {
        Ok(SLOT_E_NOTIMPL)
    } else {
        Err(FAULT)
    }
}

/// Sampled-logging schedule for the unsupported-slot line: the first
/// eight calls, then every 120th (1-based), mirroring the sampled
/// counters elsewhere in the loader so a hot unwritten slot cannot
/// flood the log.
fn unsupported_slot_should_log(call_number: u64) -> bool {
    call_number <= 8 || call_number % 120 == 0
}

/// Newer-layout `Signal2X` slot on the command queue.
const QUEUE_SIGNAL2X_SLOT: usize = 34;
/// Queue profiling slots (`BeginEvent`/`EndEvent`/`SetMarker` family).
const QUEUE_MARKER_SLOTS: [usize; 3] = [11, 12, 13];

/// Wire `Signal2X` to the `QueueSignal` trampoline when the extended
/// 44-slot queue table is in use. `Signal2X` carries the same
/// fence/value arguments as `Signal` in rcx/rdx/r8; its extra pipe
/// parameters are ignored by `QueueSignal`'s handler, so the signal
/// lands immediately, as in larp. Returns whether the slot was wired.
fn wire_queue_signal2x(queue: &mut [u64], signal: u64) -> bool {
    if queue.len() > QUEUE_SIGNAL2X_SLOT {
        queue[QUEUE_SIGNAL2X_SLOT] = signal;
        true
    } else {
        false
    }
}

/// Wire the queue marker slots to `marker` wherever they are still
/// unwritten, with no environment gate: the handlers are metadata-only
/// and answer `S_OK` for a known queue.
fn wire_queue_marker_slots(queue: &mut [u64], marker: u64, unsupported: u64) {
    for slot in QUEUE_MARKER_SLOTS {
        if queue.get(slot) == Some(&unsupported) {
            queue[slot] = marker;
        }
    }
}

#[cfg(test)]
pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let _ = register_objects(registry, state);
}

// Slot 146 (BarrierX) enhanced groups, in the wire layout larp reads from
// the title (`crates/larp-gpu/src/barriers.rs`): a 16-byte group header is
// `{kind u32, count u32, records *const u8}` (larp `Group`, size-asserted
// 16), kind 1 = TEXTURE and 2 = BUFFER (larp `GROUP_TEXTURE` /
// `GROUP_BUFFER`). A texture record is 64 bytes with pResource at offset
// 24 (sync[2], access[2], layout[2], resource, subresource range, flags;
// larp `TextureRecord`); a buffer record is 40 bytes with pResource at
// offset 16 (sync[2], access[2], resource, offset, size; larp
// `BufferRecord`).
//
// Xenora's pre-existing handler (`phoenix_v36_2_barrier146`, queues.rs)
// reads the header fields in the opposite order (`{num, type, ptr}` with
// type 2 = GLOBAL), assumes 40-byte texture records with pResource at
// offset 32, and records exactly one global UAV barrier per call. The
// two readings coincide for the observed `[1][1][ptr]` shape but diverge
// for `[1][2][ptr]`: larp reads one texture group of two records,
// Xenora reads one global barrier and never looks at the records. PE log
// shapes (`artifacts/phoenix-v21-full.log`) show both forms with the
// same records pointer, which fits the larp reading (1 vs 2 texture
// records), not a type change. The wrapper below keeps the existing
// admission and global recording untouched and, only when that succeeded
// under the barrier146 opt-in, additionally records what the larp layout
// states: a state transition for a texture whose layout changes and a
// scoped UAV barrier per named resource. Without the transitions a copy
// into a texture the guest brought to COPY_DEST through slot 146 alone
// fails Xenora's execution state gate (`submit_sync.rs` requires
// COPY_DEST for copy destinations), and a texture the guest sampled
// after slot 146 stays in its creation state. The scoped barriers also
// retain each named resource for submission and give execution a
// per-resource ordering marker where today there is only the call-wide
// global marker. Xenora's `UavBarrier` execution is a handle check
// (`submit_sync.rs`), so the sync/access masks cannot be applied beyond
// the transition / scoped-marker distinction in this layer; within one
// Metal command buffer encoder order provides the visibility the masks
// ask for, and across lists Xenora executes submissions sequentially.

const BARRIER146_GROUP_TEXTURE: u32 = 1;
const BARRIER146_GROUP_BUFFER: u32 = 2;
const BARRIER146_GROUP_HEADER_LEN: usize = 16;
const BARRIER146_TEXTURE_RECORD_LEN: usize = 64;
const BARRIER146_BUFFER_RECORD_LEN: usize = 40;
const BARRIER146_TEXTURE_RESOURCE_OFFSET: usize = 24;
const BARRIER146_BUFFER_RESOURCE_OFFSET: usize = 16;
const BARRIER146_MAX_GROUPS: u32 = 256;
const BARRIER146_MAX_RECORDS: u32 = 1024;
// D3D12_BARRIER_SYNC_SPLIT (larp barriers.rs sync-name table) and NONE.
const BARRIER146_SYNC_SPLIT: u32 = 0x8000_0000;
const BARRIER146_SYNC_NONE: u32 = 0;
const BARRIER146_ACCESS_NO_ACCESS: u32 = 0x8000_0000;
// Sync/access bits in the image of the title's mappings (larp barriers.rs
// `SYNC_IMAGE` / `ACCESS_IMAGE`); the SPLIT bit is masked out before the
// sync test. A value outside them becomes larp's FULL global barrier;
// here it suppresses only the layout transition below, the scoped
// ordering still records (the call-wide global already recorded).
const BARRIER146_SYNC_KNOWN: u32 =
    0x1 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x80 | 0x200 | 0x400 | 0x800 | 0x1000;
const BARRIER146_ACCESS_KNOWN: u32 = 0x1
    | 0x2
    | 0x4
    | 0x8
    | 0x10
    | 0x20
    | 0x40
    | 0x80
    | 0x200
    | 0x400
    | 0x800
    | 0x1000
    | 0x2000
    | 0x10000;
// D3D12_BARRIER_LAYOUT values (larp barriers.rs layout constants).
const BARRIER146_LAYOUT_UNDEFINED: u32 = u32::MAX;
const BARRIER146_LAYOUT_GENERIC_READ: u32 = 1;
const BARRIER146_LAYOUT_RENDER_TARGET: u32 = 2;
const BARRIER146_LAYOUT_UNORDERED_ACCESS: u32 = 3;
const BARRIER146_LAYOUT_DEPTH_STENCIL_WRITE: u32 = 4;
const BARRIER146_LAYOUT_DEPTH_STENCIL_READ: u32 = 5;
const BARRIER146_LAYOUT_SHADER_RESOURCE: u32 = 6;
const BARRIER146_LAYOUT_COPY_SOURCE: u32 = 7;
const BARRIER146_LAYOUT_COPY_DEST: u32 = 8;
const BARRIER146_LAYOUT_RESOLVE_SOURCE: u32 = 9;
const BARRIER146_LAYOUT_RESOLVE_DEST: u32 = 10;
const BARRIER146_LAYOUT_SHADING_RATE_SOURCE: u32 = 11;
const BARRIER146_LAYOUT_DIRECT_GENERIC_READ: u32 = 19;
const BARRIER146_LAYOUT_DISPLAYED: u32 = 31;

/// The legacy resource state for an enhanced-barrier layout: the inverse
/// of larp `state_layout` (legacy state -> layout). Combined read states
/// map to the union Xenora's descriptor/copy gates accept as a whole:
/// D3D12 GENERIC_READ is 0xac3, but its INDIRECT_ARGUMENT bit is outside
/// the descriptor-read subset (`pipelines.rs`), so 0x8c3 drops that bit;
/// DIRECT_GENERIC_READ adds DEPTH_READ. DISPLAYED (the console back
/// buffer, larp layout 31) and UNDEFINED both land on COMMON, as in
/// larp `side` / `made_in`. Unknown layouts have no legacy state here.
fn barrier146_layout_state(layout: u32) -> Option<ResourceStates> {
    Some(match layout {
        0 | BARRIER146_LAYOUT_UNDEFINED | BARRIER146_LAYOUT_DISPLAYED => ResourceStates::COMMON,
        BARRIER146_LAYOUT_GENERIC_READ => ResourceStates(0x8c3),
        BARRIER146_LAYOUT_RENDER_TARGET => ResourceStates::RENDER_TARGET,
        BARRIER146_LAYOUT_UNORDERED_ACCESS => ResourceStates::UNORDERED_ACCESS,
        BARRIER146_LAYOUT_DEPTH_STENCIL_WRITE => ResourceStates::DEPTH_WRITE,
        BARRIER146_LAYOUT_DEPTH_STENCIL_READ => ResourceStates::DEPTH_READ,
        BARRIER146_LAYOUT_SHADER_RESOURCE => ResourceStates(
            ResourceStates::NON_PIXEL_SHADER_RESOURCE.0 | ResourceStates::PIXEL_SHADER_RESOURCE.0,
        ),
        BARRIER146_LAYOUT_COPY_SOURCE => ResourceStates::COPY_SOURCE,
        BARRIER146_LAYOUT_COPY_DEST => ResourceStates::COPY_DEST,
        BARRIER146_LAYOUT_RESOLVE_SOURCE => ResourceStates(0x2000),
        BARRIER146_LAYOUT_RESOLVE_DEST => ResourceStates(0x1000),
        BARRIER146_LAYOUT_SHADING_RATE_SOURCE => ResourceStates(0x100_0000),
        BARRIER146_LAYOUT_DIRECT_GENERIC_READ => ResourceStates(0x8e3),
        _ => return None,
    })
}

/// The `(before, after)` legacy transition for a layout change, or
/// `None` when the mapped states are equal (a pure sync/access barrier
/// changes no Xenora state). For after-states the MSAA recording path
/// accepts (`recording.rs`: 0, RENDER_TARGET, DEPTH_WRITE/READ,
/// shader-resource and their union) the guest's mapped before is kept,
/// because MSAA execution checks it exactly. For every other after-state
/// the before is the COMMON wildcard `submit_sync.rs` accepts for
/// generic resources, so a lossy first-barrier mapping (combined read
/// states, a creation state Xenora stored differently) cannot fault
/// execution of an otherwise valid list.
fn barrier146_transition(
    before_layout: u32,
    after_layout: u32,
) -> Option<(ResourceStates, ResourceStates)> {
    let before = barrier146_layout_state(before_layout)?;
    let after = barrier146_layout_state(after_layout)?;
    if before == after {
        return None;
    }
    let before = if matches!(after.0, 0x0 | 0x4 | 0x10 | 0x20 | 0x40 | 0x80 | 0xc0) {
        before
    } else {
        ResourceStates::COMMON
    };
    Some((before, after))
}

fn barrier146_masks_known(sync: [u32; 2], access: [u32; 2]) -> bool {
    sync.iter()
        .all(|s| (*s & !BARRIER146_SYNC_SPLIT) & !BARRIER146_SYNC_KNOWN == 0)
        && access
            .iter()
            .all(|a| *a == BARRIER146_ACCESS_NO_ACCESS || *a & !BARRIER146_ACCESS_KNOWN == 0)
}

/// One texture record's recording decision: `(transition, scoped_uav)`.
/// A split *begin* half (SyncAfter SPLIT, SyncBefore not) transitions
/// nothing — larp's legacy BEGIN_ONLY case (`list.rs` `host_barrier`:
/// "its second half transitions") — the end half carries the layout
/// change. Unknown sync/access masks suppress the transition only.
fn barrier146_texture_entry(
    sync: [u32; 2],
    access: [u32; 2],
    layout: [u32; 2],
) -> (Option<(ResourceStates, ResourceStates)>, bool) {
    let split_begin_only =
        sync[1] & BARRIER146_SYNC_SPLIT != 0 && sync[0] & BARRIER146_SYNC_SPLIT == 0;
    if split_begin_only || !barrier146_masks_known(sync, access) {
        return (None, true);
    }
    (barrier146_transition(layout[0], layout[1]), true)
}

/// One buffer record's scoped ordering: larp `take` drops an entry whose
/// SyncBefore or SyncAfter is NONE (it orders nothing); the call-wide
/// global barrier the established handler already recorded covers the
/// ordering such an entry would have contributed.
fn barrier146_buffer_scoped(sync: [u32; 2]) -> bool {
    sync[0] != BARRIER146_SYNC_NONE && sync[1] != BARRIER146_SYNC_NONE
}

/// Parse `count` larp-layout group headers `{kind, count, records}`.
/// Unknown kinds (including a PC-style GLOBAL group, which larp's title
/// reader maps to its FULL global barrier) reject the whole plan: the
/// established handler's global recording remains the only record.
fn barrier146_parse_group_headers(bytes: &[u8], count: usize) -> Option<Vec<(u32, u32, u64)>> {
    if count == 0 || bytes.len() < count.checked_mul(BARRIER146_GROUP_HEADER_LEN)? {
        return None;
    }
    let mut groups = Vec::with_capacity(count);
    for i in 0..count {
        let at = i * BARRIER146_GROUP_HEADER_LEN;
        let kind = read32(bytes, at);
        let records = read32(bytes, at + 4);
        let ptr = read64(bytes, at + 8);
        match kind {
            BARRIER146_GROUP_TEXTURE | BARRIER146_GROUP_BUFFER => {}
            _ => return None,
        }
        if records == 0 || records > BARRIER146_MAX_RECORDS || ptr == 0 || ptr & 7 != 0 {
            return None;
        }
        groups.push((kind, records, ptr));
    }
    Some(groups)
}

/// `(sync, access, layout, resource)` of one 64-byte texture record;
/// pResource is at offset 24 (see the layout note above).
fn barrier146_texture_record(raw: &[u8]) -> Option<([u32; 2], [u32; 2], [u32; 2], u64)> {
    if raw.len() < BARRIER146_TEXTURE_RECORD_LEN {
        return None;
    }
    Some((
        [read32(raw, 0), read32(raw, 4)],
        [read32(raw, 8), read32(raw, 12)],
        [read32(raw, 16), read32(raw, 20)],
        read64(raw, BARRIER146_TEXTURE_RESOURCE_OFFSET),
    ))
}

/// `(sync, resource)` of one 40-byte buffer record; pResource at 16.
fn barrier146_buffer_record(raw: &[u8]) -> Option<([u32; 2], u64)> {
    if raw.len() < BARRIER146_BUFFER_RECORD_LEN {
        return None;
    }
    Some((
        [read32(raw, 0), read32(raw, 4)],
        read64(raw, BARRIER146_BUFFER_RESOURCE_OFFSET),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Barrier146Entry {
    resource: GraphicsHandle,
    transition: Option<(ResourceStates, ResourceStates)>,
    scoped_uav: bool,
}

/// Refusal-suppression state for the slot-146 plan/apply paths below.
///
/// Measured root cause of the `[BARRIER146-LARP] scoped UAV ... refused:
/// InvalidResourceHandle` flood (live `w2-nokeys.log`): the guest's
/// 3840x2160 fmt28 render target is a *placed* resource
/// (`CreatePlacedResourceX` at guest base `0x1c5d9a0000`, log line 7765;
/// handle `{id: 1166, generation: 1}` from its first refusal at line
/// 7885). Placement keeps native textures out of the generic
/// `resources` store on purpose (`create_phoenix_v16_msaa`,
/// pipelines.rs:572 "Keep these native textures OUT of the
/// single-sample resource store") in the separate `phoenix_v16_msaa`
/// registry, while `cmd_uav_barrier` (recording.rs:290) validates only
/// against `resources` — unlike `cmd_resource_barrier`, which has an
/// explicit `phoenix_v16_msaa` branch. So the Objects lookup in
/// `barrier146_larp_plan` succeeds (no `unregistered resource` lines in
/// the log) and every frame's scoped call deterministically refuses;
/// the handle is live (it is the MSAA target, sampled-placed and
/// present-resolve source in the same frames), not stale, and ids are
/// never recycled (handles.rs:35-45), so generation/recycling cannot
/// explain it. Tens of thousands of refusals for id 1166 were counted
/// in the log during inspection and still growing. The established handler's global UAV
/// barrier is already recorded for these calls, so a refused scoped
/// barrier records nothing either way today.
///
/// This state makes that deterministic refusal cheap without changing
/// any recorded command: the first refusal for a (context, handle)
/// pair logs once and is remembered; later calls re-probe live generic
/// membership (`resource_bytes`, the same map `cmd_uav_barrier`
/// checks) and skip the call only while the handle is still absent
/// from `resources`, so a handle that ever becomes generic is recorded
/// again (and cleared). The proper root-cause fix belongs to the
/// graphics layer — a `phoenix_v16_msaa` branch in `cmd_uav_barrier`
/// (and the matching execution widen check in submit_sync.rs) —
/// which is outside this file's BARRIER146 section; until then the
/// scoped ordering for placed resources remains exactly what it is
/// today: covered by the call-wide global barrier only. Plan-side and
/// transition refusals are log-once per key (the calls/reads still
/// run, so a later-valid plan or transition still records).
/// Context-address keying follows the sampled-hash registry precedent
/// (handles.rs `TexHashRegistry`): a key miss only re-logs/re-probes,
/// it can never make a recorded stream differ.
const BARRIER146_REFUSAL_CAP: usize = 4096;

struct Barrier146RefusalState {
    scoped_refused: std::collections::HashSet<(usize, GraphicsHandle)>,
    logged: std::collections::HashSet<(u8, u64, u64)>,
}

impl Barrier146RefusalState {
    fn new() -> Self {
        Self {
            scoped_refused: std::collections::HashSet::new(),
            logged: std::collections::HashSet::new(),
        }
    }

    fn clear_at_cap(&mut self) {
        if self.scoped_refused.len() + self.logged.len() >= BARRIER146_REFUSAL_CAP {
            self.scoped_refused.clear();
            self.logged.clear();
        }
    }

    /// True only the first time this (context, handle) is noted refused.
    fn scoped_note(&mut self, context: usize, handle: GraphicsHandle) -> bool {
        if !self.scoped_refused.contains(&(context, handle)) {
            self.clear_at_cap();
        }
        self.scoped_refused.insert((context, handle))
    }

    fn scoped_known(&self, context: usize, handle: GraphicsHandle) -> bool {
        self.scoped_refused.contains(&(context, handle))
    }

    fn scoped_clear(&mut self, context: usize, handle: GraphicsHandle) {
        self.scoped_refused.remove(&(context, handle));
    }

    /// True only the first time this log key is seen.
    fn log_first(&mut self, tag: u8, a: u64, b: u64) -> bool {
        if !self.logged.contains(&(tag, a, b)) {
            self.clear_at_cap();
        }
        self.logged.insert((tag, a, b))
    }
}

static BARRIER146_REFUSAL_STATE: std::sync::LazyLock<Mutex<Barrier146RefusalState>> =
    std::sync::LazyLock::new(|| Mutex::new(Barrier146RefusalState::new()));

fn barrier146_refusal_state() -> std::sync::MutexGuard<'static, Barrier146RefusalState> {
    BARRIER146_REFUSAL_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Log tags for `log_first` keys (kept distinct so different refusal
/// shapes at the same pointer each log once).
const BARRIER146_LOG_GROUP_UNREADABLE: u8 = 1;
const BARRIER146_LOG_GROUP_READ_FAILED: u8 = 2;
const BARRIER146_LOG_HEADERS_LAYOUT: u8 = 3;
const BARRIER146_LOG_RECORD_UNREADABLE: u8 = 4;
const BARRIER146_LOG_RECORD_READ_FAILED: u8 = 5;
const BARRIER146_LOG_BAD_RESOURCE_PTR: u8 = 6;
const BARRIER146_LOG_UNREGISTERED: u8 = 7;
const BARRIER146_LOG_LIST_NOT_FOUND: u8 = 8;
const BARRIER146_LOG_TRANSITION_REFUSED: u8 = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Barrier146ScopedOutcome {
    /// Scoped barrier recorded (or coalesced as a consecutive duplicate).
    Recorded,
    /// First `InvalidResourceHandle` refusal for this handle: logged.
    RefusedLogged,
    /// `InvalidResourceHandle` refusal already logged for this handle.
    RefusedSuppressed,
    /// Known-refused handle still absent from the generic store: the
    /// call was skipped (it provably records nothing) and not logged.
    SkippedKnownRefused,
    /// A non-handle refusal (e.g. list not recording): logged as before.
    OtherErrorLogged,
}

/// Record one enhanced scoped UAV barrier, suppressing repeats of the
/// deterministic placed-resource refusal described on
/// [`Barrier146RefusalState`]. Valid (generic-store) resources always
/// go through `cmd_uav_barrier` exactly as before.
fn barrier146_record_scoped_uav(
    g: &mut crate::graphics::GraphicsContext,
    list: GraphicsHandle,
    resource: GraphicsHandle,
) -> Barrier146ScopedOutcome {
    let context = std::ptr::from_ref(&*g) as usize;
    let known = barrier146_refusal_state().scoped_known(context, resource);
    if known && g.resource_bytes(resource).is_err() {
        return Barrier146ScopedOutcome::SkippedKnownRefused;
    }
    match g.cmd_uav_barrier(list, Some(resource)) {
        Ok(()) => {
            if known {
                barrier146_refusal_state().scoped_clear(context, resource);
            }
            Barrier146ScopedOutcome::Recorded
        }
        Err(GraphicsError::InvalidResourceHandle) => {
            if barrier146_refusal_state().scoped_note(context, resource) {
                eprintln!(
                    "[BARRIER146-LARP] scoped UAV resource={resource:?} refused: InvalidResourceHandle; repeats for this handle suppressed (not in generic resource store: placed/MSAA resource or stale handle; global barrier already recorded)"
                );
                Barrier146ScopedOutcome::RefusedLogged
            } else {
                Barrier146ScopedOutcome::RefusedSuppressed
            }
        }
        Err(e) => {
            eprintln!("[BARRIER146-LARP] scoped UAV resource={resource:?} refused: {e:?}");
            Barrier146ScopedOutcome::OtherErrorLogged
        }
    }
}

/// Build the larp-layout plan for one slot-146 call without recording
/// anything. All-or-nothing: any unreadable array, unaligned/null
/// pointer, unknown group kind, or resource pointer that is not a
/// registered Xenora resource discards the whole plan, so a misread
/// (e.g. a Xenora-layout group) can never record a transition for the
/// wrong resource; the established handler's global barrier then stands
/// alone, exactly as before this wrapper existed.
fn barrier146_larp_plan(
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Vec<Barrier146Entry> {
    let count = a.rdx as u32;
    if count == 0
        || count > BARRIER146_MAX_GROUPS
        || a.r8 == 0
        || !m.can_read(a.r8, count as usize * BARRIER146_GROUP_HEADER_LEN)
    {
        if barrier146_refusal_state().log_first(
            BARRIER146_LOG_GROUP_UNREADABLE,
            a.r8,
            u64::from(count),
        ) {
            eprintln!(
                "[BARRIER146-LARP] group array unreadable count={count} groups={:#x}; global-only",
                a.r8
            );
        }
        return Vec::new();
    }
    let mut headers = vec![0u8; count as usize * BARRIER146_GROUP_HEADER_LEN];
    if m.read_bytes(a.r8, &mut headers).is_err() {
        if barrier146_refusal_state().log_first(
            BARRIER146_LOG_GROUP_READ_FAILED,
            a.r8,
            u64::from(count),
        ) {
            eprintln!("[BARRIER146-LARP] group array read failed; global-only");
        }
        return Vec::new();
    }
    let Some(groups) = barrier146_parse_group_headers(&headers, count as usize) else {
        if barrier146_refusal_state().log_first(
            BARRIER146_LOG_HEADERS_LAYOUT,
            a.r8,
            u64::from(count),
        ) {
            eprintln!("[BARRIER146-LARP] headers not in larp layout (kind,count,ptr); global-only");
        }
        return Vec::new();
    };
    let o = match objects.lock() {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    let mut entries = Vec::new();
    for (kind, records, ptr) in groups {
        let record_len = if kind == BARRIER146_GROUP_TEXTURE {
            BARRIER146_TEXTURE_RECORD_LEN
        } else {
            BARRIER146_BUFFER_RECORD_LEN
        };
        let len = records as usize * record_len;
        if !m.can_read(ptr, len) {
            if barrier146_refusal_state().log_first(
                BARRIER146_LOG_RECORD_UNREADABLE,
                ptr,
                u64::from(kind),
            ) {
                eprintln!(
                    "[BARRIER146-LARP] record array unreadable kind={kind} records={records} ptr={ptr:#x}; global-only"
                );
            }
            return Vec::new();
        }
        let mut raw = vec![0u8; len];
        if m.read_bytes(ptr, &mut raw).is_err() {
            if barrier146_refusal_state().log_first(
                BARRIER146_LOG_RECORD_READ_FAILED,
                ptr,
                u64::from(kind),
            ) {
                eprintln!(
                    "[BARRIER146-LARP] record array read failed kind={kind} ptr={ptr:#x}; global-only"
                );
            }
            return Vec::new();
        }
        for j in 0..records as usize {
            let rec = &raw[j * record_len..(j + 1) * record_len];
            let (transition, scoped_uav, res_ptr) = if kind == BARRIER146_GROUP_TEXTURE {
                let Some((sync, access, layout, res_ptr)) = barrier146_texture_record(rec) else {
                    return Vec::new();
                };
                let (transition, scoped_uav) = barrier146_texture_entry(sync, access, layout);
                (transition, scoped_uav, res_ptr)
            } else {
                let Some((sync, res_ptr)) = barrier146_buffer_record(rec) else {
                    return Vec::new();
                };
                (None, barrier146_buffer_scoped(sync), res_ptr)
            };
            if res_ptr == 0 || res_ptr & 7 != 0 {
                if barrier146_refusal_state().log_first(
                    BARRIER146_LOG_BAD_RESOURCE_PTR,
                    res_ptr,
                    u64::from(kind),
                ) {
                    eprintln!(
                        "[BARRIER146-LARP] bad resource pointer kind={kind} record={j} ptr={res_ptr:#x}; global-only"
                    );
                }
                return Vec::new();
            }
            let Some(handle) =
                o.0.get(&res_ptr)
                    .filter(|x| x.kind == Kind::Resource)
                    .map(|x| x.handle)
            else {
                if barrier146_refusal_state().log_first(
                    BARRIER146_LOG_UNREGISTERED,
                    res_ptr,
                    u64::from(kind),
                ) {
                    eprintln!(
                        "[BARRIER146-LARP] unregistered resource kind={kind} record={j} ptr={res_ptr:#x}; global-only"
                    );
                }
                return Vec::new();
            };
            entries.push(Barrier146Entry {
                resource: handle,
                transition,
                scoped_uav,
            });
        }
    }
    entries
}

/// Record a validated plan into the list named by `a.rcx`, after the
/// established handler's global barrier. A transition the recording
/// layer refuses (e.g. an MSAA after-state outside its allowlist) is
/// logged and skipped; its scoped ordering still records. Recording
/// failures never fault the guest call: the global barrier is already
/// recorded and the established admission succeeded.
fn barrier146_apply_larp_plan(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    entries: &[Barrier146Entry],
) {
    let list = {
        let o = match objects.lock() {
            Ok(o) => o,
            Err(_) => return,
        };
        o.0.get(&a.rcx)
            .filter(|x| x.kind == Kind::List)
            .map(|x| x.handle)
    };
    let Some(list) = list else {
        if barrier146_refusal_state().log_first(BARRIER146_LOG_LIST_NOT_FOUND, a.rcx, 0) {
            eprintln!(
                "[BARRIER146-LARP] list {:#x} not found; plan dropped",
                a.rcx
            );
        }
        return;
    };
    let mut g = match state.graphics.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    for entry in entries {
        if let Some((before, after)) = entry.transition
            && let Err(e) = g.cmd_resource_barrier(list, entry.resource, before, after)
            && barrier146_refusal_state().log_first(
                BARRIER146_LOG_TRANSITION_REFUSED,
                entry.resource.to_u64(),
                (u64::from(before.0) << 32) | u64::from(after.0),
            )
        {
            eprintln!(
                "[BARRIER146-LARP] transition resource={:?} {before:?}->{after:?} refused: {e:?}; scoped ordering still recorded",
                entry.resource
            );
        }
        if entry.scoped_uav {
            barrier146_record_scoped_uav(&mut g, list, entry.resource);
        }
    }
}

/// Slot 146 entry point used by the registered closure: the established
/// handler first (admission unchanged, one global UAV barrier), then the
/// larp-layout plan above when the opt-in is on. When the opt-in is off
/// this is exactly the established handler, legacy shape included.
fn barrier146_with_larp_groups(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    if !enabled {
        return phoenix_v36_2_barrier146(state, objects, a, m, enabled);
    }
    let plan = barrier146_larp_plan(objects, a, m);
    let result = phoenix_v36_2_barrier146(state, objects, a, m, enabled)?;
    if !plan.is_empty() {
        trace_command!(
            "[BARRIER146-LARP] applying {} enhanced entr{} beyond the established global barrier",
            plan.len(),
            if plan.len() == 1 { "y" } else { "ies" }
        );
        barrier146_apply_larp_plan(state, objects, a, &plan);
    }
    Ok(result)
}

#[cfg(test)]
mod barrier146_larp_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    const SYNC_ALL: u32 = 0x1;
    const SYNC_COPY: u32 = 0x200;
    const ACCESS_COMMON: u32 = 0;
    const ACCESS_COPY_DEST: u32 = 0x400;
    const ACCESS_SHADER_RESOURCE: u32 = 0x80;

    fn barrier146_test_objects(resource_ptr: u64, handle: GraphicsHandle) -> Mutex<Objects> {
        let mut objects = Objects::default();
        objects.0.insert(
            resource_ptr,
            Object {
                kind: Kind::Resource,
                references: 1,
                handle,
                parent: None,
                resource: None,
                rtv: None,
                descriptor_backing: None,
                fence_completed_cell: None,
                dxil_pipeline: None,
                dxil_mode: false,
                dxil_suppressed: false,
                multi_target: false,
                cxviii_queue_desc: None,
                cxx_list_desc: None,
                cxxviii_placed_desc: None,
                generic_resource_budgeted: false,
                clxxi_query_heap: None,
                clxxix_signature: None,
                clxxxvi_page_pools: ClxxxviPagePools::default(),
                clxvi_backing: None,
                phoenix_v28_callback: None,
                dxgi: None,
            },
        );
        Mutex::new(objects)
    }

    #[test]
    fn barrier146_layout_state_mapping() {
        assert_eq!(barrier146_layout_state(0), Some(ResourceStates::COMMON));
        assert_eq!(barrier146_layout_state(8), Some(ResourceStates::COPY_DEST));
        assert_eq!(
            barrier146_layout_state(7),
            Some(ResourceStates::COPY_SOURCE)
        );
        assert_eq!(
            barrier146_layout_state(6),
            Some(ResourceStates(0xc0)),
            "shader-resource layout is the PS|VS union both shader stages accept"
        );
        assert_eq!(
            barrier146_layout_state(2),
            Some(ResourceStates::RENDER_TARGET)
        );
        assert_eq!(
            barrier146_layout_state(3),
            Some(ResourceStates::UNORDERED_ACCESS)
        );
        assert_eq!(
            barrier146_layout_state(BARRIER146_LAYOUT_UNDEFINED),
            Some(ResourceStates::COMMON)
        );
        assert_eq!(
            barrier146_layout_state(BARRIER146_LAYOUT_DISPLAYED),
            Some(ResourceStates::COMMON)
        );
        assert_eq!(barrier146_layout_state(12), None);
        assert_eq!(barrier146_layout_state(20), None);
    }

    #[test]
    fn barrier146_transition_before_rules() {
        // After-state outside the MSAA allowlist: COMMON wildcard before.
        assert_eq!(
            barrier146_transition(3, 8),
            Some((ResourceStates::COMMON, ResourceStates::COPY_DEST))
        );
        // After-state inside the allowlist: guest's mapped before kept.
        assert_eq!(
            barrier146_transition(8, 6),
            Some((ResourceStates::COPY_DEST, ResourceStates(0xc0)))
        );
        assert_eq!(
            barrier146_transition(BARRIER146_LAYOUT_UNDEFINED, 2),
            Some((ResourceStates::COMMON, ResourceStates::RENDER_TARGET))
        );
        // No mapped change (pure sync/access barrier): no transition.
        assert_eq!(barrier146_transition(8, 8), None);
        assert_eq!(barrier146_transition(31, 0), None);
        // Unknown layout: no invented transition.
        assert_eq!(barrier146_transition(0, 12), None);
    }

    #[test]
    fn barrier146_texture_entry_split_and_masks() {
        // COPY_DEST -> SHADER_RESOURCE with ordinary masks transitions.
        let (transition, scoped) = barrier146_texture_entry(
            [SYNC_COPY, SYNC_ALL],
            [ACCESS_COPY_DEST, ACCESS_SHADER_RESOURCE],
            [8, 6],
        );
        assert_eq!(
            transition,
            Some((ResourceStates::COPY_DEST, ResourceStates(0xc0)))
        );
        assert!(scoped);
        // Split begin half: SyncAfter SPLIT only. No transition yet.
        let (transition, scoped) =
            barrier146_texture_entry([SYNC_ALL, BARRIER146_SYNC_SPLIT], [0, 0], [8, 0]);
        assert_eq!(transition, None);
        assert!(scoped);
        // Split end half: SyncBefore SPLIT carries the layout change.
        let (transition, _) = barrier146_texture_entry(
            [BARRIER146_SYNC_SPLIT, SYNC_ALL],
            [0, ACCESS_SHADER_RESOURCE],
            [0, 6],
        );
        assert_eq!(
            transition,
            Some((ResourceStates::COMMON, ResourceStates(0xc0)))
        );
        // NONE sync paired with NO_ACCESS is a known pair (larp side()).
        let (transition, _) = barrier146_texture_entry(
            [0, 0],
            [BARRIER146_ACCESS_NO_ACCESS, BARRIER146_ACCESS_NO_ACCESS],
            [0, 8],
        );
        assert_eq!(
            transition,
            Some((ResourceStates::COMMON, ResourceStates::COPY_DEST))
        );
        // A sync bit outside the title mapping image suppresses only the
        // transition, never the scoped ordering.
        let (transition, scoped) = barrier146_texture_entry([0x2, SYNC_ALL], [0, 0], [0, 8]);
        assert_eq!(transition, None);
        assert!(scoped);
    }

    #[test]
    fn barrier146_buffer_scoped_drops_none_sync_halves() {
        assert!(barrier146_buffer_scoped([SYNC_ALL, SYNC_COPY]));
        assert!(!barrier146_buffer_scoped([0, SYNC_COPY]));
        assert!(!barrier146_buffer_scoped([SYNC_COPY, 0]));
        assert!(barrier146_buffer_scoped([
            BARRIER146_SYNC_SPLIT,
            BARRIER146_SYNC_SPLIT
        ]));
    }

    #[test]
    fn barrier146_headers_pe_shapes() {
        // Observed PE shapes under the larp reading: [kind=1][count][ptr].
        for count in [1u32, 2] {
            let mut headers = [0u8; 16];
            headers[0..4].copy_from_slice(&1u32.to_le_bytes());
            headers[4..8].copy_from_slice(&count.to_le_bytes());
            headers[8..16].copy_from_slice(&0x1c041f7c60u64.to_le_bytes());
            assert_eq!(
                barrier146_parse_group_headers(&headers, 1),
                Some(vec![(1, count, 0x1c041f7c60)])
            );
        }
        // Buffer kind is 2 in the larp layout.
        let mut headers = [0u8; 16];
        headers[0..4].copy_from_slice(&2u32.to_le_bytes());
        headers[4..8].copy_from_slice(&3u32.to_le_bytes());
        headers[8..16].copy_from_slice(&0x20000u64.to_le_bytes());
        assert_eq!(
            barrier146_parse_group_headers(&headers, 1),
            Some(vec![(2, 3, 0x20000)])
        );
        // Unknown kind, zero records, null records pointer, truncation.
        headers[0..4].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(barrier146_parse_group_headers(&headers, 1), None);
        headers[0..4].copy_from_slice(&1u32.to_le_bytes());
        headers[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(barrier146_parse_group_headers(&headers, 1), None);
        headers[4..8].copy_from_slice(&1u32.to_le_bytes());
        headers[8..16].copy_from_slice(&0u64.to_le_bytes());
        assert_eq!(barrier146_parse_group_headers(&headers, 1), None);
        assert_eq!(barrier146_parse_group_headers(&headers[..8], 1), None);
        assert_eq!(barrier146_parse_group_headers(&headers, 0), None);
    }

    #[test]
    fn barrier146_record_offsets() {
        // Texture record: resource at byte 24, not 32 (queues.rs bug).
        let mut raw = [0u8; 64];
        raw[0..4].copy_from_slice(&SYNC_ALL.to_le_bytes());
        raw[16..20].copy_from_slice(&8u32.to_le_bytes());
        raw[20..24].copy_from_slice(&6u32.to_le_bytes());
        raw[24..32].copy_from_slice(&0x30000u64.to_le_bytes());
        raw[32..36].copy_from_slice(&0xdeadbeefu32.to_le_bytes());
        let (sync, _access, layout, resource) = barrier146_texture_record(&raw).unwrap();
        assert_eq!(sync, [SYNC_ALL, 0]);
        assert_eq!(layout, [8, 6]);
        assert_eq!(resource, 0x30000);
        assert_eq!(barrier146_texture_record(&raw[..63]), None);
        // Buffer record: resource at byte 16.
        let mut raw = [0u8; 40];
        raw[4..8].copy_from_slice(&SYNC_COPY.to_le_bytes());
        raw[16..24].copy_from_slice(&0x40000u64.to_le_bytes());
        let (sync, resource) = barrier146_buffer_record(&raw).unwrap();
        assert_eq!(sync, [0, SYNC_COPY]);
        assert_eq!(resource, 0x40000);
        assert_eq!(barrier146_buffer_record(&raw[..39]), None);
    }

    #[test]
    fn barrier146_plan_texture_group_and_unregistered_discard() {
        let handle = GraphicsHandle {
            id: 77,
            generation: 1,
        };
        let objects = barrier146_test_objects(0x30000, handle);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 8192, MemoryPermissions::READ_WRITE)
            .unwrap();
        // One texture group, two records at 0x11000: COMMON->COPY_DEST,
        // then a split-begin half COPY_DEST->COMMON (no transition).
        let mut headers = [0u8; 16];
        headers[0..4].copy_from_slice(&1u32.to_le_bytes());
        headers[4..8].copy_from_slice(&2u32.to_le_bytes());
        headers[8..16].copy_from_slice(&0x11000u64.to_le_bytes());
        m.write_bytes(0x10000, &headers).unwrap();
        let mut rec0 = [0u8; 64];
        rec0[0..4].copy_from_slice(&SYNC_ALL.to_le_bytes());
        rec0[4..8].copy_from_slice(&SYNC_COPY.to_le_bytes());
        rec0[8..12].copy_from_slice(&ACCESS_COMMON.to_le_bytes());
        rec0[12..16].copy_from_slice(&ACCESS_COPY_DEST.to_le_bytes());
        rec0[20..24].copy_from_slice(&8u32.to_le_bytes());
        rec0[24..32].copy_from_slice(&0x30000u64.to_le_bytes());
        let mut rec1 = [0u8; 64];
        rec1[0..4].copy_from_slice(&SYNC_ALL.to_le_bytes());
        rec1[4..8].copy_from_slice(&BARRIER146_SYNC_SPLIT.to_le_bytes());
        rec1[16..20].copy_from_slice(&8u32.to_le_bytes());
        rec1[24..32].copy_from_slice(&0x30000u64.to_le_bytes());
        m.write_bytes(0x11000, &rec0).unwrap();
        m.write_bytes(0x11040, &rec1).unwrap();
        let args = Win64Args {
            rcx: 0,
            rdx: 1,
            r8: 0x10000,
            r9: 0,
            rsp: 0x8000,
        };
        let plan = barrier146_larp_plan(&objects, &args, &m);
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].resource, handle);
        assert_eq!(
            plan[0].transition,
            Some((ResourceStates::COMMON, ResourceStates::COPY_DEST))
        );
        assert!(plan[0].scoped_uav);
        assert_eq!(
            plan[1].transition, None,
            "split begin half must not transition"
        );
        assert!(plan[1].scoped_uav);
        // A record naming an unregistered resource discards the plan.
        let mut bad = rec0;
        bad[24..32].copy_from_slice(&0x31000u64.to_le_bytes());
        m.write_bytes(0x11000, &bad).unwrap();
        assert!(barrier146_larp_plan(&objects, &args, &m).is_empty());
    }

    #[test]
    fn barrier146_plan_buffer_group() {
        let handle = GraphicsHandle {
            id: 78,
            generation: 1,
        };
        let objects = barrier146_test_objects(0x32000, handle);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 8192, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut headers = [0u8; 16];
        headers[0..4].copy_from_slice(&2u32.to_le_bytes());
        headers[4..8].copy_from_slice(&1u32.to_le_bytes());
        headers[8..16].copy_from_slice(&0x11000u64.to_le_bytes());
        m.write_bytes(0x10000, &headers).unwrap();
        let mut rec = [0u8; 40];
        rec[0..4].copy_from_slice(&SYNC_ALL.to_le_bytes());
        rec[4..8].copy_from_slice(&SYNC_COPY.to_le_bytes());
        rec[16..24].copy_from_slice(&0x32000u64.to_le_bytes());
        m.write_bytes(0x11000, &rec).unwrap();
        let args = Win64Args {
            rcx: 0,
            rdx: 1,
            r8: 0x10000,
            r9: 0,
            rsp: 0x8000,
        };
        let plan = barrier146_larp_plan(&objects, &args, &m);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].resource, handle);
        assert_eq!(plan[0].transition, None);
        assert!(plan[0].scoped_uav);
    }

    #[test]
    fn barrier146_refusal_state_notes_once_and_clears() {
        let mut state = Barrier146RefusalState::new();
        let handle = GraphicsHandle {
            id: 9101,
            generation: 1,
        };
        assert!(!state.scoped_known(0xAA00, handle));
        assert!(state.scoped_note(0xAA00, handle), "first note logs");
        assert!(!state.scoped_note(0xAA00, handle), "repeat is suppressed");
        assert!(state.scoped_known(0xAA00, handle));
        assert!(
            !state.scoped_known(0xBB00, handle),
            "a different context is a different key"
        );
        let other = GraphicsHandle {
            id: 9102,
            generation: 1,
        };
        assert!(state.scoped_note(0xAA00, other), "a different handle logs");
        state.scoped_clear(0xAA00, handle);
        assert!(!state.scoped_known(0xAA00, handle));
        assert!(
            state.scoped_note(0xAA00, handle),
            "after a clear the next refusal logs again"
        );
        // Log-once keys: same key once, a different tag or key again.
        assert!(state.log_first(BARRIER146_LOG_UNREGISTERED, 0x31000, 1));
        assert!(!state.log_first(BARRIER146_LOG_UNREGISTERED, 0x31000, 1));
        assert!(state.log_first(BARRIER146_LOG_BAD_RESOURCE_PTR, 0x31000, 1));
        assert!(state.log_first(BARRIER146_LOG_UNREGISTERED, 0x32000, 1));
    }

    #[test]
    fn barrier146_scoped_uav_placed_refusal_skips_and_generic_records() {
        use crate::graphics::{GraphicsContext, PhoenixV16MsaaDesc};
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let alloc = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, alloc, CommandListType::Direct)
            .unwrap();
        // Placed resource: lives in the phoenix_v16_msaa registry only,
        // never in the generic `resources` store cmd_uav_barrier checks
        // (the live id-1166 shape). The first scoped call refuses and
        // logs; repeats skip the call entirely.
        g.set_phoenix_v16_msaa_factory(|_, _| Ok(std::sync::Arc::new(1u32)));
        let mut clear = [0u8; 20];
        clear[..4].copy_from_slice(&28u32.to_le_bytes());
        let placed = g
            .create_phoenix_v16_msaa(
                device,
                PhoenixV16MsaaDesc {
                    base: 0x20000,
                    bytes: 4096,
                    width: 64,
                    height: 64,
                    samples: 1,
                    mip_levels: 1,
                    depth: false,
                    clear,
                },
            )
            .unwrap();
        let first = barrier146_record_scoped_uav(&mut g, list, placed);
        assert!(
            matches!(
                first,
                Barrier146ScopedOutcome::RefusedLogged
                    | Barrier146ScopedOutcome::SkippedKnownRefused
            ),
            "placed first call refuses (or was already noted): {first:?}"
        );
        assert_eq!(
            barrier146_record_scoped_uav(&mut g, list, placed),
            Barrier146ScopedOutcome::SkippedKnownRefused,
            "placed repeat must not re-attempt or re-log"
        );
        assert_eq!(
            barrier146_record_scoped_uav(&mut g, list, placed),
            Barrier146ScopedOutcome::SkippedKnownRefused
        );
        // A generic-store resource records exactly as before, every time.
        let generic = g
            .create_committed_resource(
                device,
                ResourceDesc {
                    dimension: ResourceDimension::Buffer,
                    width: 256,
                    height: 1,
                    depth_or_array_size: 1,
                    mip_levels: 1,
                    format_rgba8: false,
                },
                ResourceStates::COMMON,
                None,
            )
            .unwrap();
        assert_eq!(
            barrier146_record_scoped_uav(&mut g, list, generic),
            Barrier146ScopedOutcome::Recorded
        );
        assert_eq!(
            barrier146_record_scoped_uav(&mut g, list, generic),
            Barrier146ScopedOutcome::Recorded,
            "generic resources are never skipped"
        );
        // An unknown handle (neither store) refuses like the placed one:
        // first attempt logs or is suppressed, then repeats skip. Its id
        // cannot collide with a live allocation in this context.
        let unknown = GraphicsHandle {
            id: 9103,
            generation: 1,
        };
        let _ = barrier146_record_scoped_uav(&mut g, list, unknown);
        assert_eq!(
            barrier146_record_scoped_uav(&mut g, list, unknown),
            Barrier146ScopedOutcome::SkippedKnownRefused
        );
    }
}

pub(super) fn register_objects(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
) -> Arc<Mutex<Objects>> {
    let objects = Arc::new(Mutex::new(Objects::default()));
    // Frame-clock state shared by the four frame handlers registered
    // below: one locked clock, as larp's `CLOCK`/`FRAME` pair
    // (frame.rs:35-36), holding the whole epoch so an interval change
    // and a tick computation cannot interleave across epochs.
    static FRAME_CLOCK: Mutex<Option<FrameIntervalClock>> = Mutex::new(None);
    static FRAME_TOKENS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // First-only guard for the SetFrameIntervalX handler's
    // `[frame-interval]` log line (see frame_interval_take_log_slot).
    static FRAME_INTERVAL_LOGGED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    // Query-slot (28-30) recorder shared by the ListClose/ListReset arms
    // in the loop below and the query handlers registered after
    // CreateQueryHeap; see the query section above register_objects.
    let query_recorder: QueryRecorderShared = Arc::new(Mutex::new(QueryRecorder::default()));
    for name in [
        "QueryInterface",
        "AddRef",
        "Release",
        "ObjectSetName",
        "ChildGetDevice",
        "GetNodeCount",
        "GetAdapterLuid",
        "DeviceCheckFeatureSupport",
        "DeviceGetResourceAllocationInfo",
        "DeviceGetCustomHeapProperties",
        "DeviceGetDeviceRemovedReason",
        "DeviceGetCopyableFootprints",
        "QueueGetDesc",
        "QueueGetTimestampFrequency",
        "QueueGetClockCalibration",
        "SetFrameIntervalX",
        "ScheduleFrameEventX",
        "WaitFrameEventX",
        "FrameStatisticsX",
        "Unsupported",
        "AllocatorReset",
        "AllocatorRegisterCallbackX",
        "ListClose",
        "ListReset",
        "ListResetX",
        "QueueExecute",
        "QueueExecuteX",
        "QueueSignal",
        "QueueWait",
        "FenceCompleted",
        "FenceSetEvent",
        "FenceSignal",
        "FenceCompletedCell",
        "ListResourceBarrier",
    ] {
        let state = Arc::clone(state);
        let objects = Arc::clone(&objects);
        let query_recorder = Arc::clone(&query_recorder);
        registry.register_with_status(
            PRIVATE,
            name,
            ServiceStatus::Partial,
            move |args, cpu, memory| match name {
                "QueryInterface" => query(&objects, args, memory),
                "AddRef" => Ok(add_ref(&objects, args.rcx)),
                "Release" => release(&objects, &state, memory, args.rcx),
                "ObjectSetName" => object_set_name(&objects, args, memory),
                "ChildGetDevice" => child_get_device(&objects, args, memory),
                "GetNodeCount" => {
                    let o = objects.lock().unwrap();
                    if o.0.get(&args.rcx).is_some_and(|x| x.kind == Kind::Device) {
                        Ok(1)
                    } else {
                        Err(FAULT)
                    }
                }
                "GetAdapterLuid" => {
                    let o = objects.lock().unwrap();
                    if !o.0.get(&args.rcx).is_some_and(|x| x.kind == Kind::Device) {
                        return Err(FAULT);
                    }
                    drop(o);
                    if args.rdx == 0 {
                        return Err(FAULT);
                    }
                    memory
                        .check_write(args.rdx, 8)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .write_u64(args.rdx, super::dxgi::ADAPTER_LUID)
                        .map_err(ExitReason::MemoryFault)?;
                    Ok(args.rdx)
                }
                "DeviceCheckFeatureSupport" => device_check_feature_support(&objects, args, memory),
                "DeviceGetResourceAllocationInfo" => {
                    device_get_resource_allocation_info(&objects, args, memory)
                }
                "DeviceGetCustomHeapProperties" => {
                    device_get_custom_heap_properties(&objects, args, memory)
                }
                "DeviceGetDeviceRemovedReason" => {
                    if objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Device)
                    {
                        Ok(0)
                    } else {
                        Err(FAULT)
                    }
                }
                "DeviceGetCopyableFootprints" => {
                    device_get_copyable_footprints(&objects, args, memory)
                }
                // V28: console allocator extension, slot 9. Record the
                // registration, not a guessed invocation ABI. Our recorded
                // command model does not allocate console command pages.
                "AllocatorRegisterCallbackX" => {
                    let mut o=objects.lock().map_err(|_|FAULT)?;
                    let Some(obj)=o.0.get_mut(&args.rcx).filter(|o|o.kind==Kind::Allocator) else{return Ok(INVALID);};
                    if args.rdx!=0 && memory.fetch_instruction_byte(args.rdx).is_err(){return Ok(INVALID);}
                    obj.phoenix_v28_callback=if args.rdx==0{None}else{Some((args.rdx,args.r8))};
                    if std::env::var_os("XENORA_PHOENIX_V27_OBJECTS").is_some(){
                        eprintln!("[PHOENIX-V28-ALLOCATOR] object={:#x} registration={:x?} invocation=unsupported",args.rcx,obj.phoenix_v28_callback);
                    }
                    Ok(0)
                }
                "ListResetX" => {
                    let result = phoenix_v29_reset_x(&state, &objects, args, memory);
                    if result == Ok(0) {
                        if let Ok(mut recorder) = query_recorder.lock() {
                            let (retired, dropped) = recorder.on_list_reset(args.rcx);
                            if retired > 0 || dropped > 0 {
                                eprintln!(
                                    "[query-reset] list={:#x} retired={retired} dropped_open={dropped} via=ListResetX",
                                    args.rcx
                                );
                            }
                        }
                    }
                    result
                }
                // Query lifecycle hooks (slots 28-30): Close ends still-open
                // queries as ended-pending (larp query.rs close, 574-589);
                // Reset retires ended queries from the finished recording
                // and drops never-ended opens (larp query.rs reset,
                // 605-614). These arms only wrap the existing delegation.
                "ListClose" => {
                    let result = command_method(name, &state, &objects, args, memory);
                    if result == Ok(0) {
                        if let Ok(mut recorder) = query_recorder.lock() {
                            let ended = recorder
                                .close_list(args.rcx, crate::graphics::monotonic_nanos());
                            if ended > 0 {
                                eprintln!(
                                    "[query-close] list={:#x} open_queries_ended_pending_retire={ended}",
                                    args.rcx
                                );
                            }
                        }
                    }
                    result
                }
                "ListReset" => {
                    let result = command_method(name, &state, &objects, args, memory);
                    if result == Ok(0) {
                        if let Ok(mut recorder) = query_recorder.lock() {
                            let (retired, dropped) = recorder.on_list_reset(args.rcx);
                            if retired > 0 || dropped > 0 {
                                eprintln!(
                                    "[query-reset] list={:#x} retired={retired} dropped_open={dropped} via=ListReset",
                                    args.rcx
                                );
                            }
                        }
                    }
                    result
                }
                "QueueGetDesc" => queue_get_desc(&state, &objects, args, memory),
                "QueueGetTimestampFrequency" => {
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Queue)
                    {
                        return Err(FAULT);
                    }
                    if args.rdx == 0 {
                        return Ok(INVALID);
                    }
                    memory
                        .check_write(args.rdx, 8)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .write_u64(args.rdx, 100_000_000)
                        .map_err(ExitReason::MemoryFault)?;
                    Ok(0)
                }
                "QueueGetClockCalibration" => {
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Queue)
                    {
                        return Err(FAULT);
                    }
                    if args.rdx == 0 || args.r8 == 0 {
                        return Ok(INVALID);
                    }
                    // Two distinct domains: GPU timestamp (100 MHz,
                    // monotonic nanos/10) and CPU QPC (10 MHz,
                    // performance_count). Writing one value to both
                    // claimed a zero GPU/CPU offset and let guests
                    // converting domains inherit an arbitrary skew
                    // between the two clocks' different anchors.
                    let gpu_ticks = crate::graphics::monotonic_nanos() / 10;
                    let cpu_ticks = state.clock.performance_count();
                    memory
                        .check_write(args.rdx, 8)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .check_write(args.r8, 8)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .write_u64(args.rdx, gpu_ticks)
                        .map_err(ExitReason::MemoryFault)?;
                    memory
                        .write_u64(args.r8, cpu_ticks)
                        .map_err(ExitReason::MemoryFault)?;
                    Ok(0)
                }
                "SetFrameIntervalX" => {
                    // Device slot 78: set_interval(this, output, length_us,
                    // period, flags). A new interval restarts the clock
                    // from now, after the last tick handed out, so ticks
                    // stay absolute across interval changes (larp
                    // frame.rs:88-110). The whole epoch swaps under the
                    // one clock lock.
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Device)
                    {
                        return Err(FAULT);
                    }
                    let requested_us = args.r8 as u32;
                    let interval_ns = frame_interval_ns_from_length_us(requested_us);
                    // Surface the guest-visible pacing once, first call
                    // only: an explicit 0 maps to the sixtieth while a
                    // title that never calls this paces lazily at the
                    // scheduler's 30 Hz interval, and the two diverge
                    // silently against the host display range otherwise.
                    if frame_interval_take_log_slot(&FRAME_INTERVAL_LOGGED) {
                        eprintln!(
                            "[frame-interval] guest requested_us={} effective_ns={}",
                            requested_us, interval_ns
                        );
                    }
                    let now_ns = crate::graphics::monotonic_nanos();
                    let mut clock = FRAME_CLOCK.lock().unwrap_or_else(|e| e.into_inner());
                    match clock.as_mut() {
                        Some(clock) => clock.restart(now_ns, interval_ns),
                        None => {
                            *clock = Some(FrameIntervalClock::started(now_ns, interval_ns));
                        }
                    }
                    Ok(0)
                }
                "ScheduleFrameEventX" => {
                    // Device slot 79: schedule(this, kind, offset, list,
                    // flags). Events fire at every tick; the offset is a
                    // shortcut we ignore, as larp's clock does
                    // (frame.rs:9-10, 112-121): tying events to their
                    // offsets needs presentation-paced events, which
                    // neither clock has.
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Device)
                    {
                        return Err(FAULT);
                    }
                    Ok(0)
                }
                "WaitFrameEventX" => {
                    // Device slot 80: wait(this, kind, timeout_ms, list,
                    // flags, token*). Tokens count frames begun, not
                    // waits: only an origin wait (kind 0) hands out the
                    // new frame's token, on success or on a time-out
                    // with TOKEN_ON_TIMEOUT; other events (vblank, flip)
                    // keep the token the title passes (larp
                    // frame.rs:158-219). A time-out consumes no tick and
                    // answers S_FALSE; a blocking wait paces to its tick
                    // instead of returning at once, which is what holds
                    // the frame rate to the interval the title set.
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Device)
                    {
                        return Err(FAULT);
                    }
                    let token_out = args.get(5, memory).map_err(ExitReason::MemoryFault)?;
                    let flags = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
                    let kind = args.rdx as u32;
                    let timeout_ms = args.r8 as u32;
                    // Decide once, then sleep min(wait, time-out) and act
                    // on that snapshot (larp frame.rs:193-245): a
                    // time-out sleeps its limit before answering S_FALSE,
                    // a success consumes the tick it paced to. Attached
                    // to the scheduler the wait parks this guest thread
                    // cooperatively (a host sleep would stall every guest
                    // thread this executor multiplexes); detached it
                    // sleeps the host thread, as larp's wait does. Parking
                    // propagates GuestBlocked before anything is consumed
                    // or minted, and the resumed call finds its snapshot
                    // in the clock by thread, so a time-out cannot flip
                    // to success on re-entry nor an over-slept success
                    // end on a later tick.
                    let timeout_ns = u64::from(timeout_ms).saturating_mul(1_000_000);
                    let attached = state.hooks.is_attached();
                    let park = |state: &ServicesState,
                                cpu: &crate::CpuState,
                                span_ns: u64|
                     -> Result<(), ExitReason> {
                        if state.hooks.is_attached() {
                            let millis = (span_ns.saturating_add(999_999) / 1_000_000)
                                .min(u64::from(u32::MAX)) as u32;
                            state.sleep_thread(cpu.gs_base, millis)?;
                        } else {
                            std::thread::sleep(std::time::Duration::from_nanos(span_ns));
                        }
                        Ok(())
                    };
                    let decision = loop {
                        let now_ns = crate::graphics::monotonic_nanos();
                        let pending = {
                            let mut clock =
                                FRAME_CLOCK.lock().unwrap_or_else(|e| e.into_inner());
                            let clock = clock.get_or_insert_with(|| {
                                FrameIntervalClock::started(now_ns, frame_interval_lazy_default_ns())
                            });
                            clock.pending_wait(cpu.gs_base, kind, timeout_ms, flags, token_out)
                        };
                        if let Some(pending) = pending {
                            if now_ns < pending.deadline_ns {
                                park(&state, cpu, pending.deadline_ns - now_ns)?;
                                continue;
                            }
                            let mut clock =
                                FRAME_CLOCK.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(clock) = clock.as_mut() {
                                clock.take_pending(cpu.gs_base);
                            }
                            break pending.decision;
                        }
                        let decision = {
                            let mut clock =
                                FRAME_CLOCK.lock().unwrap_or_else(|e| e.into_inner());
                            let clock = clock.get_or_insert_with(|| {
                                FrameIntervalClock::started(now_ns, frame_interval_lazy_default_ns())
                            });
                            clock.decision(kind, now_ns, timeout_ms, flags)
                        };
                        if decision.wait_ns == 0 {
                            break decision;
                        }
                        // The oracle sleeps the time-out itself on a
                        // time-out and the wait on a success — never
                        // longer than either (frame.rs:221-236).
                        let span_ns = if decision.timed_out {
                            timeout_ns
                        } else {
                            decision.wait_ns
                        };
                        if span_ns == 0 {
                            break decision;
                        }
                        // Only a parked (attached) call re-enters with
                        // no local state, so only it needs the snapshot
                        // kept in the clock; a detached call sleeps here
                        // and breaks with its snapshot directly.
                        if attached {
                            let mut clock =
                                FRAME_CLOCK.lock().unwrap_or_else(|e| e.into_inner());
                            let clock = clock.get_or_insert_with(|| {
                                FrameIntervalClock::started(now_ns, frame_interval_lazy_default_ns())
                            });
                            clock.store_pending(FramePendingWait {
                                thread: cpu.gs_base,
                                kind,
                                timeout_ms,
                                flags,
                                token_out,
                                decision,
                                deadline_ns: now_ns.saturating_add(span_ns),
                            });
                        }
                        park(&state, cpu, span_ns)?;
                        if !attached {
                            break decision;
                        }
                    };
                    if !decision.timed_out {
                        let mut clock =
                            FRAME_CLOCK.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(clock) = clock.as_mut() {
                            clock.consume(kind, decision.tick);
                        }
                    }
                    if decision.mint_token {
                        let token =
                            FRAME_TOKENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                + 1;
                        if token_out != 0 {
                            memory
                                .write_u64(token_out, token)
                                .map_err(ExitReason::MemoryFault)?;
                        }
                    }
                    Ok(if decision.timed_out { 1 } else { 0 })
                }
                "FrameStatisticsX" => {
                    // Device slot 81: statistics(this, token, kinds,
                    // count*, out*). The guest asks for RENDER, PRESENT
                    // and DISPLAY records (kinds 0x11100) on real frame
                    // tokens. No statistics are kept here, and present
                    // counters are not a substitute for GPU-completion
                    // and display-flip timestamps, so no records are
                    // fabricated: count = 0, `out` untouched. Return
                    // S_OK with the empty list (current larpcity
                    // behavior); S_FALSE may be read by the guest as
                    // "no frame token yet" and stall its frame loop.
                    if !objects
                        .lock()
                        .unwrap()
                        .0
                        .get(&args.rcx)
                        .is_some_and(|x| x.kind == Kind::Device)
                    {
                        return Err(FAULT);
                    }
                    if args.r9 != 0 {
                        memory
                            .write_u32(args.r9, 0)
                            .map_err(ExitReason::MemoryFault)?;
                    }
                    Ok(0)
                }
                "Unsupported" => {
                    if std::env::var_os("XENORA_CLXXVIII_TRACE")
                        .is_some_and(|v| v == "1")
                    {
                        let caller = memory.read_u64(args.rsp).ok();

                        let words = |base: u64, count: usize| {
                            (0..count)
                                .map(|i| {
                                    base.checked_add((i * 4) as u64)
                                        .and_then(|p| memory.read_u32(p).ok())
                                })
                                .collect::<Vec<_>>()
                        };

                        let iid = read_iid(memory, args.r9).ok();

                        if std::env::var_os("XENORA_CXCVI_PIPELINE_TRACE")
                            .is_some()
                        {
                            let size = memory.read_u64(args.rdx).ok();
                            let stream = args.rdx.checked_add(8)
                                .and_then(|p| memory.read_u64(p).ok());

                            eprintln!(
                                "[CXCVI] candidate size={size:#x?} stream={stream:#x?} iid={:02x?} out={:#x} writable={}",
                                read_iid(memory, args.r8).ok(),
                                args.r9,
                                memory.check_write(args.r9, 8).is_ok(),
                            );

                            if let (Some(n), Some(ptr)) = (size, stream) {
                                if n > 0 && n <= 4096 && ptr != 0 {
                                    eprintln!(
                                        "[CXCVI] stream readable={}",
                                        memory.can_read(ptr, n as usize),
                                    );


                                    // CXCVII: inspect bounded shader headers.
                                    if n == 688
                                        && memory.read_u32(ptr).ok() == Some(0)
                                        && memory.read_u32(ptr + 16).ok() == Some(1)
                                        && memory.read_u32(ptr + 40).ok() == Some(2)
                                    {
                                        for (stage, po, so) in [
                                            ("VS", 0x18u64, 0x20u64),
                                            ("PS", 0x30u64, 0x38u64),
                                        ] {
                                            let address = memory.read_u64(ptr + po).ok();
                                            let length = memory.read_u64(ptr + so).ok();

                                            if let (Some(address), Some(length)) =
                                                (address, length)
                                            {
                                                if (16..=1048576).contains(&length)
                                                    && memory.can_read(address, length as usize)
                                                {

                                                    let mut blob =
                                                        vec![0u8; length as usize];

                                                    if memory.read_bytes(address, &mut blob).is_ok() {
                                                        match cxcviii_dxcontainer_parts(&blob) {
                                                            Some(parts) => {
                                                                eprintln!(
                                                                    "[CXCVIII] stage={stage} container_valid=true parts={}",
                                                                    parts.len(),
                                                                );

                                                                for (tag, offset, size) in parts {

    if tag == *b"DXIL" {

    let payload = &blob[offset..offset + size];

    let words: Vec<u32> = payload
        .chunks_exact(4)
        .take(8)
        .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
        .collect();

    eprintln!(
        "[CC-header] stage={stage} size={size} words={words:08x?}"
    );

    for (name, magic) in [
        ("LLVM-bitcode", b"BC\xc0\xde"),
        ("DXIL", b"DXIL"),
        ("DXBC", b"DXBC"),
    ] {
        let offsets: Vec<usize> = payload
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| (w == magic).then_some(i))
            .collect();

        eprintln!(
            "[CC-magic] stage={stage} type={name} offsets={offsets:x?}"
        );
    }

    if words.len() >= 6 {
        eprintln!(
            "[CC-validation] stage={stage} program_version={:#x} declared_bytes={} magic={:#x} dxil_version={:#x} relative_offset={} bitcode_size={}",
            words[0],
            u64::from(words[1]) * 4,
            words[2],
            words[3],
            words[4],
            words[5],
        );
    }

        let program =
            cxcix_parse_dxil_program(
                &blob[offset..offset + size]
            );

        match program {
            Some(program) => {
                let expected_kind = if stage == "VS" { 1 } else { 0 };

                eprintln!(
                    "[CXCIX-DXIL] stage={stage} model={}.{} kind={} version={:#x} bitcode_bytes={} stage_match={}",
                    program.shader_model >> 4,
                    program.shader_model & 15,
                    program.shader_kind,
                    program.dxil_version,
                    program.bitcode_size,
                    program.shader_kind == expected_kind,
                );
            }
            None => {
                eprintln!(
                    "[CXCIX-DXIL] stage={stage} standard_program=false size={size}"
                );
            }
        }
    }

                                                                    eprintln!(
                                                                        "[CXCVIII-part] stage={stage} tag={} offset={offset:#x} size={size}",
                                                                        String::from_utf8_lossy(&tag),
                                                                    );
                                                                }
                                                            }
                                                            None => {
                                                                eprintln!(
                                                                    "[CXCVIII] stage={stage} container_valid=false"
                                                                );
                                                            }
                                                        }
                                                    }

                                                    let mut header = [0u8; 16];

                                                    if memory.read_bytes(address, &mut header).is_ok() {
                                                        eprintln!(
                                                            "[CXCVII-shader] stage={stage} address={address:#x} bytes={length} format={} header={header:02x?}",
                                                            shader_container_kind(&header),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }

                                    for offset in (0..n).step_by(8) {
                                        if offset + 8 <= n {
                                            let word = ptr.checked_add(offset)
                                                .and_then(|p| memory.read_u64(p).ok());

                                            eprintln!(
                                                "[CXCVI-stream] offset={offset:#06x} word={word:#018x?}"
                                            );
                                        }
                                    }
                                }
                            }
                        }



                        eprintln!(
                            "[CLXXVIII] Unsupported this={:#x} caller={caller:#x?} rdx={:#x} r8={:#x} r9={:#x} iid={iid:02x?} arg5={:#x?}",
                            args.rcx,
                            args.rdx,
                            args.r8,
                            args.r9,
                            args.get(4, memory).ok(),
                        );

                        eprintln!(
                            "[CLXXVIII] desc_words={:08x?}",
                            words(args.rdx, 6),
                        );

                        if let Some(ret) = caller {
                            if let Some(start) = ret.checked_sub(12) {
                                let mut raw = [0u8; 12];

                                if memory.read_bytes(start, &mut raw).is_ok() {
                                    eprintln!(
                                        "[CLXXVIII] call_bytes address={start:#x} bytes={raw:02x?}"
                                    );
                                }
                            }
                        }
                    }

                    // Default for every unwritten slot in every table
                    // built below: a known object answers E_NOTIMPL
                    // (larp's unwritten-slot answer) so the guest thread
                    // survives; only a `this` that is not a registered
                    // object at all faults. The line is sampled (first
                    // eight calls, then every 120th) so a hot unwritten
                    // slot cannot flood the log.
                    let known = objects
                        .lock()
                        .map_err(|_| FAULT)?
                        .0
                        .contains_key(&args.rcx);
                    let answer = unsupported_slot_answer(known);
                    static SEQ: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if unsupported_slot_should_log(n) {
                        eprintln!(
                            "[unsupported-slot] this={:#x} call={n} answer={answer:?}",
                            args.rcx
                        );
                    }
                    answer
                },
                "QueueExecuteX" => {
                    let flags = args.get(4, memory).map_err(ExitReason::MemoryFault)? as u32;
                    trace_command!("[PHOENIX-V36.1-EXECUTEX] queue={:#x} count={} lists={:#x} token={:#x} flags={:#x}",
                        args.rcx, args.rdx as u32, args.r8, args.r9, flags);
                    let enabled = std::env::var_os("XENORA_PHOENIX_V36_3_EXECUTE_FLAGS").is_some_and(|v|v=="1");
                    let result = phoenix_v36_3_execute_x(&state, &objects, args, memory, flags, enabled);
                    if !matches!(result, Ok(0)) || command_trace_enabled() {
                        eprintln!("[PHOENIX-V36.1-EXECUTEX] result={result:?}");
                    }
                    result
                }
                _ => command_method(name, &state, &objects, args, memory),
            },
        );
    }
    let trampoline = |r: &ImportRegistry, name: &str| {
        r.dynamic_trampolines()
            .expose(r.service_index(PRIVATE, name).unwrap())
    };
    let base = [
        trampoline(registry, "QueryInterface"),
        trampoline(registry, "AddRef"),
        trampoline(registry, "Release"),
    ];
    let set_name = trampoline(registry, "ObjectSetName");
    let get_device = trampoline(registry, "ChildGetDevice");
    let unsupported = trampoline(registry, "Unsupported");
    register_rtv_services(
        registry,
        state,
        &objects,
        &base,
        set_name,
        get_device,
        unsupported,
    );
    register_dxil_services(
        registry,
        state,
        &objects,
        &base,
        set_name,
        get_device,
        unsupported,
    );
    register_resource_services(
        registry,
        state,
        &objects,
        &base,
        set_name,
        get_device,
        unsupported,
    );
    // CLXXI: ID3D12QueryHeap derives from ID3D12Pageable (8 base slots).
    let mut clxxi_vt = vec![unsupported; 8];
    clxxi_vt[..3].copy_from_slice(&base);
    clxxi_vt[6] = set_name;
    clxxi_vt[7] = get_device;
    let clxxi_objects = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreateQueryHeap",
        ServiceStatus::Partial,
        move |a, _, m| {
            if !std::env::var_os("XENORA_CLXXI_QUERY_HEAP").is_some_and(|v| v == "1") {
                return Err(FAULT);
            }
            clxxi_create_query_heap(&clxxi_objects, &clxxi_vt, a, m)
        },
    );

    // Query slots 28-30 handlers, registered here so the newer-console
    // wiring below can trampoline them (see the query section above
    // register_objects for the layout evidence and the desktop-table
    // limitation).
    for (qname, qslot) in [
        ("ListBeginQuery", 28usize),
        ("ListEndQuery", 29),
        ("ListResolveQueryData", 30),
    ] {
        let qrec = Arc::clone(&query_recorder);
        let qobj = Arc::clone(&objects);
        registry.register_with_status(PRIVATE, qname, ServiceStatus::Partial, move |a, _, m| {
            match qslot {
                28 => list_begin_query(&qrec, &qobj, a),
                29 => list_end_query(&qrec, &qobj, a),
                _ => list_resolve_query_data(&qrec, &qobj, a, m),
            }
        });
    }

    // CLXXIX: ID3D12CommandSignature derives from Pageable.
    let mut clxxix_vt = vec![unsupported; 8];

    clxxix_vt[..3].copy_from_slice(&base);
    clxxix_vt[6] = set_name;
    clxxix_vt[7] = get_device;

    let clxxix_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "CreateCommandSignature",
        ServiceStatus::Partial,
        move |a, _, m| {
            if !std::env::var_os("XENORA_CLXXIX_COMMAND_SIGNATURE").is_some_and(|v| v == "1") {
                return Err(FAULT);
            }

            clxxix_create_command_signature(&clxxix_objects, &clxxix_vt, a, m)
        },
    );

    let mut device = vec![unsupported; 82];
    device[..3].copy_from_slice(&base);
    device[6] = set_name;
    device[7] = trampoline(registry, "GetNodeCount");
    device[13] = trampoline(registry, "DeviceCheckFeatureSupport");
    device[25] = trampoline(registry, "DeviceGetResourceAllocationInfo");
    device[26] = trampoline(registry, "DeviceGetCustomHeapProperties");
    device[37] = trampoline(registry, "DeviceGetDeviceRemovedReason");
    device[38] = trampoline(registry, "DeviceGetCopyableFootprints");
    device[43] = trampoline(registry, "GetAdapterLuid");
    device[78] = trampoline(registry, "SetFrameIntervalX");
    device[79] = trampoline(registry, "ScheduleFrameEventX");
    device[80] = trampoline(registry, "WaitFrameEventX");
    device[81] = trampoline(registry, "FrameStatisticsX");
    let mut queue = vec![unsupported; 20];
    queue[..3].copy_from_slice(&base);
    queue[6] = set_name;
    queue[7] = get_device;
    queue[8] = trampoline(registry, "QueueGetDesc");
    queue[10] = trampoline(registry, "QueueExecute");
    queue[14] = trampoline(registry, "QueueSignal");
    queue[15] = trampoline(registry, "QueueWait");
    queue[18] = trampoline(registry, "QueueGetTimestampFrequency");
    queue[19] = trampoline(registry, "QueueGetClockCalibration");
    // Newer console layout: Signal/Wait also at 16/17; desktop 14/15 kept.
    phoenix_queue_dual_layout_slots(&mut queue);
    // Always allocate the extended 44-slot table (unsupported-filled
    // beyond the desktop 20): a newer-layout guest calling slot 34+
    // on a 20-entry allocation reads adjacent heap garbage and jumps
    // through it with no host diagnostic. Table form, not env, gates
    // the console-only slots below.
    phoenix_v36_1_queue_table(
        &mut queue,
        unsupported,
        trampoline(registry, "QueueExecuteX"),
    );
    if std::env::var_os("XENORA_PHOENIX_V36_4_QUEUE_SYNC").is_some_and(|v| v == "1") {
        phoenix_v36_4_queue_sync(&mut queue, unsupported);
        eprintln!("[PHOENIX-V36.4-LAYOUT] newer queue signal=16 wait=17; timestamp=18/19");
    }
    // PresentX: older console layout slot 30, newer slot 32 (two methods
    // inserted before Signal shift later slots by two; xcl-mac/larp queue
    // tables). Xenora serves both layouts from this one extended table —
    // as Signal/Wait are wired at both 14/15 and 16/17 above — so install
    // the same trampoline at both slots whenever the extended 44-slot
    // table is in use; no separate env gate, layout is by table form.
    if queue.len() == 44 {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "PhoenixV364PresentX",
            ServiceStatus::Partial,
            move |a, _, m| {
                present_x(&st, &obs, a, m);
                Ok(0)
            },
        );
        let present_x_trampoline = trampoline(registry, "PhoenixV364PresentX");
        queue[30] = present_x_trampoline;
        queue[32] = present_x_trampoline;
        // CopyPageMappingsBatchX: newer-layout slot 31 (older-layout
        // slot 29; larp `queue.rs` METHODS comment). The title's
        // streaming pager calls it on its copy queue right after the
        // scatter/contiguous physical-map services establish the
        // bindings in Xenora's shared GuestMemory model, so the
        // mapping-copy effect is already in place when this runs; the
        // handler validates the queue and count shape and answers
        // success without submitting work (same metadata-only shape
        // as the marker slots below). Descriptor layout is not parsed:
        // no primary layout evidence exists in-tree (larp hooks its
        // pager's entry points whole instead), so none is invented.
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "QueueCopyPageMappingsX",
            ServiceStatus::Partial,
            move |a, _, _| {
                let o = obs.lock().map_err(|_| FAULT)?;
                if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::Queue) {
                    return Err(FAULT);
                }
                if a.rdx > 0x10_0000 {
                    return Err(FAULT);
                }
                static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n <= 8 || n % 120 == 0 {
                    eprintln!(
                        "[QueueCopyPageMappingsX] count={} mappings={:#x} arg3={:#x} (bindings established by preceding physical-map services)",
                        a.rdx, a.r8, a.r9
                    );
                }
                Ok(0)
            },
        );
        queue[31] = trampoline(registry, "QueueCopyPageMappingsX");
    }
    // Signal2X (newer-layout slot 34) shares QueueSignal's fence and
    // value arguments; the helper wires it whenever the extended
    // 44-slot table is in use and ignores the extra pipe parameters,
    // so the signal lands immediately (larp).
    wire_queue_signal2x(&mut queue, trampoline(registry, "QueueSignal"));
    {
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "PhoenixV365QueueMarker",
            ServiceStatus::Partial,
            move |a, _, _| {
                let o = obs.lock().map_err(|_| FAULT)?;
                if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::Queue) {
                    return Err(FAULT);
                }
                // Profiling metadata only. Never complete or submit work here.
                Ok(0)
            },
        );
        let marker = trampoline(registry, "PhoenixV365QueueMarker");
        // Profiling slots: wired unconditionally (no env gate) wherever
        // still unwritten; the handler above answers S_OK for a queue.
        wire_queue_marker_slots(&mut queue, marker, unsupported);
        if queue.len() == 44 && queue[28] == unsupported {
            queue[28] = trampoline(registry, "QueueGetDesc");
        }

    }
    if std::env::var_os("XENORA_PHOENIX_V36_4_SLOT_TRACE").is_some_and(|v| v == "1")
        && queue.len() == 44
    {
        for (slot, entry) in queue.iter_mut().enumerate() {
            if *entry != unsupported {
                continue;
            }
            let name = format!("PhoenixV364QueueSlot{slot}");
            let obs = Arc::clone(&objects);
            registry.register_with_status(PRIVATE,&name,ServiceStatus::Partial,move |a,_,m|{
                eprintln!("[PHOENIX-V36.4-UNKNOWN-SLOT] kind=Queue slot={slot} caller={:x?} this={:#x} args=[{:#x},{:#x},{:#x}]",m.read_u64(a.rsp).ok(),a.rcx,a.rdx,a.r8,a.r9);
                let known = obs.lock().map_err(|_| FAULT)?.0.get(&a.rcx).is_some_and(|obj| obj.kind == Kind::Queue);
                unsupported_slot_answer(known)
            });
            *entry = trampoline(registry, &name);
        }
    }
    let mut allocator = vec![unsupported; 10];
    allocator[..3].copy_from_slice(&base);
    allocator[6] = set_name;
    allocator[7] = get_device;
    allocator[8] = trampoline(registry, "AllocatorReset");
    allocator[9] = trampoline(registry, "AllocatorRegisterCallbackX");
    let mut list = vec![unsupported; 60];
    list[..3].copy_from_slice(&base);
    list[6] = set_name;
    list[7] = get_device;
    list[9] = trampoline(registry, "ListClose");
    list[10] = trampoline(registry, "ListReset");
    list[15] = trampoline(registry, "ListCopyBuffer");
    list[21] = trampoline(registry, "ListViewport");
    list[22] = trampoline(registry, "ListScissor");
    list[26] = trampoline(registry, "ListResourceBarrier");
    list[44] = trampoline(registry, "ListVertexBuffers");
    list[48] = trampoline(registry, "ListClearRtv");
    list[12] = trampoline(registry, "ListDxilDraw");
    list[13] = trampoline(registry, "ListDrawIndexed");
    list[16] = trampoline(registry, "ListCopyTextureRegion");
    list[17] = trampoline(registry, "ListCopyResource");
    list[20] = trampoline(registry, "ListDxilTopology");
    list[25] = trampoline(registry, "ListDxilPipeline");
    list[28] = trampoline(registry, "ListSetDescriptorHeaps");
    list[30] = trampoline(registry, "ListDxilRoot");
    list[32] = trampoline(registry, "ListSetRootTable");
    list[34] = trampoline(registry, "ListSetRootConstant");
    list[36] = trampoline(registry, "ListSetRootConstants");
    list[38] = trampoline(registry, "ListSetRootCbv");
    list[40] = trampoline(registry, "ListSetRootSrv");
    list[43] = trampoline(registry, "ListSetIndexBuffer");
    list[46] = trampoline(registry, "ListDxilTarget");
    list[47] = trampoline(registry, "ListClearDsv");

    // R4 slot 8 (GetType): common to desktop and newer console layouts
    // (the v33b remap leaves slots 0..27 intact). The recorded type is
    // cxx_list_desc word 0 for CreateCommandListX lists (creation admits
    // only 0=Direct / 2=Compute there). Desktop-created lists record no
    // type in Object and graphics exposes no list-type accessor, so fail
    // closed instead of guessing Direct.
    {
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "ListGetType",
            ServiceStatus::Partial,
            move |a, _, _| {
                let o = obs.lock().map_err(|_| FAULT)?;
                let l =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .ok_or(FAULT)?;
                let Some(desc) = l.cxx_list_desc.as_ref() else {
                    eprintln!(
                        "[get-type-unknown] list={:#x} type not recorded (desktop-created list)",
                        a.rcx
                    );
                    return Err(FAULT);
                };
                match read32(desc, 0) {
                    ty @ 0..=3 => Ok(u64::from(ty)),
                    ty => {
                        eprintln!("[get-type-unknown] list={:#x} recorded type={ty}", a.rcx);
                        Err(FAULT)
                    }
                }
            },
        );
        list[8] = trampoline(registry, "ListGetType");
        // R4 slot 14 (Dispatch): COM `Dispatch(this, ThreadGroupCountX,
        // ThreadGroupCountY, ThreadGroupCountZ)` — rcx is the list,
        // rdx/r8/r9 are the group counts in x/y/z order (the arg order
        // the former `[dispatch-unrecorded]` log read, matching
        // `cmd_dispatch`'s `(x, y, z)` parameters). There is no pipeline
        // argument: the pipeline is the bound state from the preceding
        // pipeline bind (`ListDxilPipeline`'s Rdna2Pipeline branch
        // records `SetRdna2Pipeline` on this list), resolved inside
        // `cmd_dispatch_with_bound_pipeline`. A bound dispatch records
        // the counts verbatim and execution counted-drops it (no compute
        // executor exists); an unbound dispatch is counted and logged at
        // record time, records nothing, and still answers success —
        // submission continues. An unknown list object or a list that is
        // not recording keeps the fault it had here before.
        let obs = Arc::clone(&objects);
        let st = Arc::clone(state);
        registry.register_with_status(
            PRIVATE,
            "ListDispatch",
            ServiceStatus::Partial,
            move |a, _, _| {
                let list_handle = {
                    let o = obs.lock().map_err(|_| FAULT)?;
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .map(|x| x.handle)
                        .ok_or(FAULT)?
                };
                let (x, y, z) = (a.rdx as u32, a.r8 as u32, a.r9 as u32);
                let mut g = st.graphics.lock().map_err(|_| FAULT)?;
                g.cmd_dispatch_with_bound_pipeline(list_handle, x, y, z)
                    .map_err(|e| {
                        eprintln!(
                            "[dispatch-record-rejected] list={:#x} groups=({x},{y},{z}) error={e:?}",
                            a.rcx
                        );
                        FAULT
                    })?;
                Ok(0)
            },
        );
        list[14] = trampoline(registry, "ListDispatch");
    }
    // R4 slots 56-58 (SetMarker/BeginEvent/EndEvent): same numbers in
    // desktop and newer console layouts (the v33b shift starts at 59);
    // void, argument pointers are never dereferenced here.
    for (slot, name) in [
        (56usize, "ListSetMarker"),
        (57, "ListBeginEvent"),
        (58, "ListEndEvent"),
    ] {
        let obs = Arc::clone(&objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, _| {
            let o = obs.lock().map_err(|_| FAULT)?;
            if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::List) {
                return Err(FAULT);
            }
            eprintln!(
                "[marker] slot={slot} list={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                a.rcx, a.rdx, a.r8, a.r9
            );
            Ok(0)
        });
        list[slot] = trampoline(registry, name);
    }

    // ExecuteIndirect: desktop/older console slot 59 here (larp list.rs:
    // 2942 METHODS 59; signature ABI list.rs:2458-2466), shifted to slot
    // 61 in the newer console layout (wired in cxx_vt below, larp
    // list.rs:2970-2982, 3081-3083). COM ABI (verified from the former
    // handler's reads, unchanged): rcx=this, rdx=signature,
    // r8=max_count (u32), r9=arg_buffer, stack arg4=arg_offset,
    // arg5=count_buffer (may be null), arg6=count_offset.
    //
    // ExecuteIndirectX (prologue audit #3, item 2): NOT registered.
    // A tree-wide search finds the name only in comments in this
    // file and in the CHANGELOG entry recording that no such slot
    // is admitted;
    // unlike slots 59/61 above (and the evidenced X slots wired in
    // `cxx_vt` below, e.g. CopyTextureRegionX/CopyResourceX at
    // 85/83 and 86/84), nothing in-tree evidences an
    // ExecuteIndirectX vtable slot number in either layout, nor
    // its trailing-flags ABI (stack position, width, or semantics).
    // Guessing a slot adjacent to 59/61 would misbind an unrelated
    // guest call, so no `cxx_vt` entry and no handler are created
    // here. Required to revisit: a cited slot in both layouts (or
    // newer-only, stated which), the full argument list including
    // the flags word, and confirmation of whether nonzero flags
    // keep the existing counted-drop arm below or gain semantics.
    // Until then `flags` records verbatim as 0 from this ABI.
    //
    // Mesh kind 10 and nonzero flags (item 3): unchanged. A mesh
    // signature admitted at creation records here exactly like
    // kinds 0/1/2/105 and counted-drops at execution
    // (`dispatch-mesh-no-executor`); a nonzero recorded flags word
    // likewise counted-drops (`indirect-flags-nonzero`), never
    // silently ignored -- both arms live in
    // `graphics/submit_sync.rs` and are not altered here. This
    // handler passes flags=0 because slots 59/61 have no flags
    // argument, so the nonzero arm is unreachable from COM until
    // an evidenced X ABI supplies the word. Multi-argument/root-
    // bound signatures likewise cannot reach here: creation
    // refuses them (see `query_signature.rs`), so they have no
    // validated descriptor for the lookup below.
    //
    // The call records verbatim (`cmd_execute_indirect`, bound pipeline
    // snapshot included) and answers success; argument/count bytes are
    // read only at execution after prior work applied (GPU-side clamp
    // remains future work, larp indirect.rs:1-19). Unknown list,
    // signature or buffer objects keep the fail-closed fault.
    {
        let obs = Arc::clone(&objects);
        let st = Arc::clone(state);
        registry.register_with_status(
            PRIVATE,
            "ListExecuteIndirect",
            ServiceStatus::Partial,
            move |a, _, m| {
                let arg_offset = a.get(4, m).map_err(ExitReason::MemoryFault)?;
                let count_ptr = a.get(5, m).map_err(ExitReason::MemoryFault)?;
                let count_offset = a.get(6, m).map_err(ExitReason::MemoryFault)?;
                let (list_handle, signature, arg_buffer, count_buffer) = {
                    let o = obs.lock().map_err(|_| FAULT)?;
                    let list = o
                        .0
                        .get(&a.rcx)
                        .filter(|v| v.kind == Kind::List)
                        .ok_or(FAULT)?;
                    let device = list_device(&o, a.rcx).ok_or(FAULT)?;
                    let signature = o
                        .0
                        .get(&a.rdx)
                        .filter(|v| v.kind == Kind::CommandSignature)
                        .and_then(|v| v.clxxix_signature);
                    let Some(signature) = signature else {
                        eprintln!(
                            "[execute-indirect-reject] slots=59/61 list={:#x} signature={:#x} max={} reason=no-validated-signature-desc",
                            a.rcx,
                            a.rdx,
                            a.r8 as u32,
                        );
                        return Err(FAULT);
                    };
                    let resolve_buffer = |ptr: u64| {
                        o.0.get(&ptr)
                            .filter(|v| v.kind == Kind::Resource)
                            .filter(|v| {
                                v.resource
                                    .as_ref()
                                    .is_some_and(|r| r.device_ptr == device)
                            })
                            .map(|v| v.handle)
                    };
                    let Some(arg_buffer) = resolve_buffer(a.r9) else {
                        eprintln!(
                            "[execute-indirect-reject] slots=59/61 list={:#x} signature={:#x} arg_buffer={:#x} reason=unknown-or-foreign-arg-buffer",
                            a.rcx, a.rdx, a.r9,
                        );
                        return Err(FAULT);
                    };
                    let count_buffer = if count_ptr == 0 {
                        None
                    } else {
                        let Some(buffer) = resolve_buffer(count_ptr) else {
                            eprintln!(
                                "[execute-indirect-reject] slots=59/61 list={:#x} count_buffer={count_ptr:#x} reason=unknown-or-foreign-count-buffer",
                                a.rcx,
                            );
                            return Err(FAULT);
                        };
                        Some((buffer, count_offset))
                    };
                    (list.handle, signature, arg_buffer, count_buffer)
                };
                st.graphics
                    .lock()
                    .map_err(|_| FAULT)?
                    .cmd_execute_indirect(
                        list_handle,
                        signature,
                        a.r8 as u32,
                        arg_buffer,
                        arg_offset,
                        count_buffer,
                        0,
                    )
                    .map_err(|e| {
                        eprintln!(
                            "[execute-indirect-record-rejected] slots=59/61 list={:#x} signature={signature:?} max={} error={e:?}",
                            a.rcx,
                            a.r8 as u32,
                        );
                        FAULT
                    })?;
                Ok(0)
            },
        );
        list[59] = trampoline(registry, "ListExecuteIndirect");
    }

    if std::env::var_os("XENORA_PHOENIX_V36_8_RESOLVE").is_some_and(|v| v == "1") {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "PhoenixV368ResolveSubresource",
            ServiceStatus::Partial,
            move |a, _, m| {
                if a.r8 != 0
                    || a.get(4, m).map_err(ExitReason::MemoryFault)? != 0
                    || a.get(5, m).map_err(ExitReason::MemoryFault)? as u32 != 28
                {
                    return Err(FAULT);
                }
                let o = obs.lock().map_err(|_| FAULT)?;
                let l =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .ok_or(FAULT)?;
                let dev = list_device(&o, a.rcx).ok_or(FAULT)?;
                let d =
                    o.0.get(&a.rdx)
                        .filter(|x| x.kind == Kind::Resource && x.parent == Some(dev))
                        .ok_or(FAULT)?;
                let s =
                    o.0.get(&a.r9)
                        .filter(|x| x.kind == Kind::Resource && x.parent == Some(dev))
                        .ok_or(FAULT)?;
                st.graphics
                    .lock()
                    .unwrap()
                    .phoenix_v368_record_resolve(l.handle, d.handle, s.handle)
                    .map_err(|e| {
                        eprintln!("[PHOENIX-V36.8-RESOLVE-REJECT] {e:?}");
                        FAULT
                    })?;
                Ok(0)
            },
        );
        list[19] = trampoline(registry, "PhoenixV368ResolveSubresource");
    }

    // Console and desktop slot 24: OMSetStencilRef(uint32). Slots 23/24 are
    // spec slots in every layout (larp table + D3D12 agree); register them
    // unconditionally instead of behind the attachments opt-in.
    {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "PhoenixV371StencilRef",
            ServiceStatus::Partial,
            move |a, _, _| {
                let o = obs.lock().map_err(|_| FAULT)?;
                let l =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .ok_or(FAULT)?;
                st.graphics
                    .lock()
                    .unwrap()
                    .phoenix_v371_record_stencil_ref(l.handle, a.rdx as u32)
                    .map_err(|_| FAULT)?;
                Ok(0)
            },
        );
        list[24] = trampoline(registry, "PhoenixV371StencilRef");
        // Console and desktop slot 23: OMSetBlendFactor(const float[4]).
        // Measured guest shape: rdx points at four blend-factor floats.
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "PhoenixV372BlendFactor",
            ServiceStatus::Partial,
            move |a, _, m| {
                // larp/D3D12 OMSetBlendFactor accepts a null pointer: the
                // factor falls back to the D3D12 default (1, 1, 1, 1).
                let factor = if a.rdx == 0 {
                    eprintln!(
                        "[PHOENIX-V372-BLENDFACTOR] list={:#x} NULL-as-default factor=[1.0; 4]",
                        a.rcx
                    );
                    [1.0; 4]
                } else {
                    let mut raw = [0u8; 16];
                    m.read_bytes(a.rdx, &mut raw)
                        .map_err(ExitReason::MemoryFault)?;
                    let mut factor = [0f32; 4];
                    for (i, slot) in factor.iter_mut().enumerate() {
                        *slot = f32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap());
                    }
                    factor
                };
                let o = obs.lock().map_err(|_| FAULT)?;
                let l =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .ok_or(FAULT)?;
                trace_command!(
                    "[PHOENIX-V36.9-BLENDFACTOR] list={:#x} factor={factor:?}",
                    a.rcx
                );
                st.graphics
                    .lock()
                    .unwrap()
                    .phoenix_v372_record_blend_factor(l.handle, factor)
                    .map_err(|_| FAULT)?;
                Ok(0)
            },
        );
        list[23] = trampoline(registry, "PhoenixV372BlendFactor");
    }

    // Console fence slot 12 returns the address of the per-fence cell
    // holding the completed value; slot 11 stays unsupported.
    let mut fence = vec![unsupported; 13];
    fence[..3].copy_from_slice(&base);
    fence[6] = set_name;
    fence[7] = get_device;
    fence[8] = trampoline(registry, "FenceCompleted");
    fence[9] = trampoline(registry, "FenceSetEvent");
    fence[10] = trampoline(registry, "FenceSignal");
    fence[12] = trampoline(registry, "FenceCompletedCell");
    for (name, kind, methods) in [
        ("CreateCommandQueue", Kind::Queue, queue.clone()),
        ("CreateCommandAllocator", Kind::Allocator, allocator),
    ] {
        let state = Arc::clone(state);
        let objects = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            name,
            ServiceStatus::Partial,
            move |args, _, memory| {
                let result = create_child(&state, &objects, &methods, kind, args, memory);
                if std::env::var_os("XENORA_CXVIII_QUEUE_TRACE").is_some() {
                    eprintln!("[phoenix-cxviii] {name} this={:#x} arg2={:#x} iid={:#x} out={:#x} result={result:?}", args.rcx, args.rdx, args.r8, args.r9);
                }
                result
            },
        );
    }
    let st_qx = Arc::clone(state);
    let o_qx = Arc::clone(&objects);
    let q_vt_x = queue;
    registry.register_with_status(
        PRIVATE,
        "CreateCommandQueueX",
        ServiceStatus::Partial,
        move |args, _, memory| create_queue_x(&st_qx, &o_qx, &q_vt_x, args, memory),
    );
    // Keep desktop slot 12 unchanged. Extend only the Xbox list vtable to
    // cover observed extension slots, with explicit traps for unknown methods.
    let mut cxx_vt = list.clone();
    cxx_vt.resize(160, unsupported);
    cxx_vt[139] = trampoline(registry, "ListResetX");
    // Console CopyTextureRegionX/CopyResourceX: newer slots 85/86,
    // older layout 83/84 (both pairs currently unsupported/free in
    // this table; the V33B remap below does not touch 83..=86).
    // X = base copy arguments plus trailing flags word(s), delegated
    // to the base handlers in list_batch3_method, which ignore the
    // trailing stack words. Desktop slots 16/17 are unchanged.
    for (slot_new, slot_old, name) in [
        (85usize, 83usize, "ListCopyTextureRegionX"),
        (86, 84, "ListCopyResourceX"),
    ] {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            list_batch3_method(name, &st, &obs, a, m)
        });
        let tramp = trampoline(registry, name);
        cxx_vt[slot_new] = tramp;
        cxx_vt[slot_old] = tramp;
    }
    // OMSetDepthBounds(float min, float max): legacy slot 68, newer slot
    // 70 (+2 shift at >=59). Float args arrive in XMM1/XMM2 (Win64 arg
    // positions 1/2); integer registers hold stale values on this call.
    {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(
            PRIVATE,
            "ListDepthBounds",
            ServiceStatus::Partial,
            move |a, cpu, _| {
                let min = f32::from_bits(cpu.xmm[1] as u32);
                let max = f32::from_bits(cpu.xmm[2] as u32);
                let o = obs.lock().map_err(|_| FAULT)?;
                let l =
                    o.0.get(&a.rcx)
                        .filter(|x| x.kind == Kind::List)
                        .ok_or(FAULT)?;
                trace_command!(
                    "[PHOENIX-V374-DEPTHBOUNDS] list={:#x} min={min:?} max={max:?}",
                    a.rcx
                );
                st.graphics
                    .lock()
                    .unwrap()
                    .phoenix_v374_record_depth_bounds(l.handle, min, max)
                    .map_err(|_| FAULT)?;
                Ok(0)
            },
        );
        cxx_vt[68] = trampoline(registry, "ListDepthBounds");
    }
    for (slot, name) in [
        (69usize, "ListWrite32BottomX"),
        (70, "ListWrite64BottomX"),
        (71, "ListWait32BitValueX"),
        (72, "ListWait64BitValueX"),
        (88, "ListWrite32TopX"),
        (89, "ListWrite64TopX"),
    ] {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            phoenix_v30_memory_method(name, &st, &obs, a, m)
        });
        cxx_vt[slot] = trampoline(registry, name);
    }
    for (slot, name) in [
        (131usize, "ListXFlushGpuCacheRange"),
        (132usize, "ListXFlushShaderCacheRange"),
    ] {
        let st = Arc::clone(state);
        let obs = Arc::clone(&objects);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            cxxi_cache_order(
                &st,
                &obs,
                slot,
                a,
                m,
                std::env::var_os("XENORA_CXXI_CACHE_ORDER").is_some_and(|v| v == "1"),
            )
        });
        cxx_vt[slot] = trampoline(registry, name);
    }
    if std::env::var_os("XENORA_PHOENIX_V33B_NEW_LIST").is_some_and(|v| v == "1") {
        phoenix_v33b_console_base(&list, &mut cxx_vt, unsupported);
        // Query slots 28-30: BeginQuery/EndQuery/ResolveQueryData (larp
        // list.rs:2957-2959; newer_slot leaves slots <59 unshifted,
        // list.rs:2980-2982). The remap cleared 28..55 to unsupported;
        // wire the query handlers registered above.
        cxx_vt[28] = trampoline(registry, "ListBeginQuery");
        cxx_vt[29] = trampoline(registry, "ListEndQuery");
        cxx_vt[30] = trampoline(registry, "ListResolveQueryData");
        for slot in [69usize, 70, 71, 72, 73, 74, 88, 89, 90, 91] {
            cxx_vt[slot] = unsupported;
        }
        for (slot, name) in [
            (71usize, "ListWrite32BottomX"),
            (72, "ListWrite64BottomX"),
            (73, "ListWait32BitValueX"),
            (74, "ListWait64BitValueX"),
            (90, "ListWrite32TopX"),
            (91, "ListWrite64TopX"),
        ] {
            cxx_vt[slot] = trampoline(registry, name);
        }
        cxx_vt[70] = trampoline(registry, "ListDepthBounds");
        // R4 slots 59/60 (InsertGpuMarker/InsertTimingMarker), newer
        // console layout only: registered in cxx_vt here, never in the
        // 60-slot desktop list[]. Void; argument pointers not dereferenced.
        for (slot, name) in [
            (59usize, "ListInsertGpuMarker"),
            (60, "ListInsertTimingMarker"),
        ] {
            let obs = Arc::clone(&objects);
            registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, _| {
                let o = obs.lock().map_err(|_| FAULT)?;
                if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::List) {
                    return Err(FAULT);
                }
                eprintln!(
                    "[marker] slot={slot} list={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                    a.rcx, a.rdx, a.r8, a.r9
                );
                Ok(0)
            });
            cxx_vt[slot] = trampoline(registry, name);
        }
        // R4 slot 61 (ExecuteIndirect), newer only: the >=59 shift puts
        // it at 61 (larp list.rs:2973-2983, 3083); same handler as
        // desktop slot 59, now recording verbatim. No
        // ExecuteIndirectX slot is wired beside it: its slot number
        // and trailing-flags ABI are not evidenced in-tree (see the
        // slot-59 note above).
        cxx_vt[61] = trampoline(registry, "ListExecuteIndirect");
        // R4 slot 101 (DriverHintX), newer only: larp returns 0.
        {
            let obs = Arc::clone(&objects);
            registry.register_with_status(
                PRIVATE,
                "ListDriverHintX101",
                ServiceStatus::Partial,
                move |a, _, _| {
                    let o = obs.lock().map_err(|_| FAULT)?;
                    if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::List) {
                        return Err(FAULT);
                    }
                    eprintln!(
                        "[driver-hint-x] slot=101 list={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                        a.rcx, a.rdx, a.r8, a.r9
                    );
                    Ok(0)
                },
            );
            cxx_vt[101] = trampoline(registry, "ListDriverHintX101");
        }
        // R4 slot 148 (AllocateUpload(size, align) -> guest ptr), newer
        // only. Allocations are made inside GuestMemory via heap
        // allocation API, so the result is a real guest VA (never a host
        // pointer): each call gets its own aligned guest allocation whose
        // pointer stays stable. Per-(list, graphics handle) totals are
        // kept in this closure map with a 64MiB cap. Limitation: no
        // Reset/Release hook exists in this file, so allocations are not
        // rewound or freed on list reset/release; they live for the
        // process duration (bounded by the per-list cap).
        {
            let obs = Arc::clone(&objects);
            let totals = Arc::new(Mutex::new(BTreeMap::<(u64, u64), u64>::new()));
            registry.register_with_status(
                PRIVATE,
                "ListAllocateUpload148",
                ServiceStatus::Partial,
                move |a, _, m| {
                    let size = a.rdx as u32;
                    let align = a.r8 as u32;
                    let handle = {
                        let o = obs.lock().map_err(|_| FAULT)?;
                        o.0.get(&a.rcx)
                            .filter(|x| x.kind == Kind::List)
                            .ok_or(FAULT)?
                            .handle
                    };
                    if size == 0 || align == 0 || !align.is_power_of_two() || align > 4096 {
                        eprintln!(
                            "[allocate-upload-reject] list={:#x} size={size} align={align} invalid size/alignment",
                            a.rcx
                        );
                        return Err(FAULT);
                    }
                    let key = (a.rcx, handle.to_u64());
                    {
                        let totals = totals.lock().map_err(|_| FAULT)?;
                        let used = totals.get(&key).copied().unwrap_or(0);
                        let exceeds = match used.checked_add(u64::from(size)) {
                            Some(total) => total > 64 * 1024 * 1024,
                            None => true,
                        };
                        if exceeds {
                            eprintln!(
                                "[allocate-upload-reject] list={:#x} size={size} used={used} exceeds 64MiB per-list cap",
                                a.rcx
                            );
                            return Err(FAULT);
                        }
                    }
                    let at = m
                        .map_heap_allocation_aligned(
                            PROCESS_HEAP,
                            size as usize,
                            u64::from(align),
                        )
                        .map_err(|e| {
                            eprintln!(
                                "[allocate-upload-reject] list={:#x} guest allocation failed: {e:?}",
                                a.rcx
                            );
                            FAULT
                        })?;
                    {
                        let mut totals = totals.lock().map_err(|_| FAULT)?;
                        *totals.entry(key).or_insert(0) += u64::from(size);
                    }
                    eprintln!(
                        "[allocate-upload] list={:#x} size={size} align={align} ptr={at:#x}",
                        a.rcx
                    );
                    Ok(at)
                },
            );
            cxx_vt[148] = trampoline(registry, "ListAllocateUpload148");
        }
        if std::env::var_os("XENORA_PHOENIX_V36_1_QUEUE_X").is_some_and(|v| v == "1") {
            let st = Arc::clone(state);
            let obs = Arc::clone(&objects);
            registry.register_with_status(
                PRIVATE,
                "ListBarrier146X",
                ServiceStatus::Partial,
                move |a, _, m| {
                    let enabled = std::env::var_os("XENORA_PHOENIX_V36_2_BARRIER146")
                        .is_some_and(|v| v == "1");
                    // Established admission/global recording first, then
                    // the larp-layout transitions/scoped barriers above
                    // (see `barrier146_with_larp_groups`).
                    barrier146_with_larp_groups(&st, &obs, a, m, enabled)
                },
            );
            cxx_vt[146] = trampoline(registry, "ListBarrier146X");
            // Console list slot 126: recorder fallback for the packed
            // state word + 16-byte block (measured shape: packed dword
            // in rdx, block pointer in r8). The recorder's inline packet
            // path already recorded the underlying state; answer void.
            let obs126 = Arc::clone(&objects);
            registry.register_with_status(
                PRIVATE,
                "ListSlot126State",
                ServiceStatus::Partial,
                move |a, _, m| {
                    let _ = m;
                    let o = obs126.lock().map_err(|_| FAULT)?;
                    if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::List) {
                        return Err(FAULT);
                    }
                    trace_command!(
                        "[PHOENIX-V36.9-SLOT126] list={:#x} packed={:#x} block={:#x}",
                        a.rcx, a.rdx, a.r8
                    );
                    Ok(0)
                },
            );
            cxx_vt[126] = trampoline(registry, "ListSlot126State");
            // Console list slot 75: measured recorder fallback, answered 0
            // and not forwarded on console.
            {
                let obs_s = Arc::clone(&objects);
                registry.register_with_status(
                    PRIVATE,
                    "ListSlot75State",
                    ServiceStatus::Partial,
                    move |a, _, m| {
                        let _ = m;
                        let o = obs_s.lock().map_err(|_| FAULT)?;
                        if !o.0.get(&a.rcx).is_some_and(|v| v.kind == Kind::List) {
                            return Err(FAULT);
                        }
                        trace_command!(
                            "[PHOENIX-V36.9-SLOT75] list={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                            a.rcx, a.rdx, a.r8, a.r9
                        );
                        Ok(0)
                    },
                );
                cxx_vt[75] = trampoline(registry, "ListSlot75State");
            }
            // Console list slot 142: quad/sample mask (larp slot-table:
            // records a u64 sample-mask state applied at draw via a
            // killed-pixel pipeline variant). Record the mask into the
            // list here; applying it to rendering is future work, so a
            // non-full mask is logged as a warning instead of silently
            // rendering differently. Slots 131/132 are NOT shadowed
            // here: they already carry the flush-cache-range handlers
            // above, which record into the list; a no-op shadow once
            // left submitted lists empty.
            {
                let st142 = Arc::clone(&state);
                let obs142 = Arc::clone(&objects);
                registry.register_with_status(
                    PRIVATE,
                    "ListSlot142State",
                    ServiceStatus::Partial,
                    move |a, _, _| {
                        let (handle, mask) = {
                            let o = obs142.lock().map_err(|_| FAULT)?;
                            let l = o
                                .0
                                .get(&a.rcx)
                                .filter(|x| x.kind == Kind::List)
                                .ok_or(FAULT)?;
                            (l.handle, a.rdx)
                        };
                        st142
                            .graphics
                            .lock()
                            .unwrap()
                            .phoenix_v373_record_quad_mask(handle, mask)
                            .map_err(|_| FAULT)?;
                        trace_command!(
                            "[PHOENIX-V373-QUADMASK] list={:#x} mask={:#x}",
                            a.rcx, mask
                        );
                        if mask != u64::MAX {
                            eprintln!("[PHOENIX-V373-QUADMASK-WARN] non-full quad mask recorded but not yet applied to pipeline variant — pixels may differ");
                        }
                        Ok(0)
                    },
                );
                cxx_vt[142] = trampoline(registry, "ListSlot142State");
            }
        }
        eprintln!(
            "[PHOENIX-V33B-LAYOUT] newer console list: heaps=32 writes=71/72 waits=73/74 reset=139"
        );
    }
    if std::env::var_os("XENORA_PHOENIX_V36_4_SLOT_TRACE").is_some_and(|v| v == "1") {
        for (slot, entry) in cxx_vt.iter_mut().enumerate() {
            if *entry != unsupported {
                continue;
            }
            let name = format!("PhoenixV364ListSlot{slot}");
            let obs = Arc::clone(&objects);
            registry.register_with_status(PRIVATE,&name,ServiceStatus::Partial,move |a,_,m|{
                eprintln!("[PHOENIX-V36.4-UNKNOWN-SLOT] kind=List slot={slot} caller={:x?} this={:#x} args=[{:#x},{:#x},{:#x}]",m.read_u64(a.rsp).ok(),a.rcx,a.rdx,a.r8,a.r9);
                let known = obs.lock().map_err(|_| FAULT)?.0.get(&a.rcx).is_some_and(|obj| obj.kind == Kind::List);
                unsupported_slot_answer(known)
            });
            *entry = trampoline(registry, &name);
        }
    }
    let cxx_state = Arc::clone(state);
    let cxx_objects = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreateCommandListX",
        ServiceStatus::Partial,
        move |a, _, m| {
            let enabled = std::env::var_os("XENORA_CXX_LIST_X").is_some_and(|v| v == "1");
            let result = cxx_new_command_list_x(&cxx_state, &cxx_objects, &cxx_vt, a, m, enabled);
            if std::env::var_os("XENORA_CXX_LIST_TRACE").is_some() {
                eprintln!("[phoenix-cxx] CreateCommandListX result={result:?}");
            }
            result
        },
    );
    let st = Arc::clone(state);
    let o = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreateCommandList",
        ServiceStatus::Partial,
        move |args, _, memory| new_command_list(&st, &o, &list, args, memory),
    );
    let st = Arc::clone(state);
    let o = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreateFence",
        ServiceStatus::Partial,
        move |args, _, memory| new_fence(&st, &o, &fence, args, memory),
    );
    for (slot, name) in [
        (8, "CreateCommandQueue"),
        (9, "CreateCommandAllocator"),
        (12, "CreateCommandList"),
        (36, "CreateFence"),
        (48, "CreateCommandQueueX"),
    ] {
        device[slot] = trampoline(registry, name);
    }
    let state = Arc::clone(state);
    let result = Arc::clone(&objects);
    device[27] = trampoline(registry, "CreateCommittedResource");
    device[14] = trampoline(registry, "CreateRtvHeap");
    device[15] = trampoline(registry, "RtvIncrement");
    device[17] = trampoline(registry, "CreateCbv");
    device[18] = trampoline(registry, "CreateSrv");
    device[19] = trampoline(registry, "CreateUav");
    device[20] = trampoline(registry, "CreateRtv");
    device[21] = trampoline(registry, "CreateDsv");
    device[22] = trampoline(registry, "CreateSampler");
    device[23] = trampoline(registry, "CopyDescriptors");
    device[24] = trampoline(registry, "CopyDescriptorsSimple");
    device[10] = trampoline(registry, "CreateDxilGraphicsPipeline");
    device[16] = trampoline(registry, "CreateEmptyRootSignature");
    // Compute pipelines record deferred handles (see `pso.rs`): they carry
    // the same nine-slot pipeline vtable as slot-86 pipelines.
    let mut compute_pipeline_vt = vec![unsupported; 9];
    compute_pipeline_vt[..3].copy_from_slice(&base);
    compute_pipeline_vt[6] = set_name;
    compute_pipeline_vt[7] = get_device;
    for (extended, name) in [
        (false, "CreateComputePipelineState"),
        (true, "CreateComputePipelineStateX"),
    ] {
        let compute_objects = Arc::clone(&objects);
        let compute_vt = compute_pipeline_vt.clone();
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            phoenix_v8_compute_pso(&compute_objects, &compute_vt, a, m, extended)
        });
    }
    device[11] = trampoline(registry, "CreateComputePipelineState");

    let cxliii_st = Arc::clone(&state);
    let cxliii_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "CreateRawSrvX",
        ServiceStatus::Partial,
        move |a, _, m| {
            // The console-only address-less SRV entry. Its bounded branches
            // are each gated on the experimental XG layout policy and its
            // placed-texture branch resolves a resource by exact object
            // identity, so it is admitted under that same policy instead of
            // trapping the whole session; the explicit override still forces
            // it on alone.
            let enabled = std::env::var_os("XENORA_CXLIII_RAW_SRV").is_some_and(|v| v == "1")
                || super::xg_linear_computer::experimental_xg_enabled();

            cxliii_create_raw_srv_x(&cxliii_st, &cxliii_objects, a, m, enabled)
        },
    );

    device[73] = trampoline(registry, "CreateCommandListX");
    device[76] = device[27];
    // Keep the public desktop vtable unchanged. Every unimplemented Xbox
    // extension in this expanded table has an explicit unsupported thunk.
    let cxxviii_st = Arc::clone(&state);
    let cxxviii_o = Arc::clone(&objects);
    registry.register_with_status(PRIVATE, "CreatePlacedResourceX", ServiceStatus::Partial,
        move |a, _, m| {
            let enabled = std::env::var_os("XENORA_CXXVIII_PLACED_BUFFER").is_some_and(|v| v == "1");
            let result = cxxviii_create_placed_resource_x(&cxxviii_st, &cxxviii_o, a, m, enabled);
            if enabled {
                eprintln!("[phoenix-cxxviii] CreatePlacedResourceX this={:#x} va={:#x} desc={:#x} layout={:#x} result={result:?}", a.rcx, a.rdx, a.r8, a.r9);
            }
            result
        });
    let mut xbox_device = device.clone();
    xbox_device[39] = trampoline(registry, "CreateQueryHeap");
    xbox_device[41] = trampoline(registry, "CreateCommandSignature");

    xbox_device.resize(134, unsupported);
    let v11_alloc_objects = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "GetResourceAllocationInfo2X",
        ServiceStatus::Partial,
        move |a, _, m| phoenix_v11_allocation_info2(&v11_alloc_objects, a, m),
    );
    xbox_device[108] = trampoline(registry, "GetResourceAllocationInfo2X");
    xbox_device[70] = trampoline(registry, "CreateRawSrvX");
    let uav_state = Arc::clone(&state);
    let uav_objects = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreateRawUavX",
        ServiceStatus::Partial,
        move |a, _, m| create_raw_volume_uav(&uav_state, &uav_objects, a, m),
    );
    xbox_device[71] = trampoline(registry, "CreateRawUavX");
    xbox_device[62] = trampoline(registry, "CreateComputePipelineStateX");

    // PHOENIX_GRAPHICS_BATCH_V5: the cache-specific PSO methods are not
    // ordinary pipeline descriptors. Reject the cache path without trapping,
    // creating a dummy object, or interpreting opaque serialized GPU data.
    for (slot, name) in [
        (57usize, "CreatePrecompiledGraphicsPipelineX"),
        (67usize, "CreatePrecompiledComputePipelineX"),
    ] {
        let cache_objects = Arc::clone(&objects);
        let calls = std::sync::atomic::AtomicU64::new(0);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial,
            move |a, _, m| {
                if !cache_objects.lock().map_err(|_| FAULT)?.0.get(&a.rcx)
                    .is_some_and(|o| o.kind == Kind::Device) {
                    return Ok(INVALID);
                }
                if a.r9 == 0 { return Ok(0x8000_4003); }
                if m.check_write(a.r9, 8).is_err() { return Ok(0x8000_4003); }
                m.write_u64(a.r9, 0).map_err(ExitReason::MemoryFault)?;
                if a.rdx == 0 { return Ok(INVALID); }
                if !matches!(read_iid(m, a.r8), Ok(Some(iid)) if is_pipeline_iid(&iid)) {
                    return Ok(NO_INTERFACE);
                }
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed).saturating_add(1);
                if std::env::var_os("XENORA_SLOT86_TRACE").is_some()
                    && (n <= 8 || n.is_power_of_two()) {
                    eprintln!("[PHOENIX-V5-PSO-CACHE] slot={slot} calls={n} hr=0x80004001 out=null");
                }
                if std::env::var_os("XENORA_PHOENIX_V36_8_CACHE_TRACE").is_some_and(|v|v=="1") && (n<=16||n.is_power_of_two()) {
                    let mut head=[0u8;64];if m.read_bytes(a.rdx,&mut head).is_ok(){
                        eprintln!("[PHOENIX-V36.8-CACHE] slot={slot} bytes={head:02x?}; opaque cache not executed");
                    }
                }
                // E_NOTIMPL: the guest may choose its normal creation path.
                Ok(0x8000_4001)
            });
        xbox_device[slot] = trampoline(registry, name);
    }

    // Slot 86: console CreatePipelineState over a pipeline-stream descriptor.
    let mut slot86_pipeline_vt = vec![unsupported; 9];
    slot86_pipeline_vt[..3].copy_from_slice(&base);
    slot86_pipeline_vt[6] = set_name;
    slot86_pipeline_vt[7] = get_device;
    let slot86_state = Arc::clone(&state);
    let slot86_objects = Arc::clone(&objects);
    registry.register_with_status(
        PRIVATE,
        "CreatePipelineStateX",
        ServiceStatus::Partial,
        move |a, _, m| {
            slot86_create_pipeline_state(&slot86_state, &slot86_objects, &slot86_pipeline_vt, a, m)
        },
    );
    xbox_device[86] = trampoline(registry, "CreatePipelineStateX");

    // CLXXXVI: console RegisterPagePool.
    let clxxxvi_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "RegisterPagePool",
        ServiceStatus::Partial,
        move |a, _, m| {
            if !std::env::var_os(
                "XENORA_CLXXXVI_PAGE_POOL"
            ).is_some_and(|v| v == "1") {
                return Err(FAULT);
            }

            let mut o = clxxxvi_objects
                .lock()
                .map_err(|_| FAULT)?;

            let Some(device) = o.0.get(&a.rcx) else {
                return Ok(INVALID);
            };

            if device.kind != Kind::Device {
                return Ok(INVALID);
            }

            let out_end = match a.r9.checked_add(8) {
                Some(end) => end,
                None => return Ok(INVALID),
            };

            // Protect all live COM object storage.
            for &ptr in o.0.keys() {
                let size = m.heap_allocation_size(
                    PROCESS_HEAP,
                    ptr,
                ).ok_or(FAULT)?;

                let end = ptr.checked_add(
                    size as u64
                ).ok_or(FAULT)?;

                if a.r9 < end && ptr < out_end {
                    return Ok(INVALID);
                }
            }

            let dev = o.0.get_mut(&a.rcx)
                .ok_or(FAULT)?;

            match dev.clxxxvi_page_pools
                .clxxxvi_register_page_pool(
                    m,
                    a.rdx,
                    a.r8 as u32,
                    a.r9,
                )
            {
                Ok(handle) => {
                    eprintln!(
                        "[CLXXXVI] RegisterPagePool device={:#x} base={:#x} pages={} bytes={} handle={handle:#x} out={:#x} execution=unsupported",
                        a.rcx,
                        a.rdx,
                        a.r8 as u32,
                        u64::from(a.r8 as u32) * 65536,
                        a.r9,
                    );

                    Ok(0)
                }

                Err(hr) => {
                    eprintln!(
                        "[CLXXXVI] RegisterPagePool rejected base={:#x} pages={} out={:#x} hr={hr:#x}",
                        a.rdx,
                        a.r8 as u32,
                        a.r9,
                    );

                    Ok(hr)
                }
            }
        },
    );

    xbox_device[74] = trampoline(registry, "RegisterPagePool");

    // CLXXXII: console sampler ABI diagnostics.
    let clxxxii_state = Arc::clone(&state);
    let clxxxii_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "CreateSamplerX",
        ServiceStatus::Partial,
        move |a, _, m| {
            // Diagnostic CLXXXII tracing must never gate sampler creation:
            // untraced runs crash the guest here if this env is absent.
            let o = clxxxii_objects.lock().unwrap();

            if !o.0.get(&a.rcx)
                .is_some_and(|x| x.kind == Kind::Device)
            {
                return Err(FAULT);
            }

            let caller = m.read_u64(a.rsp).ok();

            let words = |base: u64, count: usize| {
                (0..count)
                    .map(|i| {
                        base.checked_add((i * 4) as u64)
                            .and_then(|p| m.read_u32(p).ok())
                    })
                    .collect::<Vec<_>>()
            };

            let slot = decode_view_heap_slot(
                &o,
                &clxxxii_state,
                a.rcx,
                a.r8,
            );

            let dest_readable = m.can_read(a.r8, 16);
            let dest_writable = m.check_write(a.r8, 16).is_ok();

            eprintln!(
                "[CLXXXII] sampler caller={caller:#x?} device={:#x} desc={:#x} dest={:#x} arg4={:#x} arg5={:#x?} arg6={:#x?}",
                a.rcx,
                a.rdx,
                a.r8,
                a.r9,
                a.get(4, m).ok(),
                a.get(5, m).ok(),
            );

            eprintln!(
                "[CLXXXII] sampler desc_words={:08x?}",
                words(a.rdx, 27),
            );

            eprintln!(
                "[CLXXXII] sampler destination slot={slot:?} readable={dest_readable} writable={dest_writable} words={:08x?}",
                words(a.r8, 4),
            );

            // Distinguish a descriptor destination from a COM object.
            if let Some(obj) = o.0.get(&a.r8) {
                eprintln!(
                    "[CLXXXII] sampler destination_is_com_object handle={:?} parent={:#x?}",
                    obj.handle,
                    obj.parent,
                );
            }


            // CLXXXIII: bounded, opt-in metadata admission.
            if std::env::var_os(
                "XENORA_CLXXXIII_CONSOLE_SAMPLER"
            ).is_some_and(|v| v == "1") {
                let Some((heap, index)) = slot else {
                    eprintln!(
                        "[CLXXXIII] rejected: no live destination heap"
                    );

                    return Err(FAULT);
                };

                if !dest_readable || !dest_writable {
                    eprintln!(
                        "[CLXXXIII] rejected: inaccessible destination"
                    );

                    return Err(FAULT);
                }

                let arg5 = a.get(4, m)
                    .map_err(ExitReason::MemoryFault)?;

                // Read only the observed 84-byte prefix.
                // Do not assume trailing captured words belong
                // to the same descriptor.
                let mut raw = [0u8; 84];

                m.read_bytes(a.rdx, &mut raw)
                    .map_err(ExitReason::MemoryFault)?;

                let mut descriptor = [0u32; 21];

                for (i, value) in
                    descriptor.iter_mut().enumerate()
                {
                    *value = read32(&raw, i * 4);
                }

                let device = o.0.get(&a.rcx)
                    .filter(|obj| obj.kind == Kind::Device)
                    .ok_or(FAULT)?
                    .handle;

                let result = clxxxii_state
                    .graphics
                    .lock()
                    .unwrap()
                    .clxxxiii_create_console_sampler(
                        device,
                        descriptor,
                        a.r9,
                        arg5,
                        CpuDescriptorHandle(a.r8),
                    );

                match result {
                    Ok(()) => {
                        eprintln!(
                            "[CLXXXIII] ConsoleSampler installed heap={heap:?} slot={index} dest={:#x} arg4={:#x} arg5={arg5:#x} execution=unsupported",
                            a.r8,
                            a.r9,
                        );

                        return Ok(0);
                    }

                    Err(error) => {
                        let reason = clxxxii_state
                            .graphics
                            .lock()
                            .unwrap()
                            .clxxxiii_console_sampler_rejection(
                                &descriptor,
                                a.r9,
                                arg5,
                                CpuDescriptorHandle(a.r8),
                            );

                        eprintln!(
                            "[CLXXXIII] sampler rejected error={error:?} reason={reason:?} words={descriptor:08x?}"
                        );

                        return Err(FAULT);
                    }
                }
            }

            // Preserve the diagnostic-only path when disabled.
            Err(FAULT)
        },
    );

    xbox_device[61] = trampoline(registry, "CreateSamplerX");

    // Phoenix CXLIX: slot 127 resource creation.
    let cxlix_st = Arc::clone(&state);
    let cxlix_objects = Arc::clone(&objects);

    registry.register_with_status(
        PRIVATE,
        "CreateCommittedResource3X",
        ServiceStatus::Partial,
        move |a, _, m| {
            let enabled =
                std::env::var_os("XENORA_CXLIX_DISPLAY_RESOURCE").is_some_and(|v| v == "1");

            let result =
                cxlix_create_committed_resource3_x(&cxlix_st, &cxlix_objects, a, m, enabled);

            eprintln!("[CXLIX] CreateCommittedResource3X result={result:?}");

            result
        },
    );

    xbox_device[127] = trampoline(registry, "CreateCommittedResource3X");

    xbox_device[133] = trampoline(registry, "CreatePlacedResourceX");
    objects.lock().unwrap().3 = xbox_device;
    registry.register_with_status(
        DLL,
        "D3D12CreateDevice",
        ServiceStatus::Partial,
        move |args, _, memory| create_device(&state, &objects, &device, args, memory),
    );
    registry.register_with_status(
        DLL,
        "D3D12GetDebugInterface",
        ServiceStatus::Partial,
        move |args, _, memory| {
            if args.rdx != 0 {
                memory
                    .check_write(args.rdx, 8)
                    .map_err(ExitReason::MemoryFault)?;
                memory
                    .write_u64(args.rdx, 0)
                    .map_err(ExitReason::MemoryFault)?;
            }
            if read_iid(memory, args.rcx)?.is_none() {
                return Ok(INVALID);
            }
            Ok(NO_INTERFACE)
        },
    );
    result
}

#[cfg(test)]
mod query_slot_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn query_recorder_begin_end_retire_availability() {
        let mut rec = QueryRecorder::default();
        // Occlusion heap [type, count, node] = [0, 4, 0].
        assert_eq!(
            rec.begin(0x1000, 0x2000, [0, 4, 0], QUERY_KIND_OCCLUSION, 2),
            QueryBeginOutcome::Admitted
        );
        assert_eq!(
            rec.availability(0x2000, QUERY_KIND_OCCLUSION, 2),
            QueryAvailability::NotReady
        );
        assert_eq!(
            rec.end(
                0x1000,
                0x2000,
                [0, 4, 0],
                QUERY_KIND_OCCLUSION,
                2,
                5_000_000
            ),
            QueryEndOutcome::Admitted
        );
        assert_eq!(
            rec.availability(0x2000, QUERY_KIND_OCCLUSION, 2),
            QueryAvailability::NotReady,
            "ended but not retired"
        );
        assert_eq!(rec.retire_list(0x1000), 1);
        assert_eq!(
            rec.availability(0x2000, QUERY_KIND_OCCLUSION, 2),
            QueryAvailability::Ready(QUERY_UNCOUNTED_OCCLUSION)
        );
        // Timestamp heap: value is the end stamp in the 100 MHz domain.
        assert_eq!(
            rec.begin(0x1000, 0x3000, [1, 2, 0], QUERY_KIND_TIMESTAMP, 1),
            QueryBeginOutcome::Admitted
        );
        assert_eq!(
            rec.end(
                0x1000,
                0x3000,
                [1, 2, 0],
                QUERY_KIND_TIMESTAMP,
                1,
                1_000_000
            ),
            QueryEndOutcome::Admitted
        );
        assert_eq!(rec.retire_list(0x9999), 0, "another list does not retire");
        assert_eq!(rec.retire_list(0x1000), 1);
        assert_eq!(
            rec.availability(0x3000, QUERY_KIND_TIMESTAMP, 1),
            QueryAvailability::Ready(100_000)
        );
        // Pipeline-statistics heap: first word 0, 88-byte results.
        assert_eq!(
            rec.begin(0x1000, 0x4000, [2, 1, 0], QUERY_KIND_PIPELINE_STATISTICS, 0),
            QueryBeginOutcome::Admitted
        );
        assert_eq!(
            rec.end(
                0x1000,
                0x4000,
                [2, 1, 0],
                QUERY_KIND_PIPELINE_STATISTICS,
                0,
                123
            ),
            QueryEndOutcome::Admitted
        );
        assert_eq!(rec.retire_list(0x1000), 1);
        assert_eq!(
            rec.availability(0x4000, QUERY_KIND_PIPELINE_STATISTICS, 0),
            QueryAvailability::Ready(0)
        );
        assert_eq!(query_result_stride(QUERY_KIND_PIPELINE_STATISTICS), 88);
        assert_eq!(query_result_stride(QUERY_KIND_TIMESTAMP), 8);
    }

    #[test]
    fn query_recorder_reject_and_rebegin_semantics() {
        let mut rec = QueryRecorder::default();
        let desc = [0, 2, 0]; // occlusion heap
        assert_eq!(
            rec.begin(1, 9, desc, QUERY_KIND_TIMESTAMP, 0),
            QueryBeginOutcome::IgnoredKindMismatch
        );
        assert_eq!(
            rec.begin(1, 9, desc, QUERY_KIND_OCCLUSION, 7),
            QueryBeginOutcome::IgnoredBadIndex
        );
        assert_eq!(
            rec.begin(1, 9, desc, QUERY_KIND_OCCLUSION, 0),
            QueryBeginOutcome::Admitted
        );
        assert_eq!(
            rec.begin(1, 9, desc, QUERY_KIND_OCCLUSION, 0),
            QueryBeginOutcome::Rebegun
        );
        // End without a begin on this list: fallback, pending retire
        // (larp query.rs:472-477).
        assert_eq!(
            rec.end(2, 9, desc, QUERY_KIND_BINARY_OCCLUSION, 1, 10),
            QueryEndOutcome::EndedWithoutBegin
        );
        assert_eq!(
            rec.availability(9, QUERY_KIND_BINARY_OCCLUSION, 1),
            QueryAvailability::NotReady
        );
        assert_eq!(
            rec.availability(0xdead, QUERY_KIND_OCCLUSION, 0),
            QueryAvailability::UnknownHeap
        );
        // Slot 0 was re-begun and is still open, not ready.
        assert_eq!(
            rec.availability(9, QUERY_KIND_OCCLUSION, 0),
            QueryAvailability::NotReady
        );
    }

    #[test]
    fn query_recorder_close_then_reset_retires() {
        let mut rec = QueryRecorder::default();
        let desc = [0, 2, 0];
        assert_eq!(
            rec.begin(5, 9, desc, QUERY_KIND_OCCLUSION, 0),
            QueryBeginOutcome::Admitted
        );
        assert_eq!(
            rec.begin(5, 9, desc, QUERY_KIND_OCCLUSION, 1),
            QueryBeginOutcome::Admitted
        );
        assert_eq!(
            rec.end(5, 9, desc, QUERY_KIND_OCCLUSION, 1, 10),
            QueryEndOutcome::Admitted
        );
        // Close with slot 0 still open: ended-pending (larp close).
        assert_eq!(rec.close_list(5, 10), 1);
        assert_eq!(
            rec.availability(9, QUERY_KIND_OCCLUSION, 0),
            QueryAvailability::NotReady
        );
        // A fresh begin of slot 0 on another list supersedes the pending
        // slot; resetting list 5 retires only slot 1.
        assert_eq!(
            rec.begin(6, 9, desc, QUERY_KIND_OCCLUSION, 0),
            QueryBeginOutcome::Admitted
        );
        assert_eq!(rec.on_list_reset(5), (1, 0));
        assert_eq!(
            rec.availability(9, QUERY_KIND_OCCLUSION, 1),
            QueryAvailability::Ready(QUERY_UNCOUNTED_OCCLUSION)
        );
        assert_eq!(
            rec.availability(9, QUERY_KIND_OCCLUSION, 0),
            QueryAvailability::NotReady
        );
        // Resetting list 6 drops its never-ended open.
        assert_eq!(rec.on_list_reset(6), (0, 1));
    }

    #[test]
    fn query_handlers_gate_resolve_until_retire() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10050).unwrap(),
            0
        );
        let dev = m.read_u64(0x10050).unwrap();
        // Timestamp query heap with 2 slots (CLXXI creation, direct call
        // as in query_signature.rs tests; the env gate is on the service).
        m.write_u32(0x10000, 1).unwrap();
        m.write_u32(0x10004, 2).unwrap();
        m.write_u32(0x10008, 0).unwrap();
        m.write_bytes(0x10020, &CLXXI_QUERY_HEAP_IID).unwrap();
        let vt = [0x1234u64; 8];
        assert_eq!(
            clxxi_create_query_heap(
                &objects,
                &vt,
                &Win64Args {
                    rcx: dev,
                    rdx: 0x10000,
                    r8: 0x10020,
                    r9: 0x10040,
                    rsp: 0,
                },
                &mut m
            )
            .unwrap(),
            0
        );
        let heap = m.read_u64(0x10040).unwrap();
        assert_ne!(heap, 0);
        // A list object and a CPU-mapped destination resource.
        let (list, dest_res) = {
            let mut o = objects.lock().unwrap();
            let list = allocate(
                &mut m,
                &mut o,
                Kind::List,
                GraphicsHandle::NULL,
                Some(dev),
                &vt,
            )
            .unwrap()
            .unwrap();
            let dest_res = allocate(
                &mut m,
                &mut o,
                Kind::Resource,
                GraphicsHandle::NULL,
                Some(dev),
                &vt,
            )
            .unwrap()
            .unwrap();
            o.0.get_mut(&dest_res).unwrap().resource = Some(ResourceInfo {
                bytes: 4096,
                upload: Some(0x10400),
                dimension: ResourceDimension::Buffer,
                width: 4096,
                height: 1,
                mip_levels: 1,
                format: 0,
                initial_state: 0,
                flags: 0,
                device_ptr: dev,
                maps: 0,
            });
            (list, dest_res)
        };
        let recorder = Arc::new(Mutex::new(QueryRecorder::default()));
        // A non-list BeginQuery faults like the other list handlers here.
        assert!(
            list_begin_query(
                &recorder,
                &objects,
                &Win64Args {
                    rcx: 0x7777,
                    rdx: heap,
                    r8: 2,
                    r9: 1,
                    rsp: 0,
                }
            )
            .is_err()
        );
        // An unknown heap is ignored, not trapped (boot may poll queries).
        assert_eq!(
            list_begin_query(
                &recorder,
                &objects,
                &Win64Args {
                    rcx: list,
                    rdx: 0x7777,
                    r8: 2,
                    r9: 1,
                    rsp: 0,
                }
            )
            .unwrap(),
            0
        );
        // Begin/End slot 1 as a timestamp query.
        let qargs = Win64Args {
            rcx: list,
            rdx: heap,
            r8: u64::from(QUERY_KIND_TIMESTAMP),
            r9: 1,
            rsp: 0,
        };
        assert_eq!(list_begin_query(&recorder, &objects, &qargs).unwrap(), 0);
        assert_eq!(list_end_query(&recorder, &objects, &qargs).unwrap(), 0);
        // Resolve slots 0..2 into the mapped destination: slot 1 is ended
        // but not retired, so its word must stay untouched.
        m.write_u64(0x10408, 0xdead).unwrap();
        let rsp = 0x10300u64;
        m.write_u64(rsp + 40, 2).unwrap(); // count (arg4)
        m.write_u64(rsp + 48, dest_res).unwrap(); // destination (arg5)
        m.write_u64(rsp + 56, 0).unwrap(); // aligned offset (arg6)
        let rargs = Win64Args {
            rcx: list,
            rdx: heap,
            r8: u64::from(QUERY_KIND_TIMESTAMP),
            r9: 0,
            rsp,
        };
        assert_eq!(
            list_resolve_query_data(&recorder, &objects, &rargs, &mut m).unwrap(),
            0
        );
        assert_eq!(
            m.read_u64(0x10408).unwrap(),
            0xdead,
            "not-ready until retire"
        );
        // Retire via same transition the ListReset arms run.
        assert_eq!(recorder.lock().unwrap().on_list_reset(list), (1, 0));
        let ready = recorder
            .lock()
            .unwrap()
            .availability(heap, QUERY_KIND_TIMESTAMP, 1);
        let QueryAvailability::Ready(value) = ready else {
            panic!("expected ready availability, got {ready:?}");
        };
        assert_eq!(
            list_resolve_query_data(&recorder, &objects, &rargs, &mut m).unwrap(),
            0
        );
        assert_eq!(m.read_u64(0x10408).unwrap(), value);
    }
}

#[cfg(test)]
mod queue_slot_default_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn queue_unsupported_slot_answers_e_notimpl_only_for_known_objects() {
        // larp's unwritten-slot answer for a real object; FAULT is kept
        // for a `this` that is not a registered object.
        assert_eq!(unsupported_slot_answer(true), Ok(0x8000_4001));
        assert_eq!(unsupported_slot_answer(false), Err(FAULT));
        // Sampled logging: first eight calls, then every 120th.
        for n in 1..=8 {
            assert!(unsupported_slot_should_log(n), "call {n} logs");
        }
        assert!(!unsupported_slot_should_log(9));
        assert!(!unsupported_slot_should_log(119));
        assert!(unsupported_slot_should_log(120));
        assert!(!unsupported_slot_should_log(121));
        assert!(unsupported_slot_should_log(240));
    }

    #[test]
    fn queue_signal2x_and_marker_wiring() {
        // Signal2X lands on the extended table's slot 34 only.
        let mut queue = vec![999u64; 44];
        assert!(wire_queue_signal2x(&mut queue, 4242));
        assert_eq!(queue[34], 4242);
        assert_eq!(queue[35], 999, "ExecuteX slot untouched");
        assert_eq!(queue[14], 999, "Signal slot untouched");
        let mut short = vec![999u64; 20];
        assert!(!wire_queue_signal2x(&mut short, 4242));
        assert!(short.iter().all(|&slot| slot == 999));
        // Markers fill only unwritten slots 11/12/13.
        let mut queue = vec![999u64; 20];
        queue[12] = 777;
        wire_queue_marker_slots(&mut queue, 555, 999);
        assert_eq!((queue[11], queue[12], queue[13]), (555, 777, 555));
    }

    #[test]
    fn queue_marker_and_unsupported_handlers_answer_without_env_gate() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let objects = register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(
            create_xbox_device_object(&state, &objects, &mut m, &DEVICE, 0x10050).unwrap(),
            0
        );
        let dev = m.read_u64(0x10050).unwrap();
        // Direct queue (type 0) through the registered creation handler.
        m.write_bytes(0x10100, &[0u8; 16]).unwrap();
        m.write_bytes(0x10120, &QUEUE).unwrap();
        let mut cpu = crate::cpu::CpuState::new(0x1000, 0x8000);
        let create = registry.binding(PRIVATE, "CreateCommandQueue").unwrap();
        assert_eq!(
            (create.handler)(
                &Win64Args {
                    rcx: dev,
                    rdx: 0x10100,
                    r8: 0x10120,
                    r9: 0x10140,
                    rsp: 0x8000,
                },
                &mut cpu,
                &mut m
            )
            .unwrap(),
            0
        );
        let queue = m.read_u64(0x10140).unwrap();
        assert_ne!(queue, 0);
        // Marker slots 11/12/13 in the created queue's vtable are wired
        // (not the Unsupported trampoline) with no env gate set.
        let vt = m.read_u64(queue).unwrap();
        let unsupported_trampoline = registry
            .dynamic_trampolines()
            .expose(registry.service_index(PRIVATE, "Unsupported").unwrap());
        for slot in QUEUE_MARKER_SLOTS {
            let entry = m.read_u64(vt + slot as u64 * 8).unwrap();
            assert_ne!(entry, unsupported_trampoline, "queue slot {slot} wired");
            assert_ne!(entry, 0, "queue slot {slot} non-null");
        }
        let mut call = |name: &str, rcx: u64| {
            let binding = registry.binding(PRIVATE, name).unwrap();
            (binding.handler)(
                &Win64Args {
                    rcx,
                    rdx: 0x10100,
                    r8: 0,
                    r9: 0,
                    rsp: 0x8000,
                },
                &mut cpu,
                &mut m,
            )
        };
        // Markers: S_OK for the queue, FAULT for an unknown `this`.
        assert_eq!(call("PhoenixV365QueueMarker", queue).unwrap(), 0);
        assert_eq!(call("PhoenixV365QueueMarker", 0x7777), Err(FAULT));
        // Default unwritten slot: E_NOTIMPL for the queue, FAULT for an
        // unknown `this` (and for a null `this`).
        assert_eq!(call("Unsupported", queue).unwrap(), 0x8000_4001);
        assert_eq!(call("Unsupported", 0x7777), Err(FAULT));
        assert_eq!(call("Unsupported", 0), Err(FAULT));
    }
}
