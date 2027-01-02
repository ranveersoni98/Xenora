impl GraphicsContext {
    /// Live COM path. Preserve original read-only APIs for authored fixtures;
    /// only this path can publish linear buffer writes to guest memory.
    // No GPU work or frame is invented for a memory-only list.
    // Virtual timestamp domain: exactly the clock used by the existing
    // QueueGetClockCalibration / 100 MHz QueueGetTimestampFrequency. It is
    // sampled at execution, NOT recording. Not a native GPU cycle counter.
    #[cfg(test)]
    pub(crate) fn phoenix_v33b_record_timestamp(
        &mut self,
        list: GraphicsHandle,
        memory: &GuestMemory,
        address: u64,
    ) -> Result<(), GraphicsError> {
        self.record_guest_timestamp(list, memory, address, 8)
    }

    pub(crate) fn record_guest_timestamp(
        &mut self, list: GraphicsHandle, memory: &GuestMemory, address: u64, width: u8,
    ) -> Result<(), GraphicsError> {
        if !matches!(width, 4 | 8) || address == 0 || !address.is_multiple_of(u64::from(width)) {
            return Err(GraphicsError::InvalidDescriptor);
        }
        memory.check_write(address, usize::from(width))?;
        self.recording_list(list)?
            .commands
            .push(GraphicsCommand::PhoenixV33bTimestamp { address, width });
        Ok(())
    }

    fn guest_timestamp(width: u8) -> u64 {
        let ticks = monotonic_nanos() / 10;
        if width == 4 { ticks & u64::from(u32::MAX) } else { ticks }
    }

    fn guest_wait_met(
        memory: &GuestMemory, address: u64, width: u8,
        comparison: u32, value: u64, mask: u64,
    ) -> Result<bool, GraphicsError> {
        if !(1..=8).contains(&comparison) {
            return Ok(true);
        }
        let observed = match width {
            4 => memory.read_u32(address).map(u64::from),
            8 => memory.read_u64(address),
            _ => return Err(GraphicsError::InvalidDescriptor),
        };
        match observed {
            Ok(word) => Ok(phoenix_v30_compare(comparison, word & mask, value).unwrap_or(true)),
            Err(MemoryError::UnmappedAddress(_)) => Ok(true),
            Err(error) => Err(error.into()),
        }
    }

    fn phoenix_v33_memory_only(&self, list: GraphicsHandle) -> bool {
        self.command_lists.get(&list).is_some_and(|l| {
            !l.commands.is_empty()
                && l.commands.iter().all(|c| {
                    matches!(
                        c,
                        GraphicsCommand::PhoenixV30WaitValue { .. }
                            | GraphicsCommand::PhoenixV30WriteValue { .. }
                            | GraphicsCommand::PhoenixV33bTimestamp { .. }
                    )
                })
        })
    }

    pub(crate) fn phoenix_v33_pending(&self, queue: GraphicsHandle) -> bool {
        self.queues
            .get(&queue)
            .is_some_and(|q| !q.phoenix_v33_jobs.is_empty())
    }

    fn phoenix_v33_enqueue(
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
        if q.phoenix_v33_failed
            || q.in_flight.iter().any(|s| {
                !q.phoenix_v33_jobs
                    .iter()
                    .any(|j| matches!(j,PhoenixV33Job::List{list,..} if *list==s.list))
            })
        {
            return Err(GraphicsError::SubmissionFailed);
        }
        if q.phoenix_v33_jobs.len().saturating_add(q.phoenix_v36_jobs.len())
            .saturating_add(lists.len()) > MAX_SUBMISSION_LISTS {
            return Err(GraphicsError::FenceLimitExceeded);
        }
        for (i, &list) in lists.iter().enumerate() {
            self.preflight_command_submission(queue, list)?;
            if lists[..i].contains(&list) || !self.phoenix_v33_memory_only(list) {
                return Err(GraphicsError::Unsupported(
                    "V33 only schedules distinct memory-only lists",
                ));
            }
        }
        let q = self.queues.get_mut(&queue).unwrap();
        for &list in lists {
            q.submitted_lists.push(list);
            q.in_flight.push(InFlightSubmission {
                list,
                resources: Vec::new(),
            });
            q.submitted_submissions = q.submitted_submissions.saturating_add(1);
            q.phoenix_v33_jobs
                .push_back(PhoenixV33Job::List { list, next: 0 });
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
    // A dropped List job also counts as retired: enqueue paired every
    // List job with exactly one `submitted_submissions` increment and
    // one in-flight entry, and this drain is the terminal resolution of
    // that pair — the queue is failed, so no later step can retire it,
    // and removing the in-flight entry without counting the retirement
    // would leave `retired_submissions < submitted_submissions`
    // forever. A queue completion token registered with
    // `target = submitted` (`set_queue_completion_event`) would then
    // never fire and its guest waiter would park forever behind a batch
    // that is already drained — the same hang this drain exists to
    // prevent for Signal jobs. (V33 retirement never claimed GPU
    // completion; see the retire comment in `phoenix_v33_step_inner`.)
    fn phoenix_v33_drain_signals_cpu(
        &mut self,
        queue: GraphicsHandle,
        memory: &mut GuestMemory,
        fence_cells: &[(GraphicsHandle, u64)],
    ) {
        loop {
            let Some(job) = self
                .queues
                .get_mut(&queue)
                .and_then(|q| q.phoenix_v33_jobs.pop_front())
            else {
                return;
            };
            match job {
                PhoenixV33Job::List { list, .. } => {
                    if let Some(q) = self.queues.get_mut(&queue) {
                        q.in_flight.retain(|s| s.list != list);
                        q.retired_submissions = q.retired_submissions.saturating_add(1);
                    }
                }
                PhoenixV33Job::Wait { .. } => {}
                PhoenixV33Job::Signal { fence, value } => {
                    if self.check_queue_fence(queue, fence).is_err() {
                        eprintln!(
                            "[PHOENIX-V33-FAIL-DRAIN] skipped signal queue={:#x} fence={:#x} value={value}: queue/fence check failed",
                            queue.to_u64(),
                            fence.to_u64()
                        );
                        continue;
                    }
                    if let Err(e) = self.fence_signal(fence, value) {
                        eprintln!(
                            "[PHOENIX-V33-FAIL-DRAIN] skipped signal queue={:#x} fence={:#x} value={value}: {e:?}",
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
    fn phoenix_v33_step(
        &mut self,
        queue: GraphicsHandle,
        memory: &mut GuestMemory,
        fence_cells: &[(GraphicsHandle, u64)],
    ) -> Result<bool, GraphicsError> {
        match self.phoenix_v33_step_inner(queue, memory, fence_cells) {
            Ok(v) => Ok(v),
            Err(e) => {
                if let Some(q) = self.queues.get_mut(&queue) {
                    q.phoenix_v33_failed = true;
                }
                self.phoenix_v33_drain_signals_cpu(queue, memory, fence_cells);
                Err(e)
            }
        }
    }

    // A single cooperative step per queue per pass; the cursor only advances
    // after a successful operation. A blocked wait never replays its prefix.
    fn phoenix_v33_step_inner(
        &mut self,
        queue: GraphicsHandle,
        memory: &mut GuestMemory,
        fence_cells: &[(GraphicsHandle, u64)],
    ) -> Result<bool, GraphicsError> {
        let q = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        if q.phoenix_v33_failed {
            return Err(GraphicsError::SubmissionFailed);
        }
        let Some(job) = q.phoenix_v33_jobs.front().copied() else {
            return Ok(false);
        };
        match self.apply_queue_waits(queue, self.backend_id) {
            Ok(()) => {}
            Err(GraphicsError::FenceTimeout { .. }) => return Ok(false),
            Err(e) => return Err(e),
        }
        match job {
            PhoenixV33Job::List { list, next } => {
                let l = self
                    .command_lists
                    .get(&list)
                    .ok_or(GraphicsError::InvalidCommandListHandle)?;
                let len = l.commands.len();
                // Memory commands contain only scalar fields. Read them in
                // place, including when a pending wait is polled repeatedly.
                match *l.commands.get(next).ok_or(GraphicsError::SubmissionFailed)? {
                    GraphicsCommand::PhoenixV30WaitValue {
                        address,
                        width,
                        comparison,
                        value,
                        mask,
                    } => {
                        if !Self::guest_wait_met(memory, address, width, comparison, value, mask)? {
                            return Ok(false);
                        }
                    }
                    GraphicsCommand::PhoenixV30WriteValue {
                        address,
                        width,
                        value,
                    } => {
                        Self::phoenix_v33_store(&mut self.resources, memory, address, width, value)?
                    }
                    GraphicsCommand::PhoenixV33bTimestamp { address, width } => Self::phoenix_v33_store(
                        &mut self.resources,
                        memory,
                        address,
                        width,
                        Self::guest_timestamp(width),
                    )?,
                    _ => {
                        return Err(GraphicsError::Unsupported(
                            "V33 non-memory command in pending list",
                        ));
                    }
                }
                let q = self.queues.get_mut(&queue).unwrap();
                if next + 1 == len {
                    q.phoenix_v33_jobs.pop_front();
                    q.in_flight.retain(|s| s.list != list);
                    q.retired_submissions = q.retired_submissions.saturating_add(1);
                    let retired = q.retired_submissions;
                    // Host memory retirement is not evidence of GPU execution.
                    // Sampled per queue: first three retirements, then every
                    // 120th, reusing the existing retired_submissions count.
                    if retired <= 3 || retired % 120 == 0 {
                        eprintln!(
                            "[PHOENIX-V33-RETIRE] seq={retired} queue={:#x} list={:#x} memory_only=true",
                            queue.to_u64(),
                            list.to_u64()
                        );
                    }
                } else {
                    *q.phoenix_v33_jobs.front_mut().unwrap() = PhoenixV33Job::List {
                        list,
                        next: next + 1,
                    };
                }
            }
            PhoenixV33Job::Wait { fence, value } => {
                self.check_queue_fence(queue, fence)?;
                if self.fence(fence)?.native.is_some()
                    != (self.backend_id == GraphicsBackendId::MetalNative)
                {
                    return Err(GraphicsError::Unsupported("V33 fence backend mismatch"));
                }
                if self.fence_completed_value(fence)? < value {
                    return Ok(false);
                }
                self.queues
                    .get_mut(&queue)
                    .unwrap()
                    .phoenix_v33_jobs
                    .pop_front();
            }
            PhoenixV33Job::Signal { fence, value } => {
                self.check_queue_fence(queue, fence)?;
                if self.frame.pending_on(queue) {
                    return Err(GraphicsError::ResourceLifetimeViolation);
                }
                self.fence_signal(fence, value)?;
                self.queues
                    .get_mut(&queue)
                    .unwrap()
                    .phoenix_v33_jobs
                    .pop_front();
                // Publish mid-pass: a later step in this same pass may wait
                // (WaitValue/Wait job) on this fence's cell or value.
                self.phoenix_sync_fence_cell(memory, fence_cells, fence)?;
            }
        }
        Ok(true)
    }

    /// Poll at service boundaries; no spin, worker thread, or fake completion.
    /// A bounded budget prevents a large queue monopolizing the guest thread.
    pub(crate) fn phoenix_v33_pump(
        &mut self,
        memory: &mut GuestMemory,
    ) -> Result<(), GraphicsError> {
        self.phoenix_v33_pump_with_cells(memory, &[])
    }

    /// As `phoenix_v33_pump`, plus slot-12 cell sync: on every exit (no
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
    pub(crate) fn phoenix_v33_pump_with_cells(
        &mut self,
        memory: &mut GuestMemory,
        fence_cells: &[(GraphicsHandle, u64)],
    ) -> Result<(), GraphicsError> {
        let mut active = self
            .queues
            .iter()
            .filter(|(_, q)| !q.phoenix_v33_jobs.is_empty())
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
                match self.phoenix_v33_step(queue, memory, fence_cells) {
                    Ok(v) => progress |= v,
                    Err(e) => {
                        self.queues.get_mut(&queue).unwrap().phoenix_v33_failed = true;
                        self.phoenix_v33_drain_signals_cpu(queue, memory, fence_cells);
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

    /// Write every snapshotted fence's completed value into its cell.
    /// No allocation; the snapshot is bounded by the live fence count.
    fn phoenix_sync_fence_cells(
        &self,
        memory: &mut GuestMemory,
        fence_cells: &[(GraphicsHandle, u64)],
    ) -> Result<(), GraphicsError> {
        for &(fence, cell) in fence_cells {
            let value = self.fence_completed_value(fence)?;
            memory.write_u64(cell, value)?;
        }
        Ok(())
    }

    fn phoenix_sync_fence_cell(
        &self,
        memory: &mut GuestMemory,
        fence_cells: &[(GraphicsHandle, u64)],
        fence: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        if let Some(&(_, cell)) = fence_cells.iter().find(|&&(f, _)| f == fence) {
            let value = self.fence_completed_value(fence)?;
            memory.write_u64(cell, value)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod phoenix_v33_fail_drain_tests {
    use super::*;

    // BMV #532: a list whose apply fails must not strand the Signal job
    // queued behind it. The pump returns the list error, but the queued
    // signal is drained on the CPU: the fence lands, its cell is synced
    // and a registered waiter event becomes ready.
    #[test]
    fn phoenix_v33_failed_list_drains_queued_signal_and_wakes_waiter() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let a = g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let l = g
            .create_command_list(d, a, CommandListType::Direct)
            .unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let f = g.create_fence(d, 0).unwrap();
        g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
        g.close_command_list(l).unwrap();
        g.phoenix_v33_enqueue(q, &[l]).unwrap();
        g.queue_signal(q, f, 5).unwrap();
        assert!(!g.set_fence_event_on_completion(f, 5, 0xdef).unwrap());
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
        assert!(g.phoenix_v33_pump_with_cells(&mut m, &cells).is_err());
        assert_eq!(g.fence_completed_value(f).unwrap(), 5);
        assert_eq!(m.read_u64(0x10080).unwrap(), 5);
        // The drained signal's fence event and the batch token both fire:
        // the failed list is terminally resolved by the drain, so it
        // counts as retired.
        assert_eq!(g.poll_ready_fence_events().unwrap(), vec![0xdef, 0x999]);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 1);
        let stats = g.queue_completion_stats(q).unwrap();
        assert_eq!((stats.submitted, stats.retired), (1, 1));
        assert!(!g.phoenix_v33_pending(q));
        assert!(g.queues[&q].phoenix_v33_failed);
    }

    // Drain counting: a list queued behind the failed one never runs,
    // but enqueue paired it with a submitted increment and the drain is
    // its terminal resolution, so it counts exactly once as retired and
    // the batch token still fires.
    #[test]
    fn phoenix_v33_failed_list_drain_retires_behind_lists_and_fires_token() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let a = g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let l = g
            .create_command_list(d, a, CommandListType::Direct)
            .unwrap();
        let l2 = g
            .create_command_list(d, a, CommandListType::Direct)
            .unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let f = g.create_fence(d, 0).unwrap();
        g.phoenix_v30_record_write(l, &m, 0x10008, 4, 17).unwrap();
        g.close_command_list(l).unwrap();
        g.phoenix_v30_record_write(l2, &m, 0x1000c, 4, 23).unwrap();
        g.close_command_list(l2).unwrap();
        g.phoenix_v33_enqueue(q, &[l, l2]).unwrap();
        g.queue_signal(q, f, 5).unwrap();
        assert!(!g.set_queue_completion_event(q, 0x998).unwrap());
        match &mut g.command_lists.get_mut(&l).unwrap().commands[0] {
            GraphicsCommand::PhoenixV30WriteValue { address, .. } => *address = 0x20000,
            other => panic!("expected write command, got {other:?}"),
        }
        assert!(g.phoenix_v33_pump(&mut m).is_err());
        assert_eq!(m.read_u32(0x1000c).unwrap(), 0);
        assert_eq!(g.fence_completed_value(f).unwrap(), 5);
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 2);
        let stats = g.queue_completion_stats(q).unwrap();
        assert_eq!((stats.submitted, stats.retired), (2, 2));
        assert_eq!(g.poll_ready_fence_events().unwrap(), vec![0x998]);
        assert!(!g.phoenix_v33_pending(q));
        assert!(g.queues[&q].in_flight.is_empty());
    }

    // Submission cap: an 88-list batch of marker-only (single-write)
    // memory lists is admitted as one submission through the V33 queue,
    // every write lands, and all 88 lists retire.
    #[test]
    fn phoenix_v33_submit_accepts_88_marker_only_lists() {
        let mut g = GraphicsContext::new();
        let d = g.create_device().unwrap();
        let a = g
            .create_command_allocator(d, CommandListType::Direct)
            .unwrap();
        let q = g.create_command_queue(d, CommandListType::Direct).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut lists = Vec::new();
        for i in 0..88u64 {
            let list = g.create_command_list(d, a, CommandListType::Direct).unwrap();
            g.phoenix_v30_record_write(list, &m, 0x10000 + i * 4, 4, 1000 + i)
                .unwrap();
            g.close_command_list(list).unwrap();
            lists.push(list);
        }
        g.phoenix_v33_enqueue(q, &lists).unwrap();
        g.phoenix_v33_pump(&mut m).unwrap();
        assert!(!g.phoenix_v33_pending(q));
        assert_eq!(g.queue_retired_submissions(q).unwrap(), 88);
        assert_eq!(m.read_u32(0x10000).unwrap(), 1000);
        assert_eq!(m.read_u32(0x10000 + 87 * 4).unwrap(), 1087);
    }
}
