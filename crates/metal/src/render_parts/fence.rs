/// A GPU timeline on the render device. Signal commands use the render
/// context's queue; queue waits use a separate Metal command queue.
pub struct MetalRenderFence {
    event: Retained<ProtocolObject<dyn MTLSharedEvent>>,
    signal_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    wait_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    state: Mutex<RenderFenceState>,
}

struct RenderFenceState {
    pending_signal: Option<EventCommand>,
    enqueued_value: u64,
    failed: bool,
}

struct EventCommand(Retained<ProtocolObject<dyn MTLCommandBuffer>>);

// SAFETY: As with the compute submission table, committed Metal command
// buffers move between threads under exclusive access. We only query status
// and release the retained command under the pending-signal mutex.
unsafe impl Send for EventCommand {}

impl MetalRenderFence {
    /// Schedule an update after already-committed work on the render queue.
    /// At most one signal per fence remains in flight.
    pub fn signal(&self, value: u64) -> Result<u64, MetalError> {
        autoreleasepool(|_| {
            let mut state = self.state()?;
            if value < state.enqueued_value || value == u64::MAX {
                return Err(MetalError::new(
                    "render fence signal",
                    "reserved or decreasing value",
                ));
            }
            if let Some(previous) = state.pending_signal.as_ref() {
                Self::finish(previous, Duration::from_secs(1))?;
            }
            let command = Self::event_command(&self.signal_queue)?;
            command
                .0
                .encodeSignalEvent_value((*self.event).as_ref(), value);
            command.0.commit();
            state.pending_signal = Some(command);
            state.enqueued_value = value;
            Ok(self.event.signaledValue())
        })
    }

    /// Read the completed shared-event value and surface a failed command.
    pub fn completed_value(&self) -> Result<u64, MetalError> {
        autoreleasepool(|_| {
            let mut state = self.state()?;
            Self::retire_signal(&mut state)?;
            Ok(self.event.signaledValue())
        })
    }

    /// Wait on the host without enqueueing any GPU work.
    pub fn host_wait(&self, value: u64, timeout: Duration) -> Result<u64, MetalError> {
        let completed = self.completed_value()?;
        if completed < value {
            // Round down: a sub-millisecond budget is a poll.
            let millis = u64::try_from(timeout.min(Duration::from_secs(1)).as_millis()).unwrap();
            if millis != 0 {
                self.event.waitUntilSignaledValue_timeoutMS(value, millis);
            }
        }
        self.completed_value()
    }

    /// Encode a wait on another Metal queue once a producer has been
    /// committed. The wait value is a signal the producer scheduled with
    /// [`Self::signal`]. A value that was never enqueued is refused rather
    /// than treated as complete, because the event will not reach it on its
    /// own.
    pub fn queue_wait(&self, value: u64, timeout: Duration) -> Result<u64, MetalError> {
        autoreleasepool(|_| {
            let mut state = self.state()?;
            Self::retire_signal(&mut state)?;
            if value > state.enqueued_value {
                return Err(MetalError::new(
                    "render fence",
                    "producer value has not been enqueued",
                ));
            }
            // An already-reached value is complete even with a zero budget.
            let completed = self.event.signaledValue();
            if completed >= value {
                return Ok(completed);
            }
            if timeout.is_zero() {
                return Err(MetalError::new(
                    "render fence",
                    "queue wait budget exhausted",
                ));
            }
            let command = Self::event_command(&self.wait_queue)?;
            command
                .0
                .encodeWaitForEvent_value((*self.event).as_ref(), value);
            command.0.commit();
            if let Err(error) = Self::finish(&command, timeout.min(Duration::from_secs(1))) {
                // Retire this fence permanently and release the wait buffer
                // even if the producer failed. The sentinel is never returned
                // by completed_value, and no dependent draw is submitted.
                state.failed = true;
                self.event.setSignaledValue(u64::MAX);
                return Err(error);
            }
            Self::retire_signal(&mut state)?;
            Ok(self.event.signaledValue())
        })
    }

    fn state(&self) -> Result<std::sync::MutexGuard<'_, RenderFenceState>, MetalError> {
        let state = self
            .state
            .lock()
            .map_err(|_| MetalError::new("render fence", "state poisoned"))?;
        if state.failed {
            return Err(MetalError::new(
                "render fence",
                "previous queue wait failed",
            ));
        }
        Ok(state)
    }

    fn retire_signal(state: &mut RenderFenceState) -> Result<(), MetalError> {
        if let Some(command) = state.pending_signal.as_ref() {
            let status = command.0.status();
            if super::is_terminal(status) {
                check_command_status(&command.0, status)?;
                state.pending_signal = None;
            }
        }
        Ok(())
    }

    fn event_command(
        queue: &ProtocolObject<dyn MTLCommandQueue>,
    ) -> Result<EventCommand, MetalError> {
        queue
            .commandBuffer()
            .map(EventCommand)
            .ok_or_else(|| MetalError::new("render fence commandBuffer", "allocation failed"))
    }

    fn finish(command: &EventCommand, timeout: Duration) -> Result<(), MetalError> {
        let started = Instant::now();
        loop {
            let status = command.0.status();
            if super::is_terminal(status) {
                return check_command_status(&command.0, status);
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(MetalError::new(
                    "render fence",
                    "event command deadline exceeded",
                ));
            }
            std::thread::sleep(remaining.min(Duration::from_micros(250)));
        }
    }
}
