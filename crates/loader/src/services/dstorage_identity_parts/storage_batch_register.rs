fn query(
    f: &Factory,
    lane: &Lane,
    memory: &mut GuestMemory,
    output: u64,
    extended: bool,
) -> Result<u64, ExitReason> {
    let mut info = [0u8; 40];
    info[0] = u8::from(lane.memory_source);
    info[8..10].copy_from_slice(&(lane.capacity as u16).to_le_bytes());
    info[10] = lane.priority as u8;
    info[16..24].copy_from_slice(&lane.name.to_le_bytes());
    let counts = if extended {
        info[24..32].copy_from_slice(&lane.options.to_le_bytes());
        32
    } else {
        24
    };
    let depth = lane.commands.len();
    let empty = (lane.capacity - 1).saturating_sub(depth) as u16;
    let until_auto = lane.auto_threshold().unwrap_or(0).saturating_sub(depth) as u16;
    info[counts..counts + 2].copy_from_slice(&empty.to_le_bytes());
    info[counts + 2..counts + 4].copy_from_slice(&until_auto.to_le_bytes());
    let info = &info[..counts + 8];
    if !range_free(f, output, info.len() as u64) {
        return Err(LIMIT);
    }
    memory
        .validate_access(output, info.len(), "write")
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_bytes(output, info)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

// Turn every descriptor error into an ordered queue item. No guest bytes
// are copied until submission, and an invalid request never pins a destination.
/// Parse `XENORA_DS_POLL_RELEASE_MS`: a millisecond count, default
/// 2000 when unset or unparsable (an explicit `0` is honored: the
/// next poll is already due). Factored out of
/// `held_page_poll_release` so the parse is testable without
/// touching the process env or the once-cache.
fn parse_ds_poll_release_ms(value: Option<&str>) -> Duration {
    value
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or(Duration::from_secs(2), Duration::from_millis)
}

/// How long a status entry may be polled continuously pending before
/// the poll releases the held page reads standing in front of its
/// marker (oracle `POLLING`): `XENORA_DS_POLL_RELEASE_MS`, default
/// 2 s, read once per process. This is the poll breaker only; the
/// separate timed hold is `held_page_hold_delay`
/// (`VICTORY_DSTORAGE_HOLD_MS`, storage_batch_create.rs) — either
/// path can release, and both default to 2 s independently. On the
/// first due poll of an episode the breaker also releases every
/// other lane whole (see the status handlers); repeat due polls
/// retry only the polled entry's marker lanes.
fn held_page_poll_release() -> Duration {
    static DELAY: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *DELAY.get_or_init(|| {
        parse_ds_poll_release_ms(
            std::env::var("XENORA_DS_POLL_RELEASE_MS").ok().as_deref(),
        )
    })
}

/// Boundary-trace gate for the DS wait-target discriminator
/// (`XENORA_DS_REQUEST_TRACE`, the same gate as `[DS-REQUEST]` /
/// `[DS-DRAIN]`): enqueue-kind, Submit-composition, fence-signal and
/// pending-poll lines naming the exact signal a guest waits on.
/// Cached: the status-poll path can run per guest spin iteration.
/// Total emitted lines are capped by `ds_trace_budget` so a traced
/// run cannot flood the log through a hot poll/enqueue loop.
fn ds_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_DS_REQUEST_TRACE").is_some())
}

static DS_TRACE_LINES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const DS_TRACE_LINE_CAP: u64 = 16_384;

fn ds_trace_budget() -> bool {
    DS_TRACE_LINES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < DS_TRACE_LINE_CAP
}

