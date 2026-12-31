fn drop_status(f: &mut Factory, m: &mut GuestMemory, p: u64) -> Result<u64, ExitReason> {
    let st = f.storage_batch.statuses.get_mut(&p).ok_or(LIMIT)?;
    st.refs = st.refs.checked_sub(1).ok_or(LIMIT)?;
    let n = st.refs;
    if n == 0 {
        f.storage_batch.statuses.remove(&p);
        f.storage_batch.forget_status_mirror(p);
        // Purge this array's queued markers from every lane: with
        // the last reference gone, a marker still queued would
        // otherwise publish into whatever status array later
        // reuses this heap address (markers carry only the raw
        // address, no generation), completing a fresh entry with
        // a stale batch's result and dropping a reference it does
        // not hold. Markers already extracted into a running
        // drain are unreachable here: the drain holds the Factory
        // lock and refs still count every queued marker, so the
        // count reaches zero only at the last extracted marker
        // for `p` (whose own publication above is unaffected).
        for lane in f.storage_batch.queues.values_mut() {
            lane.commands.retain(|command| {
                !matches!(command, Command::Marker(array, _) if *array == p)
            });
        }
        if !m.release_heap_allocation(PROCESS_HEAP, p) {
            return Err(LIMIT);
        }
    }
    Ok(n as u64)
}
fn marker(f: &mut Factory, m: &mut GuestMemory, p: u64, index: usize, hr: u64) {
    // Publish to the lock-free mirror first: a Release store from
    // this finish path makes the completion visible to pollers
    // holding the publication handle without the Factory lock,
    // before the plain shadow write and reference drop below.
    // In-order semantics are unchanged — every earlier command on
    // the lane has already run and `hr` is its first failure.
    f.storage_batch.publish_status_atomic(p, index, hr);
    let Some(status) = f.storage_batch.statuses.get_mut(&p) else {
        eprintln!("[DS-MARKER] missing status array {p:#x}");
        return;
    };
    if let Some(entry) = status.values.get_mut(index) {
        *entry = hr;
        // Guest-visible publication point for the status leg: the
        // atomic mirror (above) and the plain shadow (here) now
        // both carry `hr`, under the Factory lock the drain
        // holds, after every earlier landing and its epoch
        // publication. The enqueue leg is `[DS-ENQUEUE-STATUS]`
        // and the guest-observed leg is the poll handler's
        // `[DS-STATUS-OBSERVED]`, so one traced run joins the
        // three by (status, index).
        if ds_trace_enabled() {
            eprintln!("[DS-MARKER-PUBLISH] status={p:#x} index={index} hr={hr:#x}");
        }
    } else {
        eprintln!("[DS-MARKER] missing entry {p:#x}[{index}]");
    }
    if let Err(error) = drop_status(f, m, p) {
        eprintln!("[DS-MARKER] release {p:#x} failed: {error:?}");
    }
}
#[derive(Default)]
struct DrainStats {
    completed: usize,
    failed: usize,
    cancelled: usize,
    fence_signaled: usize,
    fence_failed: usize,
    output_bytes: u64,
    worker_jobs: usize,
    widest_batch: usize,
    /// Successful landings fenced before a guest-visible publication
    /// (status marker, fence signal, or event) in this drain.
    landings_published: usize,
    /// Published landings whose declared span overlapped a live
    /// guest-backed resource: `publish` bumped that resource's
    /// `guest_write_epoch` (via `GraphicsContext::note_guest_write`)
    /// before the publication, so epoch-keyed sampled caches see the
    /// landing. Declared spans are upper bounds for short transfers
    /// (their unwritten tail overlaps no actually-written byte).
    texture_landings_published: usize,
    /// Published texture-overlapping landings in a segment during
    /// which at least one first-read-per-frame sampled-texture check
    /// completed (`sampled_hash_check_count` advanced between drain
    /// start and the publication). Diagnostic suspect counter only:
    /// that counter is process-wide and carries no resource identity,
    /// so this is an upper bound on same-frame sampled-read races,
    /// not proof the same texture was sampled. Exact detection needs
    /// a sampled-read registry accessor in the graphics module (its
    /// check registry is private there); sampled reads before this
    /// drain started are outside the window. Never alters behavior.
    same_frame_texture_landings: usize,
    io: IoStats,
}

impl DrainStats {
    fn completion(
        &mut self,
        queue: u64,
        transfer: &Transfer,
        result: Result<(), u64>,
        hr: &mut u64,
    ) {
        let failure = match result {
            Ok(()) => {
                self.completed += 1;
                self.output_bytes += transfer.output as u64;
                return;
            }
            Err(code) => code,
        };
        self.failed += 1;
        // First failure in queue order keeps its own HRESULT shape
        // (EOF / invalid-data / invalid-arg / out-of-memory / E_FAIL);
        // later failures in the same segment do not overwrite it.
        if *hr == 0 {
            *hr = failure;
        }
        if self.failed <= 4 {
            eprintln!(
                "[DS-TRANSFER-FAIL] queue={queue:#x} output={} input={} zlib={} tag={:#x} hr={failure:#x}",
                transfer.output, transfer.input, transfer.zlib, transfer.tag
            );
        }
    }
}

/// Successful copy landings since the last guest-visible publication in
/// this drain, as declared `(destination, output)` spans (a short
/// transfer's unwritten tail is inside the declared span; the record is
/// a diagnostic upper bound, not a written-byte count).
///
/// Landing order audit (ReVIctory texture-pump evidence, adapted): in
/// the reference emulator a batch could be done yet unseen for extra
/// frames because the title's retire poll ran only when a list was
/// issued and tried the ring lock once (`title_pump.rs`). Xenora has no
/// guest-side retire poll to patch: its drain runs landings
/// synchronously in queue order under the Factory mutex at submit/poll
/// time, and poll-triggered release through a held marker plus
/// held-poll diagnostics already exist below. The host-side analogue
/// that remains is ordering at publication: destination bytes must be
/// fully written — and made visible to sampled-texture consumers —
/// before anything tells the guest the landing is complete (the
/// status entry leaving `PENDING`, a fence signal, an event). That
/// order already held by construction (a copy's file-worker read is
/// collected before its bytes are written here, read-ahead notwith-
/// standing, and a marker is only reached in a later iteration), but
/// it rested on program order
/// plus the mutex alone, and no guest-write epoch was bumped for
/// overlapping textures. `publish` makes it explicit at each
/// publication point: bump overlapping resources' guest-write epochs
/// (bounded spin/yield wait for the graphics lock; if it stays
/// contended the publication is deferred to a later drain pass with
/// the ranges retained — never reported complete unapplied, the
/// ReVIctory try-once lesson), then a release fence, so no store
/// from this drain can be reordered after the publication that says
/// "complete".
///
/// Publication wiring (`drain_lane`): every publication point
/// (marker, fence signal, event, end-of-drain flush) now calls
/// `publish_blocking`, which waits out a short graphics-lock hold
/// (`PUBLISH_BLOCKING_WAIT`) in place instead of deferring — a
/// deferral there re-read and re-landed up to a whole bounded
/// segment and left the completion invisible until a later
/// submit/poll/watchdog drain. Only contention past that budget
/// still defers: on `false` the drain stops before that
/// publication, the segment's landed copies are rolled back out
/// of this drain's stats and requeued at the lane head as
/// ordinary `Copy` commands (via `take_replay_for_deferral`,
/// ahead of the unexecuted publication and everything behind
/// it), and the next submit/poll/release drain replays them,
/// re-records them in a fresh segment and retries the
/// publication. `publish` bumped nothing on the failed attempt,
/// so the replay bumps each overlapping epoch exactly once, when
/// it finally succeeds. An abort drain never replays: its copies
/// are cancelled unlanded, the segment is empty/`discard`ed, and
/// the marker is written `ABORT` as before. The marker itself is
/// additionally published to the lock-free atomic mirror
/// (`publish_status_atomic` in storage_batch_create.rs) from the
/// finish path, so completion is observable without the Factory
/// lock once the epochs above are in.
///
/// Post-opening streaming segments can run for thousands of copies
/// before the next marker/fence/event. Retaining the whole segment
/// until that publication meant (a) replay clones pinning their file
/// sources (and `ranges`/`replay` Vecs growing) without bound, and
/// (b) one `publish` holding the graphics lock for O(segment) epoch
/// bumps — past its bounded wait, the whole segment deferred and was
/// replayed (re-read, re-landed, re-recorded) on the next drain, the
/// re-read/re-land loop shape behind multi-second streaming stalls.
/// Bound the segment instead: at either cap an intermediate
/// `publish` bumps epochs and drops the replay clones mid-segment.
/// That is visibility-only (never a marker/fence/event completion),
/// so publication order and exactly-once epoch bumping are unchanged;
/// a contended intermediate publish keeps the short try-spin and
/// defers (replaying at most one bounded segment), while a
/// contended marker/fence/event publication waits on the longer
/// blocking budget first (see `publish_blocking`).
const MAX_LANDING_SEGMENT_LANDINGS: usize = 256;
const MAX_LANDING_SEGMENT_BYTES: u64 = 16 * 1024 * 1024;
/// Graphics-lock wait for bounded mid-segment publishes
/// (`auto_publish`): try-spin briefly, then defer the bounded
/// segment whole rather than stall the streaming pipeline.
const PUBLISH_TRY_WAIT: Duration = Duration::from_millis(5);
/// Graphics-lock wait at guest-visible publications (marker,
/// fence signal, event, end-of-drain flush): block briefly for
/// the lock instead of deferring. A deferral there re-reads and
/// re-lands up to a whole bounded segment (256 landings / 16 MiB)
/// on a later drain and leaves the completion invisible until
/// then; the lock is normally held only for short epoch/submit
/// critical sections, so waiting it out is far cheaper. The wait
/// stays bounded (not an unbounded `lock()`): the drain holds
/// the Factory lock across it, so a holder that itself waited on
/// the Factory lock must not deadlock behind this thread — past
/// the budget the publication defers exactly as before.
const PUBLISH_BLOCKING_WAIT: Duration = Duration::from_millis(50);
struct LandingSegment {
    ranges: Vec<(u64, u64)>,
    /// Sum of declared outputs in `ranges` (zero-output landings are
    /// not recorded), for `MAX_LANDING_SEGMENT_BYTES`.
    bytes: u64,
    /// This segment's landed copies themselves, in landing order,
    /// with the per-copy drain-stat contributions to roll back on
    /// deferral. The drain loop moves each landed `Transfer` here
    /// instead of cloning it (see `record`), so recording a landing
    /// does no `Arc` refcount churn or struct copy per copy.
    replay: Vec<LandedCopy>,
    /// `sampled_hash_check_count` at segment start; see the
    /// `same_frame_texture_landings` counter for what the delta means.
    sampled_checks_at_start: u64,
}

/// One landed copy retained for publish-deferral replay.
struct LandedCopy {
    transfer: Transfer,
    worker_jobs: usize,
    io: IoStats,
}

impl LandingSegment {
    fn new() -> Self {
        Self {
            ranges: Vec::new(),
            bytes: 0,
            replay: Vec::new(),
            sampled_checks_at_start: crate::graphics::sampled_hash_check_count(),
        }
    }

    /// Record one successful copy landing, taking ownership of its
    /// `Transfer`: its declared span for the epoch bump, plus the
    /// transfer itself (moved, never cloned — the drain loop does
    /// not reuse it after landing) and the stat contributions
    /// `completion` just counted, so a deferred publication can
    /// roll this drain's stats back and replay the copy exactly
    /// once on a later drain. Zero-output landings write nothing
    /// and need no replay: the transfer is dropped here and their
    /// completion stays counted.
    fn record(&mut self, transfer: Transfer, worker_jobs: usize, io: IoStats) {
        if transfer.output > 0 {
            self.bytes = self.bytes.saturating_add(transfer.output as u64);
            self.ranges
                .push((transfer.destination, transfer.output as u64));
            self.replay.push(LandedCopy {
                transfer,
                worker_jobs,
                io,
            });
        }
    }

    /// True once this segment reaches either retention bound (see
    /// `MAX_LANDING_SEGMENT_LANDINGS`/`_BYTES`).
    fn over_publish_bound(&self) -> bool {
        self.replay.len() >= MAX_LANDING_SEGMENT_LANDINGS
            || self.bytes >= MAX_LANDING_SEGMENT_BYTES
    }

    /// Publish now iff over the bound, otherwise keep recording.
    /// `false` is `publish`'s contended-lock result: nothing was
    /// applied or cleared, and the caller must stop the drain with
    /// the existing publish-deferral replay (bounded to this segment).
    fn auto_publish(&mut self, stats: &mut DrainStats, service: &ServicesState) -> bool {
        !self.over_publish_bound() || self.publish(stats, service)
    }

    /// Drop this segment without publishing (abort path): no epoch
    /// bump, no replay, no stat rollback (an abort drain landed
    /// nothing, so the replay log is empty by construction).
    fn discard(&mut self) {
        self.ranges.clear();
        self.bytes = 0;
        self.replay.clear();
        self.sampled_checks_at_start = crate::graphics::sampled_hash_check_count();
    }

    /// Take this segment's landed copies for deferral requeue,
    /// rolling their contributions back out of this drain's `stats`
    /// so the replay drain counts each copy once, not twice. The
    /// ranges go with them: `publish` bumped nothing for this
    /// segment, and the replay's fresh segment re-records the same
    /// spans, so each overlapping epoch is bumped exactly once, at
    /// the successful replay publication.
    fn take_replay_for_deferral(&mut self, stats: &mut DrainStats) -> Vec<Transfer> {
        let replay = std::mem::take(&mut self.replay);
        self.ranges.clear();
        self.bytes = 0;
        for landed in &replay {
            stats.completed = stats.completed.saturating_sub(1);
            stats.output_bytes = stats
                .output_bytes
                .saturating_sub(landed.transfer.output as u64);
            stats.worker_jobs = stats.worker_jobs.saturating_sub(landed.worker_jobs);
            stats.io.read_bytes = stats.io.read_bytes.saturating_sub(landed.io.read_bytes);
            stats.io.decoded_bytes = stats
                .io
                .decoded_bytes
                .saturating_sub(landed.io.decoded_bytes);
            stats.io.input_growths = stats
                .io
                .input_growths
                .saturating_sub(landed.io.input_growths);
            stats.io.read_time = stats.io.read_time.saturating_sub(landed.io.read_time);
            stats.io.decode_time = stats.io.decode_time.saturating_sub(landed.io.decode_time);
        }
        self.sampled_checks_at_start = crate::graphics::sampled_hash_check_count();
        replay.into_iter().map(|landed| landed.transfer).collect()
    }

    /// Make every landing recorded so far visible before the
    /// guest-visible publication that follows: bump overlapping
    /// guest-backed resources' epochs, release-fence all
    /// guest-memory writes of this segment, count them as published,
    /// and start a fresh segment. Runs even for an empty segment: the
    /// fence also orders any write no `record` call captured (for
    /// example a failed copy's partial write).
    ///
    /// Returns `false` without applying, counting or clearing
    /// anything when the graphics lock stays contended past the
    /// bounded wait: the ranges remain recorded for a later
    /// pass, and the caller must defer its guest-visible publication
    /// (marker, fence signal, event) — telling the guest a landing
    /// is complete while its sampled-texture epoch is still stale is
    /// the ReVIctory unseen-batch shape this segment exists to
    /// prevent. A poisoned lock is taken through `into_inner`: the
    /// epochs it guards are plain counters, and deferring forever
    /// behind an already-poisoned mutex would strand every later
    /// publication.
    ///
    /// Two waits share this body: `publish` (the short
    /// `PUBLISH_TRY_WAIT` try-spin, for bounded mid-segment
    /// publishes) and `publish_blocking` (the longer
    /// `PUBLISH_BLOCKING_WAIT`, for marker/fence/event/end-of-drain
    /// publications, where a deferral would re-read and re-land the
    /// segment and strand the completion). Both are bounded
    /// spin/yield retries — mirroring the oracle's WAIT_US spin:
    /// try, spin briefly, yield while the holder runs; yielding
    /// matters because the holder may need this very thread's core
    /// to release the lock.
    fn publish(&mut self, stats: &mut DrainStats, service: &ServicesState) -> bool {
        self.publish_within(stats, service, PUBLISH_TRY_WAIT)
    }

