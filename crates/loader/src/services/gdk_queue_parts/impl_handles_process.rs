impl QueueHandles {
    #[cfg(test)]
    pub(super) fn process_queue(&self) -> u64 {
        self.process_queue
    }

    pub(super) fn contains(&self, handle: u64) -> bool {
        self.queues.contains_key(&handle)
    }

    /// Whether the given port of a live queue has no queued callbacks.
    /// `None` for a handle this process never opened or a port index outside
    /// the documented pair. A terminated queue's remaining callbacks still
    /// count as pending work, exactly as dispatch would find them.
    pub(super) fn port_is_empty(&self, handle: u64, port: u32) -> Option<bool> {
        let queue = self.queues.get(&handle)?;
        let port_handle = *queue.ports.get(port as usize)?;
        Some(
            self.pending
                .get(&port_handle)
                .is_none_or(|pending| pending.is_empty()),
        )
    }

    pub(super) fn ensure_process_queue(&mut self) -> u64 {
        if self.process_queue_configured {
            return self.process_queue;
        }

        if self.queues.len() >= MAX_HANDLES {
            return 0;
        }

        let Some(next) = self.last_id.checked_add(1).filter(|id| *id < (1 << 48)) else {
            return 0;
        };

        let handle = 0x5144_0000_0000_0000 | next;

        self.last_id = next;

        self.queues.insert(
            handle,
            Queue {
                id: handle,
                ports: [0x5157_0000_0000_0000 | next, 0x5143_0000_0000_0000 | next],
                modes: [THREAD_POOL, THREAD_POOL],
                guest_modes: [THREAD_POOL, THREAD_POOL],
            },
        );

        self.process_queue = handle;
        self.process_queue_configured = true;

        handle
    }

    pub(super) fn set_process_queue(&mut self, handle: u64) {
        if handle == 0 {
            self.process_queue_configured = true;
            let previous = std::mem::take(&mut self.process_queue);
            self.close(previous);
            return;
        }

        let Some(&queue) = self.queues.get(&handle) else {
            return;
        };

        if self.queues.len() >= MAX_HANDLES {
            return;
        }

        let Some(next) = self.last_id.checked_add(1).filter(|id| *id < (1 << 48)) else {
            return;
        };

        let owned = 0x5144_0000_0000_0000 | next;
        self.last_id = next;
        self.queues.insert(owned, queue);

        self.process_queue_configured = true;
        let previous = std::mem::replace(&mut self.process_queue, owned);

        self.close(previous);
    }

    fn get_process_queue(&mut self, output: u64, memory: &mut GuestMemory) -> bool {
        if output == 0 || memory.check_write(output, 8).is_err() {
            return false;
        }

        let process = self.ensure_process_queue();
        let Some(&queue) = self.queues.get(&process) else {
            let _ = memory.write_u64(output, 0);
            return false;
        };

        self.open(Some(queue), None, queue.modes, output, memory)
            .is_ok()
    }

    /// XAsync queues the completion callback on the completion port with
    /// the async block as its argument, as XAsyncCompletionRoutine takes it.
    /// Every port mode accepts the submission; the mode then decides how it
    /// runs (guest dispatch for Manual, a pool worker for ThreadPool and
    /// Serialized through the pump), exactly as a submission through one of
    /// those ports would. Refusing non-Manual ports here made native
    /// completions fail outright on the default ThreadPool process queue
    /// whenever the block named a completion routine.
    pub(super) fn schedule_completion(
        &mut self,
        block: u64,
        handle: u64,
        entry: u64,
    ) -> Result<(), u32> {
        if !self.queues.contains_key(&handle) {
            return Err(ERROR_INVALID_HANDLE);
        }
        let callback = ScheduledCallback {
            owner: 0,
            termination: false,
            kind: CallbackKind::XAsyncCompletion,
            ready_at: Instant::now(),
            ready_ticks: None,
            invoke_args: Some([block, 0, 0, 0]),
            callback: GuestCallback {
                entry,
                context: 0,
                cancelled: false,
            },
        };
        self.submit(handle, 1, callback)
    }

    /// Queue one `XUserRegisterForDeviceAssociationChanged` invocation
    /// `(context, change)` on the completion port of the queue the title
    /// registered it with, mirroring `schedule_completion`'s submission
    /// shape: manual ports deliver on guest dispatch, thread-pool and
    /// serialized ports through the pump.
    pub(super) fn schedule_association(
        &mut self,
        handle: u64,
        entry: u64,
        context: u64,
        change: u64,
    ) -> Result<(), u32> {
        if !self.queues.contains_key(&handle) {
            return Err(ERROR_INVALID_HANDLE);
        }
        let callback = ScheduledCallback {
            owner: 0,
            termination: false,
            kind: CallbackKind::Standard,
            ready_at: Instant::now(),
            ready_ticks: None,
            invoke_args: Some([context, change, 0, 0]),
            callback: GuestCallback {
                entry,
                context,
                cancelled: false,
            },
        };
        self.submit(handle, 1, callback)
    }

    /// Queue one `XUserChangeEventCallback` invocation
    /// `(context, local id, event)` on the completion port of the queue
    /// the title registered it with, the same submission shape as
    /// [`Self::schedule_association`]. The documented callback takes
    /// three arguments, so the fourth register word carries the
    /// delivery tag unregister matches on.
    pub(super) fn schedule_user_change(
        &mut self,
        handle: u64,
        entry: u64,
        context: u64,
        local_id: u64,
        event: u32,
        tag: u64,
    ) -> Result<(), u32> {
        if !self.queues.contains_key(&handle) {
            return Err(ERROR_INVALID_HANDLE);
        }
        let callback = ScheduledCallback {
            owner: 0,
            termination: false,
            kind: CallbackKind::Standard,
            ready_at: Instant::now(),
            ready_ticks: None,
            invoke_args: Some([context, local_id, u64::from(event), tag]),
            callback: GuestCallback {
                entry,
                context,
                cancelled: false,
            },
        };
        self.submit(handle, 1, callback)
    }

    /// Drop every still-pending user-change invocation of one
    /// registration, matched by the callback entry and the delivery tag
    /// in the unused fourth register word. Unregister calls this so no
    /// callback for the removed registration runs after it returns.
    /// Returns how many queued callbacks were removed; deliveries
    /// already taken by a dispatch or the pump are running and are
    /// unaffected.
    pub(super) fn cancel_user_change(&mut self, entry: u64, tag: u64) -> usize {
        let mut removed = 0;
        for pending in self.pending.values_mut() {
            let before = pending.len();
            pending.retain(|item| {
                item.callback.entry != entry || item.invoke_args.is_none_or(|args| args[3] != tag)
            });
            removed += before - pending.len();
        }
        removed
    }

    /// Drop every still-pending association invocation for one
    /// registration (exact entry, context, and change-record pointer).
    /// Unregistering releases the registration's change buffer, so a
    /// queued delivery left behind would hand the guest callback a
    /// freed (and possibly reused) allocation. Returns how many queued
    /// callbacks were removed; deliveries already taken by a dispatch
    /// or the pump are running and are unaffected.
    pub(super) fn cancel_association(&mut self, entry: u64, context: u64, change: u64) -> usize {
        let mut removed = 0;
        for pending in self.pending.values_mut() {
            let before = pending.len();
            pending.retain(|item| {
                item.invoke_args != Some([context, change, 0, 0]) || item.callback.entry != entry
            });
            removed += before - pending.len();
        }
        removed
    }

    fn submit(
        &mut self,
        handle: u64,
        selector: u32,
        mut callback: ScheduledCallback,
    ) -> Result<(), u32> {
        let queue = self.queues.get(&handle).ok_or(ERROR_INVALID_HANDLE)?;
        callback.owner = queue.id;
        let port = queue
            .ports
            .get(selector as usize)
            .ok_or(ERROR_INVALID_PARAMETER)?;
        let queue = self.pending.entry(*port).or_default();
        if queue.len() >= MAX_CALLBACKS_PER_PORT {
            return Err(ERROR_OUTOFMEMORY);
        }
        let index = queue.partition_point(|item| match (item.ready_ticks, callback.ready_ticks) {
            (Some(item), Some(callback)) => item <= callback,
            _ => item.ready_at <= callback.ready_at,
        });
        queue.insert(index, callback);
        Ok(())
    }
}
