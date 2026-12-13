// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded cross-queue GPU timelines built from Metal shared events.
//!
//! The scheduler is deliberately small: it orders trusted command encoding
//! already validated by callers; it does not interpret guest commands and it
//! is not a benchmark or display-timing claim.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_metal::{MTLCommandBuffer, MTLCommandQueue, MTLDevice, MTLSharedEvent};

use crate::compute::{MetalError, NativeCompute, check_command_status, is_terminal};

/// Maximum number of event dependencies accepted for one command buffer.
pub const MAX_TIMELINE_DEPENDENCIES: usize = 8;
/// Maximum number of committed timeline command buffers not yet complete.
pub const MAX_TIMELINE_IN_FLIGHT: usize = 16;
const TIMELINE_WAIT_LIMIT: Duration = Duration::from_secs(1);
/// Slice for one CPU dependency wait. The wait repeats until the producer
/// signals, so its length bounds failure-detection latency, not total wait.
const DEPENDENCY_POLL_MS: u64 = 10;

static SCHEDULER_IDS: AtomicU64 = AtomicU64::new(1);

/// A named timeline queue. The labels describe the caller's intended work;
/// dependencies, values and accounting are enforced identically for each.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum MetalTimelineQueue {
    Compute,
    Render,
    Copy,
}

/// A dependency on a value already submitted to this scheduler. Values are
/// per-queue, monotonically increasing and start at one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MetalTimelineDependency {
    scheduler: u64,
    queue: MetalTimelineQueue,
    value: u64,
}

impl MetalTimelineDependency {
    /// Queue whose event must reach the value.
    pub fn queue(&self) -> MetalTimelineQueue {
        self.queue
    }

    /// Monotonic value on that queue.
    pub fn value(&self) -> u64 {
        self.value
    }
}

/// Correctness-gated timing for one completed command buffer. The GPU span is
/// absent when Metal does not publish usable timestamps; it is a hook for
/// controlled benchmarks, not itself a benchmark result.
#[derive(Clone, Copy, Debug)]
pub struct MetalTimelineCompletion {
    pub queue: MetalTimelineQueue,
    pub value: u64,
    pub gpu_seconds: Option<f64>,
    pub host_seconds: f64,
    pub wait_seconds: f64,
}

struct TimelineEntry {
    command: Option<Retained<ProtocolObject<dyn MTLCommandBuffer>>>,
    result: Option<Result<MetalTimelineCompletion, MetalError>>,
    queue: MetalTimelineQueue,
    value: u64,
    submitted_at: Instant,
    pending: bool,
    abandoned: bool,
}

// SAFETY: Metal command buffers may be queried and released on a thread other
// than the committing thread when access is synchronized. Every access to an
// entry is under the scheduler mutex or after ownership was consumed by wait.
unsafe impl Send for TimelineEntry {}

#[derive(Default)]
struct TimelineState {
    next_submission: u64,
    next_values: [u64; 3],
    entries: BTreeMap<u64, TimelineEntry>,
}

impl TimelineState {
    fn in_flight(&self) -> usize {
        self.entries.values().filter(|entry| entry.pending).count()
    }
}

/// A bounded scheduler with one shared-event timeline per named queue.
///
/// Every successful submission first waits for the previous value on its own
/// queue and for the caller's waits, then runs trusted commands and signals a
/// monotonic value on the selected queue timeline.
/// At most [`MAX_TIMELINE_IN_FLIGHT`] committed buffers may be incomplete.
pub struct MetalTimeline {
    scheduler: u64,
    compute_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    render_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    copy_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    compute_event: Retained<ProtocolObject<dyn MTLSharedEvent>>,
    render_event: Retained<ProtocolObject<dyn MTLSharedEvent>>,
    copy_event: Retained<ProtocolObject<dyn MTLSharedEvent>>,
    compute_order: Mutex<()>,
    render_order: Mutex<()>,
    copy_order: Mutex<()>,
    state: Mutex<TimelineState>,
}

// SAFETY: MTLDevice-created queues and shared events are documented as objects
// usable across threads; mutable scheduler bookkeeping is inside a mutex. User
// command encoding happens only inside the submission call that owns the local
// command buffer. This implementation exposes no unsynchronized mutable state.
unsafe impl Send for MetalTimeline {}
// SAFETY: See the Send implementation. Immutable Metal objects are shared only
// through synchronized scheduler methods.
unsafe impl Sync for MetalTimeline {}