    /// `publish` with the blocking budget (see
    /// `PUBLISH_BLOCKING_WAIT`): used at every guest-visible
    /// publication point so a short graphics-lock hold is waited
    /// out in place instead of deferring into a replay drain.
    fn publish_blocking(&mut self, stats: &mut DrainStats, service: &ServicesState) -> bool {
        self.publish_within(stats, service, PUBLISH_BLOCKING_WAIT)
    }

    fn publish_within(
        &mut self,
        stats: &mut DrainStats,
        service: &ServicesState,
        wait: Duration,
    ) -> bool {
        if self.ranges.is_empty() {
            std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
            debug_assert!(self.replay.is_empty() && self.bytes == 0);
            self.sampled_checks_at_start = crate::graphics::sampled_hash_check_count();
            return true;
        }
        let sampled_during =
            crate::graphics::sampled_hash_check_count() > self.sampled_checks_at_start;
        let deadline = Instant::now() + wait;
        let mut graphics = loop {
            match service.graphics.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return false;
                    }
                    std::hint::spin_loop();
                    std::thread::yield_now();
                }
            }
        };
        self.bytes = 0;
        // Published: the retained landed copies are spent; keeping
        // them would re-land (and re-bump) copies a later
        // publication already saw. Iterate `ranges` in place and
        // clear it below (retaining its capacity for the next
        // segment) instead of `mem::take`-ing it into a fresh Vec:
        // no allocation under the Factory + graphics locks here.
        self.replay.clear();
        let published = self.ranges.len();
        let mut texture_landings = 0;
        for &(destination, output) in &self.ranges {
            if !graphics.note_guest_write(destination, output).is_empty() {
                texture_landings += 1;
            }
        }
        self.ranges.clear();
        drop(graphics);
        std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
        stats.landings_published += published;
        stats.texture_landings_published += texture_landings;
        if sampled_during {
            stats.same_frame_texture_landings += texture_landings;
        }
        self.sampled_checks_at_start = crate::graphics::sampled_hash_check_count();
        true
    }
}

/// Lane counts captured at drain extraction, reported on the
/// `[DS-DRAIN]` summary line. `running` is the number of commands
/// extracted into this drain (through a polled marker, or the whole
/// lane for a submit/abort drain); `held` is what remains queued on
/// this lane after extraction (behind the polled marker, untouched);
/// `unsubmitted` is what remains queued on every lane after
/// extraction, this lane's `held` plus other lanes' untouched
/// batches. Invariant: `running + unsubmitted` equals the total
/// queued across all lanes at drain entry.
#[derive(Debug, Default, PartialEq, Eq)]
struct LaneCounts {
    held: usize,
    unsubmitted: usize,
    running: usize,
}

fn lane_counts(f: &Factory, queue: u64, running: usize) -> LaneCounts {
    let held = f
        .storage_batch
        .queues
        .get(&queue)
        .map_or(0, |lane| lane.commands.len());
    let unsubmitted = f
        .storage_batch
        .queues
        .values()
        .map(|lane| lane.commands.len())
        .sum();
    LaneCounts {
        held,
        unsubmitted,
        running,
    }
}

/// Sampled `[ds-segments]` diagnostics: distinguish the three
/// freeze shapes a stalled batch can sit in — (a) held, never
/// submitted (still in the lane queue), (b) submitted to a drain
/// but its read never handed to a file worker (extracted but not
/// worker-submitted, e.g. behind a staging refusal), and (c) landed
/// but publication deferred/requeued (`landed_unpublished` replay
/// copies). Counts are aggregated from state this drain/register
/// path already holds (`Lane::commands`, `PipeItem` flags,
/// `FilePipeline`, `LandingSegment` replay log, `DrainStats`); no
/// new state is consulted on the poll path. A young poll that does
/// not drain records nothing; the sampler is touched once at drain
/// end (already under the Factory lock) and, from the register
/// enqueue path, only on an empty-to-non-empty lane transition.
const DS_SEGMENTS_FIRST_PER_STATE: u64 = 4;
const DS_SEGMENTS_PERIODIC_EVERY: u64 = 1024;
const MAX_TRACKED_DS_SEGMENT_QUEUES: usize = 256;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DsSegmentCounts {
    /// Commands still queued on this lane (not yet submitted to a
    /// drain; publish/staging requeues count here again).
    held: usize,
    /// Copies extracted into this drain whose read was not handed
    /// to a file worker (fresh `PipeItem`s at the break snapshot).
    submitted_not_handed: usize,
    /// Copies handed to file workers during this drain.
    handed_to_workers: usize,
    /// Landed copies whose publication was deferred (replay copies
    /// requeued in this drain); zero once published/discarded.
    landed_unpublished: usize,
    /// Landed copies published in this drain (`DrainStats`).
    published: usize,
    /// Completed copies in this drain/generation.
    completed: usize,
    /// Failed copies in this drain/generation.
    failed: usize,
    /// Per-queue cumulative completed copies, this drain included.
    completed_total: u64,
    /// Per-queue cumulative failed copies, this drain included.
    failed_total: u64,
    /// Drain passes observed for this queue (0 before the first).
    generation: u64,
    publish_deferred: bool,
    staging_deferred: bool,
}

/// Per-pass inputs aggregated from already-held drain state; the
/// sampler fills in `held`, generation and per-queue totals.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DsSegmentInputs {
    submitted_not_handed: usize,
    handed_to_workers: usize,
    landed_unpublished: usize,
    published: usize,
    completed: usize,
    failed: usize,
    publish_deferred: bool,
    staging_deferred: bool,
}

impl DsSegmentCounts {
    /// Coarse state-category signature for sampled emission: which
    /// segment is populated, not the magnitudes (totals change on
    /// every drain and would defeat sampling).
    fn signature(&self) -> u64 {
        let mut sig = 0u64;
        if self.held > 0 {
            sig |= 1 << 0;
        }
        if self.submitted_not_handed > 0 {
            sig |= 1 << 1;
        }
        if self.handed_to_workers > 0 {
            sig |= 1 << 2;
        }
        if self.landed_unpublished > 0 {
            sig |= 1 << 3;
        }
        if self.published > 0 {
            sig |= 1 << 4;
        }
        if self.publish_deferred {
            sig |= 1 << 5;
        }
        if self.staging_deferred {
            sig |= 1 << 6;
        }
        if self.completed > 0 {
            sig |= 1 << 7;
        }
        if self.failed > 0 {
            sig |= 1 << 8;
        }
        sig
    }
}

fn ds_segment_counts(f: &Factory, queue: u64, inputs: &DsSegmentInputs) -> DsSegmentCounts {
    DsSegmentCounts {
        held: f
            .storage_batch
            .queues
            .get(&queue)
            .map_or(0, |lane| lane.commands.len()),
        submitted_not_handed: inputs.submitted_not_handed,
        handed_to_workers: inputs.handed_to_workers,
        landed_unpublished: inputs.landed_unpublished,
        published: inputs.published,
        completed: inputs.completed,
        failed: inputs.failed,
        completed_total: 0,
        failed_total: 0,
        generation: 0,
        publish_deferred: inputs.publish_deferred,
        staging_deferred: inputs.staging_deferred,
    }
}

/// Extracted copies not yet handed to a file worker: fresh
/// `PipeItem`s (never submitted, submission not failed) remaining
/// in the drain pipeline at the snapshot point.
fn ds_submitted_not_handed(items: &VecDeque<PipeItem>) -> usize {
    items
        .iter()
        .filter(|item| {
            matches!(
                item,
                PipeItem::Copy {
                    submitted: false,
                    submit_failed: false,
                    ..
                }
            )
        })
        .count()
}

#[cfg(test)]
fn ds_handed_to_workers_in_items(items: &VecDeque<PipeItem>) -> usize {
    items
        .iter()
        .filter(|item| {
            matches!(
                item,
                PipeItem::Copy {
                    submitted: true,
                    ..
                }
            )
        })
        .count()
}

#[derive(Debug, Default)]
struct DsSegmentQueueState {
    generation: u64,
    completed_total: u64,
    failed_total: u64,
    last_signature: Option<u64>,
    episode_emitted: u64,
    last: Option<DsSegmentCounts>,
}

fn ds_segment_states() -> &'static Mutex<BTreeMap<u64, DsSegmentQueueState>> {
    static STATES: std::sync::OnceLock<Mutex<BTreeMap<u64, DsSegmentQueueState>>> =
        std::sync::OnceLock::new();
    STATES.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Drain-pass sequence for the periodic sample (lock-free).
static DS_SEGMENTS_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Record one drain pass for `queue`: bumps its generation and
/// per-queue completed/failed totals by this pass's counts, stores
/// the snapshot, and emits the sampled `[ds-segments]` line per the
/// sampler in `record_ds_segment`.
fn note_ds_segments(queue: u64, counts: DsSegmentCounts) -> DsSegmentCounts {
    record_ds_segment(queue, counts, true)
}

/// Record a register-path snapshot without bumping the generation
/// or totals (enqueue-side held state only).
fn note_ds_segments_peek(queue: u64, counts: DsSegmentCounts) -> DsSegmentCounts {
    record_ds_segment(queue, counts, false)
}

fn record_ds_segment(
    queue: u64,
    mut counts: DsSegmentCounts,
    bump_generation: bool,
) -> DsSegmentCounts {
    let seq = if bump_generation {
        DS_SEGMENTS_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    } else {
        DS_SEGMENTS_SEQ.load(std::sync::atomic::Ordering::Relaxed)
    };
    let emit = {
        let mut states = ds_segment_states().lock().expect("DS segment diagnostics");
        if !states.contains_key(&queue) && states.len() >= MAX_TRACKED_DS_SEGMENT_QUEUES {
            return counts;
        }
        let state = states.entry(queue).or_default();
        if bump_generation {
            state.generation = state.generation.saturating_add(1);
            state.completed_total = state
                .completed_total
                .saturating_add(counts.completed as u64);
            state.failed_total = state.failed_total.saturating_add(counts.failed as u64);
        }
        counts.generation = state.generation;
        counts.completed_total = state.completed_total;
        counts.failed_total = state.failed_total;
        let signature = counts.signature();
        if state.last_signature != Some(signature) {
            state.last_signature = Some(signature);
            state.episode_emitted = 0;
        }
        let periodic = seq > 0 && seq % DS_SEGMENTS_PERIODIC_EVERY == 0;
        let emit = periodic || state.episode_emitted < DS_SEGMENTS_FIRST_PER_STATE;
        if emit {
            state.episode_emitted = state.episode_emitted.saturating_add(1);
        }
        state.last = Some(counts);
        emit
    };
    if emit {
        eprintln!(
            "[ds-segments] queue={queue:#x} generation={} state={} held={} submitted_not_handed={} \
             handed_to_workers={} landed_unpublished={} published={} completed={} failed={} \
             completed_total={} failed_total={} publish_deferred={} staging_deferred={}",
            counts.generation,
            counts.signature(),
            counts.held,
            counts.submitted_not_handed,
            counts.handed_to_workers,
            counts.landed_unpublished,
            counts.published,
            counts.completed,
            counts.failed,
            counts.completed_total,
            counts.failed_total,
            counts.publish_deferred,
            counts.staging_deferred,
        );
    }
    counts
}

#[cfg(test)]
fn ds_segment_last(queue: u64) -> Option<DsSegmentCounts> {
    ds_segment_states()
        .lock()
        .expect("DS segment diagnostics")
        .get(&queue)
        .and_then(|state| state.last)
}

/// A guest still polling `PENDING` while commands sit held should be
/// visible without flooding the log: held polls are counted per queue
/// and reported at most once per `HELD_POLL_REPORT_INTERVAL` window.
const HELD_POLL_REPORT_INTERVAL: Duration = Duration::from_secs(60);
const MAX_TRACKED_HELD_QUEUES: usize = 256;

#[derive(Debug)]
struct HeldPollWindow {
    polls: u64,
    window_start: Instant,
}

impl HeldPollWindow {
    fn new(now: Instant) -> Self {
        Self {
            polls: 0,
            window_start: now,
        }
    }

    /// Counts one held poll. When the window has reached the report
    /// interval, returns the count to report and starts a fresh
    /// window at `now`; otherwise returns `None`.
    fn note(&mut self, now: Instant) -> Option<u64> {
        self.polls = self.polls.saturating_add(1);
        let elapsed = now.checked_duration_since(self.window_start)?;
        if elapsed >= HELD_POLL_REPORT_INTERVAL {
            let polls = self.polls;
            self.polls = 0;
            self.window_start = now;
            Some(polls)
        } else {
            None
        }
    }
}

/// Records a poll that found its marker missing or held while
/// commands remain queued, per holding queue, and emits one
/// `[DS-HELD-POLL]` line per queue per report interval. Tracking is
/// bounded; queues beyond the bound are simply not diagnosed.
fn note_held_poll(queue: u64, status: u64, index: usize, held_commands: usize) {
    static HELD_POLLS: std::sync::OnceLock<Mutex<BTreeMap<u64, HeldPollWindow>>> =
        std::sync::OnceLock::new();
    let windows = HELD_POLLS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let now = Instant::now();
    let reported = {
        let mut windows = windows.lock().expect("DS held-poll diagnostics");
        if !windows.contains_key(&queue) && windows.len() >= MAX_TRACKED_HELD_QUEUES {
            return;
        }
        windows
            .entry(queue)
            .or_insert_with(|| HeldPollWindow::new(now))
            .note(now)
    };
    if let Some(polls) = reported {
        eprintln!(
            "[DS-HELD-POLL] queue={queue:#x} status={status:#x} index={index} \
             held_polls={polls} held_commands={held_commands} interval_secs={}",
            HELD_POLL_REPORT_INTERVAL.as_secs()
        );
    }
}

/// One extracted command in strict queue order. The non-copy
/// variants mirror `Command` one-to-one and are only ever executed
/// by the drain loop in this order; `Copy` items may be read and
/// decoded ahead of their turn on a file worker, but their
/// guest-memory landing, staging release, completion accounting and
/// landing record all happen in this same front-to-back loop.
enum PipeItem {
    Copy {
        transfer: Transfer,
        /// Worker slot holding this copy's outstanding read, if any.
        slot: Option<usize>,
        /// Staging bytes charged for this copy (`staging_bytes` at
        /// charge time); released exactly once at flush when charged.
        staged: u64,
        charged: bool,
        submitted: bool,
        /// Submission was attempted and failed (non-file source or a
        /// disconnected worker): the copy flushes as a read failure,
        /// exactly as the former batch path reported it.
        submit_failed: bool,
    },
    SkippedFence,
    Failed {
        hr: u64,
        tag: u64,
    },
    Marker(u64, usize),
    SignalFence(u64, u64),
    SetEvent(Arc<Mutex<Waitable>>),
}

impl PipeItem {
    fn fresh_copy(transfer: Transfer) -> Self {
        Self::Copy {
            transfer,
            slot: None,
            staged: 0,
            charged: false,
            submitted: false,
            submit_failed: false,
        }
    }

    fn from_command(command: Command) -> Self {
        match command {
            Command::Copy(transfer) => Self::fresh_copy(transfer),
            Command::SkippedFence => Self::SkippedFence,
            Command::Failed { hr, tag } => Self::Failed { hr, tag },
            Command::Marker(array, entry) => Self::Marker(array, entry),
            Command::SignalFence(fence, value) => Self::SignalFence(fence, value),
            Command::SetEvent(event) => Self::SetEvent(event),
        }
    }