/// Process-wide pending-poll count, bumped O(1) (one relaxed atomic
/// increment) on every pending status poll. It mirrors the oracle's
/// global poll counter and rides in the release log line; it is NOT
/// the release trigger. The trigger stays the per-entry episode
/// clock (`note_status_poll`: elapsed since this entry's first
/// continuous pending poll, cleared on completion/re-enqueue/drop),
/// so deciding whether *some* entry is due never scans
/// `status_polls` or the lanes on a young poll — the polled entry
/// itself is the witness, and the only lane scan (the marker scan,
/// and on an episode's first due poll the all-lane widening scan)
/// runs at release time, amortized over the episode.
static DS_PENDING_POLLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn ds_note_pending_poll() -> u64 {
    DS_PENDING_POLLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// Gate for the timed-expiry scan (`expired_held_queues`) on the poll
/// path: the scan walks the held-batch clocks, so a guest spin-polling
/// a young status must not pay it per iteration. Steady polls consult
/// this single atomic stamp instead — the scan runs at most once per
/// `DS_EXPIRED_SCAN_INTERVAL_MS`, plus unconditionally on an episode's
/// first poll (a release-due transition; see the status handlers).
/// Between scans the watchdog still expires held batches on its own
/// tick, so gating the poll-side scan only bounds how *early* a poll
/// notices an expiry (≤ one interval behind a spinning guest), never
/// whether it happens. Stamp updates are relaxed atomics: no lock, no
/// clone, O(1) on the clean path.
static DS_EXPIRED_SCAN_STAMP_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
const DS_EXPIRED_SCAN_INTERVAL_MS: u64 = 50;

fn ds_poll_stamp_base() -> Instant {
    static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *BASE.get_or_init(Instant::now)
}

/// Whether the timed-expiry scan is due at `now`, stamping `now` when
/// it is. A zero stamp (never scanned, or the process-start instant)
/// always reads due.
fn ds_expired_scan_due(now: Instant) -> bool {
    let now_ms = now
        .checked_duration_since(ds_poll_stamp_base())
        .unwrap_or_default()
        .as_millis() as u64;
    let last_ms = DS_EXPIRED_SCAN_STAMP_MS.load(std::sync::atomic::Ordering::Relaxed);
    if last_ms == 0 || now_ms.saturating_sub(last_ms) >= DS_EXPIRED_SCAN_INTERVAL_MS {
        DS_EXPIRED_SCAN_STAMP_MS.store(now_ms, std::sync::atomic::Ordering::Relaxed);
        true
    } else {
        false
    }
}

// File-only zlib uses the staging budget for compressed input. Bound its
// separate output allocation too; chained formats retain the smaller cap.
fn request_limit(file_zlib: bool, staging: usize) -> usize {
    if file_zlib {
        staging.clamp(MAX_COPY, 32 * 1024 * 1024)
    } else {
        MAX_COPY
    }
}

fn request(
    f: &mut Factory,
    memory: &GuestMemory,
    service: &ServicesState,
    queue: u64,
    b: &[u8; 72],
) -> Result<(Transfer, bool), u64> {
    let lane = &f.storage_batch.queues[&queue];
    let options = q(b, 0);
    let destination = q(b, 8);
    let output = w(b, 24) as usize;
    let source_ptr = q(b, 32);
    let offset = q(b, 40);
    let input = w(b, 48) as usize;
    let mem = options & (1 << 22) != 0;
    // PAGE_DESTINATION (bit 21): reads into physical pages are held
    // for the guest's Submit (see `HeldPages` in storage_batch_create);
    // they enqueue normally and execute, to the destination mapped by
    // then, only on Submit, on the timed hold expiry, or on the
    // >2 s continuous-poll release in the status handlers below.
    let page_destination = options & (1 << 21) != 0;
    // PAGE_DESTINATION requests carry a page offset in the low 16
    // bits of the offset field: the rest is the (page-aligned)
    // source offset. Strip and carry it instead of rejecting the
    // request as E_INVALIDARG; the scatter landing enters the
    // first listed page at this offset.
    let page_offset = if page_destination {
        (offset & 0xffff) as usize
    } else {
        0
    };
    let effective_offset = if page_destination {
        offset & !0xffffu64
    } else {
        offset
    };
    let zlib = options & 1 != 0;
    // BCPack format number in bits 1-4 (0: none).
    let bcpack = ((options >> 1) & 0xf) as u8;
    // The buffer between a zlib stage and a BCPack stage (offset 52);
    // it has no meaning for a single-stage request.
    let intermediate = if zlib && bcpack != 0 {
        w(b, 52) as usize
    } else {
        0
    };
    // Any option bit outside the PAGE_DESTINATION / memory-source /
    // zlib / BCPack set is unsupported here: it falls into this gate
    // and the caller queues it as Command::Failed, completed in order
    // through the next status marker at drain. BCPack formats with no
    // decoder (2 and 8-15) take the same path.
    if options & !((1u64 << 22) | (1u64 << 21) | 1 | (0xfu64 << 1)) != 0
        || !matches!(bcpack, 0 | 1 | 3 | 4 | 5 | 6 | 7)
    {
        return Err(NOT_IMPL);
    }
    // The destination is deliberately not validated here: the guest
    // maps it only in its own Submit path, after enqueueing. Mapping
    // and range checks happen at execute time (`write_output`, and the
    // drain's range check), so a request whose destination is mapped
    // by Submit time succeeds instead of failing at enqueue.
    let limit = request_limit(!mem && zlib && bcpack == 0, f.staging_size);
    if mem != lane.memory_source
        || q(b, 16) != 0
        || !(1..=limit).contains(&input)
        || !(1..=limit).contains(&output)
        || intermediate > MAX_COPY
        // A plain copy must fit its destination; a shorter source is a
        // successful short copy (the tail stays unwritten). Compressed
        // requests relate input to output through their stages instead.
        || (!zlib && bcpack == 0 && input > output)
        || (mem && effective_offset != 0)
        || effective_offset.checked_add(input as u64).is_none()
        || lane.bytes > MAX_BYTES - PENDING_REQUEST_BYTES
    {
        return Err(CIV_INVALIDARG);
    }
    let source = if mem {
        let base = source_ptr
            .checked_add(effective_offset)
            .ok_or(CIV_INVALIDARG)?;
        memory
            .validate_access(base, input, "read")
            .map_err(|_| CIV_INVALIDARG)?;
        Source::Memory(base)
    } else {
        let file = f.files.get_mut(&source_ptr).ok_or(CIV_INVALIDARG)?;
        let handle = file.handle.ok_or(CIV_INVALIDARG)?;
        if file.pinned.is_none() {
            let backing = super::super::files::phoenix_pin_read_source(service, handle)
                .map_err(|_| CIV_INVALIDARG)?;
            file.pinned = Some(Arc::new(backing));
        }
        Source::File(
            Arc::clone(file.pinned.as_ref().ok_or(CIV_INVALIDARG)?),
            effective_offset,
        )
    };
    if std::env::var_os("XENORA_DS_REQUEST_TRACE").is_some() {
        eprintln!(
            "[DS-REQUEST] queue={queue:#x} page={page_destination} memory={mem} zlib={zlib} bcpack={bcpack} intermediate={intermediate} offset={offset:#x} input={input} output={output} destination={destination:#x} tag={:#x}", q(b, 56)
        );
    }
    Ok((
        Transfer {
            source,
            destination,
            input,
            output,
            zlib,
            bcpack,
            intermediate,
            tag: q(b, 56),
            page_destination,
            page_offset,
        },
        page_destination,
    ))
}

/// Number of held page reads on `queue`'s commands strictly before
/// the `(status, index)` marker, counted structurally from the
/// queued transfers (`Transfer::page_destination`).
fn held_prefix_count(f: &Factory, queue: u64, status: u64, index: usize) -> usize {
    let Some(lane) = f.storage_batch.queues.get(&queue) else {
        return 0;
    };
    let mut count = 0;
    for command in &lane.commands {
        match command {
            Command::Marker(array, entry) if *array == status && *entry == index => break,
            Command::Copy(transfer) if transfer.is_held_page() => count += 1,
            _ => {}
        }
    }
    count
}

/// Queues holding the `(status, index)` marker, in queue order: the
/// lanes a poll/timed release through that marker may run. The poll
/// breaker intentionally does not require a held-prefix key match
/// (see the status handlers): held keys are a side multiset keyed by
/// a transfer tuple, so a key mismatch must not disarm the breaker
/// for the plain (or held) batch standing in front of the marker.
fn queues_holding_marker(f: &Factory, status: u64, index: usize) -> Vec<u64> {
    f.storage_batch
        .queues
        .iter()
        .filter(|(_, lane)| {
            lane.commands.iter().any(|command| {
                matches!(command, Command::Marker(array, entry)
                    if *array == status && *entry == index)
            })
        })
        .map(|(queue, _)| *queue)
        .collect()
}

/// Whether `(status, index)` has left `PENDING`: its value was
/// published, or the status array itself was dropped by the marker's
/// final reference release. A deferred drain (staging/publish
/// deferral) requeues the marker with the entry still `PENDING`, so
/// this stays false then — exactly the signal the held-key
/// bookkeeping must respect before forgetting anything.
fn status_left_pending(f: &Factory, status: u64, index: usize) -> bool {
    match f.storage_batch.statuses.get(&status) {
        Some(st) => st.values.get(index).is_some_and(|value| *value != PENDING),
        None => true,
    }
}

/// Bounded always-on stall snapshot, taken once per poll episode at
/// the moment the entry first becomes due for the poll breaker
/// (`XENORA_DS_POLL_RELEASE_MS` of continuous pending polls). Trace
/// lines already cover this transition, but a title run normally has
/// tracing off, which is exactly when a silent stall needs a witness:
/// one `[DS-POLL-STUCK]` summary plus at most
/// `MAX_REPORTED_POLL_LANES` `[DS-POLL-LANE]` lines, each naming the
/// marker's position in its lane (`marker_pos`, copies/markers
/// queued ahead of it) and the lane's outstanding state. Together
/// they distinguish the three stall shapes without guessing: no lane
/// holds the marker (the title polls an entry nobody enqueued),
/// the marker is held behind queued commands, or the marker lane is
/// empty/deferred. The caller takes the episode's `stuck_reported`
/// flag first, so a spin-polling guest cannot flood the log; the scans
/// are the same O(lanes)/O(commands) work the release path already
/// does at this transition.
fn report_stuck_poll(
    f: &Factory,
    status: u64,
    index: usize,
    polls: u64,
    pending: Duration,
    marker_queues: usize,
    due_queues: usize,
) {
    eprintln!(
        "[DS-POLL-STUCK] status={status:#x} index={index} polls={polls} pending_ms={} \
         marker_queues={marker_queues} due_queues={due_queues} \
         staged={} budget={} deferred_lanes={} held_clocks={}",
        pending.as_millis(),
        f.storage_batch.staging_staged(),
        f.storage_batch.staging_budget(),
        f.storage_batch.deferred_queues().len(),
        f.storage_batch.held_pages.len(),
    );
    const MAX_REPORTED_POLL_LANES: usize = 8;
    let mut shown = 0;
    for (queue, lane) in &f.storage_batch.queues {
        let Some(position) = lane.commands.iter().position(|command| {
            matches!(command, Command::Marker(array, entry) if *array == status && *entry == index)
        }) else {
            continue;
        };
        if shown == MAX_REPORTED_POLL_LANES {
            eprintln!("[DS-POLL-LANE] further marker lanes omitted (bounded report)");
            break;
        }
        let mut copies_before = 0;
        let mut markers_before = 0;
        for command in lane.commands.iter().take(position) {
            match command {
                Command::Copy(_) => copies_before += 1,
                Command::Marker(..) => markers_before += 1,
                _ => {}
            }
        }
        let copies = lane
            .commands
            .iter()
            .filter(|command| matches!(command, Command::Copy(_)))
            .count();
        let markers = lane
            .commands
            .iter()
            .filter(|command| matches!(command, Command::Marker(..)))
            .count();
        let held = lane
            .commands
            .iter()
            .filter(|command| matches!(command, Command::Copy(t) if t.is_held_page()))
            .count();
        eprintln!(
            "[DS-POLL-LANE] queue={queue:#x} closed={} queued={} copies={copies} markers={markers} \
             held={held} marker_pos={position} copies_before={copies_before} \
             markers_before={markers_before} bytes={} first_failure={:#x}",
            lane.closed,
            lane.commands.len(),
            lane.bytes,
            lane.first_failure,
        );
        shown += 1;
    }
}

/// Whether the `(status, index)` marker on `queue` actually left
/// `PENDING` on that lane: the entry was published and this lane no
/// longer holds the marker (a deferred drain puts it back). Only
/// then may prefix held keys be forgotten for this lane.
fn marker_published_on_lane(f: &Factory, queue: u64, status: u64, index: usize) -> bool {
    if !status_left_pending(f, status, index) {
        return false;
    }
    let Some(lane) = f.storage_batch.queues.get(&queue) else {
        return true;
    };
    !lane.commands.iter().any(|command| {
        matches!(command, Command::Marker(array, entry)
            if *array == status && *entry == index)
    })
}

fn lane_is_empty(f: &Factory, queue: u64) -> bool {
    f.storage_batch
        .queues
        .get(&queue)
        .is_some_and(|lane| lane.commands.is_empty())
}

fn query_identity(
    f: &mut Factory,
    a: &Win64Args,
    m: &mut GuestMemory,
    identity: [u8; 16],
    status: bool,
) -> Result<u64, ExitReason> {
    if a.r8 == 0 {
        return Ok(E_POINTER);
    }
    let requested = if a.rdx == 0 {
        None
    } else {
        Some(iid(m, a.rdx)?)
    };
    output(m, a.r8, f)?;
    m.write_u64(a.r8, 0).map_err(ExitReason::MemoryFault)?;
    let Some(id) = requested else {
        return Ok(E_POINTER);
    };
    if id != UNKNOWN && id != identity {
        return Ok(E_NOINTERFACE);
    }
    let refs = if status {
        &mut f.storage_batch.statuses.get_mut(&a.rcx).ok_or(LIMIT)?.refs
    } else {
        &mut f.storage_batch.queues.get_mut(&a.rcx).ok_or(LIMIT)?.refs
    };
    *refs = refs.checked_add(1).ok_or(LIMIT)?;
    m.write_u64(a.r8, a.rcx).map_err(ExitReason::MemoryFault)?;
    Ok(0)
}
pub(super) fn register(
    reg: &mut ImportRegistry,
    shared: &Arc<Mutex<Factory>>,
    state: &Arc<super::super::ServicesState>,
) -> ([u64; 5], [u64; 14]) {
    spawn_held_watchdog(shared, state);
    let sn = [
        "StatusQI",
        "StatusAddRef",
        "StatusRelease",
        "StatusIsComplete",
        "StatusGetHResult",
    ];
    for (slot, name) in sn.into_iter().enumerate() {
        let shared = Arc::clone(shared);
        let service = Arc::clone(state);
        reg.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            let mut f = shared.lock().expect("storage factory");
            let st = f.storage_batch.statuses.get_mut(&a.rcx).ok_or(LIMIT)?;
            match slot {
                0 => {
                    let id = st.identity;
                    query_identity(&mut f, a, m, id, true)
                }
                1 => {
                    st.refs = st.refs.checked_add(1).ok_or(LIMIT)?;
                    Ok(st.refs as u64)
                }
                2 => {
                    let entries = st.values.len();
                    let result = drop_status(&mut f, m, a.rcx);
                    // If that was the last reference, the array is gone:
                    // forget its poll episodes so a reused heap address
                    // does not inherit a stale continuous-pending clock.
                    if result.is_ok()
                        && !f.storage_batch.statuses.contains_key(&a.rcx)
                    {
                        for index in 0..entries {
                            f.storage_batch.clear_status_poll(a.rcx, index);
                            f.storage_batch.forget_status_observed(a.rcx, index);
                        }
                    }
                    result
                }
                3 | 4 => {
                    // Status read, as in the reference model's
                    // status_result/is_complete pair, with one late
                    // release: requests normally start only at the
                    // guest's Submit (or the full/half-queue
                    // auto-drains in the queue handlers below) —
                    // never at a young poll, which would execute
                    // against destinations/pages the guest has not
                    // mapped yet in its own submit path. The
                    // exception is the poll breaker: once the entry
                    // has been polled continuously pending for
                    // held_page_poll_release() (XENORA_DS_POLL_RELEASE_MS,
                    // default 2 s), or a held batch
                    // in front of its marker has passed its timed
                    // hold (VICTORY_DSTORAGE_HOLD_MS, default 2 s),
                    // the poll releases everything through the
                    // marker, in queue order, logs the lane state
                    // once per poll episode, and only then reads
                    // the entry. The episode's first due poll also
                    // widens the release to every other lane (drained
                    // whole, in queue order — the oracle's
                    // `release_held(0)` analogue): the guest has been
                    // stuck pending on this entry for the full
                    // threshold while those lanes hold batches whose
                    // statuses nobody is polling, so they would never
                    // release at all. Widening runs once per episode
                    // (the `reported` flag below gates the scan);
                    // repeat due polls retry only the marker lanes,
                    // and a lane whose widened drain deferred is
                    // flagged for the watchdog's deferred retry. The
                    // breaker deliberately does not
                    // consult held-prefix key bookkeeping: those
                    // keys are a side multiset keyed by a transfer
                    // tuple (the page flag is not carried on
                    // `Transfer`), so a key mismatch must not
                    // disarm it. Plain reads in the prefix execute
                    // at the breaker; PAGE_DESTINATION reads
                    // execute as-is too (after hold expiry on the
                    // timed path, at the breaker on the poll path)
                    // — a stale page list then completes the read
                    // with an error through the marker instead of
                    // hanging the polling guest forever, and the
                    // oracle's late-list retry handles reissue. A
                    // young poll with no marker queued for the entry
                    // never executes anything; an aged one still
                    // widens to all lanes (the phantom-status case:
                    // the guest is stuck polling an entry nobody
                    // enqueued while real batches sit on other lanes).
                    //
                    // The index is a u32 parameter (as in EnqueueStatus
                    // above and in the reference model): the upper bits
                    // of rdx are not part of it.
                    let index = a.rdx as u32 as usize;
                    let Some(mut hr) = st.values.get(index).copied() else {
                        // Out-of-range index: the reference model reads
                        // E_INVALIDARG there, which IsComplete reports as
                        // done (!= E_PENDING). Match that completion shape
                        // instead of faulting the polling guest.
                        return Ok(if slot == 3 { 1 } else { CIV_INVALIDARG });
                    };
                    if hr == PENDING {
                        let now = Instant::now();
                        let (pending_for, polls, reported) =
                            f.storage_batch.note_status_poll(a.rcx, index, now);
                        let global_polls = ds_note_pending_poll();
                        let poll_release = held_page_poll_release();
                        let poll_due = pending_for >= poll_release;
                        // First due poll of this episode (`reported`
                        // is the per-episode once flag, set by the
                        // release logging below): widen to all lanes.
                        // Gate and trigger are both O(1) per poll —
                        // the episode clock above plus this flag — so
                        // young polls never scan lanes or episodes.
                        let widen_all = poll_due && !reported;
                        let hold = held_page_hold_delay();
                        // Candidate lanes are exactly those holding
                        // this entry's marker. A lane is due when
                        // the poll breaker fires (poll_release of
                        // continuous pending polls, held keys or not) or when
                        // its held batch's timed hold expired
                        // (tracked per lane, not per transfer key).
                        // Prefix keys are still collected, but only
                        // to forget them after a published release.
                        // The marker scan below is O(total queued
                        // commands across every lane) and runs under
                        // the Factory mutex on every pending poll —
                        // a guest spin-polling a status behind a
                        // multi-thousand-copy held batch paid that
                        // scan per iteration while neither release
                        // condition could fire. Defer it until a
                        // release is actually due: the poll breaker
                        // (`poll_due`, from the poll episode clock)
                        // or a lane whose held batch clock expired
                        // (clock-first check over the held-clock
                        // keys, no command scans while young). The
                        // due set is unchanged: marker queues
                        // filtered by `poll_due || expired(queue)`.
                        // The scan still runs on the rare traced
                        // polls (first poll, every 100k) so the
                        // `[DS-POLL-PENDING]` marker count stays
                        // exact when it prints. The timed-expiry scan
                        // is gated the same way (episode-first poll,
                        // then the atomic stamp interval below), so a
                        // steady young poll costs one episode-map probe
                        // plus the atomic poll counter/stamp and scans
                        // no lane and no entry.
                        let trace_poll = polls == 1 || polls % 100_000 == 0;
                        // Timed-expiry scan, gated to transitions so a
                        // steady young poll scans nothing: it runs on
                        // an episode's first poll (`trace_poll` at
                        // `polls == 1`) and at most once per
                        // `DS_EXPIRED_SCAN_INTERVAL_MS` thereafter
                        // (atomic stamp, see `ds_expired_scan_due`);
                        // `poll_due` skips it because the breaker
                        // already makes every marker lane due. The
                        // watchdog backstops expiry between scans.
                        let expired_queues: Vec<u64> = if poll_due {
                            Vec::new()
                        } else if trace_poll || ds_expired_scan_due(now) {
                            f.storage_batch.expired_held_queues(hold, now)
                        } else {
                            Vec::new()
                        };
                        let release_due = poll_due || !expired_queues.is_empty();
                        // Marker scan likewise only at release-due
                        // transitions, or on traced polls when tracing
                        // is actually on (exact count for the trace
                        // line below); untraced young polls skip it.
                        let marker_queues = if release_due || (trace_poll && ds_trace_enabled())
                        {
                            queues_holding_marker(&f, a.rcx, index)
                        } else {
                            Vec::new()
                        };
                        // Widened set, computed only on the episode's
                        // first due poll: every open lane still holding
                        // queued work, in queue order (one keys scan per
                        // episode, amortized — never on a young poll).
                        // Marker lanes in it still drain through the
                        // polled marker below; every other lane drains
                        // whole. On repeat due polls (or a timed-hold
                        // release) the due set is the marker lanes, as
                        // before.
                        let all_queues: Vec<u64> = if widen_all {
                            f.storage_batch
                                .queues
                                .iter()
                                .filter(|(_, lane)| {
                                    !lane.closed && !lane.commands.is_empty()
                                })
                                .map(|(queue, _)| *queue)
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let due_queues: Vec<u64> = if widen_all {
                            all_queues
                        } else if release_due {
                            marker_queues
                                .iter()
                                .copied()
                                .filter(|&queue| {
                                    poll_due || expired_queues.contains(&queue)
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                        // First due poll of the episode: one bounded,
                        // always-on snapshot before any release runs,
                        // with tracing off or on. Later due polls retry
                        // the same state and stay silent.
                        if widen_all && f.storage_batch.note_status_stuck_report(a.rcx, index) {
                            report_stuck_poll(
                                &f,
                                a.rcx,
                                index,
                                polls,
                                pending_for,
                                marker_queues.len(),
                                due_queues.len(),
                            );
                        }
                        // Wait-target discriminator: a guest polling
                        // PENDING forever is otherwise invisible (the
                        // breaker below logs only when a marker queue
                        // is due). One line per poll episode start,
                        // then every 100k polls, naming how many
                        // queues hold this entry's marker (0 = the
                        // guest polls a status nobody enqueued).
                        if ds_trace_enabled() && trace_poll && ds_trace_budget() {
                            eprintln!(
                                "[DS-POLL-PENDING] status={:#x} index={index} polls={polls} global_polls={global_polls} pending_ms={} marker_queues={} due_queues={} widen_all={widen_all}",
                                a.rcx,
                                pending_for.as_millis(),
                                marker_queues.len(),
                                due_queues.len(),
                            );
                        }
                        if !due_queues.is_empty() {
                            if !reported {
                                log_held_lanes(&f, "a queue holds what the title polls for");
                                let release_reason = if poll_due {
                                    format!("poll>={}ms", poll_release.as_millis())
                                } else {
                                    "timed hold expired".to_string()
                                };
                                eprintln!(
                                    "[DS-HELD-RELEASE] status={:#x} index={index} polls={polls} global_polls={global_polls} \
                                     pending_ms={} reason={} widen_all={widen_all} queues={}",
                                    a.rcx,
                                    pending_for.as_millis(),
                                    release_reason,
                                    due_queues
                                        .iter()
                                        .map(|queue| format!("{queue:#x}"))
                                        .collect::<Vec<_>>()
                                        .join(",")
                                );
                                f.storage_batch.mark_status_poll_reported(a.rcx, index);
                            }
                            // Refresh the watchdog capture before
                            // this release drain: if it defers
                            // (publish/staging), the watchdog retry
                            // replays it from this post-fill snapshot
                            // rather than a pre-Submit one.
                            capture_watchdog_memory(m, true);
                            for queue in &due_queues {
                                // Marker lanes (and every lane on a
                                // non-widened release) drain through
                                // the polled marker only; other lanes
                                // in a widened release drain whole.
                                let through_marker =
                                    !widen_all || marker_queues.contains(queue);
                                if through_marker {
                                    // Through-marker drain only: the
                                    // prefix reads run first, in order,
                                    // so the status completes behind
                                    // them; later commands stay queued
                                    // for their own submit or poll.
                                    if let Err(error) = drain_lane(
                                        &mut f,
                                        m,
                                        *queue,
                                        false,
                                        &service,
                                        Some((a.rcx, index)),
                                    ) {
                                        eprintln!(
                                            "[DS-HELD-RELEASE] queue={queue:#x} release failed ({error:?}); \
                                             held reads stay queued for the next Submit"
                                        );
                                        continue;
                                    }
                                    // `drain_lane` returns `Ok` for a
                                    // deferred drain too (staging or
                                    // publish deferral requeues the
                                    // prefix copies and this marker, the
                                    // entry still `PENDING`). Forget the
                                    // prefix's held keys only when this
                                    // lane's marker actually left
                                    // `PENDING`; forgetting them on a
                                    // deferred `Ok` would empty the held
                                    // set while the reads are still
                                    // queued, freezing the batch (the
                                    // retained poll episode below keeps
                                    // the breaker primed for the retry).
                                    if marker_published_on_lane(&f, *queue, a.rcx, index) {
                                        f.storage_batch
                                            .forget_held_page_if_none_queued(*queue);
                                    }
                                } else {
                                    // Widened lane: snapshot its markers
                                    // first (mirroring Submit) so a
                                    // published marker loses its poll
                                    // episode below. A deferred drain
                                    // requeues them still pending — the
                                    // drain flags the lane deferred, the
                                    // watchdog retries it, and held keys
                                    // and episodes survive until then
                                    // (only an emptied lane forgets its
                                    // held keys, as on Submit).
                                    let markers: Vec<(u64, usize)> = f
                                        .storage_batch
                                        .queues
                                        .get(queue)
                                        .map_or_else(Vec::new, |lane| {
                                            lane.commands
                                                .iter()
                                                .filter_map(|command| match command {
                                                    Command::Marker(array, entry) => {
                                                        Some((*array, *entry))
                                                    }
                                                    _ => None,
                                                })
                                                .collect()
                                        });
                                    match drain(&mut f, m, *queue, false, &service) {
                                        Ok(()) => {
                                            if lane_is_empty(&f, *queue) {
                                                f.storage_batch.clear_held_pages(*queue);
                                            }
                                            for (status, entry) in markers {
                                                if marker_published_on_lane(
                                                    &f, *queue, status, entry,
                                                ) {
                                                    f.storage_batch
                                                        .clear_status_poll(status, entry);
                                                }
                                            }
                                        }
                                        Err(error) => eprintln!(
                                            "[DS-HELD-RELEASE] queue={queue:#x} widened release failed ({error:?}); \
                                             held reads stay queued for the next Submit"
                                        ),
                                    }
                                }
                            }
                            let st = f.storage_batch.statuses.get(&a.rcx).ok_or(LIMIT)?;
                            hr = *st.values.get(index).ok_or(LIMIT)?;
                            if hr != PENDING {
                                f.storage_batch.clear_status_poll(a.rcx, index);
                            }
                        }
                    } else {
                        f.storage_batch.clear_status_poll(a.rcx, index);
                    }
                    // Guest-observed leg of the trace discriminator:
                    // this poll read a completed entry. Recorded
                    // once per completion epoch (reset on enqueue,
                    // creation, or final drop) whether or not the
                    // trace is on; the line prints only for the
                    // first observation, so a guest spin-polling a
                    // completed entry cannot flood the log, and a
                    // published-but-never-observed marker is visible
                    // in a traced run as a `[DS-MARKER-PUBLISH]`
                    // with no later `[DS-STATUS-OBSERVED]`.
                    if hr != PENDING
                        && f.storage_batch.note_status_observed(a.rcx, index)
                        && ds_trace_enabled()
                    {
                        eprintln!(
                            "[DS-STATUS-OBSERVED] status={:#x} index={index} hr={hr:#x} via={}",
                            a.rcx,
                            if slot == 3 {
                                "StatusIsComplete"
                            } else {
                                "StatusGetHResult"
                            }
                        );
                    }
                    Ok(if slot == 3 {
                        u64::from(hr != PENDING)
                    } else {
                        hr
                    })
                }
                _ => Err(LIMIT),
            }
        });
    }
    let qn = [
        "QueueQI",
        "QueueAddRef",
        "QueueRelease",
        "QueueEnqueueRequest",
        "QueueEnqueueStatus",
        "QueueSignal",
        "QueueSubmit",
        "QueueCancel",
        "QueueClose",
        "QueueErrorEvent",
        "QueueErrorRecord",
        "QueueQuery",
        "QueueSetEvent",
        "QueueQuery1",
    ];
    for (slot, name) in qn.into_iter().enumerate() {
        let shared = Arc::clone(shared);
        let service = Arc::clone(state);
        reg.register_with_status(PRIVATE,name,ServiceStatus::Partial,move|a,_,m|{
                let mut f=shared.lock().expect("storage factory");
                // The snapshot is shared across lanes. Refresh it on any enqueue
                // while a lane can be replayed, including a different queue.
                let replay_pending = !f.storage_batch.held_pages.is_empty()
                    || !f.storage_batch.deferred_lanes.is_empty();
                if matches!(slot, 3..=6 | 12) {
                    // Submit (slot 6) refreshes the watchdog capture only
                    // when it can release held page reads or retry a
                    // deferred lane: a plain Submit has nothing the
                    // watchdog could replay, so it must not pay a full
                    // address-space deep clone. Enqueue-shaped calls
                    // coalesce against the mapping fingerprint/age bound
                    // (see `capture_watchdog_memory`) so a burst of
                    // thousands of enqueues pays one deep clone per
                    // batch, not one per copy.
                    let forced =
                        slot == 6 && f.storage_batch.needs_watchdog_capture(a.rcx);
                    if (slot != 6 && replay_pending) || forced {
                        capture_watchdog_memory(m, forced);
                    }
                }
                if matches!(slot, 11 | 13) {
                    // Timed release: held page reads whose hold has
                    // expired start on this call (the next DS call on
                    // the lane after VICTORY_DSTORAGE_HOLD_MS), ahead
                    // of the query counts.
                    let p=a.rcx;
                    if f.storage_batch.queues.get(&p).is_some_and(|lane|!lane.closed)
                        && f.storage_batch.held_page_expired(p, held_page_hold_delay(), Instant::now())
                    {
                        log_held_lanes(&f, "held page reads timed out");
                        eprintln!("[DS-HELD-RELEASE] queue={p:#x} reason=timed hold expired (Query)");
                        capture_watchdog_memory(m, true);
                        match drain(&mut f, m, p, false, &service) {
                            // A deferred drain returns Ok too, with
                            // the copies/markers requeued and still
                            // pending: only a lane the drain actually
                            // emptied may forget its held keys.
                            Ok(()) if lane_is_empty(&f, p)=>f.storage_batch.clear_held_pages(p),
                            Ok(())=>eprintln!("[DS-HELD-RELEASE] queue={p:#x} timed release deferred; held reads stay queued"),
                            Err(error)=>eprintln!("[DS-HELD-RELEASE] queue={p:#x} timed release failed ({error:?}); held reads stay queued"),
                        }
                    }
                    let lane = f.storage_batch.queues.get(&a.rcx).ok_or(LIMIT)?;
                    if lane.closed {
                        return Err(LIMIT);
                    }
                    return query(&f, lane, m, a.rdx, slot == 13);
                }
                let fence_handlers=f.d3d_fence.clone();
                let p=a.rcx;
                // Timed release, evaluated at the next enqueue on this
                // lane: expired held page reads drain (in order, with
                // the status behind them) before the new command is
                // accepted, instead of executing against page lists
                // the guest is still filling in its submit path.
                // Held-count scan gate: a lane's held batch clock
                // is inserted at its first held enqueue and removed
                // only when no held read remains queued (or on
                // clear after a draining release), so no clock
                // means no held reads and the O(commands) count
                // scan is skipped for plain batches. With a clock,
                // stop at the first held copy even on long lanes.
                let mut held_pages_pending=f.storage_batch.held_pages.contains_key(&p)&&f.storage_batch.has_held_page(p);
                if matches!(slot, 3..=5 | 12)
                    && held_pages_pending
                    && f.storage_batch.queues.get(&p).is_some_and(|lane|!lane.closed)
                    && f.storage_batch.held_page_expired(p, held_page_hold_delay(), Instant::now())
                {
                    log_held_lanes(&f, "held page reads timed out");
                    eprintln!("[DS-HELD-RELEASE] queue={p:#x} reason=timed hold expired (Enqueue)");
                    capture_watchdog_memory(m, true);
                    match drain(&mut f, m, p, false, &service) {
                        // As on Query: a deferred Ok (requeued,
                        // still-pending commands) must not forget
                        // the held keys or disarm later releases.
                        Ok(()) if lane_is_empty(&f, p)=>{f.storage_batch.clear_held_pages(p);held_pages_pending=false},
                        Ok(())=>eprintln!("[DS-HELD-RELEASE] queue={p:#x} timed release deferred; held reads stay queued"),
                        Err(error)=>eprintln!("[DS-HELD-RELEASE] queue={p:#x} timed release failed ({error:?}); held reads stay queued"),
                    }
                }
                let lane=f.storage_batch.queues.get_mut(&a.rcx).ok_or(LIMIT)?;
                match slot {
                    0=>{let id=lane.identity;return query_identity(&mut f,a,m,id,false)},
                    1=>{lane.refs=lane.refs.checked_add(1).ok_or(LIMIT)?;return Ok(lane.refs as u64)},
                    2=>{lane.refs=lane.refs.checked_sub(1).ok_or(LIMIT)?;let n=lane.refs;if n==0{drain(&mut f,m,p,true,&service)?;f.storage_batch.clear_held_pages(p);f.storage_batch.queues.remove(&p);if !m.release_heap_allocation(PROCESS_HEAP,p){return Err(LIMIT)}}return Ok(n as u64)},
                    8=>{lane.closed=true;drain(&mut f,m,p,true,&service)?;f.storage_batch.clear_held_pages(p);return Ok(0)},
                    _=>{}
                }
                if matches!(slot, 9 | 10) {return Ok(NOT_IMPL)}
                if lane.closed{return Err(LIMIT)}
                // Automatic drains restore the reference queue
                // model, evaluated before accepting the incoming
                // command (which is always preserved behind whatever
                // this drain ran):
                //
                // - Full queue (one slot always stays free; usable
                //   capacity is capacity-1, matching Query's empty
                //   count): the next enqueue would block, so the
                //   whole FIFO submits as-is — including any
                //   unexpired held PAGE_DESTINATION reads, whose
                //   page lists may not be filled yet (a stale list
                //   completes that read with an error through its
                //   marker rather than freezing the queue; the
                //   oracle's late-list retry handles reissue).
                //   Held reads no longer exempt the lane here.
                // - Half-full queue, on automatic queues only
                //   (`auto_threshold`: explicit-submit queues report
                //   no threshold and keep their Submit-only shape):
                //   the plain prefix submits — leading plain reads
                //   and the markers ahead of the first held page
                //   read run in order, the held read and everything
                //   behind it (including the status behind it) stay
                //   queued. See `drain_plain_prefix`.
                //
                // A failed or deferred auto-drain must not trap this
                // enqueue or lose the incoming command: log it and
                // fall through, deferring the queued commands (still
                // in FIFO order) to the guest's next Submit or a
                // later auto-drain, and queue the new command behind
                // them. The lane may then exceed usable capacity
                // until that drain; completion stays in-order
                // because nothing is reordered or dropped.
                if matches!(slot, 3..=5 | 12) && !lane.commands.is_empty() {
                    let depth = lane.commands.len();
                    let capacity = lane.capacity;
                    let auto_enabled = lane.auto_threshold().is_some();
                    let full_at = capacity.max(2);
                    let half_at = ((full_at + 1) / 2).max(1);
                    if depth + 1 >= full_at {
                        if held_pages_pending {
                            static WARN_FULL_HELD: std::sync::Once = std::sync::Once::new();
                            WARN_FULL_HELD.call_once(|| {
                                eprintln!(
                                    "[DS-HELD-RELEASE] queue={p:#x} reason=full queue submits held page reads as-is"
                                )
                            });
                        }
                        match drain(&mut f, m, p, false, &service) {
                            // Deferred Ok: commands were requeued
                            // still pending, so the held keys must
                            // survive for the retry (as on poll).
                            Ok(()) if lane_is_empty(&f, p) => {
                                f.storage_batch.clear_held_pages(p);
                            }
                            Ok(()) => {}
                            Err(error) => eprintln!(
                                "[DS-AUTODRAIN] queue={p:#x} auto-drain failed ({error:?}); \
                                 deferring held commands to next Submit and preserving this enqueue"
                            ),
                        }
                    } else if auto_enabled && depth + 1 >= half_at {
                        match drain_plain_prefix(&mut f, m, p, &service) {
                            Ok(_) if lane_is_empty(&f, p) => {
                                f.storage_batch.clear_held_pages(p);
                            }
                            Ok(_) => {}
                            Err(error) => eprintln!(
                                "[DS-AUTODRAIN] queue={p:#x} half-full auto-drain failed ({error:?}); \
                                 deferring held commands to next Submit and preserving this enqueue"
                            ),
                        }
                    }
                }
                let mut queued_held_page = false;
                let mut queued_poll_to_clear: Option<(u64, usize)> = None;
                let command = match slot {
                    3 => {
                        let mut b = [0; 72];
                        let transfer = read(m, a.rdx, &mut b)
                            .map_err(|_| CIV_INVALIDARG)
                            .and_then(|()| request(&mut f, m, &service, p, &b));
                        match transfer {
                            Ok((transfer, page_destination)) => {
                                if page_destination {
                                    queued_held_page = true;
                                }
                                Command::Copy(transfer)
                            }
                            Err(hr) => {
                                // The general trace budget can expire before the first bad request.
                                static FAILURES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                                if FAILURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4
                                    || (ds_trace_enabled() && ds_trace_budget()) {
                                    eprintln!("[DS-ENQUEUE-FAILED] queue={p:#x} hr={hr:#x} tag={:#x} options={:#x} destination={:#x} output={} source={:#x} offset={:#x} input={}",
                                        q(&b, 56), q(&b, 0), q(&b, 8), w(&b, 24), q(&b, 32), q(&b, 40), w(&b, 48));
                                }
                                Command::Failed { hr, tag: q(&b, 56) }
                            }
                        }
                    }
                    4 => {
                        let i = a.r8 as u32 as usize;
                        let Some(st) = f.storage_batch.statuses.get_mut(&a.rdx) else {
                            return Ok(CIV_INVALIDARG);
                        };
                        let Some(entry) = st.values.get_mut(i) else {return Ok(CIV_INVALIDARG)};
                        let Some(refs) = st.refs.checked_add(1) else {return Ok(E_OUTOFMEMORY)};
                        st.refs = refs;
                        *entry = PENDING;
                        // A re-enqueued entry starts a fresh continuous
                        // pending-poll episode.
                        queued_poll_to_clear = Some((a.rdx, i));
                        if ds_trace_enabled() && ds_trace_budget() {
                            eprintln!("[DS-ENQUEUE-STATUS] queue={p:#x} status={:#x} index={i}", a.rdx);
                        }
                        Command::Marker(a.rdx, i)
                    }
                    5 => {
                        let (fence, value) = (a.rdx, a.r8);
                        if fence != 0 && value != u64::MAX
                            && fence_handlers.is_some_and(|h| h.retain(fence, m))
                        {
                            if ds_trace_enabled() && ds_trace_budget() {
                                eprintln!("[DS-ENQUEUE-FENCE] queue={p:#x} fence={fence:#x} value={value}");
                            }
                            Command::SignalFence(fence, value)
                        } else {
                            static WARN: std::sync::Once = std::sync::Once::new();
                            WARN.call_once(|| eprintln!("[DS-FENCE] skipped unavailable fence {fence:#x} on queue {p:#x}"));
                            if ds_trace_enabled() && ds_trace_budget() {
                                eprintln!("[DS-ENQUEUE-FENCE] queue={p:#x} fence={fence:#x} value={value} result=skipped");
                            }
                            Command::SkippedFence
                        }
                    }
                    6 => {
                        // First-submit latch for the staging-size gate
                        // (clause (a) of `State::note_guest_submit`):
                        // any QueueSubmit submits this factory, even on
                        // an empty lane, so set it before the drain.
                        f.storage_batch.note_guest_submit();
                        // Explicit Submit releases every held page read
                        // on this lane, in order, with the status
                        // behind them (drain runs the whole FIFO).
                        let markers: Vec<(u64, usize)> = f.storage_batch.queues.get(&p).map_or_else(Vec::new, |lane| {
                            lane.commands.iter().filter_map(|command| match command {
                                Command::Marker(array, entry) => Some((*array, *entry)),
                                _ => None,
                            }).collect()
                        });
                        if ds_trace_enabled() && ds_trace_budget() {
                            let lane = f.storage_batch.queues.get(&p);
                            let queued = lane.map_or(0, |lane| lane.commands.len());
                            let copies = lane.map_or(0, |lane| {
                                lane.commands
                                    .iter()
                                    .filter(|command| matches!(command, Command::Copy(_)))
                                    .count()
                            });
                            let fences_n = lane.map_or(0, |lane| {
                                lane.commands
                                    .iter()
                                    .filter(|command| {
                                        matches!(
                                            command,
                                            Command::SignalFence(..) | Command::SkippedFence
                                        )
                                    })
                                    .count()
                            });
                            let events_n = lane.map_or(0, |lane| {
                                lane.commands
                                    .iter()
                                    .filter(|command| matches!(command, Command::SetEvent(_)))
                                    .count()
                            });
                            eprintln!("[DS-SUBMIT] queue={p:#x} queued={queued} copies={copies} markers={} fences={fences_n} events={events_n}", markers.len());
                        }
                        drain(&mut f, m, p, false, &service)?;
                        // Only a drain that actually emptied the
                        // lane (markers published, nothing requeued
                        // by a staging/publish deferral) forgets the
                        // held keys and the poll episodes; a deferred
                        // Ok leaves both in place for the retry.
                        if lane_is_empty(&f, p) {
                            f.storage_batch.clear_held_pages(p);
                        }
                        let markers_total = markers.len();
                        let mut markers_published = 0usize;
                        for (status, index) in markers {
                            if marker_published_on_lane(&f, p, status, index) {
                                markers_published += 1;
                                f.storage_batch.clear_status_poll(status, index);
                            }
                        }
                        if ds_trace_enabled() && ds_trace_budget() {
                            eprintln!("[DS-SUBMIT-DONE] queue={p:#x} held={} markers_published={markers_published}/{markers_total}", f.storage_batch.queues.get(&p).map_or(0, |lane| lane.commands.len()));
                        }
                        return Ok(0)
                    }
                    7 => {
                        {
                            let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
                            lane.commands.retain(|cmd| match cmd {
                                Command::Copy(r) if super::ds_tag_matches(r.tag, a.rdx, a.r8) => {
                                    lane.bytes -= r.cost();
                                    false
                                }
                                Command::Failed {tag, ..} => !super::ds_tag_matches(*tag, a.rdx, a.r8),
                                _ => true,
                            });
                        }
                        // Cancelled copies are no longer held reads;
                        // drop the batch clock if none remain queued.
                        f.storage_batch.forget_held_page_if_none_queued(p);
                        if lane_is_empty(&f, p) {
                            f.storage_batch.forget_deferred(p);
                        }
                        return Ok(0)
                    }
                    12 => {
                        let Ok(event) = retain_event(&service, a.rdx) else {return Ok(CIV_INVALIDARG)};
                        if std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|v| v == "1") {
                            eprintln!("[event-trace] DS QueueSetEvent queue={p:#x} handle={:#x} event_ptr={:p}", a.rdx, event);
                        }
                        if ds_trace_enabled() && ds_trace_budget() {
                            eprintln!("[DS-ENQUEUE-EVENT] queue={p:#x} handle={:#x} event_ptr={:p}", a.rdx, event);
                        }
                        Command::SetEvent(event)
                    }
                    _ => return Ok(NOT_IMPL),
                };
                #[cfg(target_os = "macos")]
                if let Command::Copy(request) = &command
                    && let Some(workers) = &f.storage_batch.workers
                {
                    workers.advise(request);
                }
                let lane_was_empty = {
                    let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
                    if let Command::Copy(request) = &command {
                        lane.bytes += request.cost();
                    }
                    let was_empty = lane.commands.is_empty();
                    lane.commands.push_back(command);
                    was_empty
                };
                if queued_held_page {
                    // First held request: the factory lock excludes the watchdog
                    // until both the snapshot and the clock are installed.
                    // A plain drain that defers captures at the deferral site.
                    if !replay_pending {
                        capture_watchdog_memory(m, false);
                    }
                    f.storage_batch.note_held_page(p, Instant::now());
                }
                if let Some((status, index)) = queued_poll_to_clear {
                    f.storage_batch.clear_status_poll(status, index);
                    // Re-enqueue starts a new completion epoch for
                    // the guest-observed leg as well.
                    f.storage_batch.forget_status_observed(status, index);
                }
                // Register-side `[ds-segments]` peek, only on the
                // empty-to-non-empty transition (a state change, not
                // per-enqueue): held now counts this command, totals
                // and generation are unchanged until a drain records
                // the pass. Young polls never reach this path.
                if lane_was_empty {
                    note_ds_segments_peek(
                        p,
                        ds_segment_counts(&f, p, &DsSegmentInputs::default()),
                    );
                }
                Ok(0)
            });
    }
    let expose = |name: &str| {
        reg.dynamic_trampolines()
            .expose(reg.service_index(PRIVATE, name).expect("storage method"))
    };
    (sn.map(expose), qn.map(expose))
}

/// Latest guest-memory clone captured from a DS queue call, for the
/// held-batch watchdog below. `GuestMemory` clones share the mapped
/// host backing; the wrapper's `Send` assertion covers handing the
/// clone to the watchdog thread, which only ever drains under the
/// Factory lock (the same lock every DS handler holds while it
/// lands bytes through its own clone).
struct WatchdogMemory {
    memory: Option<GuestMemory>,
    /// Mapping fingerprint (`guest_memory_fingerprint`) of the
    /// captured copy; valid while `memory` is `Some`.
    fingerprint: u64,
    /// When the captured copy was cloned; bounds how stale a
    /// coalesced capture may get (see `capture_watchdog_memory`).
    captured_at: Option<Instant>,
}
// SAFETY: see the field comment above.
unsafe impl Send for WatchdogMemory {}

fn watchdog_memory_slot() -> &'static Mutex<WatchdogMemory> {
    static SLOT: std::sync::OnceLock<Mutex<WatchdogMemory>> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| {
        Mutex::new(WatchdogMemory {
            memory: None,
            fingerprint: 0,
            captured_at: None,
        })
    })
}

