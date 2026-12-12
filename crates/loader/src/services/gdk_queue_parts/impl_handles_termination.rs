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
                finished.push((worker.owner, worker.port, worker.kind));
                if let CallbackKind::XAsyncRunWork { block } = worker.kind {
                    completed_runs.push((block, exit_code));
                }
            }
        }
        let mut owners = BTreeSet::new();
        for (owner, port, kind) in finished {
            self.clear_waiter_in_flight(kind);
            if let Some(termination) = self.terminations.get_mut(&owner) {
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
        let mut changed = false;
        for owner in owners {
            changed |= self.maybe_queue_termination_callback(owner, now, now_ticks);
        }
        // Keep results even when refresh is called from termination or manual dispatch.
        self.completed_run_results.extend(completed_runs);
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
        for worker in &self.pool_workers {
            if worker.owner != queue.id || worker.finished || pool_worker_finished(worker) {
                continue;
            }
            // A task terminating its own queue must not wait on itself: the
            // calling worker cannot return (and so cannot finish) until this
            // wait releases it. Excluding the caller from the drain count is
            // the larp #3693 shape; its return afterwards drops the count
            // harmlessly through the saturating decrement in
            // refresh_pool_workers.
            if caller_thread_id == Some(worker.id) {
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
                callback_queued: false,
                complete: false,
            },
        );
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
        self.serialized_dispatches
            .remove(&(ready.owner, ready.port));
        self.clear_waiter_in_flight(ready.kind);
        if !self.terminated.contains(&ready.owner) {
            return false;
        }
        if ready.termination {
            if let Some(termination) = self.terminations.get_mut(&ready.owner) {
                termination.complete = true;
            }
            return true;
        }
        if let Some(termination) = self.terminations.get_mut(&ready.owner) {
            match ready.port {
                0 => termination.work_remaining = termination.work_remaining.saturating_sub(1),
                1 => {
                    termination.completion_remaining =
                        termination.completion_remaining.saturating_sub(1);
                }
                _ => {}
            }
        }
        self.maybe_queue_termination_callback(ready.owner, now, now_ticks)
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
