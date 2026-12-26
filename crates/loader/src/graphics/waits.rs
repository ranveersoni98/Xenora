// BMV #1085-shape probe (diagnostics only, default off): when
// `XENORA_WAIT_TRACE=1`, blocking native fence waits lasting at least
// `GRAPHICS_WAIT_TRACE_MIN_MS` and held-signal enqueue/still-held
// snapshots (sampled 1-in-128) are logged with queue/fence/value, so a
// live run shows whether a CPU-held value wait stalls here the way
// The native reference port #1085 stalls per command buffer (~0.7 s/CB). Logging
// only: no wait, signal, or drain behaviour changes.
const GRAPHICS_WAIT_TRACE_MIN_MS: u128 = 50;
static GRAPHICS_WAIT_TRACE_ENABLED: OnceLock<bool> = OnceLock::new();
static GRAPHICS_WAIT_TRACE_HELD_SAMPLE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn graphics_wait_trace_enabled() -> bool {
    *GRAPHICS_WAIT_TRACE_ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_WAIT_TRACE").is_some_and(|value| value == "1")
    })
}

fn graphics_wait_trace_held_sampled() -> bool {
    GRAPHICS_WAIT_TRACE_HELD_SAMPLE
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        % 128
        == 0
}

impl GraphicsContext {
    pub fn destroy_fence(&mut self, fence: GraphicsHandle) -> Result<(), GraphicsError> {
        self.fence(fence)?;
        if self.frame.signals(fence) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        if self
            .queues
            .values()
            .any(|queue| queue.fence_waits.iter().any(|(handle, _)| *handle == fence)
                || queue.pending_signals.iter().any(|(handle, _)| *handle == fence)
                || queue.phoenix_v33_jobs.iter().any(|j|matches!(j,PhoenixV33Job::Wait{fence:f,..}|PhoenixV33Job::Signal{fence:f,..} if *f==fence))
                || queue.phoenix_v36_jobs.iter().any(|j|matches!(j,PhoenixV36Job::Wait{fence:f,..}|PhoenixV36Job::Signal{fence:f,..} if *f==fence)))
        {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        // A pending Win32-event registration is a live reference to the
        // fence: a guest thread may be parked in WaitForSingleObject on
        // that event, and dropping the registration here would strand it
        // forever because nothing can signal the event once the fence is
        // gone. Treat it exactly like a queue wait or a frame signal
        // instead of silently retaining the registration away.
        if self.fence_events.iter().any(|entry| entry.fence == fence) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        self.fences.remove(&fence);
        Ok(())
    }

    pub fn fence_completed_value(&self, fence: GraphicsHandle) -> Result<u64, GraphicsError> {
        self.fence(fence)?.completed_value()
    }

    /// CPU-side fence signal (`ID3D12Fence::Signal`).
    pub fn fence_signal(&mut self, fence: GraphicsHandle, value: u64) -> Result<(), GraphicsError> {
        let timeline = self
            .fences
            .get_mut(&fence)
            .ok_or(GraphicsError::InvalidFenceHandle)?;
        if value == u64::MAX || value < timeline.last_signal {
            return Err(GraphicsError::Unsupported(
                "reserved or decreasing fence signal",
            ));
        }
        if let Some(native) = &timeline.native {
            native(FenceOperation::Signal(value))?;
        }
        timeline.last_signal = value;
        timeline.completed_ns = Some(monotonic_nanos());
        // A CPU signal may satisfy waits holding ordinary queue signals
        // behind them; drain those queues now (best-effort: the signal
        // itself already succeeded).
        let queues: Vec<GraphicsHandle> = self.queues.keys().copied().collect();
        for queue in queues {
            let _ = self.drain_pending_signals(queue);
        }
        Ok(())
    }

    /// Pending Win32-event fence registrations and the values they are
    /// waiting for, for the `[fence-stall]` diagnostic: a registration
    /// whose fence never reaches `requested` is exactly what parks a guest
    /// polling the event, so naming the fence/value/completed triple says
    /// whether the missing signal is a queue that never executed or a
    /// value nothing ever produced.
    pub fn pending_fence_event_summary(&self) -> Vec<(u64, u64, u64, u64)> {
        self.fence_events
            .iter()
            .map(|entry| {
                let completed = self
                    .fences
                    .get(&entry.fence)
                    .and_then(|fence| fence.completed_value().ok())
                    .unwrap_or(u64::MAX);
                (entry.fence.to_u64(), entry.value, completed, entry.event)
            })
            .collect()
    }

    /// Whether [`Self::poll_ready_fence_events`] has any work that could
    /// change state: a fence-event registration, a queue-completion
    /// registration, or a held queue signal awaiting a drain. When this
    /// is false a poll is a pure no-op (every drain finds an empty front
    /// and both registration lists are empty), so hot pollers — a guest
    /// busy-waiting with zero-timeout `WaitForSingleObject` polls
    /// `poll_graphics_fence_events` on every iteration — can skip the
    /// poll's per-queue drains and allocations entirely.
    pub fn has_pending_fence_work(&self) -> bool {
        !self.fence_events.is_empty()
            || !self.queue_completion_events.is_empty()
            || self
                .queues
                .values()
                .any(|queue| !queue.pending_signals.is_empty())
    }

    /// Register a Win32 event handle to signal when `fence` reaches `value`.
    /// Returns `Ok(true)` if the fence has already reached `value` (caller should
    /// signal the event handle immediately), or `Ok(false)` if queued.
    pub fn set_fence_event_on_completion(
        &mut self,
        fence: GraphicsHandle,
        value: u64,
        event: u64,
    ) -> Result<bool, GraphicsError> {
        if value == u64::MAX {
            return Err(GraphicsError::Unsupported("reserved fence value"));
        }
        let completed = self.fence(fence)?.completed_value()?;
        if completed >= value {
            return Ok(true);
        }
        let entry = PendingFenceEvent {
            fence,
            value,
            event,
        };
        if !self.fence_events.contains(&entry) {
            if self.fence_events.len() >= MAX_FENCE_EVENTS {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            self.fence_events.push(entry);
        }
        Ok(false)
    }

    /// Register a Win32 event handle to signal when `queue` has retired
    /// every list counted as submitted at the moment of registration.
    ///
    /// This is the completion contract of a console `ExecuteCommandLists`
    /// token: the guest waits on the handle, so the event must become
    /// ready when the batch's work is actually done. Returns `Ok(true)`
    /// when the queue has already retired that many lists (the caller
    /// should signal the handle immediately), `Ok(false)` when the
    /// registration was queued for [`Self::poll_ready_fence_events`].
    pub fn set_queue_completion_event(
        &mut self,
        queue: GraphicsHandle,
        event: u64,
    ) -> Result<bool, GraphicsError> {
        let submitted = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?
            .submitted_submissions;
        let retired = self
            .queues
            .get(&queue)
            .map_or(0, |queue| queue.retired_submissions);
        if retired >= submitted {
            return Ok(true);
        }
        let entry = PendingQueueCompletion {
            queue,
            target: submitted,
            event,
        };
        if !self.queue_completion_events.contains(&entry) {
            if self.queue_completion_events.len() >= MAX_FENCE_EVENTS {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            self.queue_completion_events.push(entry);
        }
        Ok(false)
    }

    /// Inspect tracked fences and drain all pending Win32 event handles whose
    /// target fence values have been reached on the GPU or CPU.
    pub fn poll_ready_fence_events(&mut self) -> Result<Vec<u64>, GraphicsError> {
        // Drain held signals before evaluating events: a producer can
        // advance a fence without a drain trigger here — async submission
        // collection (`signal_completed`, frame/execute.rs) sets
        // `last_signal` directly — leaving signals behind it
        // satisfied-but-undrained until an unrelated signal, an execute
        // on the consumer queue, or a present, so a guest parked on the
        // held signal's event stalls on work already done. Same shape as
        // skuza-oss/vodka#641 ("a later signal then skipped the drain
        // even after the fence reached its target"; regression test
        // `fence_wait_releases_the_following_signal_without_a_present`).
        // Best-effort and peek-not-pop: a failed native signal stays at
        // the front for the next poll.
        let queues: Vec<GraphicsHandle> = self.queues.keys().copied().collect();
        for queue in queues {
            let _ = self.drain_pending_signals(queue);
        }
        let mut ready = Vec::new();
        let mut signaled = Vec::new();
        let mut remaining = Vec::with_capacity(self.fence_events.len());
        let now = monotonic_nanos();
        let mut deferred_error = None;
        for entry in std::mem::take(&mut self.fence_events) {
            let Some(fence) = self.fences.get_mut(&entry.fence) else {
                continue;
            };
            match fence.completed_value() {
                Ok(completed) if completed >= entry.value => {
                    fence.completed_ns = Some(now);
                    ready.push(entry.event);
                    signaled.push(entry);
                }
                Ok(_) => remaining.push(entry),
                // A native query failure is transient, and dropping the
                // registration here would strand every guest waiting on
                // the event with no way to re-register it. Keep it (and
                // any event already found ready) for the next poll and
                // report the error afterwards.
                Err(error) => {
                    if deferred_error.is_none() {
                        deferred_error = Some(error);
                    }
                    remaining.push(entry);
                }
            }
        }
        self.fence_events = remaining;
        // Submission-token events: a guest waiting on the handle an
        // execute call named is released only once the queue has retired
        // every list that was submitted when it registered. A queue that
        // no longer exists can never retire, so its registrations are
        // dropped rather than left to stall.
        let mut remaining_completions = Vec::with_capacity(self.queue_completion_events.len());
        let mut signaled_completions = Vec::new();
        for entry in std::mem::take(&mut self.queue_completion_events) {
            let Some(queue) = self.queues.get(&entry.queue) else {
                continue;
            };
            if queue.retired_submissions >= entry.target {
                ready.push(entry.event);
                signaled_completions.push(entry);
            } else {
                remaining_completions.push(entry);
            }
        }
        if !remaining_completions.is_empty()
            && std::env::var_os("XENORA_QUEUE_TOKEN_TRACE").is_some()
        {
            static POLLS: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let polls = POLLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if polls <= 10 || polls % 5000 == 0 {
                for entry in &remaining_completions {
                    if let Some(q) = self.queues.get(&entry.queue) {
                        eprintln!(
                            "[queue-token-trace] poll-pending queue={:?} event={:#x} target={} retired={} submitted={} inflight={} v33_jobs={} v36_jobs={} v33_failed={} v36_failed={} polls={polls}",
                            entry.queue,
                            entry.event,
                            entry.target,
                            q.retired_submissions,
                            q.submitted_submissions,
                            q.in_flight.len(),
                            q.phoenix_v33_jobs.len(),
                            q.phoenix_v36_jobs.len(),
                            q.phoenix_v33_failed,
                            q.phoenix_v36_failed
                        );
                    }
                }
            }
        }
        self.queue_completion_events = remaining_completions;
        if let Some(error) = deferred_error {
            // The caller discards a poll's ready list when it errors, so
            // restore the entries behind those events instead of losing
            // them; the next poll reports them again.
            self.fence_events.append(&mut signaled);
            self.queue_completion_events
                .append(&mut signaled_completions);
            return Err(error);
        }
        Ok(ready)
    }

    /// Give an in-flight native fence bounded host time to complete when a
    /// guest waits on its registered Win32 event. Other events and reference
    /// fences continue through the ordinary scheduler.
    pub fn wait_for_native_fence_event(
        &self,
        event: u64,
        timeout: Duration,
    ) -> Result<(), GraphicsError> {
        let Some(entry) = self.fence_events.iter().find(|entry| entry.event == event) else {
            return Ok(());
        };
        if self.fence(entry.fence)?.native.is_none() {
            return Ok(());
        }
        match self.wait_for_fence(entry.fence, entry.value, timeout.min(MAX_FENCE_WAIT)) {
            Ok(()) | Err(GraphicsError::FenceTimeout { .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Submission vs GPU completion statistics for a queue.
    pub fn queue_completion_stats(
        &self,
        queue: GraphicsHandle,
    ) -> Result<QueueCompletionStats, GraphicsError> {
        self.queues
            .get(&queue)
            .map(|q| QueueCompletionStats {
                submitted: q.submitted_submissions,
                retired: q.retired_submissions,
                gpu_completed: q.gpu_completed_submissions,
                last_completed_ns: q.last_completed_ns,
            })
            .ok_or(GraphicsError::InvalidQueueHandle)
    }

    /// Env-gated diagnostic detail for the V36.3 execute token trace.
    pub fn queue_token_trace_detail(&self, queue: GraphicsHandle, event: u64) -> Option<String> {
        let q = self.queues.get(&queue)?;
        let pending: Vec<String> = self
            .queue_completion_events
            .iter()
            .filter(|entry| entry.queue == queue)
            .map(|entry| {
                format!(
                    "event={:#x} target={} retired={}",
                    entry.event, entry.target, q.retired_submissions
                )
            })
            .collect();
        Some(format!(
            "event={event:#x} submitted={} retired={} gpu_completed={} inflight={} v33_jobs={} v36_jobs={} v33_failed={} v36_failed={} pending_signals={} queue_completions=[{}]",
            q.submitted_submissions,
            q.retired_submissions,
            q.gpu_completed_submissions,
            q.in_flight.len(),
            q.phoenix_v33_jobs.len(),
            q.phoenix_v36_jobs.len(),
            q.phoenix_v33_failed,
            q.phoenix_v36_failed,
            q.pending_signals.len(),
            pending.join(",")
        ))
    }

    /// Whether `fence`'s timeline is backed by a native (GPU) event that
    /// completes independently of guest-thread execution. Service layers
    /// use this to choose between a bounded host wait on the GPU event
    /// (native) and returning promptly so the caller can park the guest
    /// thread cooperatively (non-native: completion then needs scheduler
    /// pumps or another guest thread, never a host sleep).
    pub fn fence_is_native(&self, fence: GraphicsHandle) -> Result<bool, GraphicsError> {
        Ok(self.fence(fence)?.native.is_some())
    }

    /// Wait for at most the caller's budget (up to one second). Zero is a
    /// poll. Times beyond the bound are explicitly unsupported. A native
    /// fence waits host-side on its GPU event, which progresses on its
    /// own. A non-native fence returns the current completed value
    /// promptly instead of sleeping (see the `None` arm below); callers
    /// that can park cooperatively do so on the resulting
    /// [`GraphicsError::FenceTimeout`].
    pub fn wait_for_fence(
        &self,
        fence: GraphicsHandle,
        value: u64,
        timeout: Duration,
    ) -> Result<(), GraphicsError> {
        // A host wait names no queue; the handle is kept before `fence` is
        // shadowed by the timeline so the timeout can carry its identity.
        let fence_handle = fence;
        let fence = self.fence(fence)?;
        if timeout > MAX_FENCE_WAIT || value == u64::MAX {
            return Err(GraphicsError::Unsupported("fence wait value or timeout"));
        }
        let completed = fence.completed_value()?;
        if completed >= value || timeout.is_zero() {
            return Self::check_fence_value(fence_handle, GraphicsHandle::NULL, value, completed);
        }
        let trace_started = Instant::now();
        let reached = match &fence.native {
            Some(native) => native(FenceOperation::HostWait { value, timeout })?,
            None => {
                // No other thread can submit work to this context during a
                // host wait in the deterministic reference implementation,
                // so sleeping the whole timeout changed nothing: it only
                // stalled the host (and every guest thread the scheduler
                // multiplexes on it) while dependent queued signal jobs
                // could not run. This layer has no guest memory and no
                // scheduler handle, so it cannot pump those jobs itself;
                // return the current completed value promptly and let the
                // service layer park the guest thread cooperatively
                // (events.rs object waits, fences.rs null-event waits).
                completed
            }
        };
        if graphics_wait_trace_enabled() {
            let elapsed_ms = trace_started.elapsed().as_millis();
            if elapsed_ms >= GRAPHICS_WAIT_TRACE_MIN_MS {
                eprintln!(
                    "[wait-trace] loader host_wait fence={fence_handle:?} value={value} completed={reached} budget_ms={} elapsed_ms={elapsed_ms}",
                    timeout.as_millis()
                );
            }
        }
        Self::check_fence_value(fence_handle, GraphicsHandle::NULL, value, reached)
    }

    /// Record an ordered dependency and return without waiting on the host.
    /// In this synchronous graphics path the next execute or signal applies
    /// the dependency. A not-yet-submitted signal makes that operation
    /// retryable; the queue retains its dependency in that case.
    pub fn queue_wait(
        &mut self,
        queue: GraphicsHandle,
        fence: GraphicsHandle,
        value: u64,
    ) -> Result<(), GraphicsError> {
        self.check_queue_fence(queue, fence)?;
        if value == u64::MAX {
            return Err(GraphicsError::Unsupported("reserved fence value"));
        }
        // PHOENIX_V36_MIXED_QUEUE: a wait recorded while a full list is
        // suspended is a queued dependency, applied only after that list
        // retires. It is never satisfied early and never bypassed.
        if self.phoenix_v36_pending(queue) {
            let q = self.queues.get_mut(&queue).unwrap();
            if q.phoenix_v36_failed {
                return Err(GraphicsError::SubmissionFailed);
            }
            if q.phoenix_v36_jobs.len() >= 4096 {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            q.phoenix_v36_jobs
                .push_back(PhoenixV36Job::Wait { fence, value });
            return Ok(());
        }
        if self.phoenix_v33_pending(queue) {
            let q = self.queues.get_mut(&queue).unwrap();
            if q.phoenix_v33_failed {
                return Err(GraphicsError::SubmissionFailed);
            }
            if q.phoenix_v33_jobs.len() >= 4096 {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            q.phoenix_v33_jobs
                .push_back(PhoenixV33Job::Wait { fence, value });
            return Ok(());
        }
        let waits = &mut self.queues.get_mut(&queue).unwrap().fence_waits;
        if let Some((_, wanted)) = waits.iter_mut().find(|(handle, _)| *handle == fence) {
            *wanted = (*wanted).max(value);
        } else {
            if waits.len() >= MAX_QUEUE_WAITS {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            waits.push((fence, value));
        }
        Ok(())
    }

    /// BMV #532: pay Signal jobs queued on a failed queue in submission
    /// order on the CPU, dropping List/Wait jobs (cleaning in-flight
    /// entries). Memory-less counterpart of the pump drains: the caller
    /// (service layer) syncs fence cells and wakes waiters afterwards.
    /// Best-effort per signal, so a stale value never blocks later ones.
    fn drain_failed_queue_signals_cpu(&mut self, queue: GraphicsHandle) {
        loop {
            let Some(job) = self
                .queues
                .get_mut(&queue)
                .and_then(|q| q.phoenix_v36_jobs.pop_front())
            else {
                break;
            };
            match job {
                PhoenixV36Job::List { list, .. } => {
                    if let Some(q) = self.queues.get_mut(&queue) {
                        q.in_flight.retain(|s| s.list != list);
                    }
                }
                PhoenixV36Job::Wait { .. } => {}
                PhoenixV36Job::Signal { fence, value } => {
                    if self.check_queue_fence(queue, fence).is_ok() {
                        let _ = self.fence_signal(fence, value);
                    }
                }
            }
        }
        loop {
            let Some(job) = self
                .queues
                .get_mut(&queue)
                .and_then(|q| q.phoenix_v33_jobs.pop_front())
            else {
                break;
            };
            match job {
                PhoenixV33Job::List { list, .. } => {
                    if let Some(q) = self.queues.get_mut(&queue) {
                        q.in_flight.retain(|s| s.list != list);
                    }
                }
                PhoenixV33Job::Wait { .. } => {}
                PhoenixV33Job::Signal { fence, value } => {
                    if self.check_queue_fence(queue, fence).is_ok() {
                        let _ = self.fence_signal(fence, value);
                    }
                }
            }
        }
    }

    /// Signal after earlier work on this queue. The existing render backend
    /// returns only after its draw and readback complete.
    pub fn queue_signal(
        &mut self,
        queue: GraphicsHandle,
        fence: GraphicsHandle,
        value: u64,
    ) -> Result<(), GraphicsError> {
        self.check_queue_fence(queue, fence)?;
        // A signal follows all earlier work of its queue; pending frame
        // submissions must be collected first.
        if self.frame.pending_on(queue) {
            return Err(GraphicsError::ResourceLifetimeViolation);
        }
        let timeline = self.fence(fence)?;
        if value == u64::MAX || value < timeline.last_signal {
            return Err(GraphicsError::Unsupported(
                "reserved or decreasing fence signal",
            ));
        }
        // BMV #532: a signal on a failed queue must still land. Drain
        // earlier queued signals in order, pay this signal on the CPU,
        // then return SubmissionFailed (the existing contract, mapped to
        // INVALID by the service layer, which syncs the cell and wakes
        // waiters). Checking the failed flags before the pending branches
        // matters: once a failure drain empties the job queues, pending
        // is false but the queue is still failed for this submission.
        let failed = {
            let q = self.queues.get(&queue).unwrap();
            q.phoenix_v36_failed || q.phoenix_v33_failed
        };
        if failed {
            self.drain_failed_queue_signals_cpu(queue);
            let _ = self.drain_pending_signals(queue);
            let _ = self.fence_signal(fence, value);
            return Err(GraphicsError::SubmissionFailed);
        }
        // A signal behind a suspended V36 list is queued, so the fence must
        // not complete before the list's draws and writes have retired.
        if self.phoenix_v36_pending(queue) {
            let q = self.queues.get_mut(&queue).unwrap();
            if q.phoenix_v36_jobs.len() >= 4096 {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            if q.phoenix_v36_jobs.iter().any(
                |j| matches!(j,PhoenixV36Job::Signal{fence:f,value:v} if *f==fence && *v>value),
            ) {
                return Err(GraphicsError::Unsupported(
                    "V36 decreasing queued fence signal",
                ));
            }
            q.phoenix_v36_jobs
                .push_back(PhoenixV36Job::Signal { fence, value });
            return Ok(());
        }
        if self.phoenix_v33_pending(queue) {
            let q = self.queues.get_mut(&queue).unwrap();
            if q.phoenix_v33_jobs.len() >= 4096 {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            if q.phoenix_v33_jobs.iter().any(
                |j| matches!(j,PhoenixV33Job::Signal{fence:f,value:v} if *f==fence && *v>value),
            ) {
                return Err(GraphicsError::Unsupported(
                    "V33 decreasing queued fence signal",
                ));
            }
            q.phoenix_v33_jobs
                .push_back(PhoenixV33Job::Signal { fence, value });
            return Ok(());
        }
        // A signal behind unmet waits is legal queueing: hold it in order
        // instead of failing. It applies once the waits ahead of it are
        // satisfied (see drain_pending_signals); dropping it here would
        // leave the guest spinning on a fence value that never lands.
        if !self.queue_waits_satisfied(queue)? {
            let pending = &mut self.queues.get_mut(&queue).unwrap().pending_signals;
            if pending.len() >= 4096 {
                return Err(GraphicsError::FenceLimitExceeded);
            }
            pending.push_back((fence, value));
            if graphics_wait_trace_enabled() && graphics_wait_trace_held_sampled() {
                eprintln!(
                    "[wait-trace] loader held_signal queue={queue:?} fence={fence:?} value={value} depth={}",
                    pending.len()
                );
            }
            return Ok(());
        }
        self.apply_queue_waits(queue, self.backend_id)?;
        {
            let timeline = self.fences.get_mut(&fence).unwrap();
            if let Some(native) = &timeline.native {
                native(FenceOperation::Signal(value))?;
            }
            timeline.last_signal = value;
            timeline.completed_ns = Some(monotonic_nanos());
        }
        // Deliberately no cross-queue drain here: a GPU-side signal on
        // this queue must not pay other queues' held signals on the
        // producer thread. Held signals on other queues are released
        // at the poll boundaries instead — `poll_ready_fence_events`
        // (scheduler slice ends, event waits), the present-time normal
        // drain, the next execute's `apply_queue_waits`, and the CPU
        // `fence_signal` settle path — mirroring the off-lock fence
        // shape (MetalWatch `pat-cpu-offlock-pace-remirror`
        // FENCE_OFFLOCK; `trap-baremetal-valuewait-stall` is the
        // cost of CPU-held value waits pumped on every signal). The
        // signal above already succeeded; other queues' waiters
        // observe it at their next poll, exactly as a GPU SharedEvent
        // completion is observed at the waiter's next read
        // (`pat-sharedevent-cb-indirect-fence`).
        Ok(())
    }

    /// Whether every ordinary fence wait recorded on `queue` is already
    /// satisfied by its producer's last signal.
    fn queue_waits_satisfied(&self, queue: GraphicsHandle) -> Result<bool, GraphicsError> {
        let waits = &self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?
            .fence_waits;
        for &(handle, value) in waits {
            let fence = self.fence(handle)?;
            if fence.native.is_some() != (self.backend_id == GraphicsBackendId::MetalNative) {
                return Err(GraphicsError::Unsupported(
                    "fence belongs to another backend",
                ));
            }
            if fence.last_signal < value {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Apply held ordinary queue signals in submission order once the
    /// waits ahead of them are satisfied. Stops at the first signal whose
    /// preceding waits are still unmet.
    ///
    /// Peek-not-pop: the front entry leaves `pending_signals` only after
    /// its native signal succeeds (or it is proven stale, below). Popping
    /// first and then propagating a native error with `?` lost the signal
    /// forever — no retry could ever redeliver it, so any waiter on that
    /// fence value froze deterministically. On error the entry stays at
    /// the front, order is preserved, and the next drain retries it
    /// (the waits ahead were already applied and cleared, so the retry
    /// re-signals only). A value a later signal already passed
    /// (`value < last_signal`) is the one deliberate drop: popping it
    /// without a native call cannot lose a completion anyone still waits
    /// for, since `last_signal` already covers it.
    fn drain_pending_signals(&mut self, queue: GraphicsHandle) -> Result<(), GraphicsError> {
        let trace_started = Instant::now();
        loop {
            let front = self
                .queues
                .get(&queue)
                .ok_or(GraphicsError::InvalidQueueHandle)?
                .pending_signals
                .front()
                .copied();
            let Some((fence, value)) = front else {
                return Ok(());
            };
            if !self.queue_waits_satisfied(queue)? {
                if graphics_wait_trace_enabled() && graphics_wait_trace_held_sampled() {
                    let depth = self
                        .queues
                        .get(&queue)
                        .map(|held| held.pending_signals.len())
                        .unwrap_or(0);
                    eprintln!(
                        "[wait-trace] loader held_signal_still_held queue={queue:?} fence={fence:?} value={value} depth={depth}"
                    );
                }
                return Ok(());
            }
            self.apply_queue_waits_inner(queue, self.backend_id)?;
            {
                let timeline = self
                    .fences
                    .get_mut(&fence)
                    .ok_or(GraphicsError::InvalidFenceHandle)?;
                if value >= timeline.last_signal {
                    if let Some(native) = &timeline.native {
                        native(FenceOperation::Signal(value))?;
                    }
                    timeline.last_signal = value;
                    timeline.completed_ns = Some(monotonic_nanos());
                }
            }
            self.queues
                .get_mut(&queue)
                .unwrap()
                .pending_signals
                .pop_front();
            if graphics_wait_trace_enabled() {
                let elapsed_ms = trace_started.elapsed().as_millis();
                if elapsed_ms >= GRAPHICS_WAIT_TRACE_MIN_MS {
                    eprintln!(
                        "[wait-trace] loader held_signal_drained queue={queue:?} fence={fence:?} value={value} elapsed_ms={elapsed_ms}"
                    );
                }
            }
        }
    }

    /// Present-time drain of held ordinary queue signals: normal
    /// drain only, never forced.
    ///
    /// This used to mirror larp's `queue::release_held_at_present`
    /// (`drain_held(false)` then `drain_held(true)`): after the normal
    /// drain, remaining held signals were force-applied in submission
    /// order with their waits considered satisfied by the frame
    /// boundary. That invents producer completion a present has no
    /// authority to invent — a signal queued behind an unmet wait
    /// completed before the work it waits on, and any guest waiter
    /// released by it could read producer output that does not exist
    /// yet. MetalWatch v3.7 `trap-baremetal-valuewait-stall`
    /// (the native reference port #1085, CPU-held value-wait stall) is the measured
    /// form of this shape: the fix it records is to trace the
    /// SharedEvent producer/waiter timelines, not to bypass the wait
    /// at a frame boundary, and `pat-sharedevent-cb-indirect-fence`
    /// keeps completion on the producer's monotonic GPU signal.
    ///
    /// Per queue, in handle order, signals whose waits are genuinely
    /// satisfied apply through the ordinary peek-not-pop drain
    /// ([`Self::drain_pending_signals`]); signals behind unmet waits
    /// stay held, in order, for the producer's real signal. Always
    /// returns 0 forced signals (the return type is retained for the
    /// present callers in `presentation.rs`, which log only when it
    /// is non-zero). `fence_waits` are cleared only by the normal
    /// drain's own apply step, and the Phoenix V33/V36 job queues are
    /// not touched at all. Best-effort like the other present pumps:
    /// a held signal can never fail the present itself, and a native
    /// signal error leaves the entry at the front of its queue for
    /// the next drain retry (peek-not-pop in
    /// [`Self::drain_pending_signals`]), never lost and never
    /// overtaken by a later signal on the same queue.
    fn force_drain_pending_signals_at_present(&mut self) -> usize {
        // Normal drain only (see the doc comment): no forced pass.
        // `drain_pending_signals` is peek-not-pop, so a native signal
        // failure retains the front entry in order; the error is
        // swallowed here exactly as before so a held signal can never
        // fail the present itself.
        let mut queues: Vec<GraphicsHandle> = self.queues.keys().copied().collect();
        queues.sort_by_key(|handle| handle.to_u64());
        for queue in queues {
            if let Err(error) = self.drain_pending_signals(queue) {
                eprintln!(
                    "[PresentX] present signal drain: queue {queue:?} drain failed: {error:?}; held signal retained for retry"
                );
            }
        }
        0
    }

    fn fence(&self, fence: GraphicsHandle) -> Result<&GraphicsFence, GraphicsError> {
        self.fences
            .get(&fence)
            .ok_or(GraphicsError::InvalidFenceHandle)
    }

    fn check_queue_fence(
        &self,
        queue: GraphicsHandle,
        fence: GraphicsHandle,
    ) -> Result<(), GraphicsError> {
        let queue = self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?;
        let fence = self.fence(fence)?;
        if queue.device != fence.device {
            return Err(GraphicsError::Unsupported(
                "fence belongs to another device",
            ));
        }
        if fence.native.is_some() != (self.backend_id == GraphicsBackendId::MetalNative) {
            return Err(GraphicsError::Unsupported(
                "fence belongs to another backend",
            ));
        }
        Ok(())
    }

    fn check_fence_value(
        fence: GraphicsHandle,
        queue: GraphicsHandle,
        value: u64,
        completed: u64,
    ) -> Result<(), GraphicsError> {
        if completed < value {
            return Err(GraphicsError::FenceTimeout {
                fence,
                queue,
                requested: value,
                completed,
            });
        }
        Ok(())
    }

    fn apply_queue_waits(
        &mut self,
        queue: GraphicsHandle,
        backend: GraphicsBackendId,
    ) -> Result<(), GraphicsError> {
        self.apply_queue_waits_inner(queue, backend)?;
        self.drain_pending_signals(queue)
    }

    fn apply_queue_waits_inner(
        &mut self,
        queue: GraphicsHandle,
        backend: GraphicsBackendId,
    ) -> Result<(), GraphicsError> {
        let waits = &self
            .queues
            .get(&queue)
            .ok_or(GraphicsError::InvalidQueueHandle)?
            .fence_waits;
        // Check all prerequisites before submitting any command. In
        // particular, do not enqueue a Metal wait whose producer is missing.
        for &(handle, value) in waits {
            let fence = self.fence(handle)?;
            if fence.native.is_some() != (backend == GraphicsBackendId::MetalNative) {
                return Err(GraphicsError::Unsupported(
                    "fence belongs to another backend",
                ));
            }
            if fence.last_signal < value {
                return Err(GraphicsError::FenceTimeout {
                    fence: handle,
                    queue,
                    requested: value,
                    completed: fence.completed_value()?,
                });
            }
        }
        for &(handle, value) in waits {
            let fence = self.fence(handle)?;
            if let Some(native) = &fence.native {
                // Probe the GPU timeline once instead of host-holding the
                // CPU in 10 ms waitUntilSignaledValue slices for up to
                // MAX_FENCE_WAIT. This layer has no guest memory and no
                // scheduler handle, so it cannot pump a lagging producer;
                // returning FenceTimeout leaves `fence_waits` recorded and
                // lets the caller park the guest thread cooperatively
                // (submission holds, the V33/V36 pumps retry).
                let completed = native(FenceOperation::CompletedValue)?;
                Self::check_fence_value(handle, queue, value, completed)?;
                // The value is already on the GPU timeline: encode the wait
                // with a zero budget so the dependency is still recorded on
                // the queue exactly as before, without any host hold.
                let wait_started = Instant::now();
                let completed = native(FenceOperation::QueueWait {
                    value,
                    timeout: Duration::ZERO,
                })?;
                if graphics_wait_trace_enabled() {
                    let elapsed_ms = wait_started.elapsed().as_millis();
                    if elapsed_ms >= GRAPHICS_WAIT_TRACE_MIN_MS {
                        eprintln!(
                            "[wait-trace] loader queue_wait queue={queue:?} fence={handle:?} value={value} completed={completed} elapsed_ms={elapsed_ms}"
                        );
                    }
                }
                Self::check_fence_value(handle, queue, value, completed)?;
            }
        }
        self.queues.get_mut(&queue).unwrap().fence_waits.clear();
        Ok(())
    }
}

#[cfg(test)]
mod wait_promptness_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Regression test: a non-native fence has no independent agent that
    /// could advance it during a host wait, so `wait_for_fence` must
    /// report the timeout promptly instead of host-sleeping the budget
    /// (which stalled every guest thread while queued signal jobs could
    /// not run). Semantics are unchanged — still `FenceTimeout` — only
    /// the pointless sleep is gone.
    #[test]
    fn non_native_wait_for_fence_returns_promptly() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let fence = g.create_fence(device, 0).unwrap();
        assert!(!g.fence_is_native(fence).unwrap());

        let started = Instant::now();
        let result = g.wait_for_fence(fence, 1, Duration::from_secs(1));
        assert!(
            matches!(result, Err(GraphicsError::FenceTimeout { .. })),
            "unreached non-native fence must time out, got {result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "non-native wait host-slept instead of returning promptly: {:?}",
            started.elapsed()
        );

        // A reached value still succeeds immediately.
        g.fence_signal(fence, 2).unwrap();
        assert!(g.wait_for_fence(fence, 2, Duration::from_secs(1)).is_ok());
    }

    /// A queue signal recorded behind an unmet wait is legal queueing:
    /// it must be held in order (not rejected/dropped) and applied once
    /// the producer satisfies the wait.
    #[test]
    fn ordinary_queue_signal_behind_unmet_wait_is_held_then_applied() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let gate = g.create_fence(device, 0).unwrap();
        let out = g.create_fence(device, 0).unwrap();
        g.queue_wait(queue, gate, 3).unwrap();
        g.queue_signal(queue, out, 5).unwrap();
        assert_eq!(g.fence_completed_value(out).unwrap(), 0);
        assert!(g.destroy_fence(out).is_err());
        g.fence_signal(gate, 3).unwrap();
        assert_eq!(g.fence_completed_value(out).unwrap(), 5);
        g.destroy_fence(out).unwrap();
        g.destroy_fence(gate).unwrap();
    }

    /// Present-time drain (MetalWatch `trap-baremetal-valuewait-stall`):
    /// held ordinary signals behind an unmet wait do NOT force-apply at
    /// the frame boundary — a present invents no producer progress, so
    /// both signals stay held in order until the producer really
    /// signals, then apply through the ordinary drain.
    #[test]
    fn present_drain_does_not_force_held_signals_behind_unmet_wait() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let gate = g.create_fence(device, 0).unwrap();
        let out = g.create_fence(device, 0).unwrap();
        let out2 = g.create_fence(device, 0).unwrap();
        let out3 = g.create_fence(device, 0).unwrap();
        g.queue_wait(queue, gate, 3).unwrap();
        g.queue_signal(queue, out, 5).unwrap();
        g.queue_signal(queue, out2, 7).unwrap();
        assert_eq!(g.fence_completed_value(out).unwrap(), 0);
        assert_eq!(g.fence_completed_value(out2).unwrap(), 0);

        // Zero forced: nothing applied, nothing invented, order kept.
        assert_eq!(g.force_drain_pending_signals_at_present(), 0);
        assert_eq!(g.fence_completed_value(out).unwrap(), 0);
        assert_eq!(g.fence_completed_value(out2).unwrap(), 0);
        assert_eq!(g.fence_completed_value(gate).unwrap(), 0);
        assert_eq!(g.queues[&queue].pending_signals.len(), 2);
        assert_eq!(g.queues[&queue].pending_signals.front(), Some(&(out, 5)));
        assert!(g.destroy_fence(out).is_err());

        // A later signal queued behind the same unmet wait is likewise
        // held at present; only the producer's real signal releases
        // the whole held run in submission order.
        g.queue_signal(queue, out3, 9).unwrap();
        assert_eq!(g.force_drain_pending_signals_at_present(), 0);
        assert_eq!(g.fence_completed_value(out3).unwrap(), 0);
        g.fence_signal(gate, 3).unwrap();
        assert_eq!(g.fence_completed_value(out).unwrap(), 5);
        assert_eq!(g.fence_completed_value(out2).unwrap(), 7);
        assert_eq!(g.fence_completed_value(out3).unwrap(), 9);
        assert!(g.queues[&queue].pending_signals.is_empty());
    }

    #[test]
    fn has_pending_fence_work_tracks_held_signals_and_registrations() {
        let mut g = GraphicsContext::new();
        assert!(!g.has_pending_fence_work());
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let gate = g.create_fence(device, 0).unwrap();
        let out = g.create_fence(device, 0).unwrap();
        // A held signal behind an unmet wait is pending fence work: the
        // poll's drain is what would apply it once the wait is met.
        g.queue_wait(queue, gate, 3).unwrap();
        g.queue_signal(queue, out, 5).unwrap();
        assert!(g.has_pending_fence_work());
        g.fence_signal(gate, 3).unwrap();
        assert!(!g.has_pending_fence_work());
        // A fence-event registration is pending until a poll reports it.
        assert!(!g.set_fence_event_on_completion(out, 7, 0x123).unwrap());
        assert!(g.has_pending_fence_work());
        g.fence_signal(out, 7).unwrap();
        assert_eq!(g.poll_ready_fence_events().unwrap(), vec![0x123]);
        assert!(!g.has_pending_fence_work());
    }

    /// The present-time pass still runs the normal drain first: a held
    /// signal whose wait was satisfied on another queue (whose signal
    /// path does not drain this queue) applies normally, not forced.
    #[test]
    fn present_normal_drain_applies_satisfied_held_signal_without_forcing() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let q1 = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let q2 = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let gate = g.create_fence(device, 0).unwrap();
        let out = g.create_fence(device, 0).unwrap();
        g.queue_wait(q2, gate, 3).unwrap();
        g.queue_signal(q2, out, 5).unwrap();
        assert_eq!(g.fence_completed_value(out).unwrap(), 0);
        // Producer signals on q1, whose path does not drain q2.
        g.queue_signal(q1, gate, 3).unwrap();
        assert_eq!(g.fence_completed_value(gate).unwrap(), 3);
        assert_eq!(g.fence_completed_value(out).unwrap(), 0);

        assert_eq!(g.force_drain_pending_signals_at_present(), 0);
        assert_eq!(g.fence_completed_value(out).unwrap(), 5);
    }

    /// BMV #532: a signal queued behind a list that then fails is drained
    /// on the CPU by the pump, and a later `queue_signal` on the failed
    /// queue still pays its signal (in order, after the earlier drained
    /// signal) and wakes its waiter, while returning SubmissionFailed
    /// for the submission itself.
    #[test]
    fn queue_signal_on_failed_queue_pays_on_cpu_then_returns_submission_failed() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let allocator = g
            .create_command_allocator(device, CommandListType::Direct)
            .unwrap();
        let list = g
            .create_command_list(device, allocator, CommandListType::Direct)
            .unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let out = g.create_fence(device, 0).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        g.phoenix_v30_record_write(list, &m, 0x10008, 4, 17)
            .unwrap();
        g.close_command_list(list).unwrap();
        g.phoenix_v33_enqueue(queue, &[list]).unwrap();
        // Queued behind the list; the pump failure drains it (value 5).
        g.queue_signal(queue, out, 5).unwrap();
        // Retarget the write at unmapped memory so apply fails in the pump.
        match &mut g.command_lists.get_mut(&list).unwrap().commands[0] {
            GraphicsCommand::PhoenixV30WriteValue { address, .. } => *address = 0x20000,
            other => panic!("expected write command, got {other:?}"),
        }
        assert!(g.phoenix_v33_pump(&mut m).is_err());
        assert_eq!(g.fence_completed_value(out).unwrap(), 5);
        assert!(g.queues[&queue].phoenix_v33_failed);
        assert!(!g.phoenix_v33_pending(queue));

        // The job queue is now empty, but the queue is still failed: the
        // signal lands on the CPU and wakes its waiter, then the
        // submission returns SubmissionFailed.
        assert!(!g.set_fence_event_on_completion(out, 7, 0x123).unwrap());
        assert!(matches!(
            g.queue_signal(queue, out, 7),
            Err(GraphicsError::SubmissionFailed)
        ));
        assert_eq!(g.fence_completed_value(out).unwrap(), 7);
        assert_eq!(g.poll_ready_fence_events().unwrap(), vec![0x123]);
    }

    /// Native-fence context whose fake backend fails `Signal(5)` while
    /// `fail_five` is set and stores every other signal value as that
    /// fence's completed value (per-fence, via factory's initial
    /// value). Other values (the gate's 3, a later signal's 7) succeed,
    /// so a test can prove a failed front signal blocks neither its own
    /// retry nor — in the forced drain — is overtaken by a later one.
    fn native_context_failing_signal_5() -> (GraphicsContext, Arc<std::sync::atomic::AtomicBool>) {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        let fail_five = Arc::new(AtomicBool::new(false));
        let fail_factory = fail_five.clone();
        let mut g = GraphicsContext::new();
        g.backend_id = GraphicsBackendId::MetalNative;
        g.set_native_fence_factory(move |initial_value| {
            let completed = Arc::new(AtomicU64::new(initial_value));
            let fail_five = fail_factory.clone();
            Ok(Box::new(move |operation| match operation {
                FenceOperation::CompletedValue => Ok(completed.load(Ordering::SeqCst)),
                FenceOperation::Signal(value) => {
                    if value == 5 && fail_five.load(Ordering::SeqCst) {
                        Err(GraphicsError::Unsupported("injected native signal failure"))
                    } else {
                        completed.store(value, Ordering::SeqCst);
                        Ok(value)
                    }
                }
                FenceOperation::QueueWait { .. } | FenceOperation::HostWait { .. } => {
                    Ok(completed.load(Ordering::SeqCst))
                }
            }))
        })
        .unwrap();
        (g, fail_five)
    }

    /// Lost-signal regression (normal drain): a held signal whose native
    /// signal call fails must stay at the front of `pending_signals`
    /// (peek-not-pop) and be delivered by a later drain once the backend
    /// recovers — popping before the call handed the error back with the
    /// signal already gone, freezing every waiter on that value.
    #[test]
    fn drain_pending_signals_retains_signal_on_native_failure_and_delivers_on_retry() {
        let (mut g, fail_five) = native_context_failing_signal_5();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let gate = g.create_fence(device, 0).unwrap();
        let out = g.create_fence(device, 0).unwrap();
        g.queue_wait(queue, gate, 3).unwrap();
        g.queue_signal(queue, out, 5).unwrap();
        assert_eq!(g.queues[&queue].pending_signals.len(), 1);

        // The producer satisfies the wait, but the held signal's native
        // call fails (the CPU-signal drain path swallows the error, as
        // before — retention is what changed).
        fail_five.store(true, std::sync::atomic::Ordering::SeqCst);
        g.fence_signal(gate, 3).unwrap();
        assert_eq!(g.fence_completed_value(out).unwrap(), 0);
        assert_eq!(g.queues[&queue].pending_signals.len(), 1);
        assert_eq!(g.queues[&queue].pending_signals.front(), Some(&(out, 5)));
        // The direct drain reports the failure and still retains it.
        assert!(g.drain_pending_signals(queue).is_err());
        assert_eq!(g.queues[&queue].pending_signals.front(), Some(&(out, 5)));
        assert!(g.destroy_fence(out).is_err());

        // Backend recovers: the retry delivers the retained signal.
        fail_five.store(false, std::sync::atomic::Ordering::SeqCst);
        g.drain_pending_signals(queue).unwrap();
        assert_eq!(g.fence_completed_value(out).unwrap(), 5);
        assert!(g.queues[&queue].pending_signals.is_empty());
        g.destroy_fence(out).unwrap();
        g.destroy_fence(gate).unwrap();
    }

    /// Lost-signal regression (present-time normal drain): with the
    /// wait genuinely satisfied, a native failure retains the front
    /// signal and stops that queue — a later held signal whose native
    /// call would succeed must not overtake it. Once the backend
    /// recovers, the next present delivers both retained signals in
    /// submission order (still zero forced: the wait was satisfied,
    /// so this is the ordinary drain, never a bypass).
    #[test]
    fn present_drain_retains_failed_signal_in_order_and_delivers_on_retry() {
        let (mut g, fail_five) = native_context_failing_signal_5();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let gate = g.create_fence(device, 0).unwrap();
        let out = g.create_fence(device, 0).unwrap();
        let out2 = g.create_fence(device, 0).unwrap();
        g.queue_wait(queue, gate, 3).unwrap();
        g.queue_signal(queue, out, 5).unwrap();
        g.queue_signal(queue, out2, 7).unwrap();
        assert_eq!(g.queues[&queue].pending_signals.len(), 2);

        // Producer really signals the gate; the held run's first
        // native signal (value 5) now fails and must be retained.
        fail_five.store(true, std::sync::atomic::Ordering::SeqCst);
        g.fence_signal(gate, 3).unwrap();
        assert_eq!(g.force_drain_pending_signals_at_present(), 0);
        assert_eq!(g.fence_completed_value(out).unwrap(), 0);
        // Not overtaken: out2's signal would succeed, but it stayed held
        // behind the retained front signal.
        assert_eq!(g.fence_completed_value(out2).unwrap(), 0);
        assert_eq!(g.queues[&queue].pending_signals.len(), 2);
        assert_eq!(g.queues[&queue].pending_signals.front(), Some(&(out, 5)));

        fail_five.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(g.force_drain_pending_signals_at_present(), 0);
        assert_eq!(g.fence_completed_value(out).unwrap(), 5);
        assert_eq!(g.fence_completed_value(out2).unwrap(), 7);
        assert!(g.queues[&queue].pending_signals.is_empty());
    }

    /// The Vulkan reference #641 analogue
    /// (`fence_wait_releases_the_following_signal_without_a_present`):
    /// a producer that advances `last_signal` without going through
    /// `fence_signal`/`queue_signal` — the residual state async
    /// submission collection (`signal_completed`) leaves — must still
    /// release the following held signal when parked guests poll fence
    /// events, with no present.
    #[test]
    fn event_poll_releases_held_signal_after_undrained_producer_advance() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let queue = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let gate = g.create_fence(device, 0).unwrap();
        let out = g.create_fence(device, 0).unwrap();
        g.queue_wait(queue, gate, 3).unwrap();
        g.queue_signal(queue, out, 5).unwrap();
        assert!(!g.set_fence_event_on_completion(out, 5, 0x777).unwrap());

        // Producer advance with no drain trigger.
        g.fences.get_mut(&gate).unwrap().last_signal = 3;
        assert_eq!(g.fence_completed_value(out).unwrap(), 0);

        assert_eq!(g.poll_ready_fence_events().unwrap(), vec![0x777]);
        assert_eq!(g.fence_completed_value(out).unwrap(), 5);
        assert!(g.queues[&queue].pending_signals.is_empty());
        g.destroy_fence(out).unwrap();
        g.destroy_fence(gate).unwrap();
    }

    /// Poll-time registration loss: a transient native `CompletedValue`
    /// query failure used to drop every pending Win32 event registration,
    /// because the list was taken before the `?`. That strands guests that
    /// wait on those events forever. Metal completion is only observable by
    /// querying the shared event
    /// (https://developer.apple.com/documentation/metal/mtlsharedevent),
    /// and a D3D12 event notification is a one-shot registration per
    /// `SetEventOnCompletion`
    /// (https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12fence-seteventoncompletion),
    /// so a dropped registration cannot be recovered by the guest. A failed
    /// registration must be retried, and an event already found ready in
    /// the same poll must not be lost either.
    #[test]
    fn poll_ready_fence_events_keeps_registrations_when_completed_value_fails() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        let fail = Arc::new(AtomicBool::new(false));
        let fail_factory = fail.clone();
        let mut g = GraphicsContext::new();
        g.backend_id = GraphicsBackendId::MetalNative;
        g.set_native_fence_factory(move |initial_value| {
            let completed = Arc::new(AtomicU64::new(initial_value));
            // Only the fence created at 0 fails, so the other fence's
            // event can be found ready in the same errored poll.
            let fail_this_fence = initial_value == 0;
            let fail = fail_factory.clone();
            Ok(Box::new(move |operation| match operation {
                FenceOperation::CompletedValue => {
                    if fail_this_fence && fail.load(Ordering::SeqCst) {
                        Err(GraphicsError::Unsupported(
                            "injected completed value failure",
                        ))
                    } else {
                        Ok(completed.load(Ordering::SeqCst))
                    }
                }
                FenceOperation::Signal(value) => {
                    completed.store(value, Ordering::SeqCst);
                    Ok(value)
                }
                FenceOperation::QueueWait { .. } | FenceOperation::HostWait { .. } => {
                    Ok(completed.load(Ordering::SeqCst))
                }
            }))
        })
        .unwrap();
        let device = g.create_device().unwrap();
        let ready_fence = g.create_fence(device, 100).unwrap();
        let failing_fence = g.create_fence(device, 0).unwrap();
        // Registered first, so the poll finds it ready before reaching the
        // failing fence.
        assert!(!g
            .set_fence_event_on_completion(ready_fence, 150, 0x111)
            .unwrap());
        assert!(!g
            .set_fence_event_on_completion(failing_fence, 5, 0x222)
            .unwrap());
        g.fence_signal(ready_fence, 150).unwrap();

        fail.store(true, Ordering::SeqCst);
        assert!(g.poll_ready_fence_events().is_err());
        // Neither registration was dropped: the ready event was not handed
        // out (the poll errored) and the failed query is retried.
        assert_eq!(g.fence_events.len(), 2);

        fail.store(false, Ordering::SeqCst);
        g.fence_signal(failing_fence, 5).unwrap();
        let mut delivered = g.poll_ready_fence_events().unwrap();
        delivered.sort_unstable();
        assert_eq!(delivered, vec![0x111, 0x222]);
        assert!(g.fence_events.is_empty());
    }

    /// Lifetime: a Win32 event registered on a fence is a live reference.
    /// `destroy_fence` used to `retain` the registration away, so a guest
    /// parked in `WaitForSingleObject` on that event was never signalled,
    /// and a one-shot `SetEventOnCompletion` notification cannot be
    /// re-registered by the guest. The registration must keep the fence
    /// alive (refusal) until it is delivered.
    #[test]
    fn destroy_fence_refuses_while_event_registration_is_pending() {
        let mut g = GraphicsContext::new();
        let device = g.create_device().unwrap();
        let fence = g.create_fence(device, 0).unwrap();
        assert!(!g
            .set_fence_event_on_completion(fence, 1, 0x515)
            .unwrap());

        assert_eq!(
            g.destroy_fence(fence),
            Err(GraphicsError::ResourceLifetimeViolation),
            "a pending event registration must keep the fence alive"
        );
        // Not silently dropped: the registration is still tracked and is
        // delivered once the fence reaches the requested value.
        assert_eq!(g.pending_fence_event_summary().len(), 1);
        g.fence_signal(fence, 1).unwrap();
        assert_eq!(g.poll_ready_fence_events().unwrap(), vec![0x515]);
        assert!(g.fence_events.is_empty());
        g.destroy_fence(fence).unwrap();
    }

    /// Extends the budget-exhaustion scenario (a CPU hold that never sees
    /// the value signal) to the loader boundary: `apply_queue_waits` must
    /// probe the GPU timeline once and report `FenceTimeout` promptly
    /// instead of host-holding for up to `MAX_FENCE_WAIT`, and it must
    /// leave `fence_waits` recorded so the submission can be held and
    /// retried cooperatively rather than losing the dependency.
    #[test]
    fn queue_wait_probe_reports_timeout_without_host_hold_and_keeps_waits() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let queue_wait_calls = Arc::new(AtomicU64::new(0));
        let calls = queue_wait_calls.clone();
        let mut g = GraphicsContext::new();
        g.backend_id = GraphicsBackendId::MetalNative;
        g.set_native_fence_factory(move |initial_value| {
            let completed = Arc::new(AtomicU64::new(initial_value));
            let calls = calls.clone();
            Ok(Box::new(move |operation| match operation {
                FenceOperation::CompletedValue => Ok(completed.load(Ordering::SeqCst)),
                // The CPU timeline advances, but the GPU never catches up.
                FenceOperation::Signal(value) => Ok(value),
                FenceOperation::QueueWait { timeout, .. } => {
                    calls.fetch_add(1, Ordering::SeqCst);
                    // Model the old host hold: it spends its budget in
                    // slices without the value ever signaling. Capped so a
                    // regression fails the promptness assertion quickly
                    // instead of sleeping the full ~1 s.
                    std::thread::sleep(timeout.min(Duration::from_millis(200)));
                    Ok(completed.load(Ordering::SeqCst))
                }
                FenceOperation::HostWait { timeout, .. } => {
                    std::thread::sleep(timeout.min(Duration::from_millis(200)));
                    Ok(completed.load(Ordering::SeqCst))
                }
            }))
        })
        .unwrap();
        let device = g.create_device().unwrap();
        let producer = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let consumer = g
            .create_command_queue(device, CommandListType::Direct)
            .unwrap();
        let gate = g.create_fence(device, 0).unwrap();
        // CPU-side timeline reaches 3, GPU completed value stays 0.
        g.queue_signal(producer, gate, 3).unwrap();
        g.queue_wait(consumer, gate, 3).unwrap();

        let started = Instant::now();
        let result = g.apply_queue_waits(consumer, GraphicsBackendId::MetalNative);
        let elapsed = started.elapsed();
        assert!(
            matches!(
                result,
                Err(GraphicsError::FenceTimeout {
                    requested: 3,
                    completed: 0,
                    ..
                })
            ),
            "unsignaled GPU value must time out, got {result:?}"
        );
        assert!(
            elapsed < Duration::from_millis(50),
            "apply_queue_waits host-held instead of probing: {elapsed:?}"
        );
        assert_eq!(
            queue_wait_calls.load(Ordering::SeqCst),
            0,
            "an incomplete value must not enter the host-holding queue wait"
        );
        assert_eq!(
            g.queues[&consumer].fence_waits,
            vec![(gate, 3)],
            "a timed-out wait must stay recorded for the cooperative retry"
        );
    }
}