/// Upper bound on the age of a coalesced watchdog capture: a DS call
/// arriving at least this long after the last clone always refreshes
/// it, so byte-level guest changes that no mapping change (and no
/// Submit) announces can keep a capture stale for at most this long.
/// 250 ms is far below the 2 s held-batch hold and the poll-release
/// thresholds, so a watchdog drain always works from a snapshot at
/// most this old unless the guest has made no DS call at all in the
/// interval (in which case nothing fresher exists to capture).
const WATCHDOG_CAPTURE_MAX_AGE: Duration = Duration::from_millis(250);

/// Cheap mapping fingerprint of a guest address space: a mix over
/// its occupied intervals (region count and bounds only, never the
/// mapped bytes), so it costs O(regions) instead of the O(bytes)
/// deep clone it gates. Changes exactly when mappings are added,
/// removed or resized; plain byte writes into existing mappings are
/// covered by the forced refresh on Submit (the guest fills its
/// page lists immediately before submitting) and by the age bound
/// in `watchdog_capture_due`.
fn guest_memory_fingerprint(m: &GuestMemory) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    let mut mix = |value: u64| {
        hash ^= value;
        hash = hash.wrapping_mul(PRIME);
    };
    m.visit_occupied_intervals(|start, end| {
        mix(start);
        mix(end);
    });
    hash
}