    fn into_command(self) -> Command {
        match self {
            Self::Copy { transfer, .. } => Command::Copy(transfer),
            Self::SkippedFence => Command::SkippedFence,
            Self::Failed { hr, tag } => Command::Failed { hr, tag },
            Self::Marker(array, entry) => Command::Marker(array, entry),
            Self::SignalFence(fence, value) => Command::SignalFence(fence, value),
            Self::SetEvent(event) => Command::SetEvent(event),
        }
    }
}

/// Locality identity of a transfer's file source for worker-slot
/// choice: the pinned source's allocation identity and its file
/// offset, or `(0, 0)` for a memory source. The identity only ever
/// steers which *free* slot a copy is handed to (see
/// `pick_locality_slot`); the copy still reads through the `Arc`
/// its transfer actually carries, so a stale or reused identity can
/// at worst pick a different free slot — never a wrong source. A
/// `FilePipeline` lives for one drain pass, and every source it
/// records stays pinned by a queued transfer for that pass.
fn transfer_source_locality(transfer: &Transfer) -> (usize, u64) {
    match &transfer.source {
        Source::File(file, offset) => (Arc::as_ptr(file) as usize, *offset),
        Source::Memory(_) => (0, 0),
    }
}

/// Choose a currently free worker slot for the next copy to hand
/// out, preferring the slot whose last handed-out copy read the
/// same pinned source nearest this copy's offset: a sequential
/// continuation (this offset is that slot's last end offset) scores
/// distance zero, and a backward or gapped read scores its
/// absolute distance. An unused slot beats a slot last used for a
/// different source, and ties keep the former first-free choice
/// (lowest slot index). A memory source (`source_id == 0`) always
/// takes the first free slot, exactly as before this gate.
///
/// This is a seek-penalty gate on slot *choice* only, not on
/// submission order: `FilePipeline::prime` still scans copies in
/// queue order, stops at the first staging refusal, and hands out
/// at most one outstanding job per slot, so the submitted prefix,
/// the channel discipline and the in-order flush at landing are
/// all unchanged. Reads themselves stay position-independent
/// `pread`s on the shared pinned source (`read_at` in
/// `host_read.rs`); grouping near-sequential same-source chunks on
/// one slot merely reuses that slot's retained scratch at its
/// warm capacity and the kernel's readahead state for that open
/// description, instead of spreading a sequential run round-robin
/// across slots and paying a cold scratch (and a far-apart offset)
/// on each. No correctness property rests on the choice.
fn pick_locality_slot(
    busy: &[bool; MAX_FILE_WORKERS],
    locality: &[Option<(usize, u64)>; MAX_FILE_WORKERS],
    worker_count: usize,
    source_id: usize,
    offset: u64,
) -> Option<usize> {
    let mut free = (0..worker_count.min(MAX_FILE_WORKERS)).filter(|&slot| !busy[slot]);
    if source_id == 0 {
        return free.next();
    }
    free.map(|slot| {
        let (tier, distance) = match locality[slot] {
            Some((id, end)) if id == source_id => (0u8, offset.abs_diff(end)),
            Some(_) => (2u8, 0),
            None => (1u8, 0),
        };
        (tier, distance, slot)
    })
    .min()
    .map(|(_, _, slot)| slot)
}

/// Read-ahead for file lanes: host reads and decompression (zlib and
/// BCPack alike) run on the existing worker slots while the drain
/// thread flushes landings and barriers in queue order. Only the
/// read/decode half is parallel; workers never touch guest memory,
/// the staging scheduler, status entries or statistics.
///
/// Invariants the ordering rests on:
///
/// - Submission happens in queue order and stops at the first fresh
///   copy whose staging charge is refused, so submitted copies are
///   always a prefix of the copies ahead of the flush front, and no
///   later copy is ever in flight behind a refused one. A fresh copy
///   reaching the flush front therefore means the most recent
///   prime-after-release already refused it against the current
///   budget; it defers (and requeues) without a redundant retry.
/// - Each slot carries at most one outstanding job, and its scratch
///   buffer is owned by the job/result until the drain collects it
///   at flush; only then does the buffer return to the pool.
/// - Which free slot a copy goes to may differ from first-free by
///   the locality gate (`pick_locality_slot`); copies are still
///   submitted strictly in queue order as a prefix of the flush
///   front, one outstanding job per slot.
/// - `in_flight` counts submitted-but-not-yet-collected copies; its
///   peak is the drain's reported `worker_batch` width.
struct FilePipeline {
    workers: FileWorkers,
    inputs: [Vec<u8>; MAX_FILE_WORKERS],
    busy: [bool; MAX_FILE_WORKERS],
    /// Per-slot locality of the last copy handed to that slot in
    /// this drain: `(source identity, end offset)`, where the
    /// identity is `transfer_source_locality`'s and the end is
    /// that copy's offset plus its input size. `None` until a
    /// file copy is handed to the slot. Heuristic input to
    /// `pick_locality_slot` only.
    slot_locality: [Option<(usize, u64)>; MAX_FILE_WORKERS],
    in_flight: usize,
    /// Copies handed to a worker in this drain (cumulative, unlike
    /// `in_flight`); reported by the `[ds-segments]` snapshot.
    handed_total: usize,
}

impl FilePipeline {
    fn new(workers: FileWorkers) -> Self {
        Self {
            workers,
            inputs: std::array::from_fn(|_| Vec::new()),
            busy: [false; MAX_FILE_WORKERS],
            slot_locality: [None; MAX_FILE_WORKERS],
            in_flight: 0,
            handed_total: 0,
        }
    }

    fn finish(self) -> FileWorkers {
        self.workers
    }

    fn free_slot(&self) -> Option<usize> {
        (0..self.workers.len()).find(|&slot| !self.busy[slot])
    }

    /// Submit `transfer` to a currently free `slot`, taking that
    /// slot's pooled scratch. Failure returns the scratch to the
    /// pool unconsumed.
    fn submit(&mut self, slot: usize, transfer: &Transfer) -> Result<(), ()> {
        let (source_id, offset) = transfer_source_locality(transfer);
        let source_end = offset.saturating_add(transfer.input as u64);
        let scratch = std::mem::take(&mut self.inputs[slot]);
        match self.workers.submit(slot, transfer, scratch) {
            Ok(()) => {
                if source_id != 0 {
                    self.slot_locality[slot] = Some((source_id, source_end));
                }
                self.busy[slot] = true;
                self.in_flight += 1;
                self.handed_total += 1;
                Ok(())
            }
            Err(returned) => {
                self.inputs[slot] = returned;
                Err(())
            }
        }
    }

    /// Collect the outstanding result of `slot`, freeing it for the
    /// next submission.
    fn wait(&mut self, slot: usize) -> Result<FileResult, u64> {
        self.busy[slot] = false;
        self.in_flight = self.in_flight.saturating_sub(1);
        self.workers.wait(slot)
    }

    /// Charge staging for, and submit, fresh copies in queue order
    /// while a worker slot is free. Barriers between copies are
    /// skipped here (their execution still waits for every earlier
    /// copy to flush) but a staging refusal or a full pool stops the
    /// scan: nothing behind the refused copy is charged or read
    /// ahead. Returns the peak in-flight count reached.
    fn prime(
        &mut self,
        f: &mut Factory,
        queue: u64,
        priority: i8,
        items: &mut VecDeque<PipeItem>,
    ) -> usize {
        let Self {
            workers,
            inputs,
            busy,
            slot_locality,
            in_flight,
            handed_total,
        } = self;
        // No completion can free a slot during this pass. Each attempted
        // copy becomes charged or failed, so visit the prefix only once.
        static GROUP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let grouped = workers.len() >= 16
            && *GROUP.get_or_init(|| std::env::var("XENORA_DS_GROUP_READS").as_deref() == Ok("1"));
        let free = workers.len() - *in_flight;
        let refill_limit = ReadGroup::refill_limit(workers.len());
        if grouped && free < refill_limit {
            if free == 0 {
                return *in_flight;
            }
            // Peek only at the first fresh run. Admission below still
            // charges every request in order and stops at the first refusal.
            let mut fresh = items.iter().skip_while(|item| {
                !matches!(item, PipeItem::Copy { charged: false, .. })
            }).peekable();
            let Some(PipeItem::Copy { transfer: first, .. }) = fresh.peek().copied() else {
                return *in_flight;
            };
            let (id, _) = transfer_source_locality(first);
            let ranges = fresh.map_while(|item| {
                let PipeItem::Copy { transfer, charged: false, .. } = item else {
                    return None;
                };
                let (source, offset) = transfer_source_locality(transfer);
                (source == id).then_some((offset, transfer.input))
            });
            if !ReadGroup::refill_ready(free, refill_limit, ranges) {
                return *in_flight;
            }
        }
        let mut pending = Vec::new();
        let mut segment = 0usize;
        for item in items.iter_mut() {
            if *in_flight == workers.len() {
                break;
            }
            let PipeItem::Copy {
                transfer,
                slot: item_slot,
                staged,
                charged,
                submitted,
                submit_failed,
            } = item
            else {
                segment += 1;
                continue;
            };
            if *charged || *submitted || *submit_failed {
                segment += 1;
                continue;
            }
            let (source_id, offset) = transfer_source_locality(transfer);
            let Some(slot) =
                pick_locality_slot(busy, slot_locality, workers.len(), source_id, offset)
            else {
                break;
            };
            let source_end = offset.saturating_add(transfer.input as u64);
            let staged_bytes = transfer.staging_bytes();
            if !f.storage_batch.try_reserve_staging(
                queue,
                priority,
                staged_bytes,
                transfer.clock_size(),
            ) {
                // Stop at the refused copy: it stays fresh at the
                // frontier and defers at flush; copies behind it are
                // neither charged nor read ahead of it.
                break;
            }
            *staged = staged_bytes;
            *charged = true;
            // A lone slot cannot form a group. Sparse runs frequently
            // refill one slot at a time; skip allocating a pending list.
            if grouped && free > 1 {
                busy[slot] = true;
                *in_flight += 1;
                pending.push((segment, slot, &*transfer, item_slot, submitted, submit_failed));
                continue;
            }
            let scratch = std::mem::take(&mut inputs[slot]);
            match workers.submit(slot, transfer, scratch) {
                Ok(()) => {
                    if source_id != 0 {
                        slot_locality[slot] = Some((source_id, source_end));
                    }
                    *item_slot = Some(slot);
                    *submitted = true;
                    busy[slot] = true;
                    *in_flight += 1;
                    *handed_total += 1;
                }
                Err(returned) => {
                    inputs[slot] = returned;
                    *submit_failed = true;
                    if grouped {
                        // The single-slot batch exhausted its admission
                        // window even though dispatch failed.
                        break;
                    }
                }
            }
        }
        let mut rest = pending.as_mut_slice();
        while !rest.is_empty() {
            let (segment, _, first, ..) = rest[0];
            let (id, start) = transfer_source_locality(first);
            let mut end = start.saturating_add(first.input as u64);
            let mut count = 1;
            if matches!(&first.source, Source::File(file, _) if file.is_host_stream()) {
                for &(next_segment, _, next, ..) in &rest[1..] {
                    let (next_id, offset) = transfer_source_locality(next);
                    if next_segment != segment || id != next_id { break; }
                    let Some(limit) = ReadGroup::extend(start, end, offset, next.input) else { break };
                    end = limit;
                    count += 1;
                }
            }
            let group = (count > 1).then(|| Arc::new(ReadGroup {
                start,
                len: (end - start) as usize,
                data: std::sync::OnceLock::new(),
            }));
            let (batch, remaining) = rest.split_at_mut(count);
            rest = remaining;
            for (_, slot, transfer, item_slot, submitted, failed) in batch {
                let slot = *slot;
                let scratch = std::mem::take(&mut inputs[slot]);
                match workers.submit_group(slot, transfer, scratch, group.clone()) {
                    Ok(()) => {
                        let (_, offset) = transfer_source_locality(transfer);
                        if id != 0 {
                            slot_locality[slot] = Some((id, offset.saturating_add(transfer.input as u64)));
                        }
                        **item_slot = Some(slot);
                        **submitted = true;
                        *handed_total += 1;
                    }
                    Err(returned) => {
                        inputs[slot] = returned;
                        busy[slot] = false;
                        *in_flight -= 1;
                        **failed = true;
                    }
                }
            }
        }
        *in_flight
    }
}

/// Extraction scope for one drain pass over a lane: how much of the
/// FIFO this pass takes. Everything extracted still executes
/// strictly front-to-back inside the pass; the scope only decides
/// where the pass stops, never reorders.
enum DrainScope {
    /// The whole lane (Submit, timed/full-queue release, abort).
    All,
    /// Through (and including) one status marker; the suffix behind
    /// it stays queued (poll breaker).
    Through(u64, usize),
    /// Segregated plain execution (half-full auto-submit): plain
    /// copies anywhere in the lane execute; held PAGE_DESTINATION
    /// copies and every publication behind the first held copy
    /// (markers, fence signals, events, failures) stay queued in
    /// their original relative order. Statuses therefore flush
    /// only in order — a status behind a held read still waits —
    /// while plain reads behind a held copy are not frozen by it.
    PlainSegregated,
}

/// Staging head-of-line bypass: when the lane-front copy is refused
/// its staging charge, scan a bounded window behind it for a fresh
/// copy that fits now (zero-staging copies always fit) and execute
/// that one inline, ahead of the refused winner. Returns true when
/// a bypass copy ran (the refused front stays queued at the head
/// and is retried next iteration, bounded by the caller's
/// MAX_HOL_BYPASS budget). The bypassed copy's landing is recorded
/// and published exactly like a front copy's; its completion folds
/// into the same in-order `hr` a marker behind the whole segment
/// will report, so no status completes past work that has not run
/// except the bypassed-ahead landing itself (the oracle's HoL
/// trade-off, bounded).
fn execute_staging_bypass(
    f: &mut Factory,
    m: &mut GuestMemory,
    queue: u64,
    priority: i8,
    items: &mut VecDeque<PipeItem>,
    stats: &mut DrainStats,
    landings: &mut LandingSegment,
    hr: &mut u64,
) -> bool {
    let staged_now = f.storage_batch.staging_staged();
    let budget = f.storage_batch.staging_budget();
    let fits = |transfer: &Transfer| {
        let bytes = transfer.staging_bytes();
        bytes == 0 || staged_now == 0 || staged_now.saturating_add(bytes) <= budget
    };
    let position = items.iter().take(8).position(|item| {
        matches!(item, PipeItem::Copy { transfer, charged: false, submitted: false, submit_failed: false, .. } if fits(transfer))
    });
    let Some(position) = position else {
        return false;
    };
    let Some(PipeItem::Copy { transfer, .. }) = items.remove(position) else {
        return false;
    };
    let staged_bytes = transfer.staging_bytes();
    if !f
        .storage_batch
        .try_reserve_staging(queue, priority, staged_bytes, transfer.clock_size())
    {
        items.insert(position, PipeItem::fresh_copy(transfer));
        return false;
    }
    let mut input = Vec::new();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if transfer.page_destination || range_free(f, transfer.destination, transfer.output as u64)
        {
            transfer.execute(m, &mut input)
        } else {
            Err(CIV_INVALIDARG)
        }
    }))
    .unwrap_or(Err(FAIL));
    let landed = result.is_ok();
    stats.completion(queue, &transfer, result, hr);
    if landed {
        landings.record(transfer, 0, IoStats::default());
    }
    f.storage_batch.release_staging(queue, staged_bytes);
    true
}

