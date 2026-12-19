impl QueueHandles {
    /// Collect ThreadPool workers that reached their thread return. Their
    /// thread is the callback itself, so thread exit is the exact point at
    /// which that callback returned.
    fn refresh_pool_workers(&mut self, now: Instant, now_ticks: Option<u64>) -> bool {
        let mut finished = Vec::new();
        let mut completed_runs = Vec::new();
        for worker in &mut self.pool_workers {
            if !worker.finished
                && let Some(exit_code) = pool_worker_exit_code(worker)
            {
                worker.finished = true;
                finished.push((worker.id, worker.owner, worker.port, worker.kind));
                match worker.kind {
                    CallbackKind::XAsyncRunWork { block } => {
                        completed_runs.push((block, None, exit_code));
                    }
                    CallbackKind::XAsyncScheduleWork { block, generation } => {
                        completed_runs.push((block, Some(generation), exit_code));
                    }
                    _ => {}
                }
            }
        }
        // Worker retirement changes dispatch eligibility even
        // when no queue termination transition occurs.
        let mut changed = !finished.is_empty();
        let mut owners = BTreeSet::new();
        for (id, owner, port, kind) in finished {
            self.clear_waiter_in_flight(kind);
            if let Some(termination) = self.terminations.get_mut(&owner)
                && !termination.uncounted_pool_workers.remove(&id)
            {
                match port {
                    0 => {
                        termination.work_remaining = termination.work_remaining.saturating_sub(1);
                    }
                    1 => {
                        termination.completion_remaining =
                            termination.completion_remaining.saturating_sub(1);
                    }
                    _ => {}
                }
                owners.insert(owner);
            }
        }
        for owner in owners {
            changed |= self.maybe_queue_termination_callback(owner, now, now_ticks);
        }
        // Keep results even when refresh is called from termination or manual dispatch.
        self.completed_run_results.extend(completed_runs);
        self.worker_notification_pending |= changed;
        changed
    }

    /// Queue the termination callback once both ports have returned every
    /// callback that was pending when termination started. Returns true when
    /// waiters have to be woken.
    fn maybe_queue_termination_callback(
        &mut self,
        owner: u64,
        now: Instant,
        now_ticks: Option<u64>,
    ) -> bool {
        // The termination callback itself is counted in completion_remaining
        // when it is queued (below), so a drained-to-zero count with
        // callback_queued set means that callback has returned on whichever
        // executor ran it: a pump worker (refresh_pool_workers) or, via the
        // early return in callback_returned, a guest dispatch. Marking
        // completion here is what lets a pump-run termination callback
        // finish a synchronous Terminate without any guest dispatch.
        let drained = self.terminations.get(&owner).is_some_and(|termination| {
            termination.work_remaining == 0
                && termination.completion_remaining == 0
                && !termination.complete
                && termination.callback_queued
                && termination.callback.is_some()
        });
        if drained {
            if let Some(termination) = self.terminations.get_mut(&owner) {
                termination.complete = true;
            }
            return true;
        }
        let ready = self.terminations.get(&owner).is_some_and(|termination| {
            termination.work_remaining == 0
                && termination.completion_remaining == 0
                && !termination.complete
                && !termination.callback_queued
        });
        if !ready {
            return false;
        }
        let Some(queue) = self
            .queues
            .values()
            .find(|queue| queue.id == owner)
            .copied()
        else {
            if let Some(termination) = self.terminations.get_mut(&owner) {
                termination.complete = true;
            }
            return true;
        };
        let callback = self
            .terminations
            .get(&owner)
            .and_then(|termination| termination.callback);
        if let Some(callback) = callback {
            let item = ScheduledCallback {
                owner,
                termination: true,
                kind: CallbackKind::Standard,
                ready_at: now,
                ready_ticks: now_ticks,
                invoke_args: None,
                callback,
            };
            let port = queue.ports[1];
            let ready_at = item.ready_at;
            let ready_ticks = item.ready_ticks;
            let pending = self.pending.entry(port).or_default();
            // Append after callbacks already ready at this instant; later delayed
            // callbacks of other queues keep their own deadline order.
            let index =
                pending.partition_point(|existing| match (existing.ready_ticks, ready_ticks) {
                    (Some(existing), Some(new)) => existing <= new,
                    _ => existing.ready_at <= ready_at,
                });
            pending.insert(index, item);
            if let Some(termination) = self.terminations.get_mut(&owner) {
                termination.callback_queued = true;
                // Count the termination callback as outstanding completion
                // work: the drained check above can then only fire after
                // this callback itself has returned, never while it is
                // merely queued.
                termination.completion_remaining =
                    termination.completion_remaining.saturating_add(1);
            }
        } else if let Some(termination) = self.terminations.get_mut(&owner) {
            termination.complete = true;
        }
        true
    }

    /// Begin termination. Subsequent calls are idempotent so a synchronous
    /// waiter can retry its blocked service call without queueing another
    /// termination sequence.
    #[allow(clippy::too_many_arguments)] // mirrors the terminate service's caller identity
    pub(super) fn terminate(
        &mut self,
        handle: u64,
        context: u64,
        entry: u64,
        now: Instant,
        now_ticks: Option<u64>,
        caller_thread_id: Option<u32>,
    ) -> Result<(bool, Vec<u32>), u32> {
        let queue = *self.queues.get(&handle).ok_or(ERROR_INVALID_HANDLE)?;
        if self.terminated.contains(&queue.id) {
            return Ok((false, Vec::new()));
        }
        // Materialize this queue's signaled waiters before the queue is
        // marked terminated (poll_waiters skips terminated owners) and
        // before the registrations are dropped below. A waiter whose
        // waitable is already signaled becomes an ordinary pending
        // callback, which the counting loop immediately below cancels and
        // the internal drain runs; without this step its signal would be
        // consumed by a poll into a queue nobody may dispatch again, or
        // the registration would vanish without the callback ever seeing
        // the cancellation. Unsignaled waiters stay unmaterialized: their
        // waitables are not consumed and simply outlive the registration.
        let _ = self.poll_waiters(Some((queue.id, 0)), 0, now, now_ticks);
        let _ = self.poll_waiters(Some((queue.id, 1)), 0, now, now_ticks);
        let mut work_remaining = 0;
        let mut completion_remaining = 0;
        for (port_index, port) in queue.ports.into_iter().enumerate() {
            if let Some(pending) = self.pending.get_mut(&port) {
                for item in pending.iter_mut().filter(|item| item.owner == queue.id) {
                    if port_index == 0 {
                        work_remaining += 1;
                    } else {
                        completion_remaining += 1;
                    }
                    item.ready_at = item.ready_at.min(now);
                    if let (Some(ready), Some(now)) = (item.ready_ticks, now_ticks) {
                        item.ready_ticks = Some(ready.min(now));
                    }
                    item.callback.cancelled = true;
                }
                pending.make_contiguous().sort_by_key(|item| item.ready_at);
            }
        }
        // A ThreadPool worker is the callback thread itself. A worker that
        // has not exited is part of the termination drain even when the
        // cooperative scheduler has not given it its first turn yet.
        let mut pool_worker_ids = Vec::new();
        let mut uncounted_pool_workers = BTreeSet::new();

        for worker in &self.pool_workers {
            if worker.owner != queue.id || worker.finished {
                continue;
            }

            if pool_worker_finished(worker) {
                uncounted_pool_workers.insert(worker.id);
                continue;
            }
            // A task terminating its own queue must not wait on itself: the
            // calling worker cannot return (and so cannot finish) until this
            // wait releases it. Excluding the caller from the drain count is
            // the larp #3693 shape; its return afterwards drops the count
            // harmlessly through the saturating decrement in
            // refresh_pool_workers.
            if caller_thread_id == Some(worker.id) {
                uncounted_pool_workers.insert(worker.id);
                continue;
            }
            match worker.port {
                0 => work_remaining += 1,
                1 => completion_remaining += 1,
                _ => {}
            }
            pool_worker_ids.push(worker.id);
        }
        for &(owner, port) in &self.serialized_dispatches {
            if owner == queue.id {
                match port {
                    0 => work_remaining += 1,
                    1 => completion_remaining += 1,
                    _ => {}
                }
            }
        }
        self.terminated.insert(queue.id);
        self.waiters.remove(&queue.id);
        self.terminations.insert(
            queue.id,
            QueueTermination {
                callback: (entry != 0).then_some(GuestCallback {
                    entry,
                    context,
                    cancelled: false,
                }),
                work_remaining,
                completion_remaining,
                uncounted_pool_workers,
                callback_queued: false,
                complete: false,
                sync_waiters: BTreeSet::new(),
            },
        );
        // Internal drain, mirroring the reference Terminate: pending tasks
        // are removed from the ports and run cancelled by the runtime
        // itself instead of waiting for a guest dispatch that a
        // single-threaded guest blocked in Terminate(wait=true) can never
        // make. The scheduler pump is the runtime executor available
        // here, and it only picks up Serialized/ThreadPool/Immediate
        // ports, so a terminated queue's Manual ports become Serialized:
        // the pump then runs each cancelled item (and finally the
        // termination callback queued on the completion port) on a
        // worker thread, one at a time per port. Non-terminating queues
        // keep their Manual mode and dispatch semantics untouched, and a
        // guest dispatch racing the pump can still deliver a terminated
        // item exactly once (poll_dispatch falls through for terminated
        // ports). Every duplicate handle names this same queue id, so
        // flip the mode on every entry for it.
        for live in self.queues.values_mut() {
            if live.id == queue.id {
                for mode in live.modes.iter_mut() {
                    if *mode == MANUAL {
                        *mode = SERIALIZED_THREAD_POOL;
                    }
                }
            }
        }
        self.maybe_queue_termination_callback(queue.id, now, now_ticks);
        Ok((true, pool_worker_ids))
    }

    /// A dispatched callback returned to the queue dispatcher. Counts advance
    /// here, not when the callback is popped, so a synchronous termination
    /// waiter cannot pass a still-running callback.
    fn callback_returned(
        &mut self,
        ready: ReadyCallback,
        now: Instant,
        now_ticks: Option<u64>,
    ) -> bool {
        let serialized_released = self.serialized_dispatches
            .remove(&(ready.owner, ready.port));
        self.clear_waiter_in_flight(ready.kind);
        if !self.terminated.contains(&ready.owner) {
            return serialized_released;
        }
        if ready.termination {
            if let Some(termination) = self.terminations.get_mut(&ready.owner) {
                // The termination callback was counted against
                // completion_remaining when queued; drop that count as it
                // returns through a guest dispatch.
                termination.completion_remaining =
                    termination.completion_remaining.saturating_sub(1);
                termination.complete = true;
            }
            return true;
        }
        let mut work_drained = false;
        if let Some(termination) = self.terminations.get_mut(&ready.owner) {
            let previous_work = termination.work_remaining;
            match ready.port {
                0 => termination.work_remaining = termination.work_remaining.saturating_sub(1),
                1 => {
                    termination.completion_remaining =
                        termination.completion_remaining.saturating_sub(1);
                }
                _ => {}
            }
            work_drained = previous_work != 0
                && termination.work_remaining == 0;
        }

        let termination_changed = self.maybe_queue_termination_callback(
            ready.owner, now, now_ticks
        );

        termination_changed || work_drained
    }

    fn termination_complete(&mut self, handle: u64, now: Instant, now_ticks: Option<u64>) -> bool {
        let _ = self.refresh_pool_workers(now, now_ticks);
        self.queues.get(&handle).is_none_or(|queue| {
            self.terminations
                .get(&queue.id)
                .is_some_and(|termination| termination.complete)
        })
    }
}