/// Whether a DS call must refresh the watchdog capture with a fresh
/// clone. `forced` (Submit, or a poll/Query timed release about to
/// drain) always refreshes: those calls follow the guest's own
/// page-list filling in program order, so the clone is current with
/// the batch it may later have to retry. Otherwise a capture is
/// refreshed only when it is missing, older than
/// `WATCHDOG_CAPTURE_MAX_AGE`, or the guest mappings changed since
/// it was taken. A young capture over unchanged mappings can only
/// differ from the live space by byte writes made after it was
/// taken, and any guest path that writes page lists and then relies
/// on a host-side drain goes through Submit or a timed release
/// (both forced) or keeps calling DS (age bound) — the coalescing
/// therefore preserves the freshness the always-refresh capture
/// was restored for, without paying a full deep clone (every dense
/// region's bytes) on every enqueue of a multi-thousand-copy burst.
fn watchdog_capture_due(
    forced: bool,
    has_capture: bool,
    age: Option<Duration>,
    fingerprint_changed: bool,
) -> bool {
    forced
        || !has_capture
        || age.is_none_or(|age| age >= WATCHDOG_CAPTURE_MAX_AGE)
        || fingerprint_changed
}

fn capture_watchdog_memory(m: &GuestMemory, forced: bool) {
    let slot_mutex = watchdog_memory_slot();
    // Decide under the slot lock, clone outside it: the caller holds
    // the Factory lock (every DS handler does), and the watchdog
    // drains only under that same lock after locking this slot, so
    // no drain can take the slot while a capture is in flight.
    let (due, fingerprint) = {
        let Ok(slot) = slot_mutex.lock() else {
            return;
        };
        let has_capture = slot.memory.is_some();
        let age = slot.captured_at.map(|at| at.elapsed());
        if forced
            || !has_capture
            || age.is_none_or(|age| age >= WATCHDOG_CAPTURE_MAX_AGE)
        {
            // Refreshing regardless: still record the current
            // fingerprint so later calls can coalesce against it.
            // This is O(regions), negligible next to the clone.
            (true, guest_memory_fingerprint(m))
        } else {
            let fingerprint = guest_memory_fingerprint(m);
            (
                watchdog_capture_due(
                    forced,
                    has_capture,
                    age,
                    fingerprint != slot.fingerprint,
                ),
                fingerprint,
            )
        }
    };
    if !due {
        return;
    }
    let cloned = m.clone();
    if let Ok(mut slot) = slot_mutex.lock() {
        slot.memory = Some(cloned);
        slot.fingerprint = fingerprint;
        slot.captured_at = Some(Instant::now());
    }
}