// `os_signpost` (Instruments) interval for one drain pass, following
// the generated-id pattern in `crates/metal/src/archive.rs`
// (`SignpostInterval`) and the no-argument emit form in
// `scheduler.rs`: the process-lifetime log handle (category
// `DynamicTracing`, so `os_signpost_enabled` is true only while a
// performance tool records) is created once via a `OnceLock`, `begin`
// is the single enablement check per interval (one
// `os_signpost_enabled` call, then id generation only when enabled),
// and `Drop` emits END with the stored id so every exit path (`?`,
// early return, unwind) closes the interval. When Instruments is off
// the cost is the `OnceLock` load plus that one check — no id
// generation and no emit. Ids are generated (not exclusive) because
// drains run on more than one thread (guest thread and the held-page
// watchdog). The interval is plain: the no-argument emit form both
// existing patterns use carries no format arguments, so a queue-id
// argument would need packed `os_log` format-buffer encoding; queue
// correlation is already on the `[DS-DRAIN]`/`[ds-segments]` lines.
// Targets without the macOS signpost ABI get a no-op of the same shape.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[used]
static DS_DRAIN_SIGNPOST_DSO: u8 = 0;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    fn _os_log_create(
        dso: *mut std::ffi::c_void,
        subsystem: *const std::ffi::c_char,
        category: *const std::ffi::c_char,
    ) -> *mut std::ffi::c_void;
    fn os_signpost_enabled(log: *mut std::ffi::c_void) -> bool;
    fn os_signpost_id_generate(log: *mut std::ffi::c_void) -> u64;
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
const DS_DRAIN_SIGNPOST_INTERVAL_BEGIN: u8 = 1;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const DS_DRAIN_SIGNPOST_INTERVAL_END: u8 = 2;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn ds_drain_signpost_log() -> *mut std::ffi::c_void {
    // Stored as an address: raw pointers are neither `Send` nor `Sync`
    // for the `OnceLock`, while `os_log_t` handles are thread-safe and
    // this one is process-lifetime.
    static LOG: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LOG.get_or_init(|| unsafe {
        _os_log_create(
            &raw const DS_DRAIN_SIGNPOST_DSO as *mut std::ffi::c_void,
            c"org.xenora.app".as_ptr(),
            c"DynamicTracing".as_ptr(),
        ) as usize
    }) as *mut std::ffi::c_void
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn ds_drain_signpost_emit(signpost_type: u8, signpost_id: u64, name: &std::ffi::CStr) {
    // SAFETY: the log handle is process-lifetime and never null in
    // practice (checked by the begin path that generates ids), `name`
    // is a `&'static CStr`, and the empty format carries no arguments.
    // The buffer replicates the SDK macro's no-argument form exactly:
    // `__builtin_os_log_format_buffer_size("")` is 2 and the packed
    // bytes for an empty format are `00 00`, so a zeroed buffer passed
    // with size 2 matches `OS_LOG_CALL_WITH_FORMAT_NAME`. (A null
    // buffer with size 0 traps inside libsystem even while signposts
    // are enabled; the zeroed 2-byte form survives in both states.)
    let mut buf = [0u64; 1];
    unsafe {
        _os_signpost_emit_with_name_impl(
            &raw const DS_DRAIN_SIGNPOST_DSO as *mut std::ffi::c_void,
            ds_drain_signpost_log(),
            signpost_type,
            signpost_id,
            name.as_ptr(),
            c"".as_ptr(),
            buf.as_mut_ptr().cast::<u8>(),
            2,
        );
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn ds_drain_signpost_emit(_signpost_type: u8, _signpost_id: u64, _name: &std::ffi::CStr) {}

/// Begin one `ds_drain` interval; returns the generated signpost id,
/// or 0 (`OS_SIGNPOST_ID_NULL`, also what id generation returns while
/// disabled) for an inactive interval.
fn ds_drain_signpost_begin() -> u64 {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let log = ds_drain_signpost_log();
        // SAFETY: `log` is the process-lifetime handle from the cache above.
        let id = unsafe {
            if log.is_null() || !os_signpost_enabled(log) {
                0
            } else {
                os_signpost_id_generate(log)
            }
        };
        if id != 0 {
            ds_drain_signpost_emit(DS_DRAIN_SIGNPOST_INTERVAL_BEGIN, id, c"ds_drain");
        }
        id
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        0
    }
}

/// RAII `ds_drain` signpost interval over one `drain_lane_scoped`
/// pass; inactive (`id == 0`) unless signposts were enabled at begin.
struct DsDrainSignpost {
    id: u64,
}

impl DsDrainSignpost {
    fn begin() -> Self {
        Self {
            id: ds_drain_signpost_begin(),
        }
    }
}

impl Drop for DsDrainSignpost {
    fn drop(&mut self) {
        if self.id != 0 {
            ds_drain_signpost_emit(DS_DRAIN_SIGNPOST_INTERVAL_END, self.id, c"ds_drain");
        }
    }
}

fn drain_lane(
    f: &mut Factory,
    m: &mut GuestMemory,
    p: u64,
    abort: bool,
    service: &ServicesState,
    through: Option<(u64, usize)>,
) -> Result<usize, ExitReason> {
    let scope = match through {
        None => DrainScope::All,
        Some((status, index)) => DrainScope::Through(status, index),
    };
    drain_lane_scoped(f, m, p, abort, service, scope)
}

/// Half-full auto-submit: execute the lane's plain reads,
/// segregating held page reads and the publications behind them
/// (see `DrainScope::PlainSegregated`). Returns how many extracted
/// (plain) commands completed published.
fn drain_plain_prefix(
    f: &mut Factory,
    m: &mut GuestMemory,
    p: u64,
    service: &ServicesState,
) -> Result<usize, ExitReason> {
    drain_lane_scoped(f, m, p, false, service, DrainScope::PlainSegregated)
}

fn drain_lane_scoped(
    f: &mut Factory,
    m: &mut GuestMemory,
    p: u64,
    abort: bool,
    service: &ServicesState,
    scope: DrainScope,
) -> Result<usize, ExitReason> {
    // One Instruments interval per drain pass; RAII drops it on
    // every return path below. No-op when signposts are disabled.
    let _ds_drain_signpost = DsDrainSignpost::begin();
    let (file_lane, priority, cmds) = {
        let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
        let file_lane = !lane.memory_source;
        let priority = lane.priority;
        let cmds = match scope {
            DrainScope::All => {
                let cmds = std::mem::take(&mut lane.commands);
                lane.bytes = 0;
                cmds
            }
            DrainScope::PlainSegregated => {
                // Partition the FIFO structurally: plain copies run
                // (wherever they stand); held copies and every
                // publication/failure behind the first held copy
                // stay queued in original relative order. The held
                // queue is left in the lane before the pass runs,
                // so the existing deferral requeues (staging /
                // publish) land ahead of it and nothing behind a
                // held read is ever dropped.
                let all = std::mem::take(&mut lane.commands);
                let mut run: VecDeque<Command> = VecDeque::new();
                let mut held_queue: VecDeque<Command> = VecDeque::new();
                let mut blocked = false;
                for command in all {
                    let held = matches!(&command, Command::Copy(t) if t.is_held_page());
                    if held {
                        blocked = true;
                    }
                    match command {
                        Command::Copy(t) if !held => run.push_back(Command::Copy(t)),
                        _ if blocked => held_queue.push_back(command),
                        other => run.push_back(other),
                    }
                }
                let held_copies = held_queue
                    .iter()
                    .filter(|command| matches!(command, Command::Copy(_)))
                    .count();
                lane.bytes = held_copies * PENDING_REQUEST_BYTES;
                lane.commands = held_queue;
                run
            }
            DrainScope::Through(status, index) => {
                // Stop after the polled marker: every earlier command on
                // this queue runs first, in order, so the marker can never
                // complete past a failed or still-held earlier request,
                // and later commands stay queued behind it.
                let Some(position) = lane.commands.iter().position(|command| {
                    matches!(command, Command::Marker(array, entry)
                        if *array == status && *entry == index)
                }) else {
                    return Ok(0);
                };
                // Pre-sized: one allocation for the extracted
                // prefix instead of growth during collect.
                let mut prefix: VecDeque<Command> = VecDeque::with_capacity(position + 1);
                prefix.extend(lane.commands.drain(..=position));
                let copies = prefix
                    .iter()
                    .filter(|command| matches!(command, Command::Copy(_)))
                    .count();
                lane.bytes = lane.bytes.saturating_sub(copies * PENDING_REQUEST_BYTES);
                prefix
            }
        };
        (file_lane, priority, cmds)
    };
    let counts = lane_counts(f, p, cmds.len());
    let executed = cmds.len();
    // First-submit latch for the staging-size gate (clause (b) of
    // `State::note_guest_submit`): a non-abort pass handing queued
    // commands to execution is a submit in effect, even when no
    // explicit QueueSubmit preceded it. Abort passes cancel
    // unexecuted work and extract nothing for execution.
    if !abort && executed > 0 {
        f.storage_batch.note_guest_submit();
    }
    let mut hr = std::mem::take(
        &mut f
            .storage_batch
            .queues
            .get_mut(&p)
            .ok_or(LIMIT)?
            .first_failure,
    );
    let mut input = Vec::new();
    let mut stats = DrainStats::default();
    let mut landings = LandingSegment::new();
    let start = Instant::now();
    // A staging refusal at a lane front stops this drain with the
    // refused copy (and everything behind it) still queued; see the
    // requeue after the loop. Nothing is dropped or completed past it.
    let mut staging_deferred = false;
    // Staging head-of-line bypasses granted in this drain (bounded
    // by MAX_HOL_BYPASS per refusal episode; reset whenever the
    // lane-front copy itself runs).
    let mut hol_bypasses = 0usize;
    // A failed landing publication (`publish` returned false: the
    // graphics lock stayed contended past its bounded wait) stops
    // this drain before the publication that needed it; see the
    // replay requeue after the loop. Never set on an abort drain.
    let mut publish_deferred = false;
    // File-worker read-ahead (see `FilePipeline`): only non-abort file
    // lanes run copies on workers. The pool is taken out of the
    // factory for this drain so submitting and collecting slots never
    // borrows the factory across guest writes; it is restored before
    // any return below. Memory-source, inline and abort drains keep
    // the deterministic sequential path underneath.
    let mut pipeline: Option<FilePipeline> = None;
    if !abort && file_lane {
        if let Some(workers) = f.storage_batch.workers.take() {
            if workers.is_empty() {
                f.storage_batch.workers = Some(workers);
            } else {
                pipeline = Some(FilePipeline::new(workers));
            }
        }
    }
    let mut items: VecDeque<PipeItem> = cmds.into_iter().map(PipeItem::from_command).collect();
    if items.len() >= 256 && std::env::var_os("XENORA_DS_LOCALITY").is_some() {
        let mut previous = None;
        let mut reads = 0usize;
        let mut adjacent = 0usize;
        let mut nearby = 0usize;
        for item in &items {
            let PipeItem::Copy { transfer, .. } = item else {
                previous = None;
                continue;
            };
            let (source, offset) = transfer_source_locality(transfer);
            if source == 0 {
                previous = None;
                continue;
            }
            reads += 1;
            if let Some((id, end)) = previous && source == id {
                adjacent += usize::from(offset == end);
                nearby += usize::from(offset.abs_diff(end) <= 4096);
            }
            previous = offset.checked_add(transfer.input as u64).map(|end| (source, end));
        }
        eprintln!("[ds-locality] queue={p:#x} reads={reads} adjacent={adjacent} within_4k={nearby}");
    }
    if let Some(pipe) = pipeline.as_mut() {
        let peak = pipe.prime(f, p, priority, &mut items);
        stats.widest_batch = stats.widest_batch.max(peak);
    }
    'drain: while let Some(item) = items.pop_front() {
        match item {
            PipeItem::SkippedFence => stats.fence_failed += 1,
            PipeItem::Failed { hr: failure, .. } if !abort => {
                stats.failed += 1;
                if hr == 0 {
                    hr = failure;
                }
            }
            PipeItem::Failed { .. } => stats.cancelled += 1,
            PipeItem::Copy { .. } if abort => stats.cancelled += 1,
            PipeItem::Copy {
                transfer,
                slot,
                staged,
                charged,
                submitted,
                submit_failed,
            } => {
                // Staging-budget gate (larp streaming-pool model):
                // charge this copy's staging before it runs, release
                // exactly once when it finishes, on every path. On the
                // worker path the charge happens in `FilePipeline::prime`
                // in queue order, ahead of the copy's turn; a refusal
                // never drops the copy and never completes past it: the
                // front copy is deferred (requeued after the loop,
                // status stays PENDING) and retried on the next
                // submit/auto-drain for staging held outside this drain.
                // See `staging_starved_retry_count`.
                if let Some(pipe) = pipeline.as_mut() {
                    if !charged {
                        // Fresh at the flush front: the last
                        // prime-after-release already refused this
                        // copy's charge against the current budget, and
                        // submission stops at refusals, so no read is
                        // in flight behind it. Bounded HoL bypass
                        // first: a fitting/zero-staging copy behind
                        // the refused front may run ahead of it.
                        items.push_front(PipeItem::Copy {
                            transfer,
                            slot,
                            staged,
                            charged,
                            submitted,
                            submit_failed,
                        });
                        if hol_bypasses < MAX_HOL_BYPASS
                            && execute_staging_bypass(
                                f,
                                m,
                                p,
                                priority,
                                &mut items,
                                &mut stats,
                                &mut landings,
                                &mut hr,
                            )
                        {
                            hol_bypasses += 1;
                            if !landings.auto_publish(&mut stats, service) {
                                publish_deferred = true;
                                break 'drain;
                            }
                            continue 'drain;
                        }
                        staging_deferred = true;
                        break;
                    }
                    let waited = if submit_failed {
                        Err(FAIL)
                    } else {
                        debug_assert!(submitted);
                        let worker_slot = slot.expect("submitted copy carries its slot");
                        pipe.wait(worker_slot)
                    };
                    let mut returned_scratch: Option<Vec<u8>> = None;
                    let mut landed_io = IoStats::default();
                    let mut landed_worker_jobs = 0;
                    let result = match waited {
                        Err(code) => Err(code),
                        Ok(prepared) => {
                            stats.worker_jobs += 1;
                            landed_worker_jobs = 1;
                            let FileResult { scratch, data, io } = prepared;
                            landed_io = io;
                            stats.io.add(io);
                            // Retain the buffer even when the read,
                            // decode or guest write fails.
                            let landing =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    let data = data?;
                                    if !transfer.page_destination
                                        && !range_free(
                                            f,
                                            transfer.destination,
                                            transfer.output as u64,
                                        )
                                    {
                                        return Err(CIV_INVALIDARG);
                                    }
                                    let bytes = match &data {
                                        FileData::Plain => scratch.as_slice(),
                                        FileData::Grouped(group, range) => group.data.get()
                                            .and_then(Option::as_ref)
                                            .and_then(|bytes| bytes.get(range.clone()))
                                            .ok_or(FAIL)?,
                                        FileData::Decoded(bytes) => bytes.as_slice(),
                                    };
                                    transfer.land(m, bytes)
                                }))
                                .unwrap_or(Err(FAIL));
                            returned_scratch = Some(scratch);
                            landing
                        }
                    };
                    hol_bypasses = 0;
                    let landed = result.is_ok();
                    stats.completion(p, &transfer, result, &mut hr);
                    if landed {
                        landings.record(transfer, landed_worker_jobs, landed_io);
                    }
                    if let (Some(worker_slot), Some(buf)) = (slot, returned_scratch) {
                        pipe.inputs[worker_slot] = buf;
                    }
                    f.storage_batch.release_staging(p, staged);
                    // Bound segment retention (see `LandingSegment`):
                    // an over-bound segment publishes its epochs and
                    // drops its replay clones now; contention defers
                    // this bounded segment whole, before priming more
                    // read-ahead behind it.
                    if !landings.auto_publish(&mut stats, service) {
                        publish_deferred = true;
                        break 'drain;
                    }
                    // The freed charge and collected slot may admit
                    // the next fresh copies — behind whatever barriers
                    // queued next — while this drain proceeds to them.
                    let peak = pipe.prime(f, p, priority, &mut items);
                    stats.widest_batch = stats.widest_batch.max(peak);
                } else {
                    let staged_bytes = transfer.staging_bytes();
                    if !f.storage_batch.try_reserve_staging(
                        p,
                        priority,
                        staged_bytes,
                        transfer.clock_size(),
                    ) {
                        items.push_front(PipeItem::Copy {
                            transfer,
                            slot,
                            staged,
                            charged,
                            submitted,
                            submit_failed,
                        });
                        if hol_bypasses < MAX_HOL_BYPASS
                            && execute_staging_bypass(
                                f,
                                m,
                                p,
                                priority,
                                &mut items,
                                &mut stats,
                                &mut landings,
                                &mut hr,
                            )
                        {
                            hol_bypasses += 1;
                            if !landings.auto_publish(&mut stats, service) {
                                publish_deferred = true;
                                break 'drain;
                            }
                            continue 'drain;
                        }
                        staging_deferred = true;
                        break;
                    }
                    // A panicking execute (worker-side decode or
                    // landing faults included) completes this copy
                    // with E_FAIL through its marker — staging is
                    // released below exactly once and in-order
                    // flush continues; a dead copy must never strand
                    // every later status.
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if transfer.page_destination
                            || range_free(f, transfer.destination, transfer.output as u64)
                        {
                            transfer.execute(m, &mut input)
                        } else {
                            Err(CIV_INVALIDARG)
                        }
                    }))
                    .unwrap_or(Err(FAIL));
                    hol_bypasses = 0;
                    let landed = result.is_ok();
                    stats.completion(p, &transfer, result, &mut hr);
                    if landed {
                        landings.record(transfer, 0, IoStats::default());
                    }
                    f.storage_batch.release_staging(p, staged_bytes);
                    if !landings.auto_publish(&mut stats, service) {
                        publish_deferred = true;
                        break 'drain;
                    }
                }
            }
            PipeItem::Marker(a, i) => {
                // Every copy queued before this marker has already been
                // written to guest memory above; fence those landings
                // before the status entry stops reporting PENDING.
                // Blocking publish: wait out a short graphics hold
                // here instead of deferring into a segment replay.
                if landings.publish_blocking(&mut stats, service) {
                    marker(f, m, a, i, if abort { ABORT } else { hr });
                    hr = 0;
                } else if abort {
                    // Abort drops the segment without publishing: no
                    // epoch bump, no replay; the marker still reports
                    // ABORT in its turn below (existing semantics).
                    landings.discard();
                    marker(f, m, a, i, ABORT);
                    hr = 0;
                } else {
                    // Defer: the entry stays PENDING, `hr` is preserved
                    // in the lane's first_failure below, and the replay
                    // requeue after the loop puts this marker back
                    // behind the segment's landed copies.
                    items.push_front(PipeItem::Marker(a, i));
                    publish_deferred = true;
                    break 'drain;
                }
            }
            PipeItem::SignalFence(fence, value) => {
                // In-order fence signal: every copy queued before this
                // command has already run in this drain. A failed copy
                // does not suppress the signal (the status entry, not
                // the fence, reports the copy failure), and a failed
                // signal never poisons a status entry. On abort the
                // signal is dropped and only the retained reference
                // is released, so close/release cannot leak it.
                match f.d3d_fence.clone() {
                    Some(handlers) => {
                        if abort {
                            let _ = handlers.release_ref(fence, m);
                        } else if landings.publish_blocking(&mut stats, service) {
                            // Landings queued before this signal must be
                            // visible to any waiter the signal releases.
                            match handlers.signal(fence, value, m) {
                                Ok(0) => {
                                    stats.fence_signaled += 1;
                                    if ds_trace_enabled() && ds_trace_budget() {
                                        eprintln!("[DS-FENCE-SIGNAL] queue={p:#x} fence={fence:#x} value={value}");
                                    }
                                }
                                Ok(signal_hr) => {
                                    stats.fence_failed += 1;
                                    eprintln!(
                                        "[DS-FENCE-FAIL] queue={p:#x} fence={fence:#x} value={value} hr={signal_hr:#x}"
                                    );
                                }
                                Err(error) => {
                                    stats.fence_failed += 1;
                                    eprintln!(
                                        "[DS-FENCE-FAIL] queue={p:#x} fence={fence:#x} value={value} fault={error:?}"
                                    );
                                }
                            }
                            let _ = handlers.release_ref(fence, m);
                        } else {
                            // Defer: no signal, and the fence reference
                            // the queued command holds stays held by
                            // the requeued command (released only when
                            // a later drain signals it or aborts it),
                            // so close/release cannot leak it.
                            items.push_front(PipeItem::SignalFence(fence, value));
                            publish_deferred = true;
                            break 'drain;
                        }
                    }
                    None => {
                        stats.fence_failed += 1;
                        if ds_trace_enabled() && ds_trace_budget() {
                            eprintln!("[DS-FENCE-SIGNAL] queue={p:#x} fence={fence:#x} value={value} result=no-handlers");
                        }
                    }
                }
            }
            PipeItem::SetEvent(event) if !abort => {
                if std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|v| v == "1") {
                    eprintln!("[event-trace] DS drain signal queue={p:#x} event_ptr={event:p}");
                }
                // Landings queued before this event must be visible to
                // any thread the event wakes.
                if !landings.publish_blocking(&mut stats, service) {
                    items.push_front(PipeItem::SetEvent(event));
                    publish_deferred = true;
                    break 'drain;
                }
                let event_ptr = Arc::as_ptr(&event);
                let mut event = event.lock().expect("guest waitable state");
                let Waitable::Event { signaled, .. } = &mut *event else {
                    unreachable!("only validated events can be enqueued");
                };
                *signaled = true;
                drop(event);
                service.hooks.signal();
                service.hooks.bump_wake_generation();
                if ds_trace_enabled() {
                    eprintln!("[DS-EVENT-SIGNAL] queue={p:#x} event_ptr={event_ptr:p}");
                }
            }
            // Abort path (Close / final Release): the copies ahead
            // of this event are cancelled unlanded and their status
            // (if any) reports ABORT, and the event marker is
            // discarded without signaling — closing a queue discards
            // unsubmitted event markers without signaling them
            // (docs/runtime/directstorage.md), so the abort is
            // observed through the status entry, never through a
            // spurious event signal. (Staging/publish deferrals
            // never drop this command: the requeue paths above put
            // it back at the lane head for the next drain.)
            PipeItem::SetEvent(_event) => {
                landings.discard();
            }
        }
    }
    // `[ds-segments]` break snapshot, taken before the publish-
    // deferral cleanup below resets outstanding copies to fresh:
    // copies still in the pipeline that were never handed to a
    // worker, and every copy handed to one during this drain.
    let segment_submitted_not_handed = ds_submitted_not_handed(&items);
    let segment_handed_to_workers = pipeline.as_ref().map_or(0, |pipe| pipe.handed_total);
    // Publish deferral may stop the drain with read-ahead jobs still
    // outstanding on copies queued behind the publication (`prime`
    // submits across barriers). Collect each such result here and
    // discard its bytes unlanded, release its staging charge exactly
    // once, and reset the copy fresh for requeue: the slot channel is
    // drained (no result can be misattributed to a later transfer
    // submitted on the restored pool) and the replay re-reads the
    // pinned source.
    // Copies already flushed ahead of the publication were collected
    // at their turn. The staging-deferral path needs none of this:
    // submission stops at the refused copy, so nothing is outstanding.
    if publish_deferred {
        if let Some(pipe) = pipeline.as_mut() {
            let mut outstanding = Vec::new();
            let mut charged_bytes = Vec::new();
            for item in &items {
                if let PipeItem::Copy {
                    slot,
                    staged,
                    charged,
                    submitted,
                    submit_failed,
                    ..
                } = item
                {
                    if *charged {
                        charged_bytes.push(*staged);
                        if *submitted && !*submit_failed {
                            outstanding.push(slot.expect("submitted copy carries its slot"));
                        }
                    }
                }
            }
            for worker_slot in outstanding {
                if let Ok(result) = pipe.wait(worker_slot) {
                    pipe.inputs[worker_slot] = result.scratch;
                }
            }
            for staged in charged_bytes {
                f.storage_batch.release_staging(p, staged);
            }
            for item in &mut items {
                if let PipeItem::Copy {
                    slot,
                    staged,
                    charged,
                    submitted,
                    submit_failed,
                    ..
                } = item
                {
                    *slot = None;
                    *staged = 0;
                    *charged = false;
                    *submitted = false;
                    *submit_failed = false;
                }
            }
        }
    }
    // Restore the worker pool before any `?` below can return. On the
    // staging-deferral path no read is outstanding (submission stops
    // at the refused copy); on the publish-deferral path the cleanup
    // above collected every outstanding read, so the pool is idle here.
    if let Some(pipe) = pipeline.take() {
        f.storage_batch.workers = Some(pipe.finish());
    }
    // Landings with no following marker/fence/event in this drain (or
    // before a staging-deferred front copy) flush here, so their
    // epochs and release fence precede the Factory mutex release when
    // this drain returns; the deferred copy itself was not recorded.
    // Skipped after a mid-drain publish deferral: a second attempt
    // here could succeed, but the replay it would then duplicate
    // would bump the same epochs again — the deferred segment is
    // replayed whole instead. On abort the segment is dropped.
    if !publish_deferred && !landings.publish_blocking(&mut stats, service) {
        if abort {
            landings.discard();
        } else {
            publish_deferred = true;
        }
    }
    // Staging deferral: put the refused front copy and everything
    // behind it back at the head of the lane, ahead of whatever the
    // extraction left queued (the through-marker suffix), restoring
    // their byte accounting. Their status entries were never reached,
    // so they stay PENDING and the queued reads retry on the next
    // submit/auto-drain once staging frees — never dropped.
    // Publish deferral: take the segment's landed copies out of this
    // drain's stats (they replay and count once, on the replay drain)
    // and requeue them ahead of the unexecuted publication and
    // everything behind it. Extraction already removed their byte
    // accounting (a full take zeroed the lane; a through-marker
    // prefix subtracted them), so restoring adds exactly the
    // requeued copies back. They are ordinary `Copy` commands in the
    // lane queue, so a QueueCancel by tag removes replay copies (and
    // subtracts their bytes) exactly like never-landed ones, and an
    // abort drain cancels them unlanded behind an ABORT marker.
    let replay = if publish_deferred {
        landings.take_replay_for_deferral(&mut stats)
    } else {
        Vec::new()
    };
    let replay_copies = replay.len();
    let mut processed = executed;
    if staging_deferred || publish_deferred {
        processed = executed.saturating_sub(items.len() + replay_copies);
        let copies = items
            .iter()
            .filter(|item| matches!(item, PipeItem::Copy { .. }))
            .count()
            + replay_copies;
        let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
        lane.bytes = lane.bytes.saturating_add(copies * PENDING_REQUEST_BYTES);
        // Remaining items hold no live charge (submission stops at a
        // staging-refused copy; the publish cleanup above released
        // and reset every charged copy), so converting back drops
        // no live charge and forgets no worker slot.
        let mut restored: VecDeque<Command> = replay.into_iter().map(Command::Copy).collect();
        restored.extend(items.into_iter().map(PipeItem::into_command));
        let mut held = std::mem::take(&mut lane.commands);
        restored.append(&mut held);
        lane.commands = restored;
        let deferred_commands = lane.commands.len();
        if staging_deferred {
            eprintln!(
                "[DS-STAGING] queue={p:#x} deferred_commands={deferred_commands} budget={} staged={} starved={} \
                 starved_retries={} retry_on=next_submit_or_release",
                f.storage_batch.staging_budget(),
                f.storage_batch.staging_staged(),
                f.storage_batch.staging_starved_count(),
                f.storage_batch.staging_starved_retry_count(),
            );
        }
        if publish_deferred {
            eprintln!(
                "[DS-PUBLISH-DEFER] queue={p:#x} replay_copies={replay_copies} \
                 deferred_commands={deferred_commands} retry_on=next_submit_poll_or_release"
            );
        }
    }
    // Always-on slow-drain witness (bounded: one line per drain, only
    // past the threshold): a drain that ran long says whether it made
    // progress (completed/failed counts) or ended deferred, which the
    // trace-gated `[DS-DRAIN]` line below cannot say when tracing is
    // off. The elapsed clock is shared with that line.
    let elapsed = start.elapsed();
    if elapsed >= Duration::from_secs(1) {
        eprintln!(
            "[DS-SLOW-DRAIN] queue={p:#x} elapsed_ms={} completed={} failed={} cancelled={} \
             fence_signaled={} fence_failed={} output_bytes={} replay_copies={replay_copies} \
             staging_deferred={staging_deferred} publish_deferred={publish_deferred} \
             lane_held={} lane_unsubmitted={} lane_running={} worker_batch={} \
             worker_read_bytes={} summed_worker_read_ms={} summed_worker_decode_ms={}",
            elapsed.as_millis(),
            stats.completed,
            stats.failed,
            stats.cancelled,
            stats.fence_signaled,
            stats.fence_failed,
            stats.output_bytes,
            counts.held,
            counts.unsubmitted,
            counts.running,
            stats.widest_batch,
            stats.io.read_bytes,
            stats.io.read_time.as_millis(),
            stats.io.decode_time.as_millis(),
        );
    }
    if std::env::var_os("XENORA_DS_REQUEST_TRACE").is_some()
        && stats.completed + stats.failed + stats.cancelled != 0
    {
        eprintln!(
            "[DS-DRAIN] queue={p:#x} completed={} failed={} cancelled={} fence_signaled={} fence_failed={} output_bytes={} \
                 worker_jobs={} worker_batch={} worker_read_bytes={} worker_decoded_bytes={} \
                 worker_input_growths={} worker_read_ns={} worker_decode_ns={} drain_ns={} pending_hr={hr:#x} \
                 lane_held={} lane_unsubmitted={} lane_running={} landings_published={} texture_landings_published={} same_frame_suspect_landings={} \
                 staging_budget={} staging_staged={} staging_starved={} staging_starved_retries={}",
            stats.completed,
            stats.failed,
            stats.cancelled,
            stats.fence_signaled,
            stats.fence_failed,
            stats.output_bytes,
            stats.worker_jobs,
            stats.widest_batch,
            stats.io.read_bytes,
            stats.io.decoded_bytes,
            stats.io.input_growths,
            stats.io.read_time.as_nanos(),
            stats.io.decode_time.as_nanos(),
            elapsed.as_nanos(),
            counts.held,
            counts.unsubmitted,
            counts.running,
            stats.landings_published,
            stats.texture_landings_published,
            stats.same_frame_texture_landings,
            f.storage_batch.staging_budget(),
            f.storage_batch.staging_staged(),
            f.storage_batch.staging_starved_count(),
            f.storage_batch.staging_starved_retry_count()
        );
    }
    service
        .storage_completed
        .fetch_add(stats.completed as u64, std::sync::atomic::Ordering::Relaxed);
    service
        .storage_failed
        .fetch_add(stats.failed as u64, std::sync::atomic::Ordering::Relaxed);
    // Sampled segment snapshot for this drain generation: held is
    // read from the lane as the requeues above left it, landed-
    // unpublished is this drain's publish-deferred replay count
    // (zero when nothing was deferred for publication), and the
    // completed/failed totals are net of the deferral rollback.
    note_ds_segments(
        p,
        ds_segment_counts(
            f,
            p,
            &DsSegmentInputs {
                submitted_not_handed: segment_submitted_not_handed,
                handed_to_workers: segment_handed_to_workers,
                landed_unpublished: replay_copies,
                published: stats.landings_published,
                completed: stats.completed,
                failed: stats.failed,
                publish_deferred,
                staging_deferred,
            },
        ),
    );
    // A deferred drain leaves commands requeued still pending; the
    // held-batch watchdog retries flagged lanes on its 1 s tick so a
    // guest parked on the deferred fence/event/marker completes
    // without making another DS call. An abort clears the flag.
    if !abort && (staging_deferred || publish_deferred) && !ds_drain_on_watchdog() {
        // The replay reads page lists from the watchdog snapshot, so a
        // deferral must leave a capture newer than the guest's submit-time
        // page-list writes. Submit itself captures up front only when it
        // already has held/deferred work; this covers the plain batch that
        // defers mid-drain. The watchdog drainer already owns a snapshot and
        // must not clone again on every retry tick.
        capture_watchdog_memory(m, true);
    }
    f.storage_batch
        .note_deferred_requeue(p, !abort && (staging_deferred || publish_deferred));
    // Preserve failures across submits until a status marker consumes them.
    if !abort {
        f.storage_batch
            .queues
            .get_mut(&p)
            .ok_or(LIMIT)?
            .first_failure = hr;
    }
    Ok(processed)
}

