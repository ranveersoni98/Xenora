impl QueueHandles {
    pub(super) fn active_runtime_resources(&self) -> usize {
        let internal =
            usize::from(self.process_queue != 0 && self.queues.contains_key(&self.process_queue));

        let guest_handles = self.queues.len().saturating_sub(internal);

        let pending_callbacks: usize = self.pending.values().map(|queue| queue.len()).sum();

        let running_workers = self
            .pool_workers
            .iter()
            .filter(|worker| !worker.finished && !pool_worker_finished(worker))
            .count();

        guest_handles
            .saturating_add(pending_callbacks)
            .saturating_add(running_workers)
            .saturating_add(self.serialized_dispatches.len())
    }

    /// Task-queue handles the guest has open.
    pub(super) fn open_count(&self) -> usize {
        self.queues.len()
    }

    /// Process exit: every handle is closed and nothing stays scheduled.
    pub(super) fn close_all(&mut self) {
        self.process_queue = 0;
        self.process_queue_configured = true;
        self.queues.clear();
        self.terminated.clear();
        self.terminations.clear();
        self.pending.clear();
        self.pool_workers.clear();
        self.completed_run_results.clear();
        self.serialized_dispatches.clear();
        self.monitors.clear();
        self.waiters.clear();
        self.time_sensitive.clear();
    }

    fn open(
        &mut self,
        duplicate: Option<Queue>,
        composite: Option<[u64; 2]>,
        modes: [u32; 2],
        output: u64,
        memory: &mut GuestMemory,
    ) -> Result<(), u32> {
        if output == 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        if self.queues.len() == MAX_HANDLES {
            return Err(ERROR_OUTOFMEMORY);
        }
        let next = self
            .last_id
            .checked_add(1)
            .filter(|id| *id < (1 << 48))
            .ok_or(ERROR_OUTOFMEMORY)?;
        let handle = 0x5144_0000_0000_0000 | next;
        memory
            .write_u64(output, handle)
            .map_err(|_| ERROR_INVALID_PARAMETER)?;
        self.last_id = next;
        self.queues.insert(
            handle,
            duplicate.unwrap_or(Queue {
                id: handle,
                ports: composite
                    .unwrap_or([0x5157_0000_0000_0000 | next, 0x5143_0000_0000_0000 | next]),
                modes,
                guest_modes: modes,
            }),
        );
        Ok(())
    }

    fn close(&mut self, handle: u64) {
        if let Some(queue) = self.queues.remove(&handle) {
            if !self.queues.values().any(|live| live.id == queue.id) {
                self.terminated.remove(&queue.id);
                self.terminations.remove(&queue.id);
                self.monitors.remove(&queue.id);
                self.waiters.remove(&queue.id);
            }
            for port in queue.ports {
                if !self.queues.values().any(|live| live.ports.contains(&port)) {
                    self.pending.remove(&port);
                }
            }
        }
    }

    fn port_mode(&self, port: u64) -> Option<u32> {
        self.queues.values().find_map(|live| {
            live.ports
                .iter()
                .position(|&candidate| candidate == port)
                .map(|index| live.guest_modes[index])
        })
    }

    fn allocate_token(&mut self) -> Result<u64, u32> {
        let next = self.last_token.checked_add(1).ok_or(ERROR_OUTOFMEMORY)?;
        self.last_token = next;
        Ok(next)
    }

    fn register_monitor(
        &mut self,
        handle: u64,
        context: u64,
        entry: u64,
        token_out: u64,
        memory: &mut GuestMemory,
    ) -> Result<(), u32> {
        let Some(&queue) = self.queues.get(&handle) else {
            return Err(ERROR_INVALID_HANDLE);
        };
        if entry == 0 || memory.fetch_instruction_byte(entry).is_err() {
            return Err(ERROR_INVALID_PARAMETER);
        }
        if token_out == 0 || memory.check_write(token_out, 8).is_err() {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let token = self.allocate_token()?;
        memory
            .write_u64(token_out, token)
            .map_err(|_| ERROR_INVALID_PARAMETER)?;
        self.monitors
            .entry(queue.id)
            .or_default()
            .push(MonitorRegistration {
                token,
                handle,
                context,
                entry,
            });
        Ok(())
    }

    fn unregister_monitor(&mut self, handle: u64, token: u64) {
        let Some(&queue) = self.queues.get(&handle) else {
            return;
        };
        if let Some(list) = self.monitors.get_mut(&queue.id) {
            list.retain(|entry| entry.token != token);
        }
    }

    fn monitors_for(&self, handle: u64, port: u32) -> Vec<(u64, [u64; 4])> {
        let Some(&queue) = self.queues.get(&handle) else {
            return Vec::new();
        };
        let Some(&port_handle) = queue.ports.get(port as usize) else {
            return Vec::new();
        };
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for live in self.queues.values() {
            if live.id != queue.id && live.ports.get(port as usize) != Some(&port_handle) {
                continue;
            }
            if let Some(list) = self.monitors.get(&live.id) {
                for reg in list {
                    if seen.insert((live.id, reg.token)) {
                        out.push((reg.entry, [reg.context, reg.handle, u64::from(port), 0]));
                    }
                }
            }
        }
        out
    }
}