/// Watchdog tick bounds. The tick used to be a fixed 1 s sleep, so a
/// held batch whose 2 s hold expired just after a tick waited up to
/// a further second before its completions became visible (and a
/// deferred lane retry inherited the same quantization) — visible
/// as `storage_completed` sitting flat for whole seconds while a
/// parked guest waited. The tick is now adaptive: sleep until the
/// earliest held-batch expiry, clamped to
/// [`DS_WATCHDOG_MIN_DELAY`, `DS_WATCHDOG_IDLE_DELAY`]; while a
/// deferred lane awaits retry use `DS_WATCHDOG_DEFERRED_DELAY`
/// (a publish-deferred retry re-reads its bounded replay segment,
/// so its cadence must stay well below a busy loop); with no held
/// clock and nothing deferred, poll at the idle cadence — one
/// Factory lock + slot check four times a second, never a spin.
const DS_WATCHDOG_IDLE_DELAY: Duration = Duration::from_millis(250);
const DS_WATCHDOG_DEFERRED_DELAY: Duration = Duration::from_millis(200);
const DS_WATCHDOG_MIN_DELAY: Duration = Duration::from_millis(10);

/// Next watchdog sleep from the earliest held-batch expiry (if
/// any), whether a deferred lane is pending retry, and `now`.
/// Pure so the tick policy is testable without a real thread:
/// deferred work wins (its retry is due immediately, at the
/// deferred cadence), then the expiry instant clamped into
/// [min, idle], then the idle cadence when nothing is held.
fn ds_watchdog_delay(
    earliest_expiry: Option<Instant>,
    deferred_pending: bool,
    now: Instant,
) -> Duration {
    if deferred_pending {
        return DS_WATCHDOG_DEFERRED_DELAY;
    }
    match earliest_expiry {
        None => DS_WATCHDOG_IDLE_DELAY,
        Some(expiry) => expiry
            .checked_duration_since(now)
            .unwrap_or_default()
            .max(DS_WATCHDOG_MIN_DELAY)
            .min(DS_WATCHDOG_IDLE_DELAY),
    }
}

/// Queues with a deferred drain awaiting watchdog retry that can
/// actually run: the lane exists and is not closed. (A closed lane was
/// abort-drained at close; a removed lane has nothing left to drain.)
/// The watchdog's due filter already requires an open lane, so its
/// tick cadence and its idle capture-clear gate must use this
/// eligible set — a stale flag for a gone/closed lane would otherwise
/// pin the tick at the deferred cadence and block the capture clear
/// forever, for work that can never run.
fn ds_open_deferred_queues(f: &Factory) -> Vec<u64> {
    f.storage_batch
        .deferred_queues()
        .into_iter()
        .filter(|queue| {
            f.storage_batch
                .queues
                .get(queue)
                .is_some_and(|lane| !lane.closed)
        })
        .collect()
}

/// Forget deferred flags whose lane is gone or closed (see
/// `ds_open_deferred_queues`): left in place they would keep
/// `ds_watchdog_delay` at the deferred cadence and the idle capture
/// clear gated off forever. Pruning only removes flags for lanes the
/// due filter could never select, so no retryable work is lost; a
/// lane that later reappears at the same address starts unflagged
/// (queue creation already forgets any stale flag for its address).
fn ds_prune_stale_deferred(f: &mut Factory) {
    let stale: Vec<u64> = f
        .storage_batch
        .deferred_queues()
        .into_iter()
        .filter(|queue| {
            !f.storage_batch
                .queues
                .get(queue)
                .is_some_and(|lane| !lane.closed)
        })
        .collect();
    for queue in stale {
        f.storage_batch.forget_deferred(queue);
    }
}

/// Spawn the held-batch watchdog once per process (mirroring the
/// oracle's independent release thread): on its adaptive tick
/// (see `ds_watchdog_delay`), expire held PAGE_DESTINATION batches
/// past the hold delay and drain them, whether or not the guest
/// makes another DS call. The same tick retries lanes whose last
/// drain ended staging/publish-deferred (`[DS-DEFER-RETRY]`): a
/// deferred fence/event/marker publication strands a guest parked
/// INFINITE on that signal, because no further DS call from it
/// will ever retry the drain. This matters when the guest main
/// thread parks INFINITE on an event the DS completion should
/// set: no poll/Query/Enqueue would ever recur to evaluate the
/// timed release, and the event would never fire. The thread
/// sleeps (never spins: every path sleeps at least
/// `DS_WATCHDOG_MIN_DELAY`, and idle ticks sleep the idle cadence)
/// and lives for the process, as the oracles' do. One
/// `[DS-HELD-RELEASE] reason=watchdog` line per held batch.
fn spawn_held_watchdog(shared: &Arc<Mutex<Factory>>, state: &Arc<super::super::ServicesState>) {
    static WATCHDOG: std::sync::Once = std::sync::Once::new();
    static REPORTED: std::sync::OnceLock<Mutex<std::collections::BTreeSet<(u64, String)>>> =
        std::sync::OnceLock::new();
    WATCHDOG.call_once(|| {
        let shared = Arc::clone(shared);
        let service = Arc::clone(state);
        let reported = REPORTED.get_or_init(|| Mutex::new(Default::default()));
        std::thread::spawn(move || {
            // UTILITY QoS (as the file workers): the 1 s sleep must
            // not run at DEFAULT priority. The lock+drain section
            // below promotes to DEFAULT via `DsWatchdogDrainGuard`
            // and demotes back before the next sleep.
            apply_host_qos(QOS_CLASS_UTILITY);
            let reported = reported;
            // Adaptive tick (see `ds_watchdog_delay`): recomputed
            // under the Factory lock on every pass before sleeping.
            let mut tick_delay = DS_WATCHDOG_IDLE_DELAY;
            loop {
                std::thread::sleep(tick_delay);
                // Promote-on-wait for the lock+drain section only:
                // this thread blocks on file workers and on the
                // Factory mutex while draining, and the guard
                // restores UTILITY before the next sleep. The
                // marker also classifies worker jobs submitted by
                // this drain as watchdog-triggered (workers stay
                // at UTILITY for them; see `DsQosGuard`).
                let _watchdog_drain = DsWatchdogDrainGuard::enter();
                let mut f = match shared.lock() {
                    Ok(f) => f,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let hold = held_page_hold_delay();
                let now = Instant::now();
                // Deferred flags for lanes that are gone or closed can
                // never become due (the due filter below requires an
                // open lane): prune them first so the deferred
                // cadence and the idle capture-clear gate (R1 fix:
                // gated on `next_held_expiry` below) only ever see
                // lanes that can actually be retried. Eligible
                // deferred lanes are always due, so `due` below
                // retries them on this same tick.
                ds_prune_stale_deferred(&mut f);
                let deferred = ds_open_deferred_queues(&f);
                let due: Vec<u64> = f
                    .storage_batch
                    .queues
                    .iter()
                    .filter(|(queue, lane)| {
                        !lane.closed
                            && (f.storage_batch.held_page_expired(**queue, hold, now)
                                || deferred.contains(queue))
                    })
                    .map(|(queue, _)| *queue)
                    .collect();
                // Recompute the next tick under the lock: deferred
                // retry cadence, else sleep until the earliest held
                // expiry (clamped), else the idle cadence.
                let next_expiry = f.storage_batch.next_held_expiry(hold);
                tick_delay = ds_watchdog_delay(
                    next_expiry,
                    !deferred.is_empty(),
                    now,
                );
                if due.is_empty() {
                    // No held/deferred work due YET. Release the
                    // captured guest-memory copy only when no held
                    // clock is open either: clearing it while a batch
                    // is held-but-unexpired strands that batch — at
                    // expiry the watchdog finds due work but no
                    // capture, and a guest parked INFINITE on the
                    // fence/event (no further DS call to re-capture)
                    // waits forever. Clearing is safe only when
                    // nothing can become due without a new DS call.
                    if next_expiry.is_none() && deferred.is_empty()
                        && let Ok(mut slot) = watchdog_memory_slot().lock() {
                        slot.memory = None;
                        slot.captured_at = None;
                    }
                    continue;
                }
                // Take the captured guest-memory copy only once work is
                // known to be due; idle ticks above never pay for it.
                // Draining in place (restored below) avoids a second
                // full deep copy per due tick.
                let mut taken_slot = false;
                let mut memory = {
                    let Ok(mut slot) = watchdog_memory_slot().lock() else {
                        tick_delay = DS_WATCHDOG_DEFERRED_DELAY;
                        continue;
                    };
                    match slot.memory.take() {
                        Some(m) => {
                            taken_slot = true;
                            m
                        }
                        None => {
                            // Work is due but no DS call has captured
                            // memory yet: retry at the deferred
                            // cadence, not the minimum tick, so a
                            // guest parked without any DS call cannot
                            // turn this into a 100 Hz lock loop.
                            tick_delay = DS_WATCHDOG_DEFERRED_DELAY;
                            continue;
                        }
                    }
                };
                let mut drained_any = false;
                for queue in due {
                    let batch = f
                        .storage_batch
                        .held_pages
                        .get(&queue)
                        .map(|held| format!("{:?}", held.since));
                    if let Some(batch) = &batch
                        && let Ok(mut seen) = reported.lock()
                        && seen.insert((queue, batch.clone()))
                    {
                        eprintln!(
                            "[DS-HELD-RELEASE] queue={queue:#x} reason=watchdog timed hold expired"
                        );
                    }
                    if deferred.contains(&queue) {
                        eprintln!(
                            "[DS-DEFER-RETRY] queue={queue:#x} reason=watchdog retrying deferred drain"
                        );
                    }
                    match drain(&mut f, &mut memory, queue, false, &service) {
                        Ok(()) => {
                            drained_any = true;
                            if lane_is_empty(&f, queue) {
                                f.storage_batch.clear_held_pages(queue);
                            }
                        }
                        Err(error) => {
                            f.storage_batch.forget_deferred(queue);
                            eprintln!(
                                "[DS-HELD-RELEASE] queue={queue:#x} watchdog release failed ({error:?}); held reads stay queued"
                            );
                        }
                    }
                }
                // Restore the taken copy for the next tick unless a DS
                // call re-captured a fresher one meanwhile (its
                // fingerprint/captured_at stay the slot's own).
                if taken_slot
                    && let Ok(mut slot) = watchdog_memory_slot().lock()
                    && slot.memory.is_none()
                {
                    slot.memory = Some(memory);
                }
                if drained_any {
                    service.hooks.signal();
                    service.hooks.bump_wake_generation();
                }
                // Prune reported batches that are no longer current.
                if let Ok(mut seen) = reported.lock() {
                    seen.retain(|(queue, batch)| {
                        f.storage_batch
                            .held_pages
                            .get(queue)
                            .is_some_and(|held| format!("{:?}", held.since) == *batch)
                    });
                }
                // Next tick from the post-drain state: a lane still
                // deferred after this pass retries at the deferred
                // cadence; a still-held batch sleeps to its expiry.
                tick_delay = ds_watchdog_delay(
                    f.storage_batch.next_held_expiry(hold),
                    !ds_open_deferred_queues(&f).is_empty(),
                    Instant::now(),
                );
            }
        });
    });
}

/// Clone a queued transfer for test fixtures (file sources share
/// their pinned backing). Local to this file's tests: the drain
/// module's same-purpose helper is not visible here.
#[cfg(test)]
fn ds_test_clone_transfer(transfer: &Transfer) -> Transfer {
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

#[cfg(test)]
fn ds_poll_fixture() -> (
    ImportRegistry,
    Arc<Mutex<Factory>>,
    Arc<super::super::ServicesState>,
    GuestMemory,
) {
    let service = Arc::new(super::super::ServicesState::new(Arc::new(
        super::super::MockClock::new(0),
    )));
    let mut f = Factory::default();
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
            bytes: 0,
            first_failure: 0,
            commands: VecDeque::from([Command::Marker(2, 0)]),
        },
    );
    let shared = Arc::new(Mutex::new(f));
    let mut reg = ImportRegistry::new();
    register(&mut reg, &shared, &service);
    (reg, shared, service, GuestMemory::new())
}

#[cfg(test)]
fn ds_poll_invoke(
    reg: &ImportRegistry,
    m: &mut GuestMemory,
    name: &str,
    rcx: u64,
    rdx: u64,
) -> Result<u64, ExitReason> {
    let b = reg.binding(PRIVATE, name).unwrap();
    (b.handler)(
        &Win64Args {
            rcx,
            rdx,
            r8: 0,
            r9: 0,
            rsp: 0,
        },
        &mut crate::CpuState::new(0, 0),
        m,
    )
}

/// Polling is a pure status read: with garbage in the upper half of
/// rdx the u32 index still truncates to entry 0, but nothing executes —
/// the queued marker, the status values and the status refs are all
/// untouched, and entry 0 stays pending. Only the guest's explicit
/// Submit runs the held marker, in order, after which the same poll
/// reports completion.
#[cfg(test)]
#[test]
fn ds_status_poll_truncates_index_without_executing() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0xffff_ffff_0000_0000),
        Ok(0)
    );
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 0),
        Ok(PENDING)
    );
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
        assert_eq!(f.storage_batch.statuses[&2].refs, 3);
        assert_eq!(f.storage_batch.queues[&3].commands.len(), 1);
    }
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
        assert_eq!(f.storage_batch.statuses[&2].refs, 2);
        assert!(f.storage_batch.queues[&3].commands.is_empty());
    }
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(1)
    );
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 0),
        Ok(0)
    );
}

/// An entry nobody queued stays pending on poll, and the poll executes
/// nothing past commands still held ahead of it: the marker queued for
/// entry 0 remains queued and both entries remain pending.
#[cfg(test)]
#[test]
fn ds_status_poll_without_a_queued_marker_stays_pending() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 1),
        Ok(0)
    );
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 1),
        Ok(PENDING)
    );
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 1);
}