fn drain(
    f: &mut Factory,
    m: &mut GuestMemory,
    p: u64,
    abort: bool,
    service: &ServicesState,
) -> Result<(), ExitReason> {
    drain_lane(f, m, p, abort, service, None)?;
    Ok(())
}

/// Poll-triggered late release for a batch held on an explicit-submit
/// queue: drains every queue holding the polled status entry, but only
/// through that entry's marker and strictly in queue order. Returns
/// whether anything was released. A status whose marker is not queued
/// stays pending; it is never completed past commands still held ahead
/// of it, and commands queued after the marker are left for their own
/// submit or poll.
#[allow(dead_code)]
pub(super) fn drain_held_through_status(
    f: &mut Factory,
    m: &mut GuestMemory,
    status: u64,
    index: usize,
    service: &ServicesState,
) -> Result<bool, ExitReason> {
    let queues: Vec<u64> = f
        .storage_batch
        .queues
        .iter()
        .filter(|(_, lane)| {
            lane.commands.iter().any(|command| {
                matches!(command, Command::Marker(array, entry)
                    if *array == status && *entry == index)
            })
        })
        .map(|(queue, _)| *queue)
        .collect();
    let mut released = false;
    for queue in queues {
        released |= drain_lane(f, m, queue, false, service, Some((status, index)))? > 0;
    }
    if !released {
        // The guest is still polling PENDING for an entry this poll
        // could not release (its marker is missing from every lane, or
        // held on a lane whose through-drain released nothing) while
        // commands remain queued. Count the poll on each holding lane;
        // `note_held_poll` reports at most once per queue per interval.
        // A poll that did release through its marker is not held, even
        // when commands behind the marker stay queued for later.
        let held: Vec<(u64, usize)> = f
            .storage_batch
            .queues
            .iter()
            .filter(|(_, lane)| !lane.commands.is_empty())
            .map(|(queue, lane)| (*queue, lane.commands.len()))
            .collect();
        for (queue, held_commands) in held {
            note_held_poll(queue, status, index, held_commands);
        }
    }
    Ok(released)
}