impl NativeCompute {
    /// Create independent compute, render and copy timelines on this device.
    ///
    /// The queues are separate from the compute context's submission queue, so
    /// tests and later graphics backends can encode true cross-queue producer
    /// and consumer dependencies rather than ordering everything on one queue.
    pub fn new_timeline_scheduler(&self) -> Result<MetalTimeline, MetalError> {
        autoreleasepool(|_| {
            let scheduler = SCHEDULER_IDS.fetch_add(1, Ordering::Relaxed);
            if scheduler == u64::MAX {
                return Err(MetalError::new("timeline", "scheduler ids exhausted"));
            }
            let mut events = Vec::new();
            for operation in ["compute", "render", "copy"] {
                let event = self.device().newSharedEvent().ok_or_else(|| {
                    MetalError::new(
                        "newSharedEvent",
                        format!("{operation} timeline unavailable"),
                    )
                })?;
                events.push(event);
            }
            let mut queues = Vec::new();
            for operation in ["compute", "render", "copy"] {
                queues.push(self.device().newCommandQueue().ok_or_else(|| {
                    MetalError::new("newCommandQueue", format!("{operation} queue unavailable"))
                })?);
            }
            let mut events = events.into_iter();
            let mut queues = queues.into_iter();
            Ok(MetalTimeline {
                scheduler,
                compute_event: events.next().expect("three events"),
                render_event: events.next().expect("three events"),
                copy_event: events.next().expect("three events"),
                compute_queue: queues.next().expect("three queues"),
                render_queue: queues.next().expect("three queues"),
                copy_queue: queues.next().expect("three queues"),
                compute_order: Mutex::default(),
                render_order: Mutex::default(),
                copy_order: Mutex::default(),
                state: Mutex::default(),
            })
        })
    }
}

impl MetalTimeline {
    /// Submit one trusted command buffer on `queue` after all `waits` complete.
    ///
    /// `encode` is called exactly once before commit. It must create and end
    /// any command encoders it needs and must not commit the command buffer.
    /// The scheduler uses a normal retained-reference Metal command buffer.
    /// Dependencies copied from another scheduler, reserved values, too many
    /// dependencies and a full in-flight table are explicit errors.
    ///
    /// Cross-queue dependencies are observed on the CPU before anything is
    /// encoded: while a producer value is unsignaled this call waits in short
    /// slices instead of encoding a GPU event wait, so a producer delayed
    /// past Metal's event-wait timeout window cannot fail this command
    /// buffer (and, through its signal, every buffer chained behind it).
    /// Already-signaled dependencies take the previous path unchanged. The
    /// wait ends early only when the producer has terminally failed or is no
    /// longer tracked without signaling, which is an explicit error rather
    /// than a hang. The same-queue predecessor wait stays GPU-encoded: the
    /// predecessor is committed ahead on the same FIFO queue, and CPU-holding
    /// it would serialize every pipelined submission.
    pub fn submit<F>(
        &self,
        queue: MetalTimelineQueue,
        waits: &[MetalTimelineDependency],
        encode: F,
    ) -> Result<MetalTimelineSubmission<'_>, MetalError>
    where
        F: FnOnce(&ProtocolObject<dyn MTLCommandBuffer>) -> Result<(), MetalError>,
    {
        validate_timeline_dependencies(self.scheduler, waits)?;
        // Hold unsatisfied cross-queue dependencies on the CPU before taking
        // the ordering mutex or reserving a value. Producer completion needs
        // no scheduler lock (the producer buffer is already committed), and a
        // dependency can only name an already-returned submission, so this
        // wait cannot form a cycle. Signaled values are monotonic, so a
        // dependency observed satisfied here stays satisfied at encode time.
        self.wait_for_dependencies_on_cpu(waits)?;

        // Hold the selected queue's ordering mutex until commit. Values are
        // scalar and monotonic, so same-queue reservation order must also be
        // commit order; otherwise a later signal could incorrectly satisfy a
        // wait for an earlier, still-incomplete command buffer. Encoding for
        // different queues remains concurrent. Do not reenter submit for the
        // same queue from inside an encode closure.
        let _order = self
            .order_lock(queue)
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        autoreleasepool(|_| {
            let (id, value) = {
                let mut state = self.state();
                self.retire_locked(&mut state);
                if state.in_flight() >= MAX_TIMELINE_IN_FLIGHT {
                    return Err(MetalError::new(
                        "timeline in-flight limit",
                        format!("at most {MAX_TIMELINE_IN_FLIGHT} commands may be in flight"),
                    ));
                }
                let id = state.next_submission;
                state.next_submission = id
                    .checked_add(1)
                    .ok_or_else(|| MetalError::new("timeline", "submission ids exhausted"))?;
                let slot = queue_slot(queue);
                let value = state.next_values[slot]
                    .checked_add(1)
                    .ok_or_else(|| MetalError::new("timeline", "timeline values exhausted"))?;
                if value == u64::MAX {
                    return Err(MetalError::new("timeline", "reserved timeline value"));
                }
                state.next_values[slot] = value;
                state.entries.insert(
                    id,
                    TimelineEntry {
                        command: None,
                        result: None,
                        queue,
                        value,
                        submitted_at: Instant::now(),
                        pending: true,
                        abandoned: false,
                    },
                );
                (id, value)
            };

            let result = catch_unwind(AssertUnwindSafe(|| {
                self.encode_submission(queue, waits, value, encode)
            }));
            let result = match result {
                Ok(result) => result,
                Err(payload) => {
                    self.state().entries.remove(&id);
                    resume_unwind(payload);
                }
            };
            let mut state = self.state();
            let entry = state.entries.get_mut(&id).expect("reserved submission");
            match result {
                Ok(command) => {
                    entry.command = Some(command);
                    entry
                        .command
                        .as_ref()
                        .expect("command just installed")
                        .commit();
                    drop(state);
                    Ok(MetalTimelineSubmission {
                        scheduler: self,
                        id,
                        queue,
                        value,
                        collected: Cell::new(false),
                    })
                }
                Err(error) => {
                    state.entries.remove(&id);
                    Err(error)
                }
            }
        })
    }

