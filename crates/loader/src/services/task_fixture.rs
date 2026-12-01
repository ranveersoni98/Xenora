// SPDX-License-Identifier: GPL-3.0-or-later

//! Original guest fixture services for exercising manual task dispatch.

use super::{ERROR_INVALID_PARAMETER, ERROR_NOACCESS, ERROR_NOT_ENOUGH_MEMORY, ServicesState};
use crate::imports::ImportRegistry;
use crate::tasks::{TaskId, TaskQueue, TaskResult};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MODULE: &str = "xenora_fixture.dll";
const COMPLETION_SIZE: usize = 24;

type Delivered = Option<(TaskId, TaskResult<u64, u32>)>;

pub(super) struct TaskFixture {
    queue: TaskQueue<u64, u32>,
    delivered: Arc<Mutex<Delivered>>,
}

impl Default for TaskFixture {
    fn default() -> Self {
        Self {
            queue: TaskQueue::new(16),
            delivered: Arc::default(),
        }
    }
}

/// SubmitFixtureTask: queue the squaring task with its optional deadline,
/// answering the task identifier or the out-of-memory failure.
pub(super) fn submit_fixture_task(
    state: &ServicesState,
    teb: u64,
    input: u64,
    deadline_ms: u64,
) -> Result<u64, crate::cpu::ExitReason> {
    let now = Duration::from_millis(state.uptime_millis());
    let deadline = (deadline_ms != 0).then(|| now + Duration::from_millis(deadline_ms));
    let mut tasks = state.task_fixture.lock().expect("fixture task queue");
    let delivered = Arc::clone(&tasks.delivered);
    match tasks.queue.submit_cancellable(
        deadline,
        move |token| {
            if token.is_cancelled() {
                return Err(995);
            }
            input.checked_mul(input).ok_or(ERROR_INVALID_PARAMETER)
        },
        move |id, result| {
            *delivered.lock().expect("fixture task completion") = Some((id, result));
        },
    ) {
        Ok(id) => Ok(id.raw()),
        Err(_) => state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0),
    }
}

/// CancelFixtureTask: cancel the task, answering whether it was pending.
pub(super) fn cancel_fixture_task(
    state: &ServicesState,
    id: u64,
) -> Result<u64, crate::cpu::ExitReason> {
    let mut tasks = state.task_fixture.lock().expect("fixture task queue");
    Ok(u64::from(tasks.queue.cancel(TaskId::from_raw(id))))
}

/// DispatchFixtureWork: run the due work items, answering how many ran.
pub(super) fn dispatch_fixture_work(state: &ServicesState) -> Result<u64, crate::cpu::ExitReason> {
    let now = Duration::from_millis(state.uptime_millis());
    let mut tasks = state.task_fixture.lock().expect("fixture task queue");
    Ok(u64::from(tasks.queue.dispatch_work(now)))
}

/// DispatchFixtureBackground: start the due background items, or the
/// out-of-memory failure when the workers cannot start.
pub(super) fn dispatch_fixture_background(
    state: &ServicesState,
    teb: u64,
) -> Result<u64, crate::cpu::ExitReason> {
    let now = Duration::from_millis(state.uptime_millis());
    let mut tasks = state.task_fixture.lock().expect("fixture task queue");
    match tasks.queue.dispatch_background(now) {
        Ok(started) => Ok(u64::from(started)),
        Err(_) => state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0),
    }
}

/// DispatchFixtureCompletion: deliver one completion record — the identifier,
/// the status and the value as the fixture documents them — answering whether
/// one was pending.
pub(super) fn dispatch_fixture_completion(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    output: u64,
) -> Result<u64, crate::cpu::ExitReason> {
    if output == 0 || memory.check_write(output, COMPLETION_SIZE).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    let mut tasks = state.task_fixture.lock().expect("fixture task queue");
    tasks
        .queue
        .advance_time(Duration::from_millis(state.uptime_millis()));
    if !tasks.queue.dispatch_completion() {
        return Ok(0);
    }
    let (id, result) = tasks
        .delivered
        .lock()
        .expect("fixture task completion")
        .take()
        .expect("dispatch delivers a completion");
    let (status, value): (u32, u64) = match result {
        TaskResult::Finished(Ok(value)) => (0, value),
        TaskResult::Finished(Err(error)) => (error, 0),
        TaskResult::Cancelled => (995, 0),
        TaskResult::TimedOut => (1460, 0),
        TaskResult::WorkerPanicked => (31, 0),
    };
    let mut record = [0; COMPLETION_SIZE];
    record[..8].copy_from_slice(&id.raw().to_le_bytes());
    record[8..12].copy_from_slice(&status.to_le_bytes());
    record[16..24].copy_from_slice(&value.to_le_bytes());
    memory
        .write_bytes(output, &record)
        .map_err(crate::cpu::ExitReason::MemoryFault)?;
    Ok(1)
}