/// A due poll of an entry nobody enqueued stays pending (the widen path
/// can drain other lanes but cannot invent a marker), and the always-on
/// `[DS-POLL-STUCK]` snapshot runs at most once for that episode: the
/// `stuck_reported` flag is set by the first due poll and refused after.
#[cfg(test)]
#[test]
fn ds_due_poll_without_marker_stays_pending_and_reports_once() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 1),
        Ok(0)
    );
    shared
        .lock()
        .unwrap()
        .storage_batch
        .status_polls
        .get_mut(&(2, 1))
        .unwrap()
        .since = Instant::now() - Duration::from_secs(3);
    // First due poll: the snapshot is taken and the entry stays pending.
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 1),
        Ok(0)
    );
    {
        let mut f = shared.lock().unwrap();
        assert!(f.storage_batch.status_polls[&(2, 1)].stuck_reported);
        assert_eq!(f.storage_batch.statuses[&2].values[1], PENDING);
        // The same episode never reports a second snapshot.
        assert!(!f.storage_batch.note_status_stuck_report(2, 1));
    }
    // Still pending on the next due poll.
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 1),
        Ok(0)
    );
    assert_eq!(
        shared.lock().unwrap().storage_batch.statuses[&2].values[1],
        PENDING
    );
}

/// The full-queue gate auto-drains held unsubmitted work before
/// accepting the command that would overflow, and the incoming command
/// is preserved behind the drained prefix — never lost. Enqueueing a
/// second marker at capacity 2 first completes the queued first
/// marker (auto-drain), then queues the second, which a later Submit
/// completes in order.
#[cfg(test)]
#[test]
fn ds_full_queue_gate_autodrains_and_preserves_incoming_command() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    shared
        .lock()
        .unwrap()
        .storage_batch
        .queues
        .get_mut(&3)
        .unwrap()
        .capacity = 2;
    let b = reg.binding(PRIVATE, "QueueEnqueueStatus").unwrap();
    let invoke = |m: &mut GuestMemory| {
        (b.handler)(
            &Win64Args {
                rcx: 3,
                rdx: 2,
                r8: 1,
                r9: 0,
                rsp: 0,
            },
            &mut crate::CpuState::new(0, 0),
            m,
        )
    };
    assert_eq!(invoke(&mut m), Ok(0));
    {
        let f = shared.lock().unwrap();
        // Auto-drain ran the held Marker(2, 0): entry 0 completed and
        // released its status ref; the incoming Marker(2, 1) is queued
        // (and took its own ref), still pending.
        assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
        assert_eq!(f.storage_batch.statuses[&2].refs, 3);
        assert_eq!(f.storage_batch.queues[&3].commands.len(), 1);
        assert!(matches!(
            f.storage_batch.queues[&3].commands.front(),
            Some(Command::Marker(2, 1))
        ));
    }
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, 0]);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

/// Out-of-range poll indices read E_INVALIDARG; IsComplete reports
/// that as done, matching the reference model's status_result /
/// is_complete pair, instead of faulting the polling guest.
#[cfg(test)]
#[test]
fn ds_status_poll_out_of_range_index_completes_with_invalidarg() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 7),
        Ok(1)
    );
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 7),
        Ok(CIV_INVALIDARG)
    );
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 1);
}

/// Guest-observed bookkeeping behind `[DS-STATUS-OBSERVED]`: a
/// poll that reads a completed entry records exactly one
/// observation for that completion epoch (host publication alone
/// records none), repeat polls record no new one, and re-enqueue
/// of the entry resets the epoch. The trace line itself is gated
/// on `XENORA_DS_REQUEST_TRACE` and not asserted here; the
/// bookkeeping it prints from is.
#[cfg(test)]
#[test]
fn ds_status_observed_once_per_completion_and_reset_on_reenqueue() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    // Young poll (still PENDING): nothing observed.
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    {
        let f = shared.lock().unwrap();
        assert!(!f.storage_batch.status_observed.contains(&(2, 0)));
    }
    // Submit publishes the marker host-side; still unobserved.
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
        assert!(!f.storage_batch.status_observed.contains(&(2, 0)));
    }
    // First completed poll observes it; the next poll does not
    // count as a new observation.
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(1)
    );
    {
        let f = shared.lock().unwrap();
        assert!(f.storage_batch.status_observed.contains(&(2, 0)));
    }
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 0),
        Ok(0)
    );
    {
        let mut f = shared.lock().unwrap();
        assert!(!f.storage_batch.note_status_observed(2, 0));
    }
    // Re-enqueue resets the entry to PENDING and forgets the
    // observation; the next completion is a new epoch.
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "QueueEnqueueStatus", 3, 2),
        Ok(0)
    );
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
        assert!(!f.storage_batch.status_observed.contains(&(2, 0)));
        assert!(matches!(
            f.storage_batch.queues[&3].commands.front(),
            Some(Command::Marker(2, 0))
        ));
    }
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    {
        let f = shared.lock().unwrap();
        assert!(!f.storage_batch.status_observed.contains(&(2, 0)));
    }
}

/// PAGE_DESTINATION requests enqueue as held reads (flagged for the
/// register handler's held bookkeeping), not NOT_IMPL failures: they
/// execute to their destination only on Submit, timed expiry, or the
/// >2 s poll release. BCPack requests (bits 1-4) enqueue normally and
/// decode at execute; only the formats with no decoder (2 and 8-15)
/// stay NOT_IMPL.
#[cfg(test)]
#[test]
fn ds_file_zlib_limit_tracks_staging_up_to_32_mib() {
    const MIB: usize = 1024 * 1024;
    let limit = request_limit(true, 32 << 20);
    assert!((1..=limit).contains(&18_412_913));
    assert_eq!(limit, 32 * MIB);
    assert_eq!(request_limit(true, 64 << 20), 32 * MIB);
    assert_eq!(request_limit(true, 16 << 20), 16 * MIB);
    assert_eq!(request_limit(false, 32 << 20), 16 * MIB);
}

#[cfg(test)]
#[test]
fn ds_page_requests_enqueue_held_and_bcpack_requests_enqueue() {
    let service = super::super::ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let mut f = Factory::default();
    let mut memory = GuestMemory::new();
    let heap = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    f.storage_batch.queues.insert(
        9,
        Lane {
            refs: 1,
            identity: UNKNOWN,
            capacity: 8,
            memory_source: true,
            priority: 0,
            name: 0,
            options: 1,
            closed: false,
            bytes: 0,
            first_failure: 0,
            commands: VecDeque::new(),
        },
    );
    let req = |options: u64| {
        let mut b = [0u8; 72];
        b[0..8].copy_from_slice(&options.to_le_bytes());
        b[8..16].copy_from_slice(&(heap + 0x200).to_le_bytes());
        b[24..28].copy_from_slice(&4u32.to_le_bytes());
        b[32..40].copy_from_slice(&heap.to_le_bytes());
        b[48..52].copy_from_slice(&4u32.to_le_bytes());
        b
    };
    let (page, held) = request(&mut f, &memory, &service, 9, &req((1 << 21) | (1 << 22)))
        .expect("page-destination request enqueues held");
    assert!(held);
    assert_eq!(page.destination, heap + 0x200);
    // BC7 BCPack from memory source enqueues with its format recorded.
    let (bc7, held) = request(&mut f, &memory, &service, 9, &req((7 << 1) | (1 << 22)))
        .expect("bcpack request enqueues");
    assert!(!held);
    assert_eq!(bc7.bcpack, 7);
    assert!(!bc7.zlib);
    // BC2 has no decoder here, and format 9 is not a BC format at all.
    assert_eq!(
        request(&mut f, &memory, &service, 9, &req((2 << 1) | (1 << 22))).err(),
        Some(NOT_IMPL)
    );
    assert_eq!(
        request(&mut f, &memory, &service, 9, &req((9 << 1) | (1 << 22))).err(),
        Some(NOT_IMPL)
    );
    // zlib+BCPack carries the intermediate size through.
    let mut chained = req(1 | (4 << 1) | (1 << 22));
    chained[52..56].copy_from_slice(&123u32.to_le_bytes());
    let (chained, held) = request(&mut f, &memory, &service, 9, &chained).expect("chained request");
    assert!(!held);
    assert_eq!(
        (chained.zlib, chained.bcpack, chained.intermediate),
        (true, 4, 123)
    );
    let (_, held) = request(&mut f, &memory, &service, 9, &req(1 << 22)).expect("plain request");
    assert!(!held);
}

/// Held-page fixture on the poll fixture's lane 3 / status 2: one
/// PAGE_DESTINATION copy (recorded held) in front of marker (2, 0),
/// source bytes at `heap+0x200`, destination at `heap+0x300`.
#[cfg(test)]
fn ds_held_page_fixture() -> (ImportRegistry, Arc<Mutex<Factory>>, GuestMemory, u64) {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    let heap = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    m.write_bytes(heap + 0x200, b"abcd").unwrap();
    // Destination is the page list at heap+0x180, listing heap+0x300.
    m.write_bytes(heap + 0x180, &(heap + 0x300).to_le_bytes())
        .unwrap();
    let transfer = Transfer {
        source: Source::Memory(heap + 0x200),
        destination: heap + 0x180,
        input: 4,
        output: 4,
        zlib: false,
        bcpack: 0,
        intermediate: 0,
        tag: 7,
        page_destination: true,
        page_offset: 0,
    };
    let mut f = shared.lock().unwrap();
    let lane = f.storage_batch.queues.get_mut(&3).unwrap();
    lane.commands = VecDeque::from([Command::Copy(transfer), Command::Marker(2, 0)]);
    lane.bytes = PENDING_REQUEST_BYTES;
    f.storage_batch.note_held_page(3, Instant::now());
    drop(f);
    (reg, shared, m, heap)
}

#[cfg(test)]
fn ds_held_destination(m: &GuestMemory, heap: u64) -> [u8; 4] {
    let mut written = [0u8; 4];
    m.read_bytes(heap + 0x300, &mut written).unwrap();
    written
}

/// A poll of a status behind a held page read executes nothing while
/// the pending poll is young; once the entry has been polled
/// continuously pending for over 2 s, the poll releases the held read
/// through its marker (in order, status completing behind it), logs
/// the lane state, and the same poll then reports completion.
#[cfg(test)]
#[test]
fn ds_held_page_poll_releases_after_two_seconds_continuous_pending() {
    let (reg, shared, mut m, heap) = ds_held_page_fixture();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), [0, 0, 0, 0]);
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
        assert_eq!(f.storage_batch.queues[&3].commands.len(), 2);
        assert_eq!(f.storage_batch.held_page_count(3), 1);
    }
    // Age the open poll episode past the 2 s release threshold.
    shared
        .lock()
        .unwrap()
        .storage_batch
        .status_polls
        .get_mut(&(2, 0))
        .unwrap()
        .since = Instant::now() - Duration::from_secs(3);
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(1)
    );
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert_eq!(f.storage_batch.statuses[&2].refs, 2);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
    assert_eq!(f.storage_batch.held_page_count(3), 0);
    assert!(!f.storage_batch.status_polls.contains_key(&(2, 0)));
}

/// The timed release (VICTORY_DSTORAGE_HOLD_MS, default 2 s): once the
/// held batch's hold has expired, the next poll releases it through
/// its marker even if this entry was only just polled.
#[cfg(test)]
#[test]
fn ds_held_page_timed_release_fires_on_poll() {
    let (reg, shared, mut m, heap) = ds_held_page_fixture();
    shared
        .lock()
        .unwrap()
        .storage_batch
        .held_pages
        .get_mut(&3)
        .unwrap()
        .since = Instant::now() - Duration::from_secs(3);
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusGetHResult", 2, 0),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert_eq!(f.storage_batch.held_page_count(3), 0);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

/// Clock-first expiry keeps the old conjunction exactly: a young
/// clock refuses, an absent clock refuses, an aged clock with a
/// held copy queued accepts (and is the only lane reported by
/// `expired_held_queues`), and an aged clock over a lane with no
/// held copy queued refuses again — the structural count still
/// decides once the clock passes.
#[cfg(test)]
#[test]
fn ds_held_page_expired_clock_first_semantics() {
    let (_reg, shared, _m, _heap) = ds_held_page_fixture();
    let hold = Duration::from_secs(2);
    let now = Instant::now();
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.held_page_count(3), 1);
        assert!(!f.storage_batch.held_page_expired(3, hold, now));
        assert_eq!(f.storage_batch.expired_held_queues(hold, now), Vec::<u64>::new());
        assert!(!f.storage_batch.held_page_expired(9, hold, now));
    }
    shared
        .lock()
        .unwrap()
        .storage_batch
        .held_pages
        .get_mut(&3)
        .unwrap()
        .since = now - Duration::from_secs(3);
    {
        let f = shared.lock().unwrap();
        assert!(f.storage_batch.held_page_expired(3, hold, now));
        assert_eq!(f.storage_batch.expired_held_queues(hold, now), vec![3]);
    }
    // Aged clock but no held copy queued any more: refuse.
    {
        let mut f = shared.lock().unwrap();
        f.storage_batch
            .queues
            .get_mut(&3)
            .unwrap()
            .commands
            .retain(|command| !matches!(command, Command::Copy(_)));
        assert_eq!(f.storage_batch.held_page_count(3), 0);
        assert!(!f.storage_batch.held_page_expired(3, hold, now));
        assert_eq!(f.storage_batch.expired_held_queues(hold, now), Vec::<u64>::new());
        // No clock at all: refuse even with the aged timestamp gone.
        f.storage_batch.held_pages.remove(&3);
        assert!(!f.storage_batch.held_page_expired(3, hold, now));
    }
}

/// An expired held batch on a lane that does NOT hold the polled
/// marker must not release the marker's lane on a young poll: the
/// deferred marker scan runs (an expired lane exists), the due
/// filter keeps only marker lanes that are themselves due, and
/// nothing executes.
#[cfg(test)]
#[test]
fn ds_poll_young_with_expired_other_lane_releases_nothing() {
    let (reg, shared, mut m, heap) = ds_held_page_fixture();
    {
        let mut f = shared.lock().unwrap();
        // Lane 4: one held copy, clock aged past the hold, no marker.
        let transfer = match &f.storage_batch.queues[&3].commands[0] {
            Command::Copy(transfer) => Transfer { ..ds_test_clone_transfer(transfer) },
            _ => panic!("fixture front is the held copy"),
        };
        f.storage_batch.queues.insert(
            4,
            Lane {
                refs: 1,
                identity: UNKNOWN,
                capacity: 8,
                memory_source: true,
                priority: 0,
                name: 0,
                options: 1,
                closed: false,
                bytes: PENDING_REQUEST_BYTES,
                first_failure: 0,
                commands: VecDeque::from([Command::Copy(transfer)]),
            },
        );
        f.storage_batch.note_held_page(4, Instant::now() - Duration::from_secs(3));
    }
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), [0, 0, 0, 0]);
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 2);
    assert_eq!(f.storage_batch.queues[&4].commands.len(), 1);
}

