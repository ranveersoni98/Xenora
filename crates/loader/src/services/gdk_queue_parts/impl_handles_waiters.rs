impl QueueHandles {
    fn register_waiter(
        &mut self,
        handle: u64,
        port: u32,
        waitable: Arc<Mutex<Waitable>>,
        context: u64,
        entry: u64,
        token_out: u64,
        memory: &mut GuestMemory,
    ) -> Result<(), u64> {
        let Some(&queue) = self.queues.get(&handle) else {
            return Err(HResult::from_win32(ERROR_INVALID_HANDLE).guest_return());
        };
        if port > 1 || entry == 0 || memory.fetch_instruction_byte(entry).is_err() {
            return Err(HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return());
        }
        if token_out == 0 || memory.check_write(token_out, 8).is_err() {
            return Err(HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return());
        }
        if self.terminated.contains(&queue.id) {
            return Err(E_ABORT);
        }
        let token = self
            .allocate_token()
            .map_err(|err| HResult::from_win32(err).guest_return())?;
        memory
            .write_u64(token_out, token)
            .map_err(|_| HResult::from_win32(ERROR_INVALID_PARAMETER).guest_return())?;
        self.waiters
            .entry(queue.id)
            .or_default()
            .push(WaiterRegistration {
                token,
                owner: queue.id,
                port,
                waitable,
                context,
                entry,
                in_flight: false,
            });
        Ok(())
    }

    fn unregister_waiter(&mut self, handle: u64, token: u64) {
        let Some(&queue) = self.queues.get(&handle) else {
            return;
        };
        if let Some(list) = self.waiters.get_mut(&queue.id) {
            list.retain(|entry| entry.token != token);
        }
        for port in queue.ports {
            if let Some(pending) = self.pending.get_mut(&port) {
                pending.retain(|item| {
                    item.kind
                        != CallbackKind::Waiter {
                            owner: queue.id,
                            token,
                        }
                });
            }
        }
    }

    fn clear_waiter_in_flight(&mut self, kind: CallbackKind) {
        if let CallbackKind::Waiter { owner, token } = kind
            && let Some(list) = self.waiters.get_mut(&owner)
        {
            for waiter in list {
                if waiter.token == token {
                    waiter.in_flight = false;
                }
            }
        }
    }

    fn poll_waiters(
        &mut self,
        filter: Option<(u64, u32)>,
        teb: u64,
        now: Instant,
        now_ticks: Option<u64>,
    ) -> bool {
        let mut to_push: Vec<(u64, ScheduledCallback)> = Vec::new();
        let mut staged_per_port = BTreeMap::<u64, usize>::new();

        for (&owner, list) in &mut self.waiters {
            if self.terminated.contains(&owner) {
                continue;
            }
            let Some(queue) = self.queues.values().find(|q| q.id == owner).copied() else {
                continue;
            };
            for waiter in list {
                if waiter.in_flight {
                    continue;
                }
                if let Some((filter_owner, filter_port)) = filter
                    && (waiter.owner != filter_owner || waiter.port != filter_port)
                {
                    continue;
                }
                let Some(&port_handle) = queue.ports.get(waiter.port as usize) else {
                    continue;
                };
                let pending_len = self.pending.get(&port_handle).map_or(0, VecDeque::len);
                let staged = staged_per_port
                    .get(&port_handle).copied().unwrap_or(0);

                if pending_len.saturating_add(staged)
                    >= MAX_CALLBACKS_PER_PORT
                {
                    continue;
                }
                let ready = {
                    let mut guard = waiter.waitable.lock().expect("waitable object");
                    if guard.is_ready(teb) {
                        guard.consume(teb);
                        true
                    } else {
                        false
                    }
                };
                if ready {
                    *staged_per_port.entry(port_handle)
                        .or_default() += 1;

                    waiter.in_flight = true;
                    to_push.push((
                        port_handle,
                        ScheduledCallback {
                            owner: waiter.owner,
                            termination: false,
                            kind: CallbackKind::Waiter {
                                owner: waiter.owner,
                                token: waiter.token,
                            },
                            ready_at: now,
                            ready_ticks: now_ticks,
                            invoke_args: None,
                            callback: GuestCallback {
                                entry: waiter.entry,
                                context: waiter.context,
                                cancelled: false,
                            },
                        },
                    ));
                }
            }
        }
        let changed = !to_push.is_empty();
        for (port_handle, callback) in to_push {
            let queue = self.pending.entry(port_handle).or_default();
            if queue.len() < MAX_CALLBACKS_PER_PORT {
                let index =
                    queue.partition_point(|item| match (item.ready_ticks, callback.ready_ticks) {
                        (Some(item), Some(callback)) => item <= callback,
                        _ => item.ready_at <= callback.ready_at,
                    });
                queue.insert(index, callback);
            }
        }
        changed
    }
}
