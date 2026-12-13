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

struct EventCommand(
    Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    std::sync::Arc<CompletionSignal>,
);

/// One-shot completion rendezvous for a single [`MetalRenderFence::finish`]
/// wait. The Metal completion handler holds only a weak reference, so after a
/// timeout the handler that Metal may still invoke owns nothing and upgrades
/// to `None`.
struct CompletionSignal {
    completed: Mutex<bool>,
    condvar: std::sync::Condvar,
}

impl CompletionSignal {
    fn new() -> Self {
        Self {
            completed: Mutex::new(false),
            condvar: std::sync::Condvar::new(),
        }
    }

    fn lock_completed(&self) -> std::sync::MutexGuard<'_, bool> {
        self.completed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mark_completed(&self) {
        let mut completed = self.lock_completed();
        *completed = true;
        drop(completed);
        self.condvar.notify_all();
    }
}

// SAFETY: As with the compute submission table, committed Metal command
// buffers move between threads under exclusive access. We only query status
// and release the retained command under the pending-signal mutex.
unsafe impl Send for EventCommand {}

/// Slice for one CPU hold of a queue-wait value on the render fence.
/// Mirrors the timeline scheduler's 10 ms dependency poll.
const QUEUE_WAIT_POLL_MS: u64 = 10;

/// Outcome of a CPU-held queue wait that did not fail.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum QueueWaitHoldOutcome {
    /// The shared event reached the waited value on the CPU.
    Signaled,
    /// The caller's budget expired before the value signaled. Nothing
    /// was encoded, so the caller may retry the wait.
    BudgetExhausted,
}