/// Explicit Submit releases held page reads to the destination mapped
/// by then, completing the status behind them and clearing the held
/// state, without any poll having run them.
#[cfg(test)]
#[test]
fn ds_held_page_submit_releases_to_mapped_destination() {
    let (reg, shared, mut m, heap) = ds_held_page_fixture();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), [0, 0, 0, 0]);
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert_eq!(f.storage_batch.held_page_count(3), 0);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

/// Poll breaker without any held-key bookkeeping: a plain batch
/// queued in front of its marker (no PAGE_DESTINATION copy, so no
/// held key was ever recorded) still executes through the marker
/// once the entry has been polled continuously pending past the
/// release threshold — a held-key mismatch must not disarm it.
#[cfg(test)]
#[test]
fn ds_plain_batch_poll_releases_after_hold_without_held_keys() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    let heap = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    m.write_bytes(heap + 0x200, b"abcd").unwrap();
    let transfer = Transfer {
        source: Source::Memory(heap + 0x200),
        destination: heap + 0x300,
        input: 4,
        output: 4,
        zlib: false,
        bcpack: 0,
        intermediate: 0,
        tag: 7,
        page_destination: false,
        page_offset: 0,
    };
    {
        let mut f = shared.lock().unwrap();
        let lane = f.storage_batch.queues.get_mut(&3).unwrap();
        lane.commands = VecDeque::from([Command::Copy(transfer), Command::Marker(2, 0)]);
        lane.bytes = PENDING_REQUEST_BYTES;
        assert_eq!(f.storage_batch.held_page_count(3), 0);
    }
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), [0, 0, 0, 0]);
    shared
        .lock()
        .unwrap()
        .storage_batch
        .status_polls
        .get_mut(&(2, 0))
        .unwrap()
        .since = Instant::now() - Duration::from_secs(3);
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(1)
    );
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

/// A poll-triggered drain deferred by publish contention returns
/// `Ok` with the marker requeued still `PENDING`: the prefix's held
/// keys (and the poll episode) must survive, and a later poll —
/// still primed by the retained episode — completes the marker.
#[cfg(test)]
#[test]
fn ds_deferred_poll_drain_retains_held_keys_and_later_poll_completes() {
    let (reg, shared, service, mut m) = ds_poll_fixture();
    let heap = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    m.write_bytes(heap + 0x200, b"abcd").unwrap();
    m.write_bytes(heap + 0x180, &(heap + 0x300).to_le_bytes())
        .unwrap();
    let transfer = Transfer {
        source: Source::Memory(heap + 0x200),
        destination: heap + 0x180,
        input: 4,
        output: 4,
        zlib: false,
        bcpack: 0,
        intermediate: 0,
        tag: 7,
        page_destination: true,
        page_offset: 0,
    };
    {
        let mut f = shared.lock().unwrap();
        let lane = f.storage_batch.queues.get_mut(&3).unwrap();
        lane.commands = VecDeque::from([Command::Copy(transfer), Command::Marker(2, 0)]);
        lane.bytes = PENDING_REQUEST_BYTES;
        f.storage_batch.note_held_page(3, Instant::now());
    }
    // Age the poll episode past the breaker threshold, then hold the
    // graphics lock so the drain's `publish` defers at the marker.
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    shared
        .lock()
        .unwrap()
        .storage_batch
        .status_polls
        .get_mut(&(2, 0))
        .unwrap()
        .since = Instant::now() - Duration::from_secs(3);
    let held_graphics = service.graphics.lock().unwrap();
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
        assert_eq!(f.storage_batch.held_page_count(3), 1);
        assert_eq!(f.storage_batch.queues[&3].commands.len(), 2);
        assert!(f.storage_batch.status_polls.contains_key(&(2, 0)));
    }
    drop(held_graphics);
    // The retained episode keeps the breaker due: this poll replays
    // the deferred prefix and completes the marker behind it.
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(1)
    );
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert_eq!(f.storage_batch.held_page_count(3), 0);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
    assert!(!f.storage_batch.status_polls.contains_key(&(2, 0)));
}

/// Full queue with an unexpired held page read: the enqueue that
/// would overflow submits the held read as-is instead of blocking
/// behind (or exceeding) capacity, and the held state is forgotten
/// only because that drain actually emptied the lane.
#[cfg(test)]
#[test]
fn ds_full_queue_submits_held_page_read_as_is() {
    let (reg, shared, mut m, heap) = ds_held_page_fixture();
    shared
        .lock()
        .unwrap()
        .storage_batch
        .queues
        .get_mut(&3)
        .unwrap()
        .capacity = 2;
    // Depth 2 (held copy + marker) at capacity 2: this enqueue is
    // the one that would overflow usable capacity.
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "QueueEnqueueStatus", 3, 2),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.held_page_count(3), 0);
        // The incoming marker was preserved behind the drained
        // prefix; it re-pended entry 0 at enqueue.
        assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
        assert_eq!(f.storage_batch.queues[&3].commands.len(), 1);
    }
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

/// Half-full auto-submit on an automatic queue runs the leading
/// plain prefix (and publishes the marker ahead of the held read,
/// in order) while the held page read and the status behind it
/// stay queued until Submit.
#[cfg(test)]
#[test]
fn ds_half_full_autosubmit_executes_plain_prefix_in_order() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    let heap = m.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    m.write_bytes(heap + 0x200, b"abcd").unwrap();
    let copy = |destination: u64, tag: u64| Transfer {
        source: Source::Memory(heap + 0x200),
        destination,
        input: 4,
        output: 4,
        zlib: false,
        bcpack: 0,
        intermediate: 0,
        tag,
        page_destination: false,
        page_offset: 0,
    };
    m.write_bytes(heap + 0x180, &(heap + 0x310).to_le_bytes())
        .unwrap();
    let held = Transfer {
        page_destination: true,
        destination: heap + 0x180,
        tag: 8,
        ..copy(heap + 0x310, 8)
    };
    {
        let mut f = shared.lock().unwrap();
        let lane = f.storage_batch.queues.get_mut(&3).unwrap();
        lane.capacity = 8;
        lane.options = 0; // automatic queue: reports a threshold
        lane.commands = VecDeque::from([
            Command::Copy(copy(heap + 0x300, 7)),
            Command::Marker(2, 0),
            Command::Copy(held),
            Command::Copy(copy(heap + 0x320, 9)),
            Command::Marker(2, 1),
        ]);
        lane.bytes = 3 * PENDING_REQUEST_BYTES;
        f.storage_batch.note_held_page(3, Instant::now());
    }
    // Depth 4 reaches the rounded-up half of capacity 8 on this
    // enqueue (QueueSignal with no fence queues a skipped fence
    // behind everything, triggering the gate without side effects).
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSignal", 3, 0), Ok(0));
    let mut written = [0u8; 4];
    m.read_bytes(heap + 0x300, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
    m.read_bytes(heap + 0x310, &mut written).unwrap();
    assert_eq!(written, [0u8; 4]);
    // Segregation: the plain read behind the held copy also ran.
    m.read_bytes(heap + 0x320, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
    {
        let f = shared.lock().unwrap();
        // Plain prefix published in order; the status behind the
        // held read still waits.
        assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
        assert_eq!(f.storage_batch.held_page_count(3), 1);
        assert_eq!(f.storage_batch.queues[&3].commands.len(), 3);
        assert!(matches!(
            f.storage_batch.queues[&3].commands.front(),
            Some(Command::Copy(_))
        ));
    }
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    m.read_bytes(heap + 0x310, &mut written).unwrap();
    assert_eq!(&written, b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, 0]);
    assert_eq!(f.storage_batch.held_page_count(3), 0);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
}

/// Staging resize is locked by the first Submit, not by queue
/// creation: the fixture lane (and its queued marker) already exist,
/// yet resizing succeeds until QueueSubmit, and is refused — with
/// size and budget unchanged — from then on.
#[cfg(test)]
#[test]
fn ds_staging_resize_locked_by_first_submit_not_queue_creation() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    {
        let mut f = shared.lock().unwrap();
        assert!(!f.storage_batch.queues.is_empty());
        assert!(!f.storage_batch.has_submitted());
        assert_eq!(civ_staging(&mut f, (64 * CIV_MIB) as u32), 0);
        assert_eq!(f.storage_batch.staging_budget(), 64 * CIV_MIB as u64);
    }
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    let mut f = shared.lock().unwrap();
    assert!(f.storage_batch.has_submitted());
    assert_eq!(civ_staging(&mut f, (16 * CIV_MIB) as u32), CIV_INVALIDARG);
    assert_eq!(civ_staging(&mut f, 0), CIV_INVALIDARG);
    assert_eq!(f.staging_size, 64 * CIV_MIB);
    assert_eq!(f.storage_batch.staging_budget(), 64 * CIV_MIB as u64);
}

/// Clause (a) of the submit latch: a QueueSubmit on an empty lane is
/// still a submit — it locks the staging size even though its drain
/// extracted nothing.
#[cfg(test)]
#[test]
fn ds_empty_submit_still_latches_staging_lock() {
    let (reg, shared, _service, mut m) = ds_poll_fixture();
    shared
        .lock()
        .unwrap()
        .storage_batch
        .queues
        .get_mut(&3)
        .unwrap()
        .commands
        .clear();
    assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0), Ok(0));
    let mut f = shared.lock().unwrap();
    assert!(f.storage_batch.has_submitted());
    assert_eq!(civ_staging(&mut f, (16 * CIV_MIB) as u32), CIV_INVALIDARG);
}

/// A plain copy shorter than its destination enqueues (and copies only
/// the source bytes at execute); a plain source larger than the
/// destination is E_INVALIDARG. Destination mapping is not checked at
/// enqueue: a destination the guest has not mapped yet still enqueues.
#[cfg(test)]
#[test]
fn ds_plain_short_copy_enqueues_and_long_copy_is_invalidarg() {
    let service = super::super::ServicesState::new(Arc::new(super::super::MockClock::new(0)));
    let mut f = Factory::default();
    let mut memory = GuestMemory::new();
    let heap = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    f.storage_batch.queues.insert(
        9,
        Lane {
            refs: 1,
            identity: UNKNOWN,
            capacity: 8,
            memory_source: true,
            priority: 0,
            name: 0,
            options: 1,
            closed: false,
            bytes: 0,
            first_failure: 0,
            commands: VecDeque::new(),
        },
    );
    let req = |input: u32, output: u32, destination: u64| {
        let mut b = [0u8; 72];
        b[0..8].copy_from_slice(&(1u64 << 22).to_le_bytes());
        b[8..16].copy_from_slice(&destination.to_le_bytes());
        b[24..28].copy_from_slice(&output.to_le_bytes());
        b[32..40].copy_from_slice(&heap.to_le_bytes());
        b[48..52].copy_from_slice(&input.to_le_bytes());
        b
    };
    // input 4 < output 16: accepted.
    assert!(request(&mut f, &memory, &service, 9, &req(4, 16, heap + 0x200)).is_ok());
    // input 16 > output 4: E_INVALIDARG, not a silent truncation.
    assert_eq!(
        request(&mut f, &memory, &service, 9, &req(16, 4, heap + 0x200)).err(),
        Some(CIV_INVALIDARG)
    );
    // Destination not yet mapped (the guest maps it at Submit): the
    // request still enqueues; validation is deferred to execute.
    assert!(request(&mut f, &memory, &service, 9, &req(4, 16, 0xdead_0000)).is_ok());
}

/// Query reports capacity-1 usable slots: the empty count is
/// (capacity - 1) - queued, for both query shapes.
#[cfg(test)]
#[test]
fn ds_query_reports_capacity_minus_one_usable_slots() {
    let f = Factory::default();
    let mut memory = GuestMemory::new();
    let heap = memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    let lane = Lane {
        refs: 1,
        identity: UNKNOWN,
        capacity: 4,
        memory_source: true,
        priority: 0,
        name: 0,
        options: 1,
        closed: false,
        bytes: 0,
        first_failure: 0,
        commands: VecDeque::from([Command::Marker(2, 0)]),
    };
    let mut out = [0u8; 40];
    assert_eq!(query(&f, &lane, &mut memory, heap, false), Ok(0));
    memory.read_bytes(heap, &mut out).unwrap();
    assert_eq!(u16::from_le_bytes(out[8..10].try_into().unwrap()), 4);
    assert_eq!(u16::from_le_bytes(out[24..26].try_into().unwrap()), 2);
    assert_eq!(u16::from_le_bytes(out[26..28].try_into().unwrap()), 0);
    let lane = Lane { options: 0, ..lane };
    assert_eq!(query(&f, &lane, &mut memory, heap, true), Ok(0));
    memory.read_bytes(heap, &mut out).unwrap();
    assert_eq!(u16::from_le_bytes(out[32..34].try_into().unwrap()), 2);
    assert_eq!(u16::from_le_bytes(out[34..36].try_into().unwrap()), 3);
}

/// The poll-release breaker is env-tunable (`XENORA_DS_POLL_RELEASE_MS`)
/// with the previous 2 s behavior as the default for unset and
/// unparsable values; an explicit `0` is honored. The process env
/// itself is not exercised here: `held_page_poll_release` reads it
/// once via `OnceLock`, so only the pure parse is pinned.
#[cfg(test)]
#[test]
fn ds_poll_release_ms_parse_defaults_to_2000_and_honors_values() {
    assert_eq!(parse_ds_poll_release_ms(None), Duration::from_millis(2000));
    assert_eq!(
        parse_ds_poll_release_ms(Some("250")),
        Duration::from_millis(250)
    );
    assert_eq!(
        parse_ds_poll_release_ms(Some(" 1500 ")),
        Duration::from_millis(1500)
    );
    assert_eq!(parse_ds_poll_release_ms(Some("0")), Duration::ZERO);
    assert_eq!(
        parse_ds_poll_release_ms(Some("junk")),
        Duration::from_millis(2000)
    );
    assert_eq!(
        parse_ds_poll_release_ms(Some("-5")),
        Duration::from_millis(2000)
    );
}