#[cfg(test)]
#[test]
fn missing_marker_does_not_strand_following_status_or_event() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let mut f = Factory::default();
    let mut memory = GuestMemory::new();
    let event = Arc::new(Mutex::new(Waitable::Event {
        manual_reset: true,
        signaled: false,
        pending: 0,
        pulse_epoch: 0,
    }));
    f.storage_batch.statuses.insert(
        2,
        Status {
            refs: 2,
            identity: UNKNOWN,
            values: vec![PENDING],
        },
    );
    f.storage_batch.queues.insert(
        3,
        Lane {
            refs: 1,
            identity: UNKNOWN,
            capacity: 4,
            memory_source: true,
            priority: 0,
            name: 0,
            options: 0,
            closed: false,
            bytes: 0,
            first_failure: 0,
            commands: VecDeque::from([
                Command::Marker(1, 0),
                Command::Failed {
                    hr: NOT_IMPL,
                    tag: 1,
                },
                Command::Marker(2, 0),
                Command::SetEvent(Arc::clone(&event)),
            ]),
        },
    );
    assert_eq!(drain(&mut f, &mut memory, 3, false, &service), Ok(()));
    assert_eq!(f.storage_batch.statuses[&2].values, [NOT_IMPL]);
    assert_eq!(f.storage_batch.statuses[&2].refs, 1);
    assert!(matches!(
        *event.lock().unwrap(),
        Waitable::Event { signaled: true, .. }
    ));
}

/// Clause (b) of the submit latch: a non-explicit-Submit drain that
/// extracts queued work (auto/poll/timed release) locks the staging
/// size just like QueueSubmit does, while an abort drain cancelling
/// unexecuted work does not.
#[test]
fn non_submit_drain_latches_staging_but_abort_drain_does_not() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let build = || {
        let mut f = Factory::default();
        f.storage_batch.statuses.insert(
            2,
            Status {
                refs: 2,
                identity: UNKNOWN,
                values: vec![PENDING],
            },
        );
        f.storage_batch.queues.insert(
            3,
            Lane {
                refs: 1,
                identity: UNKNOWN,
                capacity: 4,
                memory_source: true,
                priority: 0,
                name: 0,
                options: 0,
                closed: false,
                bytes: 0,
                first_failure: 0,
                commands: VecDeque::from([Command::Marker(2, 0)]),
            },
        );
        f
    };
    // Abort drain first: cancels the marker without executing it, so
    // the staging size stays resizeable.
    let mut aborted = build();
    let mut memory = GuestMemory::new();
    assert_eq!(drain(&mut aborted, &mut memory, 3, true, &service), Ok(()));
    assert!(!aborted.storage_batch.has_submitted());
    assert_eq!(civ_staging(&mut aborted, (16 * CIV_MIB) as u32), 0);
    // Ordinary drain: extracting the marker latches the lock.
    let mut f = build();
    assert_eq!(civ_staging(&mut f, (64 * CIV_MIB) as u32), 0);
    assert_eq!(drain(&mut f, &mut memory, 3, false, &service), Ok(()));
    assert!(f.storage_batch.has_submitted());
    assert_eq!(civ_staging(&mut f, (16 * CIV_MIB) as u32), CIV_INVALIDARG);
    assert_eq!(f.staging_size, 64 * CIV_MIB);
}

#[test]
fn held_batch_releases_through_polled_marker_in_order() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let mut f = Factory::default();
    let mut memory = GuestMemory::new();
    let heap = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    memory.write_bytes(heap + 0x200, b"abcd").unwrap();
    let copy = |destination: u64| Transfer {
        source: Source::Memory(heap + 0x200),
        destination,
        input: 4,
        output: 4,
        zlib: false,
        bcpack: 0,
        intermediate: 0,
        tag: 0,
        page_destination: false,
        page_offset: 0,
    };
    f.storage_batch.statuses.insert(
        2,
        Status {
            refs: 3,
            identity: UNKNOWN,
            values: vec![PENDING, PENDING],
        },
    );
    f.storage_batch.queues.insert(
        3,
        Lane {
            refs: 1,
            identity: UNKNOWN,
            capacity: 8,
            memory_source: true,
            priority: 0,
            name: 0,
            options: 1,
            closed: false,
            bytes: 2 * PENDING_REQUEST_BYTES,
            first_failure: 0,
            commands: VecDeque::from([
                Command::Copy(copy(0xdead_0000)),
                Command::Marker(2, 0),
                Command::Copy(copy(heap + 0x300)),
                Command::Marker(2, 1),
            ]),
        },
    );
    // Polling an entry nobody queued releases nothing and completes nothing.
    assert_eq!(
        drain_held_through_status(&mut f, &mut memory, 2, 7, &service),
        Ok(false)
    );
    assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 4);
    // Releasing through the first marker runs the earlier failed copy
    // first: the marker reports that failure, the later copy has not run,
    // and its marker stays pending behind it.
    assert_eq!(
        drain_held_through_status(&mut f, &mut memory, 2, 0, &service),
        Ok(true)
    );
    // Destination 0xdead_0000 is unmapped: the landing faults and the
    // marker keeps the invalid-argument shape, not generic FAIL.
    assert_eq!(f.storage_batch.statuses[&2].values, [CIV_INVALIDARG, PENDING]);
    assert_eq!(memory.read_bytes(heap + 0x300, &mut [0u8; 4]), Ok(()));
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 2);
    assert_eq!(f.storage_batch.queues[&3].bytes, PENDING_REQUEST_BYTES);
    assert_eq!(f.storage_batch.queues[&3].first_failure, 0);
    // Releasing through the second marker now runs its copy, cleanly.
    assert_eq!(
        drain_held_through_status(&mut f, &mut memory, 2, 1, &service),
        Ok(true)
    );
    let mut written = [0u8; 4];
    memory.read_bytes(heap + 0x300, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
    assert_eq!(f.storage_batch.statuses[&2].values, [CIV_INVALIDARG, 0]);
    assert_eq!(f.storage_batch.statuses[&2].refs, 1);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
    assert_eq!(f.storage_batch.queues[&3].bytes, 0);
}

#[cfg(test)]
fn drain_test_memory() -> (GuestMemory, u64) {
    let mut memory = GuestMemory::new();
    let heap = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    memory.write_bytes(heap + 0x200, b"abcd").unwrap();
    (memory, heap)
}

#[cfg(test)]
fn drain_test_copy(heap: u64, destination: u64) -> Transfer {
    Transfer {
        source: Source::Memory(heap + 0x200),
        destination,
        input: 4,
        output: 4,
        zlib: false,
        bcpack: 0,
        intermediate: 0,
        tag: 0,
        page_destination: false,
        page_offset: 0,
    }
}

#[cfg(test)]
fn drain_test_lane(commands: VecDeque<Command>, first_failure: u64) -> Lane {
    let bytes = commands
        .iter()
        .filter(|command| matches!(command, Command::Copy(_)))
        .count()
        * PENDING_REQUEST_BYTES;
    Lane {
        refs: 1,
        identity: UNKNOWN,
        capacity: 8,
        memory_source: true,
        priority: 0,
        name: 0,
        options: 1,
        closed: false,
        bytes,
        first_failure,
        commands,
    }
}

#[cfg(test)]
fn drain_test_factory(
    build: impl FnOnce(u64) -> VecDeque<Command>,
    first_failure: u64,
) -> (Factory, GuestMemory, u64) {
    let (memory, heap) = drain_test_memory();
    let commands = build(heap);
    let mut f = Factory::default();
    f.storage_batch.statuses.insert(
        2,
        Status {
            refs: 8,
            identity: UNKNOWN,
            values: vec![PENDING; 3],
        },
    );
    f.storage_batch
        .queues
        .insert(3, drain_test_lane(commands, first_failure));
    (f, memory, heap)
}

#[test]
fn lane_counts_partition_queued_commands_by_lane() {
    let mut f = Factory::default();
    // Lane 3 as it stands after a through-marker extraction removed
    // two commands to run; lane 4 still holds its whole batch.
    f.storage_batch.queues.insert(
        3,
        drain_test_lane(
            VecDeque::from([Command::Marker(2, 1), Command::Marker(2, 2)]),
            0,
        ),
    );
    f.storage_batch.queues.insert(
        4,
        drain_test_lane(
            VecDeque::from([
                Command::Marker(2, 0),
                Command::Failed {
                    hr: NOT_IMPL,
                    tag: 1,
                },
                Command::Marker(2, 1),
            ]),
            0,
        ),
    );
    assert_eq!(
        lane_counts(&f, 3, 2),
        LaneCounts {
            held: 2,
            unsubmitted: 5,
            running: 2,
        }
    );
    // An unknown lane holds nothing itself; other lanes still count
    // as unsubmitted.
    assert_eq!(
        lane_counts(&f, 99, 0),
        LaneCounts {
            held: 0,
            unsubmitted: 5,
            running: 0,
        }
    );
}

#[cfg(test)]
fn landing_test_transfer(destination: u64, output: usize) -> Transfer {
    Transfer {
        source: Source::Memory(0),
        destination,
        input: output,
        output,
        zlib: false,
        bcpack: 0,
        intermediate: 0,
        tag: 0,
        page_destination: false,
        page_offset: 0,
    }
}

#[test]
fn landing_segment_publishes_each_landing_once_in_order() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let mut stats = DrainStats::default();
    let mut segment = LandingSegment::new();
    // An empty segment fences but publishes nothing.
    segment.publish(&mut stats, &service);
    assert_eq!(stats.landings_published, 0);
    segment.record(landing_test_transfer(0x1000, 16), 0, IoStats::default());
    segment.record(landing_test_transfer(0x2000, 0), 0, IoStats::default());
    segment.record(landing_test_transfer(0x3000, 8), 0, IoStats::default());
    segment.publish(&mut stats, &service);
    assert_eq!(stats.landings_published, 2);
    // The segment was cleared: a second publication (e.g. a fence signal
    // after a marker in the same drain) must not recount the landings.
    segment.publish(&mut stats, &service);
    assert_eq!(stats.landings_published, 2);
    segment.record(landing_test_transfer(0x4000, 4), 0, IoStats::default());
    segment.publish(&mut stats, &service);
    assert_eq!(stats.landings_published, 3);
    // The fresh graphics context holds no guest-backed resource, so no
    // landing overlaps a texture and the sampled-suspect counter (which
    // only counts texture-overlapping landings) stays zero here.
    assert_eq!(stats.texture_landings_published, 0);
    assert_eq!(stats.same_frame_texture_landings, 0);
}

#[test]
fn landing_segment_auto_publish_bounds_retention() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let mut stats = DrainStats::default();
    let mut segment = LandingSegment::new();
    // Below both bounds: retained, nothing published.
    for _ in 0..MAX_LANDING_SEGMENT_LANDINGS - 1 {
        segment.record(landing_test_transfer(0x1000, 4), 0, IoStats::default());
    }
    assert!(segment.auto_publish(&mut stats, &service));
    assert_eq!(stats.landings_published, 0);
    assert_eq!(segment.replay.len(), MAX_LANDING_SEGMENT_LANDINGS - 1);
    // At the count bound: publishes once, dropping ranges/replay.
    segment.record(landing_test_transfer(0x2000, 4), 0, IoStats::default());
    assert!(segment.over_publish_bound());
    assert!(segment.auto_publish(&mut stats, &service));
    assert_eq!(stats.landings_published, MAX_LANDING_SEGMENT_LANDINGS);
    assert!(segment.ranges.is_empty() && segment.bytes == 0 && segment.replay.is_empty());
    // At the byte bound alone (metadata only, no allocation):
    // contended publish retains the bounded segment for deferral.
    segment.record(
        landing_test_transfer(0x3000, MAX_LANDING_SEGMENT_BYTES as usize),
        0,
        IoStats::default(),
    );
    assert_eq!(segment.replay.len(), 1);
    let held = service.graphics.lock().unwrap();
    assert!(!segment.auto_publish(&mut stats, &service));
    assert_eq!(stats.landings_published, MAX_LANDING_SEGMENT_LANDINGS);
    assert_eq!(segment.replay.len(), 1);
    drop(held);
    assert!(segment.auto_publish(&mut stats, &service));
    assert_eq!(stats.landings_published, MAX_LANDING_SEGMENT_LANDINGS + 1);
    assert!(segment.replay.is_empty());
}

