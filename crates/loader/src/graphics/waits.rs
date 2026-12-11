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

    /// Block the host for at most the caller's budget (up to one second).
    /// Zero is a poll. Times beyond the bound are explicitly unsupported.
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
            return Self::check_fence_value(
                fence_handle,
                GraphicsHandle::NULL,
                value,
                completed,
            );
        }
        let reached = match &fence.native {
            Some(native) => native(FenceOperation::HostWait { value, timeout })?,
            None => {
                // No other thread can submit work to this context during a
                // host wait in the deterministic reference implementation.
                std::thread::sleep(timeout);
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
        if self.phoenix_v36_pending(queue){
            let q=self.queues.get_mut(&queue).unwrap();
            if q.phoenix_v36_failed{return Err(GraphicsError::SubmissionFailed);}
            if q.phoenix_v36_jobs.len()>=4096{return Err(GraphicsError::FenceLimitExceeded);}
            q.phoenix_v36_jobs.push_back(PhoenixV36Job::Wait{fence,value});return Ok(());
        }
        if self.phoenix_v33_pending(queue){
            let q=self.queues.get_mut(&queue).unwrap();
            if q.phoenix_v33_failed{return Err(GraphicsError::SubmissionFailed);}
            if q.phoenix_v33_jobs.len()>=4096{return Err(GraphicsError::FenceLimitExceeded);}
            q.phoenix_v33_jobs.push_back(PhoenixV33Job::Wait{fence,value});return Ok(());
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
        // A signal behind a suspended V36 list is queued, so the fence must
        // not complete before the list's draws and writes have retired.
        if self.phoenix_v36_pending(queue){
            let q=self.queues.get_mut(&queue).unwrap();
            if q.phoenix_v36_failed{return Err(GraphicsError::SubmissionFailed);}
            if q.phoenix_v36_jobs.len()>=4096{return Err(GraphicsError::FenceLimitExceeded);}
            if q.phoenix_v36_jobs.iter().any(|j|matches!(j,PhoenixV36Job::Signal{fence:f,value:v} if *f==fence && *v>value)){return Err(GraphicsError::Unsupported("V36 decreasing queued fence signal"));}
            q.phoenix_v36_jobs.push_back(PhoenixV36Job::Signal{fence,value});return Ok(());
        }
        if self.phoenix_v33_pending(queue){
            let q=self.queues.get_mut(&queue).unwrap();
            if q.phoenix_v33_failed{return Err(GraphicsError::SubmissionFailed);}
            if q.phoenix_v33_jobs.len()>=4096{return Err(GraphicsError::FenceLimitExceeded);}
            if q.phoenix_v33_jobs.iter().any(|j|matches!(j,PhoenixV33Job::Signal{fence:f,value:v} if *f==fence && *v>value)){return Err(GraphicsError::Unsupported("V33 decreasing queued fence signal"));}
            q.phoenix_v33_jobs.push_back(PhoenixV33Job::Signal{fence,value});return Ok(());
        }
        self.apply_queue_waits(queue, self.backend_id)?;
        let timeline = self.fences.get_mut(&fence).unwrap();
        if let Some(native) = &timeline.native {
            native(FenceOperation::Signal(value))?;
        }
        timeline.last_signal = value;
        timeline.completed_ns = Some(monotonic_nanos());
        Ok(())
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
