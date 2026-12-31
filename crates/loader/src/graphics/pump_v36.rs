// Bounded, deduped fence-stall diagnostics for the V36 cooperative pump,
// mirroring `note_fence_poll_error` in services/events.rs: one line per
// distinct queue/fence/requested/completed tuple (cap 64), reported via
// `try_lock` so a contended or poisoned lock only skips the diagnostic and
// never changes scheduling or fails the step. The dedup key is the raw
// tuple, checked before any string is formatted, so a repeated stall
// poll costs one bounded tuple scan and no allocation.
const PHOENIX_V36_FENCE_STALL_CAP: usize = 64;
static PHOENIX_V36_FENCE_STALL_SEEN: Mutex<Vec<(u64, u64, u64, u64)>> = Mutex::new(Vec::new());

/// Completed-list retirements reported by `note_v36_retire` below.
static PHOENIX_V36_RETIRE_REPORTED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Maximum commands applied in one cooperative step (run-to-boundary
/// budget). The step builds `PhoenixV36ExecCtx` once — including the
/// `rdna2_pipelines` HashMap clone and the renderer Arc clones — instead of
/// once per command, so this budget is the amortization factor for that
/// rebuild cost. This bounds one queue's turn within a pump pass before
/// other queues or the caller run again; an unmet wait still ends the step
/// immediately regardless of remaining budget, and the pump pass cap is
/// unchanged. This is a per-step *command* budget, not a list cap: a
/// submission may carry up to `MAX_SUBMISSION_LISTS` lists (see
/// `phoenix_v36_enqueue`), matching the 4096-job bound the enqueue and
/// pump loops already used, so no internal chunking is needed.
const PHOENIX_V36_COMMANDS_PER_STEP: usize = 64;

fn note_v36_fence_stall(
    queue: GraphicsHandle,
    fence: GraphicsHandle,
    requested: u64,
    completed: u64,
) {
    // Tuple-keyed dedup first: no formatting or allocation happens
    // unless this distinct tuple is actually going to be reported.
    let key = (queue.to_u64(), fence.to_u64(), requested, completed);
    let fresh = match PHOENIX_V36_FENCE_STALL_SEEN.try_lock() {
        Ok(mut seen) if seen.len() < PHOENIX_V36_FENCE_STALL_CAP && !seen.contains(&key) => {
            seen.push(key);
            true
        }
        _ => false,
    };
    if fresh {
        eprintln!(
            "[fence-stall] queue={:#x} fence={:#x} requested={requested} completed={completed}",
            queue.to_u64(),
            fence.to_u64()
        );
    }
}

/// Report a retired list, sampled: the counter always advances (the
/// retire count itself is unchanged -- queue retirement, draw counts
/// and scheduling are untouched), but the log line is emitted only
/// for the first completion and every 1024th thereafter, instead of
/// one unconditional line per completed list. Empty-list retirements
/// keep their `empty=true` marker in the sampled line.
fn note_v36_retire(queue: GraphicsHandle, list: GraphicsHandle, draws: usize, empty: bool) {
    use std::sync::atomic::Ordering;
    let total = PHOENIX_V36_RETIRE_REPORTED.fetch_add(1, Ordering::Relaxed) + 1;
    if total == 1 || total % 1024 == 0 {
        if empty {
            eprintln!(
                "[PHOENIX-V36-RETIRE] queue={:#x} list={:#x} draws={} empty=true total_completed={total}",
                queue.to_u64(),
                list.to_u64(),
                draws
            );
        } else {
            eprintln!(
                "[PHOENIX-V36-RETIRE] queue={:#x} list={:#x} draws={} total_completed={total}",
                queue.to_u64(),
                list.to_u64(),
                draws
            );
        }
    }
}

impl GraphicsContext {
    // PHOENIX_V36_MIXED_QUEUE: the cooperative scheduler extended to full
    // graphics lists. A list suspends on an unmet WaitValue and resumes from
    // its persistent cursor with every binding preserved; completed commands
    // are never replayed and an unmet wait never retires a fence.
    pub(crate) fn phoenix_v36_pending(&self, queue: GraphicsHandle) -> bool {
        self.queues
            .get(&queue)
            .is_some_and(|q| !q.phoenix_v36_jobs.is_empty())
    }

    /// A list that a suspended cooperative job still owns. Such a list cannot
    /// be reset or destroyed until the job retires it.
    fn phoenix_v36_references_list(&self, list: GraphicsHandle) -> bool {
        self.queues.values().any(|q| {
            q.phoenix_v36_jobs.iter().any(
                |job| matches!(job, PhoenixV36Job::List { list: queued, .. } if *queued == list),
            )
        })
    }

    fn phoenix_v36_enqueue(
        &mut self,
        queue: GraphicsHandle,
        lists: &[GraphicsHandle],
    ) -> Result<(), GraphicsError> {
        if lists.len() > MAX_SUBMISSION_LISTS || self.frame.pending_on(queue) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let q = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.phoenix_v33_failed || q.phoenix_v36_failed {
            return Err(GraphicsError::SubmissionFailed);
        }
        if q.phoenix_v33_jobs.len().saturating_add(q.phoenix_v36_jobs.len())
            .saturating_add(lists.len()) > MAX_SUBMISSION_LISTS {
            return Err(GraphicsError::FenceLimitExceeded);
        }
        // A repeated list is legal (D3D12 runs it per occurrence, in
        // order) and the title submits [list, list] batches on its
        // front end; each occurrence is preflighted the same way.
        for &list in lists {
            self.preflight_command_submission(queue, list)?;
        }
        let q = self.queues.get_mut(&queue).unwrap();
        for &list in lists {
            // Same capacity heuristic as the synchronous executor
            // (submit_sync.rs): most lists name few resources, and the
            // upfront bound avoids repeated growth reallocations while
            // collecting. The Vec is still the in-flight attribution, so
            // the collect/sort/dedup itself is unchanged.
            let capacity = self.command_lists[&list].commands.len().min(32);
            let mut resources = Vec::with_capacity(capacity);
            for cmd in &self.command_lists[&list].commands {
                Self::collect_command_resources(cmd, &mut resources);
            }
            resources.sort_by_key(|h| h.id);
            resources.dedup();
            q.submitted_lists.push(list);
            q.in_flight.push(InFlightSubmission { list, resources });
            q.submitted_submissions = q.submitted_submissions.saturating_add(1);
            q.phoenix_v36_jobs.push_back(PhoenixV36Job::List {
                list,
                next: 0,
                state: Some(PhoenixV36ExecState::new()),
            });
        }
        Ok(())
    }

    // BMV #532 failure drain: a failed list must not strand Signal jobs
    // queued behind it (waiters would hang forever on a value that never
    // lands). Pop jobs in queue order, drop List/Wait jobs (cleaning the
    // in-flight entry), pay each Signal on the CPU via `fence_signal`,
    // and publish its cell. Best-effort per signal: a stale or otherwise
    // unpayable signal is logged and later signals still pay.
    //
    // A dropped List job also counts as retired (but NOT gpu_completed):
    // enqueue paired every List job with exactly one
    // `submitted_submissions` increment and one in-flight entry, and this
    // drain is the terminal resolution of that pair — the queue is
    // failed, so no later step can retire it, and removing the in-flight
    // entry without counting the retirement would leave
    // `retired_submissions < submitted_submissions` forever. A queue
    // completion token registered with `target = submitted`
    // (`set_queue_completion_event`) would then never fire and its guest
    // waiter would park forever behind a batch that is already drained —
    // the same hang this drain exists to prevent for Signal jobs.
    // `gpu_completed_submissions` is deliberately not incremented: the
    // work did not complete, and the stats keep the distinction.
    fn phoenix_v36_drain_signals_cpu(
        &mut self,
        queue: GraphicsHandle,
        memory: &mut GuestMemory,
        fence_cells: &[(GraphicsHandle, u64)],
    ) {
        loop {
            let Some(job) = self
                .queues
                .get_mut(&queue)
                .and_then(|q| q.phoenix_v36_jobs.pop_front())
            else {
                return;
            };
            match job {
                PhoenixV36Job::List { list, .. } => {
                    if let Some(q) = self.queues.get_mut(&queue) {
                        q.in_flight.retain(|s| s.list != list);
                        q.retired_submissions = q.retired_submissions.saturating_add(1);
                    }
                }
                PhoenixV36Job::Wait { .. } => {}
                PhoenixV36Job::Signal { fence, value } => {
                    if self.check_queue_fence(queue, fence).is_err() {
                        eprintln!(
                            "[PHOENIX-V36-FAIL-DRAIN] skipped signal queue={:#x} fence={:#x} value={value}: queue/fence check failed",
                            queue.to_u64(),
                            fence.to_u64()
                        );
                        continue;
                    }
                    if let Err(e) = self.fence_signal(fence, value) {
                        eprintln!(
                            "[PHOENIX-V36-FAIL-DRAIN] skipped signal queue={:#x} fence={:#x} value={value}: {e:?}",
                            queue.to_u64(),
                            fence.to_u64()
                        );
                        continue;
                    }
                    let _ = self.phoenix_sync_fence_cell(memory, fence_cells, fence);
                }
            }
        }
    }

    // Step wrapper (BMV #532): any step error poisons the queue for list
    // submissions (existing contract) but first drains queued Signal jobs
    // on the CPU so their fences land and waiters can wake, instead of
    // leaving them behind the failed job forever.
    fn phoenix_v36_step(
        &mut self,
        queue: GraphicsHandle,
        memory: &mut GuestMemory,
        fence_cells: &[(GraphicsHandle, u64)],
    ) -> Result<bool, GraphicsError> {
        match self.phoenix_v36_step_inner(queue, memory, fence_cells) {
            Ok(v) => Ok(v),
            Err(e) => {
                if let Some(q) = self.queues.get_mut(&queue) {
                    q.phoenix_v36_failed = true;
                }
                self.phoenix_v36_drain_signals_cpu(queue, memory, fence_cells);
                Err(e)
            }
        }
    }

    // One cooperative step per queue per pass. A list job runs to a boundary
    // (up to PHOENIX_V36_COMMANDS_PER_STEP commands, an unmet WaitValue, list
    // completion, or an error) under one borrowed execution context; the
    // cursor only advances after a command fully applied, so a blocked wait
    // never replays its prefix.
    fn phoenix_v36_step_inner(
        &mut self,
        queue: GraphicsHandle,
        memory: &mut GuestMemory,
        fence_cells: &[(GraphicsHandle, u64)],
    ) -> Result<bool, GraphicsError> {
        let q = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        // A suspended memory prefix owns the queue until its cursor
        // retires. Later lists, signals and waits all join the V36 tail.
        if !q.phoenix_v33_jobs.is_empty() { return Ok(false); }
        if q.phoenix_v36_failed || q.phoenix_v33_failed {
            return Err(GraphicsError::SubmissionFailed);
        }
        if q.phoenix_v36_jobs.is_empty() {
            return Ok(false);
        }
        match self.apply_queue_waits(queue, self.backend_id) {
            Ok(()) => {}
            Err(GraphicsError::FenceTimeout {
                fence,
                queue: waited_queue,
                requested,
                completed,
            }) => {
                note_v36_fence_stall(waited_queue, fence, requested, completed);
                return Ok(false);
            }
            Err(e) => return Err(e),
        }
        // Move the front job out of the deque instead of cloning it: a
        // List job's ExecState can carry a full rendered frame
        // (`rendered_output`), a cloned root signature and the
        // descriptor-binding maps, so the previous per-step
        // `front().cloned()` copied all of that on every step — and again
        // on every resume after a budget/wait suspension. The job was
        // still queued during `apply_queue_waits` above, exactly as
        // before; every exit below either consumes the moved job
        // (success, as the old explicit pop did) or pushes it back to
        // the front before returning, so queue order and the wrapper's
        // failure drain observe the same deque as the clone version.
        // Nothing between the emptiness check and this pop can remove
        // the front job (`apply_queue_waits` only touches ordinary
        // waits/held signals), and the `else` keeps a defensive
        // no-progress exit instead of a panic if that ever changes.
        let Some(job) = self
            .queues
            .get_mut(&queue)
            .unwrap()
            .phoenix_v36_jobs
            .pop_front()
        else {
            return Ok(false);
        };
        match job {
            PhoenixV36Job::List { list, next, state } => {
                let Some(cmd_list) = self.command_lists.get(&list) else {
                    // Restore before returning so the wrapper's drain
                    // resolves the job as when it stayed queued.
                    self.queues
                        .get_mut(&queue)
                        .unwrap()
                        .phoenix_v36_jobs
                        .push_front(PhoenixV36Job::List { list, next, state });
                    return Err(GraphicsError::InvalidCommandListHandle);
                };
                let len = cmd_list.commands.len();
                if next >= len && len == 0 {
                    // Closed empty list: retire immediately with no draws
                    // instead of poisoning the queue (see preflight).
                    let mut st = state.unwrap_or_else(PhoenixV36ExecState::new);
                    let backend_id = self.backend_id;
                    if let Err(e) = self.phoenix_v36_finish_list::<false>(
                        queue,
                        list,
                        &mut st,
                        backend_id,
                        true,
                        monotonic_nanos(),
                    ) {
                        // Restore the job so the wrapper's failure drain
                        // resolves it exactly as when it stayed queued.
                        self.queues
                            .get_mut(&queue)
                            .unwrap()
                            .phoenix_v36_jobs
                            .push_front(PhoenixV36Job::List {
                                list,
                                next,
                                state: Some(st),
                            });
                        return Err(e);
                    }
                    // `phoenix_v36_finish_list` already removed the
                    // in-flight entry and counted the retirement, and
                    // preflight guarantees at most one in-flight entry
                    // per list, so no second removal scan is needed here.
                    note_v36_retire(queue, list, st.draw_count, true);
                    return Ok(true);
                }
                if next >= len {
                    self.queues.get_mut(&queue).unwrap().phoenix_v36_failed = true;
                    self.queues
                        .get_mut(&queue)
                        .unwrap()
                        .phoenix_v36_jobs
                        .push_front(PhoenixV36Job::List { list, next, state });
                    return Err(GraphicsError::SubmissionFailed);
                }
                let mut st = state.unwrap_or_else(PhoenixV36ExecState::new);
                // Run-to-boundary: build the borrowed execution context once
                // for this step (nothing between steps holds a borrow of guest
                // memory) and apply commands until a boundary below.
                // `phoenix_v36_apply_command_at` (submit_sync.rs) extracts
                // owned `Copy` payloads for the state-bind/barrier variants
                // under a shared borrow of `self.command_lists`, drops that
                // borrow, and applies them without cloning the command;
                // the remaining variants keep the clone that the
                // `&mut self` apply entry requires (the synchronous
                // executor takes the same entry).
                let textured_backend = self.textured_backend.clone();
                let closure = self.backend.clone();
                let backend_renderer: Option<&BackendRenderer<'_>> = match &closure {
                    Some(r) => {
                        let renderer: &BackendRenderer<'_> = r.as_ref();
                        Some(renderer)
                    }
                    None => None,
                };
                let (device, list_type) = {
                    let cl = self.command_lists.get(&list).unwrap();
                    (cl.device, cl.list_type)
                };
                let mut ctx = PhoenixV36ExecCtx {
                    queue,
                    list,
                    device,
                    list_type,
                    memory_access: PhoenixV27Memory::Live(memory),
                    backend_renderer,
                    textured_renderer: match &textured_backend {
                        Some(arc) => Some(arc.as_ref()),
                        None => None,
                    },
                    backend_id: self.backend_id,
                    rdna2_backend: self.rdna2_renderer.clone(),
                    rdna2_geometry_backend: self.rdna2_geometry_renderer.clone(),
                    rdna2_pipelines_snapshot: self.rdna2_pipelines_snapshot_arc(),
                };
                let mut cursor = next;
                let mut applied_count = 0usize;
                let mut validation = TableValidation::default();
                loop {
                    debug_assert!(cursor < len);
                    match self.phoenix_v36_apply_command_at(
                        &mut ctx,
                        &mut st,
                        list,
                        cursor,
                        &mut validation,
                    ) {
                        Ok(true) => {
                            cursor += 1;
                            applied_count += 1;
                            if cursor == len {
                                drop(ctx);
                                let backend_id = self.backend_id;
                                if let Err(e) = self.phoenix_v36_finish_list::<false>(
                                    queue,
                                    list,
                                    &mut st,
                                    backend_id,
                                    true,
                                    monotonic_nanos(),
                                ) {
                                    self.queues
                                        .get_mut(&queue)
                                        .unwrap()
                                        .phoenix_v36_jobs
                                        .push_front(PhoenixV36Job::List {
                                            list,
                                            next: cursor,
                                            state: Some(st),
                                        });
                                    return Err(e);
                                }
                                // Retirement and in-flight removal already
                                // done by `phoenix_v36_finish_list` (see
                                // the empty-list arm above).
                                note_v36_retire(queue, list, st.draw_count, false);
                                return Ok(true);
                            }
                            if applied_count >= PHOENIX_V36_COMMANDS_PER_STEP {
                                // Budget boundary: put the job back at the
                                // front with its cursor and bound state and
                                // report progress, exactly as one applied
                                // command reported it before.
                                drop(ctx);
                                self.queues
                                    .get_mut(&queue)
                                    .unwrap()
                                    .phoenix_v36_jobs
                                    .push_front(PhoenixV36Job::List {
                                        list,
                                        next: cursor,
                                        state: Some(st),
                                    });
                                return Ok(true);
                            }
                        }
                        Ok(false) => {
                            // Blocked on an unmet wait. Keep the job at the
                            // front with its cursor (at the wait) and bound
                            // state; nothing retired. Report no progress for
                            // this queue, as the old wait-only step did: the
                            // pump still re-passes when another queue
                            // progresses, and otherwise exits and syncs fence
                            // cells exactly as before.
                            drop(ctx);
                            self.queues
                                .get_mut(&queue)
                                .unwrap()
                                .phoenix_v36_jobs
                                .push_front(PhoenixV36Job::List {
                                    list,
                                    next: cursor,
                                    state: Some(st),
                                });
                            return Ok(false);
                        }
                        Err(e) => {
                            drop(ctx);
                            let detail = format!(
                                "{:?}",
                                self.command_lists.get(&list).unwrap().commands[cursor]
                            );
                            let brief: String = detail.chars().take(320).collect();
                            eprintln!(
                                "[PHOENIX-V36.4-COMMAND-FAULT] queue={queue:?} list={list:?} cursor={cursor}/{len} command={brief} error={e:?}"
                            );
                            self.queues.get_mut(&queue).unwrap().phoenix_v36_failed = true;
                            // Restore the job so the wrapper's failure
                            // drain resolves it (the drain discards the
                            // cursor/state either way, as it did the
                            // pre-step clone before).
                            self.queues
                                .get_mut(&queue)
                                .unwrap()
                                .phoenix_v36_jobs
                                .push_front(PhoenixV36Job::List {
                                    list,
                                    next: cursor,
                                    state: Some(st),
                                });
                            return Err(e);
                        }
                    }
                }
            }
            PhoenixV36Job::Wait { fence, value } => {
                // Any error or unmet value restores the job to the front,
                // as when it stayed queued: errors reach the wrapper's
                // failure drain, an unmet value simply remains pending.
                let outcome = (|| -> Result<bool, GraphicsError> {
                    self.check_queue_fence(queue, fence)?;
                    if self.fence(fence)?.native.is_some()
                        != (self.backend_id == GraphicsBackendId::MetalNative)
                    {
                        return Err(GraphicsError::Unsupported("V36 fence backend mismatch"));
                    }
                    if self.fence_completed_value(fence)? < value {
                        return Ok(false);
                    }
                    Ok(true)
                })();
                match outcome {
                    Ok(done) => {
                        if !done {
                            self.queues
                                .get_mut(&queue)
                                .unwrap()
                                .phoenix_v36_jobs
                                .push_front(PhoenixV36Job::Wait { fence, value });
                        }
                        Ok(done)
                    }
                    Err(e) => {
                        self.queues
                            .get_mut(&queue)
                            .unwrap()
                            .phoenix_v36_jobs
                            .push_front(PhoenixV36Job::Wait { fence, value });
                        Err(e)
                    }
                }
            }
            PhoenixV36Job::Signal { fence, value } => {
                // Errors before the signal lands restore the job to the
                // front (the wrapper's drain then retries/pays it, as
                // when it stayed queued). Once `fence_signal` succeeds
                // the job is consumed even if the cell sync fails,
                // matching the previous pop-before-sync order.
                if let Err(e) = self.check_queue_fence(queue, fence) {
                    self.queues
                        .get_mut(&queue)
                        .unwrap()
                        .phoenix_v36_jobs
                        .push_front(PhoenixV36Job::Signal { fence, value });
                    return Err(e);
                }
                if self.frame.pending_on(queue) {
                    self.queues
                        .get_mut(&queue)
                        .unwrap()
                        .phoenix_v36_jobs
                        .push_front(PhoenixV36Job::Signal { fence, value });
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                if let Err(e) = self.fence_signal(fence, value) {
                    self.queues
                        .get_mut(&queue)
                        .unwrap()
                        .phoenix_v36_jobs
                        .push_front(PhoenixV36Job::Signal { fence, value });
                    return Err(e);
                }
                // Publish mid-pass: a later step in this same pass may wait
                // (WaitValue/Wait job) on this fence's cell or value.
                self.phoenix_sync_fence_cell(memory, fence_cells, fence)?;
                Ok(true)
            }
        }
    }

    /// Poll at service boundaries; no spin, worker thread, or fake completion.
    /// A bounded budget prevents a large queue monopolizing the guest thread.
    pub(crate) fn phoenix_v36_pump(
        &mut self,
        memory: &mut GuestMemory,
    ) -> Result<(), GraphicsError> {
        self.phoenix_v36_pump_with_cells(memory, &[])
    }

    /// As `phoenix_v36_pump`, plus slot-12 cell sync: on every exit (no
    /// jobs, no progress, budget exhausted, step error) each snapshotted
    /// fence's current completed value is written into its cell, so a
    /// guest polling the cell in memory sees completions produced here,
    /// by Signal jobs, or by an asynchronous native fence without making
    /// a further fence service call. Values written are exactly
    /// `fence_completed_value`, so the cell never disagrees with
    /// FenceCompleted; it only becomes current sooner. An empty snapshot
    /// is a no-op. On a step error queued Signal jobs are drained on the
    /// CPU first (BMV #532), the sync is best-effort and the step error
    /// is returned unchanged.
    pub(crate) fn phoenix_v36_pump_with_cells(
        &mut self,
        memory: &mut GuestMemory,
        fence_cells: &[(GraphicsHandle, u64)],
    ) -> Result<(), GraphicsError> {
        // Batches the title submitted while a list was still recording
        // run here once every list of the batch has closed, before this
        // pump advances the queues.
        self.run_deferred_executes()?;
        let mut active = self
            .queues
            .iter()
            .filter(|(_, q)| !q.phoenix_v36_jobs.is_empty())
            .map(|(&h, _)| h);
        let Some(first) = active.next() else {
            return self.phoenix_sync_fence_cells(memory, fence_cells);
        };
        let mut multiple;
        let queues = if let Some(second) = active.next() {
            multiple = vec![first, second];
            multiple.extend(active);
            multiple.sort_by_key(|h| h.to_u64());
            multiple.as_slice()
        } else {
            std::slice::from_ref(&first)
        };
        for _ in 0..4096 {
            let mut progress = false;
            for &queue in queues {
                match self.phoenix_v36_step(queue, memory, fence_cells) {
                    Ok(v) => progress |= v,
                    Err(e) => {
                        self.queues.get_mut(&queue).unwrap().phoenix_v36_failed = true;
                        self.phoenix_v36_drain_signals_cpu(queue, memory, fence_cells);
                        let _ = self.phoenix_sync_fence_cells(memory, fence_cells);
                        return Err(e);
                    }
                }
            }
            if !progress {
                return self.phoenix_sync_fence_cells(memory, fence_cells);
            }
        }
        self.phoenix_sync_fence_cells(memory, fence_cells)
    }

    fn phoenix_v33_store(
        resources: &mut HashMap<GraphicsHandle, GraphicsResource>,
        m: &mut GuestMemory,
        address: u64,
        width: u8,
        value: u64,
    ) -> Result<(), GraphicsError> {
        if !matches!(width, 4 | 8)
            || address == 0
            || address % u64::from(width) != 0
            || (width == 4 && value > u64::from(u32::MAX))
        {
            return Err(GraphicsError::InvalidDescriptor);
        }
        let bytes = value.to_le_bytes();
        let bytes = &bytes[..usize::from(width)];
        let end = address
            .checked_add(bytes.len() as u64)
            .ok_or(GraphicsError::CopyOutOfRange)?;
        for res in resources.values() {
            let Some(base) = res.guest_backing_addr else {
                continue;
            };
            let limit = base
                .checked_add(res.data.len() as u64)
                .ok_or(GraphicsError::CopyOutOfRange)?;
            if address < limit
                && end > base
                && (res.desc.dimension != ResourceDimension::Buffer
                    || address < base
                    || end > limit)
            {
                return Err(GraphicsError::Unsupported(
                    "V33 immediate write crosses resource or texture boundary",
                ));
            }
        }
        m.check_write(address, bytes.len())?;
        m.write_bytes(address, bytes)?;
        for res in resources.values_mut() {
            let Some(base) = res.guest_backing_addr else {
                continue;
            };
            if res.desc.dimension == ResourceDimension::Buffer && address >= base {
                if let Ok(offset) = usize::try_from(address - base) {
                    if let Some(limit) = offset.checked_add(bytes.len()) {
                        if let Some(dst) = res.data.get_mut(offset..limit) {
                            dst.copy_from_slice(bytes);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod phoenix_v36_run_to_boundary_tests {
    use super::*;

    fn vertex_buffer(
        g: &mut GraphicsContext,
        d: GraphicsHandle,
        m: &mut GuestMemory,
    ) -> GraphicsHandle {
        m.map_region(0x11000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let desc = ResourceDesc {
            dimension: ResourceDimension::Buffer,
            width: 4096,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format_rgba8: false,
        };
        let vb = g
            .create_committed_resource(
                d,
                desc,
                ResourceStates::VERTEX_AND_CONSTANT_BUFFER,
                Some(0x11000),
            )
            .unwrap();
        let tri: Vec<u8> = [
            [-1.0f32, 1.0, 0.5, 1.0],
            [3.0, 1.0, 0.5, 1.0],
            [-1.0, -3.0, 0.5, 1.0],
        ]
        .iter()
        .flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes()))
        .collect();
        m.write_bytes(0x11000, &tri).unwrap();
        vb
    }

    fn fresh(
        g: &mut GraphicsContext,
    ) -> (
        GraphicsHandle,
        GraphicsHandle,
        GraphicsHandle,
        GraphicsHandle,
    ) {
        let d = g.create_device().unwrap();
        let a = g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let l = g
            .create_command_list(d, a, CommandListType::Direct)
            .unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        (d, a, l, q)
    }

    // Run-to-boundary: a wait-free multi-command list (bind, write, draw,
    // write) completes and retires within a single step, not one step per
    // command.
    #[test]
    fn phoenix_v36_step_runs_wait_free_list_to_completion() {
        let mut g = GraphicsContext::new();
        let (d, _a, l, q) = fresh(&mut g);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let vb = vertex_buffer(&mut g, d, &mut m);
        g.cmd_set_vertex_buffer(l, vb, 0, 16).unwrap();
        g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
        g.cmd_draw_instanced(l, 3, 1, 0, 0).unwrap();
        g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 99).unwrap();
        g.close_command_list(l).unwrap();
        g.phoenix_v36_enqueue(q, &[l]).unwrap();
        assert!(g.phoenix_v36_step(q, &mut m, &[]).unwrap());
        assert!(!g.phoenix_v36_pending(q));
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
        assert_eq!(m.read_u32(0x10008).unwrap(), 17);
        assert_eq!(m.read_u32(0x1000c).unwrap(), 99);
        let pres = g.last_presentation.lock().unwrap().clone();
        assert_eq!(pres.draw_count, 1);
    }

    // Budget boundary: one step applies exactly PHOENIX_V36_COMMANDS_PER_STEP
    // commands, stores cursor/state back, and a later pump resumes and
    // completes the remainder without replay.
    #[test]
    fn phoenix_v36_step_budget_suspends_and_resumes() {
        let mut g = GraphicsContext::new();
        let (_d, _a, l, q) = fresh(&mut g);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        for i in 0..70u64 {
            g.phoenix_v30_record_write(l, &m, 0x10000 + i * 4, 4, 1000 + i)
                .unwrap();
        }
        g.close_command_list(l).unwrap();
        g.phoenix_v36_enqueue(q, &[l]).unwrap();
        assert!(g.phoenix_v36_step(q, &mut m, &[]).unwrap());
        assert!(g.phoenix_v36_pending(q));
        assert_eq!(m.read_u32(0x10000).unwrap(), 1000);
        assert_eq!(m.read_u32(0x10000 + 63 * 4).unwrap(), 1063);
        // The 65th write is past the per-step budget: not applied yet.
        assert_eq!(m.read_u32(0x10000 + 64 * 4).unwrap(), 0);
        g.phoenix_v36_pump(&mut m).unwrap();
        assert!(!g.phoenix_v36_pending(q));
        assert_eq!(m.read_u32(0x10000 + 69 * 4).unwrap(), 1069);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
    }

    // BMV #532: a list whose apply fails must not strand the Signal job
    // queued behind it. The pump returns the list error, but the queued
    // signal is drained on the CPU: the fence lands, its cell is synced
    // and a registered waiter event becomes ready.
    #[test]
    fn phoenix_v36_failed_list_drains_queued_signal_and_wakes_waiter() {
        let mut g = GraphicsContext::new();
        let (d, _a, l, q) = fresh(&mut g);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let f = g.create_fence(d, 0).unwrap();
        g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
        g.close_command_list(l).unwrap();
        g.phoenix_v36_enqueue(q, &[l]).unwrap();
        g.queue_signal(q, f, 5).unwrap();
        assert!(!g.set_fence_event_on_completion(f, 5, 0xabc).unwrap());
        // Execute-token registration for this batch: target is the
        // submitted count (1) while nothing has retired yet.
        assert!(!g.set_queue_completion_event(q, 0x999).unwrap());
        assert_eq!(g.poll_ready_fence_events().unwrap(), Vec::<u64>::new());
        // Retarget the write at unmapped memory so apply fails in the pump.
        match &mut g.command_lists.get_mut(&l).unwrap().commands[0] {
            GraphicsCommand::PhoenixV30WriteValue { address, .. } => *address = 0x20000,
            other => panic!("expected write command, got {other:?}"),
        }
        let cells = [(f, 0x10080)];
        assert!(g.phoenix_v36_pump_with_cells(&mut m, &cells).is_err());
        assert_eq!(g.fence_completed_value(f).unwrap(), 5);
        assert_eq!(m.read_u64(0x10080).unwrap(), 5);
        // The drained signal's fence event and the batch token both fire:
        // the failed list is terminally resolved by the drain, so it
        // counts as retired (but not gpu_completed).
        assert_eq!(g.poll_ready_fence_events().unwrap(), vec![0xabc, 0x999]);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
        let stats = g.queue_completion_stats(q).unwrap();
        assert_eq!(stats.submitted, 1);
        assert_eq!(stats.retired, 1);
        assert_eq!(stats.gpu_completed, 0);
        assert!(!g.phoenix_v36_pending(q));
        assert!(g.queues[&q].phoenix_v36_failed);
    }

    // Drain counting: lists queued behind the failed one never run, but
    // each was paired with a submitted increment at enqueue and the
    // drain is their terminal resolution, so each counts exactly once
    // as retired and the batch token still fires.
    #[test]
    fn phoenix_v36_failed_list_drain_retires_behind_lists_and_fires_token() {
        let mut g = GraphicsContext::new();
        let (d, a, l, q) = fresh(&mut g);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let f = g.create_fence(d, 0).unwrap();
        let l2 = g
            .create_command_list(d, a, CommandListType::Direct)
            .unwrap();
        g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
        g.close_command_list(l).unwrap();
        g.phoenix_v30_record_write(l2, &m, 0x1000c, 4, 23).unwrap();
        g.close_command_list(l2).unwrap();
        g.phoenix_v36_enqueue(q, &[l, l2]).unwrap();
        g.queue_signal(q, f, 5).unwrap();
        assert!(!g.set_queue_completion_event(q, 0x998).unwrap());
        match &mut g.command_lists.get_mut(&l).unwrap().commands[0] {
            GraphicsCommand::PhoenixV30WriteValue { address, .. } => *address = 0x20000,
            other => panic!("expected write command, got {other:?}"),
        }
        assert!(g.phoenix_v36_pump(&mut m).is_err());
        // The behind list was dropped unexecuted...
        assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
        // ...but both lists terminally retired exactly once, the queued
        // signal was paid, and the token fired.
        assert_eq!(g.fence_completed_value(f).unwrap(), 5);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 2);
        let stats = g.queue_completion_stats(q).unwrap();
        assert_eq!(
            (stats.submitted, stats.retired, stats.gpu_completed),
            (2, 2, 0)
        );
        assert_eq!(g.poll_ready_fence_events().unwrap(), vec![0x998]);
        assert!(!g.phoenix_v36_pending(q));
        assert!(g.queues[&q].in_flight.is_empty());
    }

    // Wait boundary: one step applies the prefix (viewport and vertex buffer
    // bound before the wait), stops at the unmet WaitValue reporting no
    // progress, and resumption draws with the preserved bindings.
    #[test]
    fn phoenix_v36_step_suspends_at_mid_wait_and_preserves_bindings() {
        let mut g = GraphicsContext::new();
        let (d, _a, l, q) = fresh(&mut g);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let vb = vertex_buffer(&mut g, d, &mut m);
        g.cmd_set_viewport(l, 6, 4).unwrap();
        g.cmd_set_vertex_buffer(l, vb, 0, 16).unwrap();
        g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
        g.phoenix_v30_record_wait(l, &m, 0x10000, 8, 7, 1, u64::MAX)
            .unwrap();
        g.cmd_draw_instanced(l, 3, 1, 0, 0).unwrap();
        g.phoenix_v30_record_write(l, &m, 0x1000c, 4, 99).unwrap();
        g.close_command_list(l).unwrap();
        g.phoenix_v36_enqueue(q, &[l]).unwrap();
        assert!(!g.phoenix_v36_step(q, &mut m, &[]).unwrap());
        assert!(g.phoenix_v36_pending(q));
        assert_eq!(m.read_u32(0x10008).unwrap(), 17);
        assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
        assert_eq!(g.last_presentation.lock().unwrap().frame_index, 0);
        m.write_bytes(0x10000, &1u64.to_le_bytes()).unwrap();
        g.phoenix_v36_pump(&mut m).unwrap();
        assert_eq!(m.read_u32(0x1000c).unwrap(), 99);
        let pres = g.last_presentation.lock().unwrap().clone();
        assert_eq!(pres.draw_count, 1);
        assert_eq!((pres.width, pres.height), (6, 4));
        assert!(!g.phoenix_v36_pending(q));
    }

    // Submission cap: an 88-list batch (the title's main graphics lists,
    // per larp research) is admitted as one submission, and a marker-only
    // list (a single write) counts as real work: its effect lands and it
    // retires alongside the empty lists instead of being skipped.
    #[test]
    fn phoenix_v36_submit_accepts_88_lists_including_marker_only() {
        let mut g = GraphicsContext::new();
        let (d, a, l, q) = fresh(&mut g);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
        g.close_command_list(l).unwrap();
        let mut lists = vec![l];
        for _ in 1..88 {
            let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
            g.close_command_list(list).unwrap();
            lists.push(list);
        }
        g.phoenix_v36_enqueue(q, &lists).unwrap();
        g.phoenix_v36_pump(&mut m).unwrap();
        assert!(!g.phoenix_v36_pending(q));
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 88);
        assert_eq!(g.queue_completion_stats(q).unwrap().submitted, 88);
        assert_eq!(m.read_u32(0x10008).unwrap(), 17);
    }
}
