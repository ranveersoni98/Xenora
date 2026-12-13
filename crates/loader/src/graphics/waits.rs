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
        self.fence_events.retain(|entry| entry.fence != fence);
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
        let mut remaining = Vec::with_capacity(self.fence_events.len());
        let now = monotonic_nanos();
        for entry in std::mem::take(&mut self.fence_events) {
            let Some(fence) = self.fences.get_mut(&entry.fence) else {
                continue;
            };
            let completed = fence.completed_value()?;
            if completed >= entry.value {
                fence.completed_ns = Some(now);
                ready.push(entry.event);
            } else {
                remaining.push(entry);
            }
        }
        self.fence_events = remaining;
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
        // This signal may satisfy waits holding signals on OTHER queues;
        // drain them all (best-effort: this signal already succeeded).
        let queues: Vec<GraphicsHandle> = self.queues.keys().copied().collect();
        for other in queues {
            if other != queue {
                let _ = self.drain_pending_signals(other);
            }
        }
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
        }
    }

    /// Present-time forced drain of held ordinary queue signals, mirroring
    /// larp's `queue::release_held_at_present` (`drain_held(false)` then
    /// `drain_held(true)` under one guard): at a present, what a queue still
    /// holds runs now, whatever its fence or memory value — a wait is not
    /// kept across frames.
    ///
    /// Per queue, in handle order: first the normal drain attempt
    /// ([`Self::drain_pending_signals`]), so signals whose waits are
    /// genuinely satisfied apply through the ordinary path; then any
    /// remaining held signals are force-applied in submission order with
    /// their waits considered satisfied by the frame boundary. Returns how
    /// many signals the forced pass applied (a stale value a later signal
    /// already passed is dropped uncounted, as in the normal drain).
    ///
    /// Deliberately narrow: `fence_waits` are not cleared and native queue
    /// waits are not submitted, so later executes and V33/V36 steps still
    /// gate on the producer exactly as before; the Phoenix V33/V36 job
    /// queues are not touched at all. Best-effort like the other present
    /// pumps in that a held signal can never fail the present itself (this
    /// returns a count, not a `Result`), but peek-not-pop: a native signal
    /// error is logged and the entry stays at the front of its queue for
    /// the next present/drain retry instead of being lost, and the rest of
    /// that queue stops there so no later signal overtakes the failed one.
    /// The one deliberate drop is a stale value a later signal already
    /// passed (`value < last_signal`), popped uncounted as in the normal
    /// drain.
    fn force_drain_pending_signals_at_present(&mut self) -> usize {
        enum ForcedOutcome {
            Applied,
            Stale,
            NativeFailed(GraphicsError),
            UnknownFence,
        }
        let mut queues: Vec<GraphicsHandle> = self.queues.keys().copied().collect();
        queues.sort_by_key(|handle| handle.to_u64());
        let mut forced = 0usize;
        for queue in queues {
            let _ = self.drain_pending_signals(queue);
            loop {
                let front = self
                    .queues
                    .get(&queue)
                    .and_then(|q| q.pending_signals.front().copied());
                let Some((fence, value)) = front else {
                    break;
                };
                let outcome = match self.fences.get_mut(&fence) {
                    None => ForcedOutcome::UnknownFence,
                    Some(timeline) => {
                        if value < timeline.last_signal {
                            ForcedOutcome::Stale
                        } else {
                            match timeline
                                .native
                                .as_ref()
                                .map(|native| native(FenceOperation::Signal(value)))
                            {
                                Some(Err(error)) => ForcedOutcome::NativeFailed(error),
                                _ => {
                                    timeline.last_signal = value;
                                    timeline.completed_ns = Some(monotonic_nanos());
                                    ForcedOutcome::Applied
                                }
                            }
                        }
                    }
                };
                match outcome {
                    ForcedOutcome::Applied => {
                        self.queues
                            .get_mut(&queue)
                            .unwrap()
                            .pending_signals
                            .pop_front();
                        forced += 1;
                    }
                    ForcedOutcome::Stale => {
                        self.queues
                            .get_mut(&queue)
                            .unwrap()
                            .pending_signals
                            .pop_front();
                    }
                    ForcedOutcome::NativeFailed(error) => {
                        eprintln!(
                            "[PresentX] forced signal drain: native signal {value} on fence {fence:?} failed: {error:?}; signal retained for retry"
                        );
                        break;
                    }
                    ForcedOutcome::UnknownFence => {
                        eprintln!(
                            "[PresentX] forced signal drain: held signal for unknown fence {fence:?} retained for retry"
                        );
                        break;
                    }
                }
            }
        }
        forced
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
        let started = Instant::now();
        for &(handle, value) in waits {
            let fence = self.fence(handle)?;
            if let Some(native) = &fence.native {
                let timeout = MAX_FENCE_WAIT.saturating_sub(started.elapsed());
                let completed = native(FenceOperation::QueueWait { value, timeout })?;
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

    /// Present-time forced drain (larp `queue::release_held_at_present`):
    /// held ordinary signals behind an unmet wait force-apply in order at
    /// the frame boundary, without inventing producer progress and
    /// without consuming the wait itself — a later signal behind the same
    /// wait is still held until the producer really signals.
    #[test]
    fn present_force_drains_held_signals_behind_unmet_wait() {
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

        assert_eq!(g.force_drain_pending_signals_at_present(), 2);
        assert_eq!(g.fence_completed_value(out).unwrap(), 5);
        assert_eq!(g.fence_completed_value(out2).unwrap(), 7);
        // No producer progress was invented for the wait itself.
        assert_eq!(g.fence_completed_value(gate).unwrap(), 0);
        g.destroy_fence(out).unwrap();
        g.destroy_fence(out2).unwrap();

        // The wait was not consumed: a new signal behind it is held again
        // and applies only when the producer really signals.
        g.queue_signal(queue, out3, 9).unwrap();
        assert_eq!(g.fence_completed_value(out3).unwrap(), 0);
        g.fence_signal(gate, 3).unwrap();
        assert_eq!(g.fence_completed_value(out3).unwrap(), 9);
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
    /// fence's completed value (per-fence, via the factory's initial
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

    /// Lost-signal regression (present-time forced drain): a native
    /// failure logs but retains the front signal and stops that queue —
    /// a later held signal whose native call would succeed must not
    /// overtake it. Once the backend recovers, the next present delivers
    /// both retained signals in submission order.
    #[test]
    fn present_forced_drain_retains_failed_signal_in_order_and_delivers_on_retry() {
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

        fail_five.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(g.force_drain_pending_signals_at_present(), 0);
        assert_eq!(g.fence_completed_value(out).unwrap(), 0);
        // Not overtaken: out2's signal would succeed, but it stayed held
        // behind the retained front signal.
        assert_eq!(g.fence_completed_value(out2).unwrap(), 0);
        assert_eq!(g.queues[&queue].pending_signals.len(), 2);
        assert_eq!(g.queues[&queue].pending_signals.front(), Some(&(out, 5)));

        fail_five.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(g.force_drain_pending_signals_at_present(), 2);
        assert_eq!(g.fence_completed_value(out).unwrap(), 5);
        assert_eq!(g.fence_completed_value(out2).unwrap(), 7);
        assert!(g.queues[&queue].pending_signals.is_empty());
    }

    /// Vodka#641 analogue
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
}