    /// Completed value currently visible on a queue's shared event.
    pub fn completed_value(&self, queue: MetalTimelineQueue) -> u64 {
        let mut state = self.state();
        self.retire_locked(&mut state);
        drop(state);
        self.event(queue).signaledValue()
    }

    /// Number of committed or reserved command buffers not known complete.
    pub fn in_flight(&self) -> usize {
        self.state().in_flight()
    }

    /// Number of entries still owned by the scheduler, including completed
    /// results waiting for collection.
    pub fn tracked(&self) -> usize {
        self.state().entries.len()
    }

    /// Wait up to one second for the submission and return its timing hook.
    /// This consuming form is the common terminal case; use
    /// [`Self::wait_timeout`] when a caller needs retryable deadline control.
    pub fn wait(
        &self,
        submission: MetalTimelineSubmission<'_>,
    ) -> Result<MetalTimelineCompletion, MetalError> {
        self.wait_timeout(&submission, TIMELINE_WAIT_LIMIT)
    }

    /// Wait with an explicit retryable budget, capped at one second so callers
    /// cannot hide a dead dependency graph behind an unbounded host sleep. A
    /// timeout leaves the token valid and retryable. A completed result is
    /// collected exactly once.
    pub fn wait_timeout(
        &self,
        submission: &MetalTimelineSubmission<'_>,
        timeout: Duration,
    ) -> Result<MetalTimelineCompletion, MetalError> {
        if !std::ptr::eq(self, submission.scheduler) {
            return Err(MetalError::new(
                "timeline submission",
                "token belongs to another scheduler",
            ));
        }
        if submission.collected.get() {
            return Err(MetalError::new(
                "timeline submission",
                "result has already been collected",
            ));
        }
        match self.collect(submission.id, submission.queue, submission.value, timeout)? {
            Some(result) => {
                submission.collected.set(true);
                Ok(result)
            }
            None => Err(MetalError::new(
                "timeline wait",
                format!(
                    "submission did not complete within {:?}",
                    timeout.min(TIMELINE_WAIT_LIMIT)
                ),
            )),
        }
    }

    /// Wait for the detached submission `ticket` for at most `timeout`,
    /// capped at one second. `Ok(None)` leaves it pending; a completed result
    /// is returned exactly once.
    pub fn wait_ticket(
        &self,
        ticket: &MetalTimelineTicket,
        timeout: Duration,
    ) -> Result<Option<MetalTimelineCompletion>, MetalError> {
        if ticket.scheduler != self.scheduler {
            return Err(MetalError::new(
                "timeline submission",
                "ticket belongs to another scheduler",
            ));
        }
        self.collect(ticket.id, ticket.queue, ticket.value, timeout)
    }