#[test]
fn locality_slot_pick_prefers_same_source_continuation() {
    let free = [false; MAX_FILE_WORKERS];
    let unused = [None; MAX_FILE_WORKERS];
    // No locality yet, and a memory source: first-free, as before.
    assert_eq!(pick_locality_slot(&free, &unused, 3, 0, 0), Some(0));
    assert_eq!(pick_locality_slot(&free, &unused, 3, 7, 100), Some(0));
    // A sequential continuation on slot 2 (its last end is this
    // offset) beats slot 0 (different source) and slot 1 (unused).
    let mut locality = unused;
    locality[0] = Some((9, 500));
    locality[2] = Some((7, 100));
    assert_eq!(pick_locality_slot(&free, &locality, 3, 7, 100), Some(2));
    // Among same-source slots the nearest end wins, in either
    // direction (forward continuation or backward re-read).
    let mut locality = unused;
    locality[0] = Some((7, 0));
    locality[1] = Some((7, 90));
    assert_eq!(pick_locality_slot(&free, &locality, 3, 7, 100), Some(1));
    locality[1] = Some((7, 400));
    assert_eq!(pick_locality_slot(&free, &locality, 3, 7, 100), Some(0));
    // An unused slot beats a different-source slot.
    let mut locality = unused;
    locality[0] = Some((9, 0));
    assert_eq!(pick_locality_slot(&free, &locality, 2, 7, 0), Some(1));
    // Equal same-source distances keep the lowest slot (first-free).
    let mut locality = unused;
    locality[0] = Some((7, 100));
    locality[1] = Some((7, 100));
    assert_eq!(pick_locality_slot(&free, &locality, 3, 7, 100), Some(0));
    // Busy slots and slots past the worker count are never picked.
    let mut busy = free;
    busy[0] = true;
    busy[1] = true;
    assert_eq!(pick_locality_slot(&busy, &unused, 6, 7, 0), Some(2));
    assert_eq!(pick_locality_slot(&busy, &unused, 2, 7, 0), None);
    assert_eq!(
        pick_locality_slot(&[true; MAX_FILE_WORKERS], &unused, 6, 7, 0),
        None
    );
    assert_eq!(pick_locality_slot(&free, &unused, 0, 7, 0), None);
    // An over-large worker count is clamped to the slot arrays.
    let picked = pick_locality_slot(&free, &unused, usize::MAX, 7, 0).unwrap();
    assert!(picked < MAX_FILE_WORKERS);
}

#[test]
fn held_poll_window_reports_at_most_once_per_interval() {
    let start = Instant::now();
    let mut window = HeldPollWindow::new(start);
    assert_eq!(window.note(start), None);
    assert_eq!(window.note(start + Duration::from_secs(59)), None);
    assert_eq!(window.note(start + Duration::from_secs(60)), Some(3));
    // The reporting poll closes the window; the next polls count
    // into a fresh one anchored at the report.
    assert_eq!(window.note(start + Duration::from_secs(60)), None);
    assert_eq!(window.note(start + Duration::from_secs(119)), None);
    assert_eq!(window.note(start + Duration::from_secs(120)), Some(3));
}

#[test]
fn submit_drains_all_while_poll_releases_through_marker_only() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    fn batch(heap: u64) -> VecDeque<Command> {
        VecDeque::from([
            Command::Copy(drain_test_copy(heap, heap + 0x300)),
            Command::Marker(2, 0),
            Command::Copy(drain_test_copy(heap, heap + 0x310)),
            Command::Marker(2, 1),
        ])
    }
    // Submit ordering: a full drain runs every queued command and
    // completes both markers at once.
    let (mut f, mut memory, heap) = drain_test_factory(batch, 0);
    assert_eq!(drain(&mut f, &mut memory, 3, false, &service), Ok(()));
    assert_eq!(f.storage_batch.statuses[&2].values, [0, 0, PENDING]);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
    assert_eq!(f.storage_batch.queues[&3].bytes, 0);
    for destination in [heap + 0x300, heap + 0x310] {
        let mut written = [0u8; 4];
        memory.read_bytes(destination, &mut written).unwrap();
        assert_eq!(&written, b"abcd");
    }
    // Poll ordering on an identical lane: polling the first marker
    // runs only through it; the later copy and marker stay queued
    // and pending until their own poll (or a submit).
    let (mut f, mut memory, heap) = drain_test_factory(batch, 0);
    assert_eq!(
        drain_held_through_status(&mut f, &mut memory, 2, 0, &service),
        Ok(true)
    );
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING, PENDING]);
    let mut written = [0u8; 4];
    memory.read_bytes(heap + 0x300, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
    assert_eq!(memory.read_bytes(heap + 0x310, &mut written), Ok(()));
    assert_eq!(&written, &[0u8; 4]);
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 2);
    assert_eq!(f.storage_batch.queues[&3].bytes, PENDING_REQUEST_BYTES);
    assert_eq!(
        lane_counts(&f, 3, 0),
        LaneCounts {
            held: 2,
            unsubmitted: 2,
            running: 0,
        }
    );
    // A submit now drains the remainder all at once.
    assert_eq!(drain(&mut f, &mut memory, 3, false, &service), Ok(()));
    assert_eq!(f.storage_batch.statuses[&2].values, [0, 0, PENDING]);
    memory.read_bytes(heap + 0x310, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

#[test]
fn through_marker_preserves_failure_after_marker() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    const PRESET: u64 = 0x8000_0999;
    let (mut f, mut memory, heap) = drain_test_factory(
        |heap| {
            VecDeque::from([
                Command::Copy(drain_test_copy(heap, heap + 0x300)),
                Command::Marker(2, 0),
                Command::Failed {
                    hr: NOT_IMPL,
                    tag: 1,
                },
                Command::Marker(2, 1),
            ])
        },
        PRESET,
    );
    // Polling an entry nobody queued releases nothing: the preset
    // failure and every queued command survive untouched.
    assert_eq!(
        drain_held_through_status(&mut f, &mut memory, 2, 7, &service),
        Ok(false)
    );
    assert_eq!(
        f.storage_batch.statuses[&2].values,
        [PENDING, PENDING, PENDING]
    );
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 4);
    assert_eq!(f.storage_batch.queues[&3].first_failure, PRESET);
    assert_eq!(memory.read_bytes(heap + 0x300, &mut [0u8; 4]), Ok(()));
    // Releasing through the first marker consumes the preset failure
    // at that marker (the copy itself succeeded); the failure queued
    // after the marker is neither run nor folded into first_failure.
    assert_eq!(
        drain_held_through_status(&mut f, &mut memory, 2, 0, &service),
        Ok(true)
    );
    assert_eq!(
        f.storage_batch.statuses[&2].values,
        [PRESET, PENDING, PENDING]
    );
    let mut written = [0u8; 4];
    memory.read_bytes(heap + 0x300, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 2);
    assert!(matches!(
        f.storage_batch.queues[&3].commands.front(),
        Some(Command::Failed {
            hr: NOT_IMPL,
            tag: 1
        })
    ));
    assert!(matches!(
        f.storage_batch.queues[&3].commands.back(),
        Some(Command::Marker(2, 1))
    ));
    assert_eq!(f.storage_batch.queues[&3].first_failure, 0);
    assert_eq!(f.storage_batch.queues[&3].bytes, 0);
    // Releasing through the second marker now runs the queued
    // failure and reports it there.
    assert_eq!(
        drain_held_through_status(&mut f, &mut memory, 2, 1, &service),
        Ok(true)
    );
    assert_eq!(
        f.storage_batch.statuses[&2].values,
        [PRESET, NOT_IMPL, PENDING]
    );
    assert_eq!(f.storage_batch.queues[&3].first_failure, 0);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

#[test]
fn plain_short_copy_writes_source_bytes_and_leaves_tail() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let (mut f, mut memory, heap) = drain_test_factory(
        |heap| {
            VecDeque::from([
                Command::Copy(Transfer {
                    source: Source::Memory(heap + 0x200),
                    destination: heap + 0x300,
                    input: 4,
                    output: 12,
                    zlib: false,
                    bcpack: 0,
                    intermediate: 0,
                    tag: 0,
                    page_destination: false,
                    page_offset: 0,
                }),
                Command::Marker(2, 0),
            ])
        },
        0,
    );
    memory.write_bytes(heap + 0x300, b"unchanged!!!").unwrap();
    assert_eq!(drain(&mut f, &mut memory, 3, false, &service), Ok(()));
    assert_eq!(f.storage_batch.statuses[&2].values[0], 0);
    let mut written = [0u8; 12];
    memory.read_bytes(heap + 0x300, &mut written).unwrap();
    assert_eq!(&written, b"abcdanged!!!");
}

#[test]
fn bcpack_and_zlib_bcpack_chain_decode_at_drain() {
    fn from_hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
    // Two BC4 blocks (endpoints +10/-3 then +1 residuals against block 0,
    // indices p&7 then (p+1)&7), packed for the shipped tables.
    let packed = from_hex(
        "000000000000000005050505040404040101010110101010020100000000000000001405d890ece4030302022c2c2c2c020000000000000000000000040404041010101000000000d890ece42c2c2c2c0000000000000000",
    );
    let chained = from_hex(
        "78da63608000562060010246201000022646a8048308eb8d096f9e30333331e9000113030280d483d482d820352079981c00217e08b1",
    );
    let expected = from_hex("8a7dd0583fd0583f8b7e1aeb071aeb07");
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let (mut f, mut memory, heap) = drain_test_factory(
        |heap| {
            VecDeque::from([
                Command::Copy(Transfer {
                    source: Source::Memory(heap + 0x200),
                    destination: heap + 0x300,
                    input: packed.len(),
                    output: 16,
                    zlib: false,
                    bcpack: 4,
                    intermediate: 0,
                    tag: 0,
                    page_destination: false,
                    page_offset: 0,
                }),
                Command::Marker(2, 0),
                Command::Copy(Transfer {
                    source: Source::Memory(heap + 0x400),
                    destination: heap + 0x320,
                    input: chained.len(),
                    output: 16,
                    zlib: true,
                    bcpack: 4,
                    intermediate: packed.len(),
                    tag: 0,
                    page_destination: false,
                    page_offset: 0,
                }),
                Command::Marker(2, 1),
            ])
        },
        0,
    );
    memory.write_bytes(heap + 0x200, &packed).unwrap();
    memory.write_bytes(heap + 0x400, &chained).unwrap();
    assert_eq!(drain(&mut f, &mut memory, 3, false, &service), Ok(()));
    assert_eq!(f.storage_batch.statuses[&2].values[..2], [0, 0]);
    for destination in [heap + 0x300, heap + 0x320] {
        let mut written = [0u8; 16];
        memory.read_bytes(destination, &mut written).unwrap();
        assert_eq!(written.to_vec(), expected);
    }
}

/// Streaming-pool starvation (larp `g_mem_stream_starved` shape): a
/// staging refusal must defer the queued read — never drop it, never
/// complete its marker past it — and the read must run on retry once
/// the holder frees the budget. The zlib+BCPack memory transfer
/// charges its inflated intermediate as staging, so it can be refused
/// by a tiny budget without needing a file backing.
#[test]
fn staging_refusal_defers_without_drop_and_retries_after_release() {
    fn from_hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
    let packed = from_hex(
        "000000000000000005050505040404040101010110101010020100000000000000001405d890ece4030302022c2c2c2c020000000000000000000000040404041010101000000000d890ece42c2c2c2c0000000000000000",
    );
    let chained = from_hex(
        "78da63608000562060010246201000022646a8048308eb8d096f9e30333331e9000113030280d483d482d820352079981c00217e08b1",
    );
    let expected = from_hex("8a7dd0583fd0583f8b7e1aeb071aeb07");
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let intermediate = packed.len();
    let (mut f, mut memory, heap) = drain_test_factory(
        |heap| {
            VecDeque::from([
                Command::Copy(Transfer {
                    source: Source::Memory(heap + 0x400),
                    destination: heap + 0x320,
                    input: chained.len(),
                    output: 16,
                    zlib: true,
                    bcpack: 4,
                    intermediate,
                    tag: 0,
                    page_destination: false,
                    page_offset: 0,
                }),
                Command::Marker(2, 0),
            ])
        },
        0,
    );
    memory.write_bytes(heap + 0x400, &chained).unwrap();
    // A 64-byte budget with 32 bytes held elsewhere refuses this
    // copy's intermediate staging charge.
    assert!(intermediate > 32);
    f.storage_batch.set_staging_budget(64);
    assert!(f.storage_batch.try_reserve_staging(99, 0, 32, 32));
    assert_eq!(
        drain_lane(&mut f, &mut memory, 3, false, &service, None),
        Ok(0)
    );
    // Deferred intact: copy and marker still queued in order, byte
    // accounting restored, marker still PENDING, nothing landed.
    assert_eq!(f.storage_batch.statuses[&2].values[0], PENDING);
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 2);
    assert!(matches!(
        f.storage_batch.queues[&3].commands.front(),
        Some(Command::Copy(_))
    ));
    assert_eq!(f.storage_batch.queues[&3].bytes, PENDING_REQUEST_BYTES);
    assert_eq!(f.storage_batch.staging_staged(), 32);
    assert_eq!(f.storage_batch.staging_starved_count(), 1);
    assert_eq!(f.storage_batch.staging_starved_retry_count(), 0);
    // The holder frees the budget; the retry drain runs the queued
    // read, completes its marker, and counts the starved retry.
    f.storage_batch.release_staging(99, 32);
    assert_eq!(
        drain_lane(&mut f, &mut memory, 3, false, &service, None),
        Ok(2)
    );
    assert_eq!(f.storage_batch.statuses[&2].values[0], 0);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
    assert_eq!(f.storage_batch.queues[&3].bytes, 0);
    assert_eq!(f.storage_batch.staging_staged(), 0);
    assert_eq!(f.storage_batch.staging_starved_retry_count(), 1);
    let mut written = [0u8; 16];
    memory.read_bytes(heap + 0x320, &mut written).unwrap();
    assert_eq!(written.to_vec(), expected);
}

/// Guest-backed texture overlapping `backing`, for epoch assertions.
#[cfg(test)]
fn publish_deferral_texture(
    service: &ServicesState,
    backing: u64,
) -> crate::graphics::GraphicsHandle {
    let mut graphics = service.graphics.lock().unwrap();
    let device = graphics.create_device().unwrap();
    graphics
        .create_committed_texture2d(
            device,
            2,
            2,
            28,
            crate::graphics::ResourceStates::COMMON,
            Some(backing),
        )
        .unwrap()
}

#[test]
fn landing_segment_retains_ranges_and_replay_on_contended_publish() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let mut stats = DrainStats::default();
    stats.completed = 1;
    stats.output_bytes = 16;
    stats.worker_jobs = 1;
    stats.io.read_bytes = 16;
    let mut segment = LandingSegment::new();
    segment.record(
        landing_test_transfer(0x1000, 16),
        1,
        IoStats {
            read_bytes: 16,
            ..IoStats::default()
        },
    );
    // Contended past publish's bounded wait: nothing applied,
    // counted or cleared; ranges and replay log retained.
    let held = service.graphics.lock().unwrap();
    assert!(!segment.publish(&mut stats, &service));
    assert_eq!(stats.landings_published, 0);
    assert_eq!(segment.ranges, [(0x1000, 16)]);
    assert_eq!(segment.replay.len(), 1);
    drop(held);
    // Deferral takeover rolls this drain's stats back exactly once.
    let replay = segment.take_replay_for_deferral(&mut stats);
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].destination, 0x1000);
    assert_eq!(stats.completed, 0);
    assert_eq!(stats.output_bytes, 0);
    assert_eq!(stats.worker_jobs, 0);
    assert_eq!(stats.io.read_bytes, 0);
    assert!(segment.ranges.is_empty() && segment.replay.is_empty());
    // The replay drain's fresh segment publishes exactly once.
    let mut replay_segment = LandingSegment::new();
    replay_segment.record(
        landing_test_transfer(replay[0].destination, replay[0].output),
        0,
        IoStats::default(),
    );
    assert!(replay_segment.publish(&mut stats, &service));
    assert_eq!(stats.landings_published, 1);
    assert!(replay_segment.publish(&mut stats, &service));
    assert_eq!(stats.landings_published, 1);
}