/// Watchdog capture coalescing policy: forced calls (Submit and the
/// about-to-drain releases) always refresh, a missing capture always
/// refreshes, a capture at/past the age bound always refreshes, and
/// a mapping change always refreshes — while a young capture over
/// unchanged mappings (the multi-thousand-enqueue burst shape)
/// coalesces. The age bound is pinned below the 2 s hold so a
/// coalesced capture can never approach hold-expiry staleness.
#[cfg(test)]
#[test]
fn ds_watchdog_capture_coalesces_only_young_unchanged_captures() {
    let young = Duration::from_millis(10);
    assert!(watchdog_capture_due(true, true, Some(young), false));
    assert!(watchdog_capture_due(false, false, Some(young), false));
    assert!(watchdog_capture_due(false, false, None, false));
    assert!(watchdog_capture_due(
        false,
        true,
        Some(WATCHDOG_CAPTURE_MAX_AGE),
        false
    ));
    assert!(watchdog_capture_due(
        false,
        true,
        Some(WATCHDOG_CAPTURE_MAX_AGE + Duration::from_secs(1)),
        false
    ));
    assert!(watchdog_capture_due(false, true, Some(young), true));
    assert!(!watchdog_capture_due(false, true, Some(young), false));
    assert!(!watchdog_capture_due(
        false,
        true,
        Some(WATCHDOG_CAPTURE_MAX_AGE - Duration::from_millis(1)),
        false
    ));
    assert!(WATCHDOG_CAPTURE_MAX_AGE < Duration::from_secs(2));
}

/// A Submit with no held page reads and no deferred lane has nothing the
/// watchdog could replay, so it must not deep-clone the address space.
/// The slot mutex is held across the Submit: a capture attempt would block
/// on it rather than complete, which the timeout reports as a failure. The
/// guard is released before joining so a regressed capture can finish.
#[cfg(test)]
#[test]
fn ds_plain_submit_does_not_capture_watchdog_memory() {
    let mut slot = watchdog_memory_slot()
        .lock()
        .expect("watchdog memory slot");
    slot.memory = None;
    slot.captured_at = None;
    let (done, finished) = std::sync::mpsc::channel();
    let submitter = std::thread::spawn(move || {
        let (reg, _shared, _service, mut m) = ds_poll_fixture();
        assert_eq!(ds_poll_invoke(&reg, &mut m, "QueueEnqueueStatus", 3, 2), Ok(0));
        let result = ds_poll_invoke(&reg, &mut m, "QueueSubmit", 3, 0);
        let _ = done.send(());
        result
    });
    if finished.recv_timeout(Duration::from_secs(5)).is_err() {
        drop(slot);
        let _ = submitter.join();
        panic!("plain enqueue or Submit blocked on the watchdog slot");
    }
    assert!(
        slot.memory.is_none(),
        "plain Submit deep-cloned guest memory"
    );
    drop(slot);
    assert_eq!(submitter.join().unwrap(), Ok(0));
}

/// Submit only needs a fresh capture for work the watchdog could replay:
/// deferred lanes (and held page reads, exercised by the held-batch suite).
#[cfg(test)]
#[test]
fn ds_needs_watchdog_capture_tracks_deferred_lanes() {
    let mut f = Factory::default();
    assert!(!f.storage_batch.needs_watchdog_capture(3));
    f.storage_batch.note_deferred_requeue(3, true);
    assert!(f.storage_batch.needs_watchdog_capture(3));
    assert!(!f.storage_batch.needs_watchdog_capture(4));
    f.storage_batch.note_deferred_requeue(3, false);
    assert!(!f.storage_batch.needs_watchdog_capture(3));
}

/// The mapping fingerprint is stable for one address space and
/// changes when a mapping is added — the exact signal the capture
/// coalescing refreshes on. Byte writes into existing mappings do
/// not move it (covered by Submit's forced refresh and the age
/// bound, per `watchdog_capture_due`).
#[cfg(test)]
#[test]
fn ds_guest_memory_fingerprint_tracks_mapping_changes() {
    let mut memory = GuestMemory::new();
    let before = guest_memory_fingerprint(&memory);
    assert_eq!(guest_memory_fingerprint(&memory), before);
    memory.map_heap_allocation(PROCESS_HEAP, 4096).unwrap();
    let after_one = guest_memory_fingerprint(&memory);
    assert_ne!(after_one, before);
    memory.map_heap_allocation(PROCESS_HEAP, 8192).unwrap();
    assert_ne!(guest_memory_fingerprint(&memory), after_one);
}

/// Adaptive watchdog tick policy: idle cadence with nothing held,
/// deferred cadence while a retry is pending, otherwise sleep to
/// the earliest expiry clamped to [10 ms, 250 ms] — prompt expiry
/// (no 1 s quantization) without ever spinning.
#[cfg(test)]
#[test]
fn ds_watchdog_delay_is_adaptive_and_never_spins() {
    let now = Instant::now();
    assert_eq!(
        ds_watchdog_delay(None, false, now),
        DS_WATCHDOG_IDLE_DELAY
    );
    assert_eq!(
        DS_WATCHDOG_IDLE_DELAY,
        Duration::from_millis(250)
    );
    assert_eq!(
        ds_watchdog_delay(None, true, now),
        DS_WATCHDOG_DEFERRED_DELAY
    );
    // Deferred wins over a far-future expiry.
    assert_eq!(
        ds_watchdog_delay(now.checked_add(Duration::from_secs(30)), true, now),
        DS_WATCHDOG_DEFERRED_DELAY
    );
    // Expiry 5 ms away floors at the minimum tick, not zero.
    assert_eq!(
        ds_watchdog_delay(now.checked_add(Duration::from_millis(5)), false, now),
        DS_WATCHDOG_MIN_DELAY
    );
    assert_eq!(DS_WATCHDOG_MIN_DELAY, Duration::from_millis(10));
    // Expiry already past also floors (the tick finds it due).
    assert_eq!(
        ds_watchdog_delay(now.checked_sub(Duration::from_secs(1)), false, now),
        DS_WATCHDOG_MIN_DELAY
    );
    // Distant expiry caps at the idle cadence.
    assert_eq!(
        ds_watchdog_delay(now.checked_add(Duration::from_secs(30)), false, now),
        DS_WATCHDOG_IDLE_DELAY
    );
    // Mid-range expiry sleeps (about) until it.
    let delay = ds_watchdog_delay(
        now.checked_add(Duration::from_millis(120)),
        false,
        now,
    );
    assert!(delay > Duration::from_millis(100) && delay <= Duration::from_millis(120));
}

/// `next_held_expiry` reports the open batch clock's expiry while a
/// held copy is queued, and nothing once the lane queues none —
/// the value the adaptive watchdog tick sleeps to.
#[cfg(test)]
#[test]
fn ds_next_held_expiry_tracks_open_batch_clock() {
    let (_reg, shared, _m, _heap) = ds_held_page_fixture();
    let hold = Duration::from_secs(2);
    let f = shared.lock().unwrap();
    let since = f.storage_batch.held_pages[&3].since;
    assert_eq!(
        f.storage_batch.next_held_expiry(hold),
        since.checked_add(hold)
    );
    drop(f);
    let mut f = shared.lock().unwrap();
    f.storage_batch
        .queues
        .get_mut(&3)
        .unwrap()
        .commands
        .retain(|command| !matches!(command, Command::Copy(_)));
    assert_eq!(f.storage_batch.next_held_expiry(hold), None);
}

/// Widened poll release: on the first due poll of an episode (entry 0
/// polled continuously pending past the threshold), a lane that does
/// not hold the polled marker drains whole — its held copy, its marker
/// and a plain copy behind that marker all run, in order — while the
/// marker lane still drains only through its marker. Entry 1 was
/// polled young first, so its episode (published by the widened drain)
/// must be cleared as well.
#[cfg(test)]
#[test]
fn ds_poll_release_widens_to_all_lanes_on_first_due_poll() {
    let (reg, shared, mut m, heap) = ds_held_page_fixture();
    {
        let mut f = shared.lock().unwrap();
        let held = match &f.storage_batch.queues[&3].commands[0] {
            Command::Copy(transfer) => ds_test_clone_transfer(transfer),
            _ => panic!("fixture front is the held copy"),
        };
        let plain = Transfer {
            source: Source::Memory(heap + 0x200),
            destination: heap + 0x330,
            input: 4,
            output: 4,
            zlib: false,
            bcpack: 0,
            intermediate: 0,
            tag: 9,
            page_destination: false,
            page_offset: 0,
        };
        f.storage_batch.queues.insert(
            4,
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
                    Command::Copy(held),
                    Command::Marker(2, 1),
                    Command::Copy(plain),
                ]),
            },
        );
        f.storage_batch.note_held_page(4, Instant::now());
    }
    // Young polls of both entries execute nothing anywhere.
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 1),
        Ok(0)
    );
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), [0, 0, 0, 0]);
    // Age only entry 0's episode past the breaker threshold.
    shared
        .lock()
        .unwrap()
        .storage_batch
        .status_polls
        .get_mut(&(2, 0))
        .unwrap()
        .since = Instant::now() - Duration::from_secs(3);
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 0),
        Ok(1)
    );
    // Marker lane drained through its marker; widened lane drained
    // whole, including the plain copy behind its marker.
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    let mut behind_marker = [0u8; 4];
    m.read_bytes(heap + 0x330, &mut behind_marker).unwrap();
    assert_eq!(&behind_marker, b"abcd");
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [0, 0]);
    assert!(f.storage_batch.queues[&3].commands.is_empty());
    assert!(f.storage_batch.queues[&4].commands.is_empty());
    assert!(!f.storage_batch.held_pages.contains_key(&4));
    assert!(!f.storage_batch.status_polls.contains_key(&(2, 1)));
    assert!(!f.storage_batch.status_polls.contains_key(&(2, 0)));
}

/// Widening is once per episode, and an aged poll of an entry with no
/// queued marker anywhere (a phantom status nobody enqueued) still
/// widens: the held batch on the only lane drains whole on the first
/// due poll. A re-armed batch is not released by later due polls of
/// the same still-pending phantom episode — repeat due polls retry
/// only marker lanes, of which there are none for entry 1.
#[cfg(test)]
#[test]
fn ds_poll_widening_is_once_per_episode_and_covers_phantom_polls() {
    let (reg, shared, mut m, heap) = ds_held_page_fixture();
    let held_transfer = {
        let f = shared.lock().unwrap();
        match &f.storage_batch.queues[&3].commands[0] {
            Command::Copy(transfer) => ds_test_clone_transfer(transfer),
            _ => panic!("fixture front is the held copy"),
        }
    };
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 1),
        Ok(0)
    );
    shared
        .lock()
        .unwrap()
        .storage_batch
        .status_polls
        .get_mut(&(2, 1))
        .unwrap()
        .since = Instant::now() - Duration::from_secs(3);
    // First due poll of the phantom episode: entry 1 itself stays
    // pending, but lane 3 (not a marker lane for entry 1) drained
    // whole behind the widening.
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 1),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), *b"abcd");
    {
        let f = shared.lock().unwrap();
        assert_eq!(f.storage_batch.statuses[&2].values, [0, PENDING]);
        assert!(f.storage_batch.queues[&3].commands.is_empty());
        assert!(f.storage_batch.status_polls[&(2, 1)].reported);
    }
    // Re-arm the same batch and poll the phantom again: the episode
    // is already reported, so no second widening runs.
    m.write_bytes(heap + 0x300, b"\0\0\0\0").unwrap();
    {
        let mut f = shared.lock().unwrap();
        f.storage_batch.statuses.get_mut(&2).unwrap().values[0] = PENDING;
        let lane = f.storage_batch.queues.get_mut(&3).unwrap();
        lane.commands =
            VecDeque::from([Command::Copy(held_transfer), Command::Marker(2, 0)]);
        lane.bytes = PENDING_REQUEST_BYTES;
        f.storage_batch.note_held_page(3, Instant::now());
    }
    assert_eq!(
        ds_poll_invoke(&reg, &mut m, "StatusIsComplete", 2, 1),
        Ok(0)
    );
    assert_eq!(ds_held_destination(&m, heap), [0, 0, 0, 0]);
    let f = shared.lock().unwrap();
    assert_eq!(f.storage_batch.statuses[&2].values, [PENDING, PENDING]);
    assert_eq!(f.storage_batch.queues[&3].commands.len(), 2);
}

/// Watchdog deferred bookkeeping: flags for lanes that are gone or
/// closed can never become due, so they are pruned instead of pinning
/// the adaptive tick at the deferred cadence (and blocking the idle
/// capture clear) forever; an open lane's flag survives pruning.
#[cfg(test)]
#[test]
fn ds_watchdog_prunes_stale_deferred_flags() {
    let (_reg, shared, _service, _m) = ds_poll_fixture();
    let mut f = shared.lock().unwrap();
    f.storage_batch.queues.insert(
        4,
        Lane {
            refs: 1,
            identity: UNKNOWN,
            capacity: 8,
            memory_source: true,
            priority: 0,
            name: 0,
            options: 1,
            closed: true,
            bytes: 0,
            first_failure: 0,
            commands: VecDeque::new(),
        },
    );
    for queue in [3, 4, 9] {
        f.storage_batch.note_deferred_requeue(queue, true);
    }
    assert_eq!(ds_open_deferred_queues(&f), vec![3]);
    ds_prune_stale_deferred(&mut f);
    assert_eq!(f.storage_batch.deferred_queues(), vec![3]);
}