    /// Give up a detached submission: its entry is released once complete.
    pub fn abandon(&self, ticket: MetalTimelineTicket) {
        if ticket.scheduler == self.scheduler {
            self.release(ticket.id);
        }
    }

    fn release(&self, id: u64) {
        let mut state = self.state();
        if let Some(entry) = state.entries.get_mut(&id) {
            if entry.result.is_some() {
                state.entries.remove(&id);
            } else {
                entry.abandoned = true;
            }
        }
    }

    /// Collect the result of entry `id`, waiting up to `timeout`.
    fn collect(
        &self,
        id: u64,
        queue: MetalTimelineQueue,
        value: u64,
        timeout: Duration,
    ) -> Result<Option<MetalTimelineCompletion>, MetalError> {
        let budget = timeout.min(TIMELINE_WAIT_LIMIT);
        let started = Instant::now();
        loop {
            {
                let mut state = self.state();
                self.retire_locked(&mut state);
                let Some(entry) = state.entries.get(&id) else {
                    return Err(MetalError::new(
                        "timeline submission",
                        "result has already been collected",
                    ));
                };
                if entry.result.is_some() {
                    let mut entry = state.entries.remove(&id).expect("entry checked above");
                    let mut result = entry.result.take().expect("result checked above")?;
                    result.wait_seconds = started.elapsed().as_secs_f64();
                    return Ok(Some(result));
                }
            }
            if started.elapsed() >= budget {
                return Ok(None);
            }
            let remaining = budget.saturating_sub(started.elapsed());
            let millis = u64::try_from(remaining.max(Duration::from_millis(1)).as_millis())
                .unwrap_or(1)
                .min(10);
            self.event(queue)
                .waitUntilSignaledValue_timeoutMS(value, millis);
        }
    }

    /// Wait on the CPU until every dependency's shared event has signaled.
    /// No command buffer exists yet, so no GPU event wait ages during a long
    /// producer delay. Already-signaled dependencies return immediately.
    fn wait_for_dependencies_on_cpu(
        &self,
        waits: &[MetalTimelineDependency],
    ) -> Result<(), MetalError> {
        hold_dependencies_on_cpu(
            waits,
            |queue| self.event(queue).signaledValue(),
            |wait| {
                self.event(wait.queue)
                    .waitUntilSignaledValue_timeoutMS(wait.value, DEPENDENCY_POLL_MS);
            },
            |wait| self.check_dependency_blocker(wait),
        )
    }

    /// Fail a CPU-held wait whose producer can never signal: it completed
    /// with an error, or was retired after collection without its value ever
    /// being signaled. A still-pending producer (its command retained in its
    /// entry until terminal) is not a blocker, and neither is a completed
    /// producer whose signal has not been observed yet. The signaled value
    /// is re-checked first because a producer may complete and be collected
    /// between the caller's check and this one.
    fn check_dependency_blocker(&self, wait: &MetalTimelineDependency) -> Result<(), MetalError> {
        if self.event(wait.queue).signaledValue() >= wait.value {
            return Ok(());
        }
        let mut state = self.state();
        self.retire_locked(&mut state);
        let blocked = |detail: String| {
            Err(MetalError::new(
                "timeline dependency",
                format!(
                    "producer on {:?} at value {}: {detail}",
                    wait.queue, wait.value
                ),
            ))
        };
        match state
            .entries
            .values()
            .find(|entry| entry.queue == wait.queue && entry.value == wait.value)
        {
            Some(entry) => match &entry.result {
                Some(Ok(_)) => Ok(()),
                Some(Err(error)) => blocked(format!(
                    "failed with {}: {}",
                    error.operation, error.detail
                )),
                None => Ok(()),
            },
            None => blocked(
                "is no longer tracked and its value was never signaled; the wait can never be satisfied"
                    .into(),
            ),
        }
    }