#[test]
fn publish_contention_defers_marker_then_release_completes_in_order() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let (mut f, mut memory, heap) = drain_test_factory(
        |heap| {
            VecDeque::from([
                Command::Copy(drain_test_copy(heap, heap + 0x300)),
                Command::Marker(2, 0),
                Command::Copy(drain_test_copy(heap, heap + 0x308)),
                Command::Marker(2, 1),
            ])
        },
        0,
    );
    // A guest-backed texture spanning both destinations (16 bytes
    // at heap+0x300): each segment's successful publication must
    // bump its epoch once.
    let texture = publish_deferral_texture(&service, heap + 0x300);
    let held = service.graphics.lock().unwrap();
    assert_eq!(
        drain_lane(&mut f, &mut memory, 3, false, &service, None),
        Ok(0)
    );
    // Landed but unpublished: bytes are in guest memory, both
    // markers stay PENDING, no epoch was bumped, and the deferred
    // copy was rolled back out of this drain's completion count.
    let mut written = [0u8; 4];
    memory.read_bytes(heap + 0x300, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
    assert_eq!(
        f.storage_batch.statuses[&2].values,
        [PENDING, PENDING, PENDING]
    );
    assert_eq!(held.guest_write_epoch(texture), Some(0));
    assert_eq!(
        service
            .storage_completed
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    // Requeued intact, in order, with byte accounting restored.
    let queued: Vec<&Command> = f.storage_batch.queues[&3].commands.iter().collect();
    assert_eq!(queued.len(), 4);
    assert!(matches!(queued[0], Command::Copy(_)));
    assert!(matches!(queued[1], Command::Marker(2, 0)));
    assert!(matches!(queued[2], Command::Copy(_)));
    assert!(matches!(queued[3], Command::Marker(2, 1)));
    assert_eq!(f.storage_batch.queues[&3].bytes, 2 * PENDING_REQUEST_BYTES);
    drop(held);
    // Release: the replay drain lands both copies, publishes both
    // segments (one epoch bump each, never two for the replayed
    // first copy), completes both markers in order, and counts
    // each copy exactly once.
    assert_eq!(
        drain_lane(&mut f, &mut memory, 3, false, &service, None),
        Ok(4)
    );
    assert_eq!(f.storage_batch.statuses[&2].values, [0, 0, PENDING]);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
    assert_eq!(
        service
            .storage_completed
            .load(std::sync::atomic::Ordering::Relaxed),
        2
    );
    assert_eq!(
        service.graphics.lock().unwrap().guest_write_epoch(texture),
        Some(2)
    );
    for destination in [heap + 0x300, heap + 0x308] {
        memory.read_bytes(destination, &mut written).unwrap();
        assert_eq!(&written, b"abcd");
    }
}

#[test]
fn publish_contention_defers_event_then_release_signals() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let event = Arc::new(Mutex::new(Waitable::Event {
        manual_reset: true,
        signaled: false,
        pending: 0,
        pulse_epoch: 0,
    }));
    let (mut f, mut memory, heap) = drain_test_factory(
        |heap| {
            VecDeque::from([
                Command::Copy(drain_test_copy(heap, heap + 0x300)),
                Command::SetEvent(Arc::clone(&event)),
            ])
        },
        0,
    );
    let held = service.graphics.lock().unwrap();
    assert_eq!(
        drain_lane(&mut f, &mut memory, 3, false, &service, None),
        Ok(0)
    );
    assert!(matches!(
        *event.lock().unwrap(),
        Waitable::Event {
            signaled: false,
            ..
        }
    ));
    assert_eq!(
        service
            .storage_completed
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 2);
    assert!(matches!(
        f.storage_batch.queues[&3].commands.front(),
        Some(Command::Copy(_))
    ));
    assert_eq!(f.storage_batch.queues[&3].bytes, PENDING_REQUEST_BYTES);
    drop(held);
    assert_eq!(
        drain_lane(&mut f, &mut memory, 3, false, &service, None),
        Ok(2)
    );
    assert!(matches!(
        *event.lock().unwrap(),
        Waitable::Event { signaled: true, .. }
    ));
    assert_eq!(
        service
            .storage_completed
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    let mut written = [0u8; 4];
    memory.read_bytes(heap + 0x300, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
}

#[test]
fn publish_contention_at_end_of_drain_requeues_landed_copy() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let (mut f, mut memory, heap) = drain_test_factory(
        |heap| VecDeque::from([Command::Copy(drain_test_copy(heap, heap + 0x300))]),
        0,
    );
    let held = service.graphics.lock().unwrap();
    assert_eq!(
        drain_lane(&mut f, &mut memory, 3, false, &service, None),
        Ok(0)
    );
    assert_eq!(
        service
            .storage_completed
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 1);
    assert!(matches!(
        f.storage_batch.queues[&3].commands.front(),
        Some(Command::Copy(_))
    ));
    assert_eq!(f.storage_batch.queues[&3].bytes, PENDING_REQUEST_BYTES);
    drop(held);
    assert_eq!(
        drain_lane(&mut f, &mut memory, 3, false, &service, None),
        Ok(1)
    );
    assert!(f.storage_batch.queues[&3].commands.is_empty());
    assert_eq!(
        service
            .storage_completed
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    let mut written = [0u8; 4];
    memory.read_bytes(heap + 0x300, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
}

#[test]
fn abort_during_publish_deferral_drops_segment_and_marks_abort() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let (mut f, mut memory, heap) = drain_test_factory(
        |heap| {
            VecDeque::from([
                Command::Copy(drain_test_copy(heap, heap + 0x300)),
                Command::Marker(2, 0),
            ])
        },
        0,
    );
    let texture = publish_deferral_texture(&service, heap + 0x300);
    let held = service.graphics.lock().unwrap();
    assert_eq!(
        drain_lane(&mut f, &mut memory, 3, false, &service, None),
        Ok(0)
    );
    assert_eq!(f.storage_batch.statuses[&2].values[0], PENDING);
    assert_eq!(held.guest_write_epoch(texture), Some(0));
    drop(held);
    // Abort: the replay copy is cancelled unlanded, the segment is
    // dropped with no epoch bump, and the marker reports ABORT.
    assert_eq!(drain(&mut f, &mut memory, 3, true, &service), Ok(()));
    assert_eq!(f.storage_batch.statuses[&2].values[0], ABORT);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
    assert_eq!(f.storage_batch.queues[&3].bytes, 0);
    assert_eq!(
        service.graphics.lock().unwrap().guest_write_epoch(texture),
        Some(0)
    );
    assert_eq!(
        service
            .storage_completed
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert_eq!(
        service
            .storage_failed
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}

/// `[ds-segments]` transitions for one copy+status batch under a
/// forced publish deferral: held (queued, generation 0) ->
/// submitted-not-handed (extracted to drain items, none handed to
/// a worker) -> landed-unpublished (bytes landed, marker still
/// PENDING, replay copy counted, completion rolled back) ->
/// published (marker completes, per-queue totals count the copy
/// exactly once). Unique queue/status ids keep the process-local
/// sampler state isolated from the other drain tests.
#[test]
fn ds_segments_transition_held_submitted_landed_published() {
    const QUEUE: u64 = 0xd510;
    const STATUS: u64 = 0xd520;
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let (mut memory, heap) = drain_test_memory();
    let mut f = Factory::default();
    f.storage_batch.statuses.insert(
        STATUS,
        Status {
            refs: 8,
            identity: UNKNOWN,
            values: vec![PENDING],
        },
    );
    f.storage_batch.queues.insert(
        QUEUE,
        drain_test_lane(
            VecDeque::from([
                Command::Copy(drain_test_copy(heap, heap + 0x300)),
                Command::Marker(STATUS, 0),
            ]),
            0,
        ),
    );
    // Held: both commands queued, nothing submitted or landed; the
    // register-style peek records the snapshot without bumping the
    // generation or totals.
    let held_counts = ds_segment_counts(&f, QUEUE, &DsSegmentInputs::default());
    assert_eq!(held_counts.held, 2);
    assert_eq!(held_counts.submitted_not_handed, 0);
    assert_eq!(held_counts.handed_to_workers, 0);
    assert_eq!(held_counts.landed_unpublished, 0);
    let peeked = note_ds_segments_peek(QUEUE, held_counts);
    assert_eq!(peeked.generation, 0);
    assert_eq!(peeked.completed_total, 0);
    assert_eq!(peeked.failed_total, 0);
    // Submitted: extracted into drain items exactly as the drain
    // extracts them; the copy is submitted-not-handed (memory lane,
    // so no file worker is involved) and nothing has landed.
    let items: VecDeque<PipeItem> = VecDeque::from([
        Command::Copy(drain_test_copy(heap, heap + 0x300)),
        Command::Marker(STATUS, 0),
    ])
    .into_iter()
    .map(PipeItem::from_command)
    .collect();
    assert_eq!(ds_submitted_not_handed(&items), 1);
    assert_eq!(ds_handed_to_workers_in_items(&items), 0);
    let submitted_counts = ds_segment_counts(
        &f,
        QUEUE,
        &DsSegmentInputs {
            submitted_not_handed: ds_submitted_not_handed(&items),
            ..DsSegmentInputs::default()
        },
    );
    assert_eq!(submitted_counts.submitted_not_handed, 1);
    assert_eq!(submitted_counts.handed_to_workers, 0);
    assert_eq!(submitted_counts.landed_unpublished, 0);
    // Landed-unpublished: holding the graphics lock forces the
    // marker publication to defer; the copy lands, is rolled back
    // out of completion accounting and requeued behind its marker.
    let held_graphics = service.graphics.lock().unwrap();
    assert_eq!(
        drain_lane(&mut f, &mut memory, QUEUE, false, &service, None),
        Ok(0)
    );
    assert_eq!(f.storage_batch.statuses[&STATUS].values, [PENDING]);
    let mut written = [0u8; 4];
    memory.read_bytes(heap + 0x300, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
    let landed = ds_segment_last(QUEUE).expect("segment snapshot recorded at drain end");
    assert_eq!(landed.landed_unpublished, 1);
    assert!(landed.publish_deferred);
    assert_eq!(landed.held, 2);
    assert_eq!(landed.submitted_not_handed, 0);
    assert_eq!(landed.handed_to_workers, 0);
    assert_eq!(landed.completed, 0);
    assert_eq!(landed.completed_total, 0);
    assert_eq!(landed.failed_total, 0);
    assert_eq!(landed.generation, 1);
    drop(held_graphics);
    // Published: release replays the copy, publishes it once and
    // completes the marker; per-queue totals count it exactly once.
    // Retried briefly so a parallel test holding the graphics lock
    // cannot strand the assertion (extra deferred passes only bump
    // the generation, never the totals).
    for _ in 0..20 {
        assert!(drain_lane(&mut f, &mut memory, QUEUE, false, &service, None).is_ok());
        if f.storage_batch.statuses[&STATUS].values[0] != PENDING {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(f.storage_batch.statuses[&STATUS].values, [0]);
    assert!(f.storage_batch.queues[&QUEUE].commands.is_empty());
    let published = ds_segment_last(QUEUE).expect("segment snapshot recorded at drain end");
    assert_eq!(published.held, 0);
    assert_eq!(published.submitted_not_handed, 0);
    assert_eq!(published.landed_unpublished, 0);
    assert!(!published.publish_deferred);
    assert_eq!(published.published, 1);
    assert_eq!(published.completed, 1);
    assert_eq!(published.failed, 0);
    assert_eq!(published.completed_total, 1);
    assert_eq!(published.failed_total, 0);
    assert!(published.generation >= 2);
}

/// The lock-free mirror tracks the plain shadow at every sync
/// point this scope owns: first publication (`marker`, creating
/// the mirror for a directly-inserted status), enqueue reset
/// (plain `PENDING` + `clear_status_poll`, the funnel the register
/// enqueue handler uses), and final reference drop (map entry
/// removed, cloned handle keeps the published value). A poller
/// thread holding only the handle observes completion without
/// touching the Factory.
#[test]
fn atomic_status_publication_tracks_marker_enqueue_and_drop() {
    let mut f = Factory::default();
    let mut memory = GuestMemory::new();
    let status = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    f.storage_batch.statuses.insert(
        status,
        Status {
            refs: 3,
            identity: UNKNOWN,
            values: vec![PENDING],
        },
    );
    // Direct insert bypasses `create_status`: no mirror yet.
    assert!(f.storage_batch.status_publication_handle(status).is_none());
    marker(&mut f, &mut memory, status, 0, 0x8000_1111);
    assert_eq!(f.storage_batch.statuses[&status].values, [0x8000_1111]);
    assert_eq!(f.storage_batch.statuses[&status].refs, 2);
    let handle = f
        .storage_batch
        .status_publication_handle(status)
        .expect("mirror created at first marker publication");
    assert_eq!(status_value_atomic(&handle, 0), Some(0x8000_1111));
    assert_eq!(status_is_complete_atomic(&handle, 0), Some(true));
    assert_eq!(status_value_atomic(&handle, 9), None);
    assert_eq!(status_is_complete_atomic(&handle, 9), None);
    // Lock-free observer: a thread holding only the cloned handle
    // sees the next completion while this thread re-enqueues
    // (plain reset synced by `clear_status_poll`) and re-publishes.
    let observer = Arc::clone(&handle);
    std::thread::scope(|scope| {
        let saw = scope.spawn(|| {
            for _ in 0..100_000 {
                if status_value_atomic(&observer, 0) == Some(0) {
                    return true;
                }
                std::thread::yield_now();
            }
            false
        });
        f.storage_batch.statuses.get_mut(&status).unwrap().values[0] = PENDING;
        f.storage_batch.clear_status_poll(status, 0);
        assert_eq!(status_value_atomic(&handle, 0), Some(PENDING));
        assert_eq!(status_is_complete_atomic(&handle, 0), Some(false));
        marker(&mut f, &mut memory, status, 0, 0);
        assert!(saw.join().unwrap());
    });
    assert_eq!(f.storage_batch.statuses[&status].values, [0]);
    assert_eq!(f.storage_batch.statuses[&status].refs, 1);
    assert_eq!(status_value_atomic(&handle, 0), Some(0));
    // Final reference drop removes the status and the mirror map
    // entry; the cloned handle still reads the last published hr.
    assert_eq!(drop_status(&mut f, &mut memory, status), Ok(0));
    assert!(!f.storage_batch.statuses.contains_key(&status));
    assert!(f.storage_batch.status_publication_handle(status).is_none());
    assert_eq!(status_value_atomic(&handle, 0), Some(0));
}

/// Final reference drop purges the array's queued markers from
/// every lane: a marker left queued past the drop would publish
/// into whatever status array later reuses the heap address
/// (markers carry only the raw address, no generation), so the
/// drop itself removes them while the status is still the one
/// that owns the address.
#[test]
fn drop_status_purges_queued_markers_for_reused_address() {
    let mut f = Factory::default();
    let mut memory = GuestMemory::new();
    let status = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    f.storage_batch.statuses.insert(
        status,
        Status {
            refs: 1,
            identity: UNKNOWN,
            values: vec![PENDING, PENDING],
        },
    );
    f.storage_batch.queues.insert(
        3,
        drain_test_lane(
            VecDeque::from([
                Command::Marker(status, 0),
                Command::Marker(status, 1),
            ]),
            0,
        ),
    );
    f.storage_batch.queues.insert(
        4,
        drain_test_lane(VecDeque::from([Command::Marker(status, 0)]), 0),
    );
    assert_eq!(drop_status(&mut f, &mut memory, status), Ok(0));
    assert!(!f.storage_batch.statuses.contains_key(&status));
    assert!(f.storage_batch.queues[&3].commands.is_empty());
    assert!(f.storage_batch.queues[&4].commands.is_empty());
}

/// `publish_blocking` waits out a short graphics-lock hold that
/// the short try-publish gives up on, instead of deferring the
/// segment into a replay drain. The holder releases after ~10 ms:
/// past the 5 ms try budget, well inside the 50 ms blocking one.
#[test]
fn publish_blocking_waits_out_short_graphics_contention() {
    let service = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let mut stats = DrainStats::default();
    let mut segment = LandingSegment::new();
    segment.record(landing_test_transfer(0x1000, 16), 0, IoStats::default());
    let graphics = Arc::clone(&service.graphics);
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _guard = graphics.lock().unwrap();
        held_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(10));
    });
    held_rx.recv().unwrap();
    // Short try-publish: still contended, nothing applied/cleared.
    assert!(!segment.publish(&mut stats, &service));
    assert_eq!(stats.landings_published, 0);
    assert_eq!(segment.replay.len(), 1);
    // Blocking publish: waits out the remaining hold and lands.
    assert!(segment.publish_blocking(&mut stats, &service));
    assert_eq!(stats.landings_published, 1);
    assert!(segment.replay.is_empty());
    holder.join().unwrap();
}
