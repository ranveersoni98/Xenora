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

fn drain_lane(
    f: &mut Factory,
    m: &mut GuestMemory,
    p: u64,
    abort: bool,
    service: &ServicesState,
    through: Option<(u64, usize)>,
) -> Result<usize, ExitReason> {
    let (file_lane, mut cmds) = {
        let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
        let file_lane = !lane.memory_source;
        let cmds = match through {
            None => {
                let cmds = std::mem::take(&mut lane.commands);
                lane.bytes = 0;
                cmds
            }
            Some((status, index)) => {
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
        (file_lane, cmds)
    };
    let counts = lane_counts(f, p, cmds.len());
    let executed = cmds.len();
    let mut hr = std::mem::take(
        &mut f.storage_batch
            .queues
            .get_mut(&p)
            .ok_or(LIMIT)?
            .first_failure,
    );
    let mut input = Vec::new();
    let mut stats = DrainStats::default();
    let start = Instant::now();
    let mut batch = Vec::new();
    // Keep one reusable input per worker slot, only until this drain ends.
    let mut worker_inputs = std::array::from_fn(|_| Vec::new());
    while let Some(cmd) = cmds.pop_front() {
        match cmd {
            Command::SkippedFence => stats.fence_failed += 1,
            Command::Failed { hr: failure, .. } if !abort => {
                stats.failed += 1;
                if hr == 0 {
                    hr = failure;
                }
            }
            Command::Failed { .. } => stats.cancelled += 1,
            Command::Copy(_) if abort => stats.cancelled += 1,
            Command::Copy(transfer) => {
                let workers = f.storage_batch.workers.as_ref().filter(|_| file_lane);
                if let Some(workers) = workers {
                    batch.push(transfer);
                    while batch.len() < workers.0.len() {
                        if !matches!(cmds.front(), Some(Command::Copy(_))) {
                            break;
                        }
                        let Some(Command::Copy(transfer)) = cmds.pop_front() else {
                            unreachable!("the next entry is a copy");
                        };
                        batch.push(transfer);
                    }
                    stats.widest_batch = stats.widest_batch.max(batch.len());
                    let results = workers.read_batch(&batch, &mut worker_inputs);
                    for (index, (transfer, result)) in batch.drain(..).zip(results).enumerate() {
                        let result = result.and_then(|prepared| {
                            stats.worker_jobs += 1;
                            stats.io.add(prepared.io);
                            // Retain the buffer even when the read, decode or guest write fails.
                            let scratch = &mut worker_inputs[index];
                            *scratch = prepared.scratch;
                            let data = prepared.data?;
                            if !range_free(f, transfer.destination, transfer.output as u64) {
                                return Err(());
                            }
                            let bytes = match &data {
                                FileData::Plain => scratch.as_slice(),
                                FileData::Decoded(bytes) => bytes.as_slice(),
                            };
                            transfer.write_output(m, bytes)
                        });
                        stats.completion(p, &transfer, result, &mut hr);
                    }
                } else {
                    let result = if range_free(f, transfer.destination, transfer.output as u64) {
                        transfer.execute(m, &mut input)
                    } else {
                        Err(())
                    };
                    stats.completion(p, &transfer, result, &mut hr);
                }
            }
            Command::Marker(a, i) => {
                marker(f, m, a, i, if abort { ABORT } else { hr });
                hr = 0;
            }
            Command::SignalFence(fence, value) => {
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
                        } else {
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
                        }
                    }
                    None => stats.fence_failed += 1,
                }
            }
            Command::SetEvent(event) if !abort => {
                if std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|v| v == "1") {
                    eprintln!("[event-trace] DS drain signal queue={p:#x} event_ptr={event:p}");
                }
                let mut event = event.lock().expect("guest waitable state");
                let Waitable::Event { signaled, .. } = &mut *event else {
                    unreachable!("only validated events can be enqueued");
                };
                *signaled = true;
                drop(event);
                service.hooks.signal();
            }
            Command::SetEvent(_) => {}
        }
    }
    if std::env::var_os("XENORA_DS_REQUEST_TRACE").is_some()
        && stats.completed + stats.failed + stats.cancelled != 0
    {
        eprintln!(
            "[DS-DRAIN] queue={p:#x} completed={} failed={} cancelled={} fence_signaled={} fence_failed={} output_bytes={} \
                 worker_jobs={} worker_batch={} worker_read_bytes={} worker_decoded_bytes={} \
                 worker_input_growths={} worker_read_ns={} worker_decode_ns={} drain_ns={} pending_hr={hr:#x} \
                 lane_held={} lane_unsubmitted={} lane_running={}",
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
            counts.running
        );
    }
    // Preserve failures across submits until a status marker consumes them.
    if !abort {
        f.storage_batch
            .queues
            .get_mut(&p)
            .ok_or(LIMIT)?
            .first_failure = hr;
    }
    Ok(executed)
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
        Some(Command::Failed { hr: NOT_IMPL, tag: 1 })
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