    fn encode_submission<F>(
        &self,
        queue: MetalTimelineQueue,
        waits: &[MetalTimelineDependency],
        value: u64,
        encode: F,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>, MetalError>
    where
        F: FnOnce(&ProtocolObject<dyn MTLCommandBuffer>) -> Result<(), MetalError>,
    {
        let command = self.queue(queue).commandBuffer().ok_or_else(|| {
            MetalError::new("commandBuffer", "timeline command buffer creation failed")
        })?;
        // Metal does not expose a D3D-style queue timestamp command outside a
        // command buffer, and independent command buffers may overlap after
        // their start order is established. A scalar timeline must nevertheless
        // mean that every lower value on the same queue is complete. Chain each
        // command to the previous value on its own event before applying the
        // caller's cross-queue dependencies. Value zero is the shared event's
        // initial state, so the first submission proceeds immediately.
        // Cross-queue waits passed the CPU hold in `submit` before this
        // buffer existed, and signaled values are monotonic, so the waits
        // encoded below are already satisfied and cannot age into Metal's
        // event-wait timeout; they are retained so the satisfied fast path
        // encodes exactly as before.
        command.encodeWaitForEvent_value((*self.event(queue)).as_ref(), value - 1);
        for wait in waits {
            command.encodeWaitForEvent_value((*self.event(wait.queue)).as_ref(), wait.value);
        }
        encode(&command)?;
        command.encodeSignalEvent_value((*self.event(queue)).as_ref(), value);
        Ok(command)
    }

    fn retire_locked(&self, state: &mut TimelineState) {
        let mut remove = Vec::new();
        for (&id, entry) in &mut state.entries {
            if !entry.pending {
                if entry.abandoned && entry.result.is_some() {
                    remove.push(id);
                }
                continue;
            }
            let Some(command) = entry.command.as_ref() else {
                continue;
            };
            let status = command.status();
            if !is_terminal(status) {
                continue;
            }
            let host_seconds = entry.submitted_at.elapsed().as_secs_f64();
            let result = check_command_status(command, status).map(|()| {
                let gpu_start = command.GPUStartTime();
                let gpu_seconds = command.GPUEndTime() - gpu_start;
                MetalTimelineCompletion {
                    queue: entry.queue,
                    value: entry.value,
                    gpu_seconds: (gpu_start > 0.0 && gpu_seconds.is_finite() && gpu_seconds > 0.0)
                        .then_some(gpu_seconds),
                    host_seconds,
                    wait_seconds: 0.0,
                }
            });
            entry.pending = false;
            entry.command = None;
            entry.result = Some(result);
            if entry.abandoned {
                remove.push(id);
            }
        }
        for id in remove {
            state.entries.remove(&id);
        }
    }

    fn queue(&self, queue: MetalTimelineQueue) -> &ProtocolObject<dyn MTLCommandQueue> {
        match queue {
            MetalTimelineQueue::Compute => &self.compute_queue,
            MetalTimelineQueue::Render => &self.render_queue,
            MetalTimelineQueue::Copy => &self.copy_queue,
        }
    }

    fn event(&self, queue: MetalTimelineQueue) -> &ProtocolObject<dyn MTLSharedEvent> {
        match queue {
            MetalTimelineQueue::Compute => &self.compute_event,
            MetalTimelineQueue::Render => &self.render_event,
            MetalTimelineQueue::Copy => &self.copy_event,
        }
    }

    fn order_lock(&self, queue: MetalTimelineQueue) -> &Mutex<()> {
        match queue {
            MetalTimelineQueue::Compute => &self.compute_order,
            MetalTimelineQueue::Render => &self.render_order,
            MetalTimelineQueue::Copy => &self.copy_order,
        }
    }

    fn state(&self) -> MutexGuard<'_, TimelineState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// First dependency whose queue event has not yet signaled the waited
/// value, in list order. `None` is the satisfied fast path: every waited
/// value is at or below its queue's signaled value.
fn first_unsatisfied<'a>(
    waits: &'a [MetalTimelineDependency],
    signaled_of: &dyn Fn(MetalTimelineQueue) -> u64,
) -> Option<&'a MetalTimelineDependency> {
    waits
        .iter()
        .find(|wait| signaled_of(wait.queue) < wait.value)
}

/// Hold dependencies on the CPU until all are signaled. Each round checks
/// the blocker for the first unsatisfied dependency, then waits one slice
/// on that dependency's event (which returns early when it signals). There
/// is deliberately no total deadline: a producer that legitimately takes
/// longer than Metal's GPU event-wait window must still release the hold,
/// while a producer that can never signal fails via `check_blocker`.
fn hold_dependencies_on_cpu<F, W, B>(
    waits: &[MetalTimelineDependency],
    signaled_of: F,
    wait_slice: W,
    check_blocker: B,
) -> Result<(), MetalError>
where
    F: Fn(MetalTimelineQueue) -> u64,
    W: Fn(&MetalTimelineDependency),
    B: Fn(&MetalTimelineDependency) -> Result<(), MetalError>,
{
    while let Some(wait) = first_unsatisfied(waits, &signaled_of) {
        check_blocker(wait)?;
        wait_slice(wait);
    }
    Ok(())
}

