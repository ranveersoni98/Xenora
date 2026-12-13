fn drop_status(f: &mut Factory, m: &mut GuestMemory, p: u64) -> Result<u64, ExitReason> {
    let st = f.storage_batch.statuses.get_mut(&p).ok_or(LIMIT)?;
    st.refs = st.refs.checked_sub(1).ok_or(LIMIT)?;
    let n = st.refs;
    if n == 0 {
        f.storage_batch.statuses.remove(&p);
        if !m.release_heap_allocation(PROCESS_HEAP, p) {
            return Err(LIMIT);
        }
    }
    Ok(n as u64)
}
fn marker(f: &mut Factory, m: &mut GuestMemory, p: u64, index: usize, hr: u64) {
    let Some(status) = f.storage_batch.statuses.get_mut(&p) else {
        eprintln!("[DS-MARKER] missing status array {p:#x}");
        return;
    };
    if let Some(entry) = status.values.get_mut(index) {
        *entry = hr;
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
        result: Result<(), ()>,
        hr: &mut u64,
    ) {
        if result.is_ok() {
            self.completed += 1;
            self.output_bytes += transfer.output as u64;
            return;
        }
        self.failed += 1;
        if *hr == 0 {
            *hr = FAIL;
        }
        if self.failed <= 4 {
            eprintln!(
                "[DS-TRANSFER-FAIL] queue={queue:#x} output={} input={} zlib={} tag={:#x}",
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
/// Deferral wiring (`drain_lane`): every publication point (marker,
/// fence signal, event, end-of-drain flush) checks `publish`'s result.
/// On `false` the drain stops before that publication, the segment's
/// landed copies are rolled back out of this drain's stats and
/// requeued at the lane head as ordinary `Copy` commands (via
/// `take_replay_for_deferral`, ahead of the unexecuted publication and
/// everything behind it), and the next submit/poll/release drain
/// replays them, re-records them in a fresh segment and retries the
/// publication. `publish` bumped nothing on the failed attempt, so
/// the replay bumps each overlapping epoch exactly once, when it
/// finally succeeds. An abort drain never replays: its copies are
/// cancelled unlanded, the segment is empty/`discard`ed, and the
/// marker is written `ABORT` as before.
struct LandingSegment {
    ranges: Vec<(u64, u64)>,
    /// Clones of this segment's landed copies, in landing order, with
    /// the per-copy drain-stat contributions to roll back on deferral.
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
            replay: Vec::new(),
            sampled_checks_at_start: crate::graphics::sampled_hash_check_count(),
        }
    }

    /// Record one successful copy landing: its declared span for the
    /// epoch bump, plus a replay clone (see `clone_transfer`) and the
    /// stat contributions `completion` just counted, so a deferred
    /// publication can roll this drain's stats back and replay the
    /// copy exactly once on a later drain. Zero-output landings write
    /// nothing and need no replay: their completion stays counted.
    fn record(&mut self, transfer: &Transfer, worker_jobs: usize, io: IoStats) {
        if transfer.output > 0 {
            self.ranges
                .push((transfer.destination, transfer.output as u64));
            self.replay.push(LandedCopy {
                transfer: clone_transfer(transfer),
                worker_jobs,
                io,
            });
        }
    }

    /// Drop this segment without publishing (abort path): no epoch
    /// bump, no replay, no stat rollback (an abort drain landed
    /// nothing, so the replay log is empty by construction).
    fn discard(&mut self) {
        self.ranges.clear();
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
    /// bounded wait below: the ranges remain recorded for a later
    /// pass, and the caller must defer its guest-visible publication
    /// (marker, fence signal, event) — telling the guest a landing
    /// is complete while its sampled-texture epoch is still stale is
    /// the ReVIctory unseen-batch shape this segment exists to
    /// prevent. A poisoned lock is taken through `into_inner`: the
    /// epochs it guards are plain counters, and deferring forever
    /// behind an already-poisoned mutex would strand every later
    /// publication.
    fn publish(&mut self, stats: &mut DrainStats, service: &ServicesState) -> bool {
        if self.ranges.is_empty() {
            std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
            debug_assert!(self.replay.is_empty());
            self.sampled_checks_at_start = crate::graphics::sampled_hash_check_count();
            return true;
        }
        let sampled_during =
            crate::graphics::sampled_hash_check_count() > self.sampled_checks_at_start;
        // Bounded retry, mirroring the oracle's WAIT_US spin: try,
        // spin briefly, yield while the holder runs, for at most
        // ~5 ms; yielding matters because the holder may need this
        // very thread's core to release the lock.
        const PUBLISH_LOCK_WAIT: Duration = Duration::from_millis(5);
        let deadline = Instant::now() + PUBLISH_LOCK_WAIT;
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
        let ranges = std::mem::take(&mut self.ranges);
        // Published: the replay clones are spent; keeping them would
        // re-land (and re-bump) copies a later publication already saw.
        self.replay.clear();
        let mut texture_landings = 0;
        for &(destination, output) in &ranges {
            if !graphics.note_guest_write(destination, output).is_empty() {
                texture_landings += 1;
            }
        }
        let published = ranges.len();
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

/// Clone a landed transfer for the publish-replay log (recorded by
/// `LandingSegment::record`, consumed by `take_replay_for_deferral`):
/// file sources share their pinned backing, memory sources re-read
/// the same guest span on replay.
fn clone_transfer(transfer: &Transfer) -> Transfer {
    Transfer {
        source: match &transfer.source {
            Source::Memory(ptr) => Source::Memory(*ptr),
            Source::File(file, offset) => Source::File(Arc::clone(file), *offset),
        },
        destination: transfer.destination,
        input: transfer.input,
        output: transfer.output,
        zlib: transfer.zlib,
        bcpack: transfer.bcpack,
        intermediate: transfer.intermediate,
        tag: transfer.tag,
        page_destination: transfer.page_destination,
        page_offset: transfer.page_offset,
    }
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
/// - `in_flight` counts submitted-but-not-yet-collected copies; its
///   peak is the drain's reported `worker_batch` width.
struct FilePipeline {
    workers: FileWorkers,
    inputs: [Vec<u8>; MAX_FILE_WORKERS],
    busy: [bool; MAX_FILE_WORKERS],
    in_flight: usize,
}

impl FilePipeline {
    fn new(workers: FileWorkers) -> Self {
        Self {
            workers,
            inputs: std::array::from_fn(|_| Vec::new()),
            busy: [false; MAX_FILE_WORKERS],
            in_flight: 0,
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
        let scratch = std::mem::take(&mut self.inputs[slot]);
        match self.workers.submit(slot, transfer, scratch) {
            Ok(()) => {
                self.busy[slot] = true;
                self.in_flight += 1;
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
    fn wait(&mut self, slot: usize) -> Result<FileResult, ()> {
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
            in_flight,
        } = self;
        loop {
            let Some(slot) = (0..workers.len()).find(|&slot| !busy[slot]) else {
                break;
            };
            let Some(item) = items.iter_mut().find(|item| {
                matches!(
                    item,
                    PipeItem::Copy {
                        charged: false,
                        submitted: false,
                        submit_failed: false,
                        ..
                    }
                )
            }) else {
                break;
            };
            let PipeItem::Copy {
                transfer,
                slot: item_slot,
                staged,
                charged,
                submitted,
                submit_failed,
            } = item
            else {
                unreachable!("the scan only selects fresh copies");
            };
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
            let scratch = std::mem::take(&mut inputs[slot]);
            match workers.submit(slot, transfer, scratch) {
                Ok(()) => {
                    *item_slot = Some(slot);
                    *submitted = true;
                    busy[slot] = true;
                    *in_flight += 1;
                }
                Err(returned) => {
                    inputs[slot] = returned;
                    *submit_failed = true;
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
            Err(())
        }
    }))
    .unwrap_or(Err(()));
    let landed = result.is_ok();
    stats.completion(queue, &transfer, result, hr);
    if landed {
        landings.record(&transfer, 0, IoStats::default());
    }
    f.storage_batch.release_staging(queue, staged_bytes);
    true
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
                let prefix: VecDeque<Command> = lane.commands.drain(..=position).collect();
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
                            continue 'drain;
                        }
                        staging_deferred = true;
                        break;
                    }
                    let waited = if submit_failed {
                        Err(())
                    } else {
                        debug_assert!(submitted);
                        let worker_slot = slot.expect("submitted copy carries its slot");
                        pipe.wait(worker_slot)
                    };
                    let mut returned_scratch: Option<Vec<u8>> = None;
                    let mut landed_io = IoStats::default();
                    let mut landed_worker_jobs = 0;
                    let result = match waited {
                        Err(()) => Err(()),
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
                                        return Err(());
                                    }
                                    let bytes = match &data {
                                        FileData::Plain => scratch.as_slice(),
                                        FileData::Decoded(bytes) => bytes.as_slice(),
                                    };
                                    transfer.land(m, bytes)
                                }))
                                .unwrap_or(Err(()));
                            returned_scratch = Some(scratch);
                            landing
                        }
                    };
                    hol_bypasses = 0;
                    let landed = result.is_ok();
                    stats.completion(p, &transfer, result, &mut hr);
                    if landed {
                        landings.record(&transfer, landed_worker_jobs, landed_io);
                    }
                    if let (Some(worker_slot), Some(buf)) = (slot, returned_scratch) {
                        pipe.inputs[worker_slot] = buf;
                    }
                    f.storage_batch.release_staging(p, staged);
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
                            Err(())
                        }
                    }))
                    .unwrap_or(Err(()));
                    hol_bypasses = 0;
                    let landed = result.is_ok();
                    stats.completion(p, &transfer, result, &mut hr);
                    if landed {
                        landings.record(&transfer, 0, IoStats::default());
                    }
                    f.storage_batch.release_staging(p, staged_bytes);
                }
            }
            PipeItem::Marker(a, i) => {
                // Every copy queued before this marker has already been
                // written to guest memory above; fence those landings
                // before the status entry stops reporting PENDING.
                if landings.publish(&mut stats, service) {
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
                        } else if landings.publish(&mut stats, service) {
                            // Landings queued before this signal must be
                            // visible to any waiter the signal releases.
                            match handlers.signal(fence, value, m) {
                                Ok(0) => stats.fence_signaled += 1,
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
                    None => stats.fence_failed += 1,
                }
            }
            PipeItem::SetEvent(event) if !abort => {
                if std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|v| v == "1") {
                    eprintln!("[event-trace] DS drain signal queue={p:#x} event_ptr={event:p}");
                }
                // Landings queued before this event must be visible to
                // any thread the event wakes.
                if !landings.publish(&mut stats, service) {
                    items.push_front(PipeItem::SetEvent(event));
                    publish_deferred = true;
                    break 'drain;
                }
                let mut event = event.lock().expect("guest waitable state");
                let Waitable::Event { signaled, .. } = &mut *event else {
                    unreachable!("only validated events can be enqueued");
                };
                *signaled = true;
                drop(event);
                service.hooks.signal();
            }
            // Abort path: the copies ahead of this event are
            // cancelled unlanded and their status (if any) reports
            // ABORT, but the event itself still signals — a waiter
            // parked on it must wake to observe the abort instead
            // of hanging forever. (Staging/publish deferrals never
            // drop this command: the requeue paths above put it
            // back at the lane head for the next drain.)
            PipeItem::SetEvent(event) => {
                landings.discard();
                let mut event = event.lock().expect("guest waitable state");
                let Waitable::Event { signaled, .. } = &mut *event else {
                    unreachable!("only validated events can be enqueued");
                };
                *signaled = true;
                drop(event);
                service.hooks.signal();
            }
        }
    }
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
    if !publish_deferred && !landings.publish(&mut stats, service) {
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
            start.elapsed().as_nanos(),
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
    assert_eq!(f.storage_batch.statuses[&2].values, [FAIL, PENDING]);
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
    assert_eq!(f.storage_batch.statuses[&2].values, [FAIL, 0]);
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
    segment.record(&landing_test_transfer(0x1000, 16), 0, IoStats::default());
    segment.record(&landing_test_transfer(0x2000, 0), 0, IoStats::default());
    segment.record(&landing_test_transfer(0x3000, 8), 0, IoStats::default());
    segment.publish(&mut stats, &service);
    assert_eq!(stats.landings_published, 2);
    // The segment was cleared: a second publication (e.g. a fence signal
    // after a marker in the same drain) must not recount the landings.
    segment.publish(&mut stats, &service);
    assert_eq!(stats.landings_published, 2);
    segment.record(&landing_test_transfer(0x4000, 4), 0, IoStats::default());
    segment.publish(&mut stats, &service);
    assert_eq!(stats.landings_published, 3);
    // The fresh graphics context holds no guest-backed resource, so no
    // landing overlaps a texture and the sampled-suspect counter (which
    // only counts texture-overlapping landings) stays zero here.
    assert_eq!(stats.texture_landings_published, 0);
    assert_eq!(stats.same_frame_texture_landings, 0);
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
        &landing_test_transfer(0x1000, 16),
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
    replay_segment.record(&replay[0], 0, IoStats::default());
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
