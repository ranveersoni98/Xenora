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

fn drain(
    f: &mut Factory,
    m: &mut GuestMemory,
    p: u64,
    abort: bool,
    service: &ServicesState,
) -> Result<(), ExitReason> {
    let lane = f.storage_batch.queues.get_mut(&p).ok_or(LIMIT)?;
    let file_lane = !lane.memory_source;
    let mut cmds = std::mem::take(&mut lane.commands);
    lane.bytes = 0;
    let mut hr = std::mem::take(&mut lane.first_failure);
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
                 worker_input_growths={} worker_read_ns={} worker_decode_ns={} drain_ns={} pending_hr={hr:#x}",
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
            start.elapsed().as_nanos()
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
    Ok(())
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