fn validate_timeline_dependencies(
    scheduler: u64,
    waits: &[MetalTimelineDependency],
) -> Result<(), MetalError> {
    if waits.len() > MAX_TIMELINE_DEPENDENCIES {
        return Err(MetalError::new(
            "timeline dependencies",
            format!("at most {MAX_TIMELINE_DEPENDENCIES} dependencies are allowed"),
        ));
    }
    for wait in waits {
        if wait.scheduler != scheduler || wait.value == 0 || wait.value == u64::MAX {
            return Err(MetalError::new(
                "timeline dependencies",
                "foreign, reserved or unsubmitted dependency value",
            ));
        }
    }
    Ok(())
}

fn queue_slot(queue: MetalTimelineQueue) -> usize {
    match queue {
        MetalTimelineQueue::Compute => 0,
        MetalTimelineQueue::Render => 1,
        MetalTimelineQueue::Copy => 2,
    }
}

/// Ownership token for one submitted timeline command buffer.
#[must_use]
pub struct MetalTimelineSubmission<'a> {
    scheduler: &'a MetalTimeline,
    id: u64,
    queue: MetalTimelineQueue,
    value: u64,
    collected: Cell<bool>,
}

impl MetalTimelineSubmission<'_> {
    /// Dependency usable by a later command buffer in this scheduler.
    pub fn dependency(&self) -> MetalTimelineDependency {
        MetalTimelineDependency {
            scheduler: self.scheduler.scheduler,
            queue: self.queue,
            value: self.value,
        }
    }

    /// Queue selected at submission.
    pub fn queue(&self) -> MetalTimelineQueue {
        self.queue
    }

    /// Monotonic value this submission signals on its queue.
    pub fn value(&self) -> u64 {
        self.value
    }

    /// Release the borrow of the scheduler for an owner that keeps both. The
    /// ticket must be waited on with [`MetalTimeline::wait_ticket`] or given
    /// to [`MetalTimeline::abandon`].
    pub fn detach(self) -> MetalTimelineTicket {
        let ticket = MetalTimelineTicket {
            scheduler: self.scheduler.scheduler,
            id: self.id,
            queue: self.queue,
            value: self.value,
        };
        // The entry now belongs to the ticket, so dropping must not abandon.
        std::mem::forget(self);
        ticket
    }
}

/// A submission detached from its borrow of the scheduler.
#[derive(Debug)]
#[must_use]
pub struct MetalTimelineTicket {
    scheduler: u64,
    id: u64,
    queue: MetalTimelineQueue,
    value: u64,
}

