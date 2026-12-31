impl GraphicsContext {
    /// Execute command list on command queue using the configured backend.
    pub fn execute_command_list(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory: &GuestMemory,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        let backend_closure = self.backend.clone();
        let backend_id = self.backend_id;
        let renderer_ref: Option<&BackendRenderer<'_>> = match &backend_closure {
            Some(arc) => {
                let r: &BackendRenderer<'_> = arc.as_ref();
                Some(r)
            }
            None => None,
        };
        self.execute_command_list_internal_with_in_flight::<true>(
            queue,
            list,
            PhoenixV27Memory::ReadOnly(memory),
            renderer_ref,
            backend_id,
            None,
        )
        .map(|frame| frame.expect("single-list submission returns its frame"))
    }

    /// Execute command list strictly using native Metal. Fails with `GraphicsError::NativeMetalRequired`
    /// if a native Metal backend is not attached.
    pub fn execute_command_list_native_metal(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory: &GuestMemory,
        metal_renderer: &BackendRenderer<'_>,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        self.execute_command_list_internal_with_in_flight::<true>(
            queue,
            list,
            PhoenixV27Memory::ReadOnly(memory),
            Some(metal_renderer),
            GraphicsBackendId::MetalNative,
            None,
        )
        .map(|frame| frame.expect("single-list submission returns its frame"))
    }

    // PHOENIX XII: batch submission preflight. No GPU or guest-memory mutation.
    fn preflight_command_submission(
        &self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        self.preflight_command_submission_with_in_flight(queue, list, None)
    }

    /// Snapshot of every list currently in flight on any queue, taken
    /// once per batch submission. Steady state this is empty (the
    /// synchronous executor retires an entry on success; only a failed
    /// submission stays in flight until its list is reset), so building
    /// it is one pass over the queues instead of one all-queues scan per
    /// list per preflight pass.
    fn in_flight_list_snapshot(&self) -> std::collections::HashSet<GraphicsHandle> {
        let capacity = self
            .queues
            .values()
            .fold(0usize, |total, queue| total.saturating_add(queue.in_flight.len()));
        let mut snapshot = std::collections::HashSet::with_capacity(capacity);
        for queue in self.queues.values() {
            for submission in &queue.in_flight {
                snapshot.insert(submission.list);
            }
        }
        snapshot
    }

    /// `preflight_command_submission` with the in-flight membership test
    /// answered from `in_flight` when a caller supplies a snapshot taken
    /// at the start of the same batch. Every other check (queue/list
    /// lookup, device, list type, recording state, empty-list sample)
    /// still runs against live state on every call, so a snapshot only
    /// replaces the repeated all-queues scan, never a validation. With
    /// `None` the membership test is the original all-queues scan.
    /// A supplied snapshot is sound only for the batch that took it:
    /// `execute_command_lists` aborts on the first execution failure,
    /// and a successful execution retires its entry before the next
    /// occurrence is checked (a repeated list re-runs the same
    /// preflight against the same snapshot), so the snapshot never
    /// misses an in-flight list of this batch.
    fn preflight_command_submission_with_in_flight(
        &self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        in_flight: Option<&std::collections::HashSet<GraphicsHandle>>,
    ) -> Result<(), GraphicsError> {
        let queue = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        let cmd = self
            .command_lists
            .get(&list)
            .ok_or(GraphicsError::InvalidCommandListHandle)?;
        if queue.device != cmd.device {
            return Err(GraphicsError::Unsupported(
                "command list belongs to another device",
            ));
        }
        if queue.list_type != cmd.list_type || cmd.list_type == CommandListType::Bundle {
            return Err(GraphicsError::Unsupported(
                "command list type incompatible with queue",
            ));
        }
        if cmd.is_recording {
            return Err(GraphicsError::CommandListNotRecording);
        }
        if cmd.commands.is_empty() {
            // A closed list the title opened but recorded nothing into is a
            // no-op submission, not an error (upstream titles submit empty
            // lists routinely). The recording-state check above still
            // rejects lists that are not closed.
            if let Some(n) = submit_sync_log_sample(&EMPTY_LIST_LOG_COUNT) {
                eprintln!(
                    "[PHOENIX-EMPTY-LIST] count={n} list={:#x} closed empty list submitted as no-op",
                    list.to_u64()
                );
            }
        }
        let already_in_flight = match in_flight {
            Some(snapshot) => snapshot.contains(&list),
            None => self
                .queues
                .values()
                .any(|q| q.in_flight.iter().any(|s| s.list == list)),
        };
        if already_in_flight {
            return Err(GraphicsError::SubmissionFailed);
        }
        Ok(())
    }

    /// Synchronous bounded batch. Validate the whole list array before any work.
    /// Backend errors can occur after earlier lists have completed; do not roll
    /// back or replay completed work. Repeated lists run in order.
    pub fn execute_command_lists(
        &mut self,
        queue: GraphicsHandle,
        lists: &[GraphicsHandle],
        memory: &GuestMemory,
    ) -> Result<(), GraphicsError> {
        if lists.len() > MAX_SUBMISSION_LISTS {
            return Err(GraphicsError::Unsupported(
                "more than 4096 command lists per submission",
            ));
        }
        if !self.queues.contains_key(&queue) {
            return Err(GraphicsError::InvalidQueueHandle);
        }
        // One in-flight snapshot for the whole batch: the preflight pass
        // below and the per-list preflight inside execution then answer
        // membership in O(1) instead of rescanning every queue's
        // in-flight vec for every list, twice (batch pass + execution).
        let in_flight_snapshot = self.in_flight_list_snapshot();
        // A repeated list is not an error: D3D12 runs it once per
        // occurrence, in order (the title submits [list, list] batches).
        // Each occurrence is still preflighted against the same snapshot.
        for &list in lists {
            self.preflight_command_submission_with_in_flight(
                queue,
                list,
                Some(&in_flight_snapshot),
            )?;
        }
        // Resolve the backend once for the batch (previously re-cloned
        // per list via `execute_command_list`, whose ReadOnly-memory
        // wrapper this reproduces) and thread the same snapshot into
        // each list's execution preflight.
        let backend_closure = self.backend.clone();
        let backend_id = self.backend_id;
        let renderer_ref: Option<&BackendRenderer<'_>> = match &backend_closure {
            Some(arc) => {
                let renderer: &BackendRenderer<'_> = arc.as_ref();
                Some(renderer)
            }
            None => None,
        };
        for &list in lists {
            self.execute_command_list_internal_with_in_flight::<false>(
                queue,
                list,
                PhoenixV27Memory::ReadOnly(memory),
                renderer_ref,
                backend_id,
                Some(&in_flight_snapshot),
            )?;
        }
        Ok(())
    }

    /// Guest batches consume effects and presentation only.
    ///
    /// PHOENIX_V36_MIXED_QUEUE: every command application moved into
    /// `phoenix_v36_apply_command` with its renderer-local state in a
    /// `PhoenixV36ExecState`, so the cooperative scheduler can suspend a list
    /// on an unmet wait and resume from a persistent cursor with all bound
    /// state intact. The synchronous path runs the same state machine to
    /// completion and converts a suspended wait back into the historical
    /// unsupported-scheduling error.
    fn execute_command_list_internal(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory_access: PhoenixV27Memory<'_>,
        backend_renderer: Option<&BackendRenderer<'_>>,
        backend_id: GraphicsBackendId,
    ) -> Result<(), GraphicsError> {
        self.execute_command_list_internal_with_in_flight::<false>(
            queue,
            list,
            memory_access,
            backend_renderer,
            backend_id,
            None,
        )
        .map(|_| ())
    }

    /// Whether a synchronous submission on `queue` must be held for the
    /// cooperative queues instead of running now: recorded fence waits
    /// that are not yet satisfied, or pending V33/V36 jobs ahead of it on
    /// this queue. A peek error (unknown fence, or a backend mismatch
    /// judged under this context's backend) is not a hold: the
    /// synchronous `apply_queue_waits` path reports it with the caller's
    /// backend exactly as before.
    fn queue_must_hold_for_cooperative(&self, queue: GraphicsHandle) -> bool {
        self.phoenix_v33_pending(queue)
            || self.phoenix_v36_pending(queue)
            || matches!(self.queue_waits_satisfied(queue), Ok(false))
    }

    /// Hold `list` on `queue`'s cooperative V36 tail instead of running
    /// it synchronously. Nothing runs early: the V36 step applies the
    /// queue's recorded fence waits before its front job and stops at
    /// the first unmet wait (FIFO drain), and a pending V33 prefix owns
    /// the queue until its cursor retires, so this list runs only once
    /// every wait ahead of it is satisfied and in submission order.
    /// Enqueueing needs no guest memory (the pump supplies it later),
    /// so a read-only synchronous caller can hold as well as a live
    /// guest caller. Returns the empty outcome: work that the
    /// best-effort pump below does retire during this call publishes
    /// through the usual presentation accounting, not this outcome.
    fn hold_submission_for_cooperative(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        memory_access: &mut PhoenixV27Memory<'_>,
        backend_id: GraphicsBackendId,
    ) -> Result<ExecutionOutcome, GraphicsError> {
        self.phoenix_v36_enqueue(queue, &[list])?;
        if let Some(n) = submit_sync_log_sample(&HELD_SUBMISSION_LOG_COUNT) {
            eprintln!(
                "[queue-hold] count={n} queue={queue:?} list={list:?} held for cooperative queue (unmet fence wait or pending jobs ahead); not run early"
            );
        }
        if let PhoenixV27Memory::Live(memory) = memory_access {
            let _ = self.phoenix_v36_pump(&mut **memory);
        }
        Ok(ExecutionOutcome {
            backend: backend_id,
            pixels: Vec::new(),
            width: 0,
            height: 0,
            draw_count: 0,
        })
    }

    /// `execute_command_list_internal` with the preflight in-flight test
    /// answered from a batch snapshot (see
    /// `preflight_command_submission_with_in_flight`); `None` keeps the
    /// original all-queues scan for single-list callers.
    #[allow(clippy::too_many_arguments)]
    fn execute_command_list_internal_with_in_flight<const RETURN_FRAME: bool>(
        &mut self,
        queue: GraphicsHandle,
        list: GraphicsHandle,
        mut memory_access: PhoenixV27Memory<'_>,
        backend_renderer: Option<&BackendRenderer<'_>>,
        backend_id: GraphicsBackendId,
        in_flight: Option<&std::collections::HashSet<GraphicsHandle>>,
    ) -> Result<Option<ExecutionOutcome>, GraphicsError> {
        let submission_started_ns = monotonic_nanos();
        let textured_backend = self.textured_backend.clone();
        self.preflight_command_submission_with_in_flight(queue, list, in_flight)?;

        // Fence-wait region: a synchronous list's queue waits may name a
        // fence whose signal is queued behind a suspended list on another
        // queue (cross-queue wait). Pump the cooperative queues first, as
        // the service-boundary pumps do, so a producer that can run signals
        // before this queue's waits are applied; larp drains every queue's
        // held work after each submission and signal for the same reason.
        // Best-effort: a producer queue that still cannot run leaves its
        // fence unreached, and a failed producer queue surfaces at its own
        // pump boundaries as before. Read-only memory cannot pump, so the
        // hold check below is the only path there.
        if let PhoenixV27Memory::Live(memory) = &mut memory_access {
            let _ = self.phoenix_v33_pump(&mut **memory);
            let _ = self.phoenix_v36_pump(&mut **memory);
        }
        // Held queue: unsatisfied fence waits or pending V33/V36 jobs
        // ahead of this list on its queue. Holding is not an error: the
        // guest thread may submit the producer later, so this submission
        // joins the cooperative tail (in order, nothing runs early)
        // instead of faulting the whole submission on an unmet wait.
        if self.queue_must_hold_for_cooperative(queue) {
            return self
                .hold_submission_for_cooperative(queue, list, &mut memory_access, backend_id)
                .map(|out| RETURN_FRAME.then_some(out));
        }
        match self.apply_queue_waits(queue, backend_id) {
            Ok(()) => {}
            // A native fence still lagging its CPU timeline (or a signal
            // that lost the race with the peek above) surfaces here as a
            // timeout with the waits still recorded: hold the same way
            // instead of propagating `FenceTimeout` to the caller.
            Err(GraphicsError::FenceTimeout { .. }) => {
                return self
                    .hold_submission_for_cooperative(queue, list, &mut memory_access, backend_id)
                    .map(|out| RETURN_FRAME.then_some(out));
            }
            Err(e) => return Err(e),
        }
        let cmd_list = self.command_lists.get(&list).unwrap();
        let (device, list_type, command_count) =
            (cmd_list.device, cmd_list.list_type, cmd_list.commands.len());
        let q = self.queues.get_mut(&queue).unwrap();
        q.submitted_lists.push(list);
        // One map lookup for the whole scan instead of one per command.
        // Borrowed in place: nothing here needs `&mut self`, so the
        // historical clone only copied each command to walk it.
        let mut in_flight_resources = Vec::with_capacity(command_count.min(32));
        for cmd in &cmd_list.commands {
            Self::collect_command_resources(cmd, &mut in_flight_resources);
        }
        in_flight_resources.sort_by_key(|handle| handle.id);
        in_flight_resources.dedup();
        q.in_flight.push(InFlightSubmission {
            list,
            resources: in_flight_resources,
        });
        q.submitted_submissions = q.submitted_submissions.saturating_add(1);

        let live_memory = matches!(&memory_access, PhoenixV27Memory::Live(_));
        let mut ctx = PhoenixV36ExecCtx {
            queue,
            list,
            device,
            list_type,
            memory_access,
            backend_renderer,
            textured_renderer: match &textured_backend {
                Some(arc) => Some(arc.as_ref()),
                None => None,
            },
            backend_id,
            rdna2_backend: self.rdna2_renderer.clone(),
            rdna2_geometry_backend: self.rdna2_geometry_renderer.clone(),
            rdna2_pipelines_snapshot: self.rdna2_pipelines_snapshot_arc(),
        };
        let mut st = PhoenixV36ExecState::new();
        let mut validation = TableValidation::default();
        for command_index in 0..command_count {
            // An unmet wait in the synchronous executor has no producer to
            // pump, so it stays the historical hard error. The cooperative
            // V36 queue suspends instead.
            let failure =
                match self.phoenix_v36_apply_command_at(
                    &mut ctx, &mut st, list, command_index, &mut validation,
                ) {
                    Ok(true) => None,
                    Ok(false) => Some((
                        GraphicsError::Unsupported(
                            "V30 pending memory wait requires asynchronous queue scheduling",
                        ),
                        true,
                    )),
                    Err(e) => Some((e, false)),
                };
            if let Some((e, unmet_wait)) = failure {
                // Only an unmet wait drops this submission's in-flight entry
                // (preflight made it unique for this list): no work ran for
                // the wait itself, so nothing is poisoned. Real apply errors
                // keep the historical contract — the failed submission stays
                // in flight until list reset and a retry reports
                // SubmissionFailed instead of re-running partial work.
                if unmet_wait {
                    if let Some(q) = self.queues.get_mut(&queue) {
                        if let Some(position) = q
                            .in_flight
                            .iter()
                            .position(|submission| submission.list == list)
                        {
                            q.in_flight.remove(position);
                        }
                    }
                }
                return Err(e);
            }
        }
        self.phoenix_v36_finish_list::<RETURN_FRAME>(
            queue,
            list,
            &mut st,
            backend_id,
            live_memory,
            submission_started_ns,
        )
    }
}