/// Hold one render-fence value on the CPU until it signals or the
/// caller's budget expires. Each round checks the blocker for the
/// still-unsatisfied value, then the budget, then waits one slice on
/// the event (which returns early when it signals). Already-signaled
/// values return without waiting.
fn hold_queue_wait_on_cpu<F, W, B, E>(
    value: u64,
    signaled_of: F,
    wait_slice: W,
    check_blocker: B,
    budget_exhausted: E,
) -> Result<QueueWaitHoldOutcome, MetalError>
where
    F: Fn() -> u64,
    W: Fn(),
    B: Fn() -> Result<(), MetalError>,
    E: Fn() -> bool,
{
    while signaled_of() < value {
        check_blocker()?;
        if budget_exhausted() {
            return Ok(QueueWaitHoldOutcome::BudgetExhausted);
        }
        wait_slice();
    }
    Ok(QueueWaitHoldOutcome::Signaled)
}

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
    ///
    /// An unsignaled value is first held on the CPU in short slices
    /// within the caller's `timeout` budget: no command buffer exists
    /// while the producer is in flight, so a producer delayed past
    /// Metal's ~5 s GPU event-wait window cannot fail a committed wait
    /// buffer. Budget exhaustion before the signal is a retryable error
    /// and leaves the fence usable (nothing was encoded, so there is no
    /// failed buffer to retire). Once the value is signaled, the encoded
    /// wait below is already satisfied and takes the previous path
    /// unchanged.
    pub fn queue_wait(&self, value: u64, timeout: Duration) -> Result<u64, MetalError> {
        {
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
        }
        let deadline = Instant::now().checked_add(timeout);
        let outcome = hold_queue_wait_on_cpu(
            value,
            || self.event.signaledValue(),
            || {
                let slice_ms = match deadline {
                    Some(deadline) => u64::try_from(
                        deadline
                            .saturating_duration_since(Instant::now())
                            .as_millis(),
                    )
                    .unwrap_or(0)
                    .min(QUEUE_WAIT_POLL_MS)
                    .max(1),
                    None => QUEUE_WAIT_POLL_MS,
                };
                self.event.waitUntilSignaledValue_timeoutMS(value, slice_ms);
            },
            || self.check_queue_wait_blocker(value),
            || deadline.is_some_and(|deadline| Instant::now() >= deadline),
        )?;
        if outcome == QueueWaitHoldOutcome::BudgetExhausted {
            return Err(MetalError::new(
                "render fence",
                "queue wait budget exhausted",
            ));
        }
        autoreleasepool(|_| {
            let mut state = self.state()?;
            Self::retire_signal(&mut state)?;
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

    /// Fail a CPU-held queue wait whose producer can never signal: its
    /// signal command completed with an error, or the fence was retired
    /// by an earlier failed wait. The signaled value is re-checked
    /// first because the producer may signal between the caller's check
    /// and this one. A still-running producer is not a blocker; its
    /// command buffer is already committed, so its GPU progress needs
    /// no fence lock while the caller waits.
    fn check_queue_wait_blocker(&self, value: u64) -> Result<(), MetalError> {
        if self.event.signaledValue() >= value {
            return Ok(());
        }
        let mut state = self.state()?;
        Self::retire_signal(&mut state).map_err(|error| {
            MetalError::new(
                "render fence",
                format!(
                    "producer for queue wait value {value} failed: {}: {}",
                    error.operation, error.detail
                ),
            )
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
        let command = queue
            .commandBuffer()
            .ok_or_else(|| MetalError::new("render fence commandBuffer", "allocation failed"))?;
        let signal = std::sync::Arc::new(CompletionSignal::new());
        let handler_signal = std::sync::Arc::downgrade(&signal);
        let handler =
            block2::RcBlock::new(move |_: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                if let Some(signal) = handler_signal.upgrade() {
                    signal.mark_completed();
                }
            });
        // SAFETY: Metal copies this block before commit. Its weak reference
        // cannot keep a retired command alive. All retries wait on the same
        // one-shot signal, including if completion precedes the first wait.
        unsafe { command.addCompletedHandler(block2::RcBlock::as_ptr(&handler)) };
        Ok(EventCommand(command, signal))
    }

    fn finish(command: &EventCommand, timeout: Duration) -> Result<(), MetalError> {
        let started = Instant::now();
        let signal = &command.1;
        let status = command.0.status();
        if super::is_terminal(status) {
            return check_command_status(&command.0, status);
        }

        let mut completed = signal.lock_completed();
        loop {
            if *completed {
                break;
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                drop(completed);
                let status = command.0.status();
                if super::is_terminal(status) {
                    return check_command_status(&command.0, status);
                }
                return Err(MetalError::new(
                    "render fence",
                    "event command deadline exceeded",
                ));
            }
            let (guard, _) = signal
                .condvar
                .wait_timeout(completed, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            completed = guard;
        }
        drop(completed);
        // Identical post-wake status check as the former poll loop:
        // `check_command_status` accepts only `Completed` and otherwise
        // surfaces the command-buffer error.
        let status = command.0.status();
        check_command_status(&command.0, status)
    }
}

#[cfg(test)]
mod queue_wait_hold_tests {
    use std::cell::Cell;

    use super::{QUEUE_WAIT_POLL_MS, QueueWaitHoldOutcome, hold_queue_wait_on_cpu};

    #[test]
    fn queue_wait_hold_fast_path_when_already_signaled() {
        // Boundary included: signaled == waited is satisfied, and the
        // hold must not wait, consult the blocker, or spend budget.
        let waits_taken = Cell::new(0_u64);
        let outcome = hold_queue_wait_on_cpu(
            4,
            || 4,
            || waits_taken.set(waits_taken.get() + 1),
            || {
                Err(super::super::MetalError::new(
                    "render fence",
                    "must not be consulted",
                ))
            },
            || true,
        )
        .expect("signaled value holds for zero slices");
        assert_eq!(outcome, QueueWaitHoldOutcome::Signaled);
        assert_eq!(waits_taken.get(), 0, "fast path must not wait at all");
    }

    #[test]
    fn queue_wait_hold_releases_after_delay_beyond_gpu_event_window() {
        // Simulation only: each slice stands for one real 10 ms poll, and
        // the producer signals after 501 slices (~5.01 s of polling) --
        // past the window in which an encoded GPU event wait would have
        // timed out the wait buffer. Because the hold runs before any
        // buffer is encoded, encoding is reached with the value already
        // signaled.
        let signaled = Cell::new(0_u64);
        let slices = Cell::new(0_u64);
        let outcome = hold_queue_wait_on_cpu(
            4,
            || signaled.get(),
            || {
                let elapsed = slices.get() + 1;
                slices.set(elapsed);
                if elapsed * QUEUE_WAIT_POLL_MS > 5_000 {
                    signaled.set(4);
                }
            },
            || Ok(()),
            || false,
        )
        .expect("long-delayed producer releases the CPU hold");
        assert_eq!(outcome, QueueWaitHoldOutcome::Signaled);
        assert!(
            slices.get() * QUEUE_WAIT_POLL_MS > 5_000,
            "hold released before the simulated long delay elapsed"
        );
        assert_eq!(signaled.get(), 4);
    }

    #[test]
    fn queue_wait_hold_reports_budget_exhaustion_without_signaling() {
        let slices = Cell::new(0_u64);
        let budget_checks = Cell::new(0_u64);
        let outcome = hold_queue_wait_on_cpu(
            9,
            || 0,
            || slices.set(slices.get() + 1),
            || Ok(()),
            || {
                let check = budget_checks.get() + 1;
                budget_checks.set(check);
                check > 3
            },
        )
        .expect("budget exhaustion is an outcome, not a failure");
        assert_eq!(outcome, QueueWaitHoldOutcome::BudgetExhausted);
        // Three slices ran; the fourth budget check stopped the hold
        // before a fourth slice.
        assert_eq!(slices.get(), 3);
    }

    #[test]
    fn queue_wait_hold_stops_when_producer_can_never_signal() {
        let slices = Cell::new(0_u64);
        let checks = Cell::new(0_u64);
        let error = hold_queue_wait_on_cpu(
            2,
            || 0,
            || slices.set(slices.get() + 1),
            || {
                let check = checks.get() + 1;
                checks.set(check);
                if check == 1 {
                    Ok(())
                } else {
                    Err(super::super::MetalError::new(
                        "render fence",
                        "producer failed",
                    ))
                }
            },
            || false,
        )
        .expect_err("failed producer must stop the CPU hold");
        assert_eq!(error.operation, "render fence");
        assert_eq!(slices.get(), 1, "hold must not wait again after failure");
    }
}