impl Drop for MetalTimelineSubmission<'_> {
    fn drop(&mut self) {
        self.scheduler.release(self.id);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::{
        DEPENDENCY_POLL_MS, MAX_TIMELINE_DEPENDENCIES, MetalError, MetalTimelineDependency,
        MetalTimelineQueue, first_unsatisfied, hold_dependencies_on_cpu,
        validate_timeline_dependencies,
    };

    fn dependency(scheduler: u64, value: u64) -> MetalTimelineDependency {
        MetalTimelineDependency {
            scheduler,
            queue: MetalTimelineQueue::Compute,
            value,
        }
    }

    fn dependency_on(
        queue: MetalTimelineQueue,
        scheduler: u64,
        value: u64,
    ) -> MetalTimelineDependency {
        MetalTimelineDependency {
            scheduler,
            queue,
            value,
        }
    }

    #[test]
    fn dependency_validation_accepts_same_scheduler_nonzero_values() {
        validate_timeline_dependencies(7, &[dependency(7, 1), dependency(7, u64::MAX - 1)])
            .expect("valid same-scheduler dependencies");
    }

    #[test]
    fn dependency_validation_rejects_foreign_and_reserved_values() {
        for dependency in [dependency(6, 1), dependency(7, 0), dependency(7, u64::MAX)] {
            let error = validate_timeline_dependencies(7, &[dependency])
                .expect_err("invalid dependency accepted");
            assert_eq!(error.operation, "timeline dependencies");
        }
    }

    #[test]
    fn cpu_hold_fast_path_when_every_value_is_signaled() {
        let waits = [
            dependency_on(MetalTimelineQueue::Compute, 7, 3),
            dependency_on(MetalTimelineQueue::Render, 7, 1),
            dependency_on(MetalTimelineQueue::Copy, 7, 9),
        ];
        // Boundary included: signaled == waited is satisfied.
        let signaled_of = |queue: MetalTimelineQueue| match queue {
            MetalTimelineQueue::Compute => 3,
            MetalTimelineQueue::Render => 12,
            MetalTimelineQueue::Copy => 9,
        };
        assert!(first_unsatisfied(&waits, &signaled_of).is_none());
        let waits_taken = Cell::new(0_u64);
        hold_dependencies_on_cpu(
            &waits,
            signaled_of,
            |_| waits_taken.set(waits_taken.get() + 1),
            |_| Ok(()),
        )
        .expect("signaled dependencies hold for zero slices");
        assert_eq!(waits_taken.get(), 0, "fast path must not wait at all");
        assert!(first_unsatisfied(&[], &signaled_of).is_none());
    }

    #[test]
    fn cpu_hold_reports_first_unsatisfied_in_list_order() {
        let waits = [
            dependency_on(MetalTimelineQueue::Compute, 7, 3),
            dependency_on(MetalTimelineQueue::Render, 7, 2),
            dependency_on(MetalTimelineQueue::Copy, 7, 9),
        ];
        let signaled_of = |queue: MetalTimelineQueue| match queue {
            MetalTimelineQueue::Compute => 3,
            MetalTimelineQueue::Render => 1,
            MetalTimelineQueue::Copy => 0,
        };
        let blocked = first_unsatisfied(&waits, &signaled_of).expect("render dep unsatisfied");
        assert_eq!(blocked.queue, MetalTimelineQueue::Render);
        assert_eq!(blocked.value, 2);
    }

    #[test]
    fn cpu_hold_releases_after_producer_delay_beyond_gpu_event_window() {
        // Simulation only: each slice stands for one real 10 ms poll, and
        // the producer signals after 501 slices (~5.01 s of polling) -- past
        // the window in which an encoded GPU event wait would have timed
        // out the dependent buffer. The CPU hold has no total deadline, so
        // encoding is reached with the dependency already signaled.
        let signaled = Cell::new(0_u64);
        let slices = Cell::new(0_u64);
        let waits = [dependency_on(MetalTimelineQueue::Render, 7, 4)];
        hold_dependencies_on_cpu(
            &waits,
            |_| signaled.get(),
            |_| {
                let elapsed = slices.get() + 1;
                slices.set(elapsed);
                if elapsed * u64::from(DEPENDENCY_POLL_MS) > 5_000 {
                    signaled.set(4);
                }
            },
            |_| Ok(()),
        )
        .expect("long-delayed producer releases the CPU hold");
        assert!(
            slices.get() * u64::from(DEPENDENCY_POLL_MS) > 5_000,
            "hold released before the simulated long delay elapsed"
        );
        assert!(first_unsatisfied(&waits, &|_| signaled.get()).is_none());
    }

    #[test]
    fn cpu_hold_stops_when_producer_can_never_signal() {
        let slices = Cell::new(0_u64);
        let checks = Cell::new(0_u64);
        let waits = [dependency_on(MetalTimelineQueue::Compute, 7, 2)];
        let error = hold_dependencies_on_cpu(
            &waits,
            |_| 0,
            |_| slices.set(slices.get() + 1),
            |_| {
                let check = checks.get() + 1;
                checks.set(check);
                if check == 1 {
                    Ok(())
                } else {
                    Err(MetalError::new("timeline dependency", "producer failed"))
                }
            },
        )
        .expect_err("failed producer must stop the CPU hold");
        assert_eq!(error.operation, "timeline dependency");
        assert_eq!(slices.get(), 1, "hold must not wait again after failure");
    }

    #[test]
    fn dependency_validation_rejects_excess_waits() {
        let waits = vec![dependency(7, 1); MAX_TIMELINE_DEPENDENCIES + 1];
        let error =
            validate_timeline_dependencies(7, &waits).expect_err("excess dependency list accepted");
        assert_eq!(error.operation, "timeline dependencies");
    }
}
