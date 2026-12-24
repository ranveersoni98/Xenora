// SPDX-License-Identifier: GPL-3.0-or-later

//! The XAsync provider protocol core (`xgameruntime.dll`), as Microsoft Learn
//! documents it in XAsync.h and XAsyncProvider.h. Every GDK asynchronous API
//! is specified in terms of the `XAsyncBlock` lifetime and the provider
//! operation codes; these services are the protocol those APIs speak.
//!
//! Layout evidence, all from the public Microsoft Learn reference pages:
//!
//! - `XAsyncBlock` is 56 bytes: the queue handle at 0, the caller's context
//!   at 8, the completion callback at 16, and 32 bytes of `internal` space
//!   at 24 reserved for the implementation. The provider data block handed
//!   to the provider lives in that internal space: it is the
//!   implementation's to use, it is exactly the 32 bytes
//!   `XAsyncProviderData` needs, and the caller may never look at it.
//! - `XAsyncProviderData` is `async` at 0, `bufferSize` at 8, `buffer` at 16
//!   and `context` at 24.
//! - `XAsyncOp` numbers `Begin` 0, `DoWork` 1, `GetResult` 2, `Cancel` 3
//!   and `Cleanup` 4 in declaration order.

use super::ServicesState;
use super::gdk_queue::{
    CallbackKind, SubmissionOutcome, finish_submission, schedule_callback_plan,
};
use crate::cpu::ExitReason;
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args,
};
use crate::memory::{GuestMemory, MemoryError};
use crate::runtime::HResult;
use std::collections::BTreeMap;
use std::sync::Arc;

const MODULE: &str = "xgameruntime.dll";

/// The operation codes of the provider callback, in their documented order.
const OP_BEGIN: u64 = 0;
const OP_DO_WORK: u64 = 1;
const OP_GET_RESULT: u64 = 2;
const OP_CANCEL: u64 = 3;
const OP_CLEANUP: u64 = 4;

/// `E_PENDING`: the operation keeps running. Standard HRESULT.
const E_PENDING: u64 = 0x8000_000A;
/// `E_ABORT`: the completion a cancelled operation ends with when its
/// provider does not complete it itself. Standard HRESULT.
const E_ABORT: u64 = 0x8000_4004;
/// `E_INVALIDARG` of an identity mismatch, HRESULT_FROM_WIN32 as the
/// XAsyncGetResult page documents the mismatch failure.
const E_INVALIDARG: u64 = 0x8007_0057;
/// The `E_NOT_SUPPORTED` the XAsyncGetResult page names for a payload-less
/// operation: HRESULT_FROM_WIN32 of ERROR_NOT_SUPPORTED (50), the reading
/// the name itself documents. No public page nails the GDK's exact constant.
const E_NOT_SUPPORTED: u64 = 0x8007_0032;
/// The `E_NO_TASK_QUEUE` the XAsyncBlock page names when neither the block
/// nor the process carries a queue: 0x800701AB as independent public
/// reconstructions of the GDK headers record it; the Microsoft pages name
/// the constant without printing its value.
const E_NO_TASK_QUEUE: u64 = 0x8007_01AB;

/// The `XAsyncBlock` field offsets, per the documented layout.
const BLOCK_CALLBACK: u64 = 16;
/// The `internal` space the provider data block is written into.
const BLOCK_INTERNAL: u64 = 24;

/// One in-flight asynchronous operation, keyed in the table by the guest
/// address of its `XAsyncBlock`. The block must outlive the call as the
/// documentation demands, so the address is a stable key.
pub(super) struct AsyncOp {
    provider: u64,
    context: u64,
    identity: u64,
    /// The final result once the operation completed; pending while None.
    result: Option<u64>,
    result_size: u64,
    queue: u64,
    /// Unique per operation ever recorded at this block address. Scheduled
    /// DoWork items carry the generation that scheduled them so dispatch
    /// can tell a stale item from the current operation's work.
    generation: u64,
}

#[derive(Default)]
pub(super) struct AsyncOperations {
    ops: BTreeMap<u64, AsyncOp>,
    next_generation: u64,
}

impl AsyncOperations {
    fn fresh_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        self.next_generation
    }

    pub(super) fn active_runtime_resources(&self) -> usize {
        self.ops
            .values()
            .filter(|op| op.result.is_none() || op.provider != 0)
            .count()
    }

    /// Process exit ends every operation the dead process tracked: the
    /// guest memory the blocks live in dies with it, so nothing here can
    /// ever complete again.
    pub(super) fn clear(&mut self) {
        self.ops.clear();
    }

    /// The recorded terminal status and size, if the operation at `block`
    /// already completed.
    fn recorded_status(&self, block: u64) -> Option<(u64, u64)> {
        self.ops
            .get(&block)
            .and_then(|op| op.result.map(|result| (result, op.result_size)))
    }
}

/// Test hook: the number of `xasync_ops` critical sections entered on this
/// thread. It is thread-local so the many parallel tests in one binary do
/// not disturb each other, and it lets a test assert that an operation
/// takes the table once instead of once per stage.
#[cfg(test)]
thread_local! {
    static OPS_LOCK_ACQUISITIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The one accessor for the XAsync operation table. Keeping the lock here
/// gives the test hook a single place to count acquisitions.
fn lock_ops(state: &ServicesState) -> std::sync::MutexGuard<'_, AsyncOperations> {
    let guard = state.xasync_ops.lock().expect("XAsync operation table");
    #[cfg(test)]
    OPS_LOCK_ACQUISITIONS.with(|count| count.set(count.get() + 1));
    guard
}

/// Test hook: how many `xasync_ops` critical sections this thread entered
/// since the last reset.
#[cfg(test)]
fn ops_lock_acquisitions() -> u64 {
    OPS_LOCK_ACQUISITIONS.with(std::cell::Cell::get)
}

/// Test hook: clear the acquisition counter before measuring one operation.
#[cfg(test)]
fn reset_ops_lock_acquisitions() {
    OPS_LOCK_ACQUISITIONS.with(|count| count.set(0));
}

/// A reusable queue of provider calls a callback task chains after the
/// current one. The backing `VecDeque` comes from a small thread-local pool
/// and returns to it on drop, so ordinary completions do not allocate a
/// queue per operation; the pool is thread-local because a task is resumed
/// on whichever scheduler thread delivers it, and each thread only recycles
/// buffers it can safely own.
#[derive(Default)]
struct FollowUpQueue(Option<std::collections::VecDeque<(u64, [u64; 4])>>);

thread_local! {
    static FOLLOW_UP_POOL: std::cell::RefCell<
        Vec<std::collections::VecDeque<(u64, [u64; 4])>>,
    > = const { std::cell::RefCell::new(Vec::new()) };
}

impl FollowUpQueue {
    fn push(&mut self, call: (u64, [u64; 4])) {
        let queue = self.0.get_or_insert_with(|| {
            FOLLOW_UP_POOL
                .with(|pool| pool.borrow_mut().pop())
                .unwrap_or_default()
        });
        queue.push_back(call);
    }

    fn pop(&mut self) -> Option<(u64, [u64; 4])> {
        self.0.as_mut().and_then(|queue| queue.pop_front())
    }
}

impl Drop for FollowUpQueue {
    fn drop(&mut self) {
        let Some(mut queue) = self.0.take() else {
            return;
        };
        queue.clear();
        FOLLOW_UP_POOL.with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.len() < 8 {
                pool.push(queue);
            }
        });
    }
}

fn block_field(block: u64, offset: u64) -> Result<u64, ExitReason> {
    block
        .checked_add(offset)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))
}

/// Write the provider data block into the operation's internal space:
/// `async` is the block itself, `context` never changes after begin, and
/// the buffer fields are meaningful only for a GetResult invocation.
fn write_provider_data(
    memory: &mut GuestMemory,
    block: u64,
    buffer_size: u64,
    buffer: u64,
    context: u64,
) -> Result<u64, ExitReason> {
    let address = block_field(block, BLOCK_INTERNAL)?;
    let mut data = [0; 32];
    let (fields, _) = data.as_chunks_mut::<8>();
    for (slot, value) in fields.iter_mut().zip([block, buffer_size, buffer, context]) {
        *slot = value.to_le_bytes();
    }
    // GuestMemory validates the entire span before modifying any bytes.
    memory
        .write_bytes(address, &data)
        .map_err(ExitReason::MemoryFault)?;
    Ok(address)
}

/// Publish the terminal status into the block's guest-visible internal
/// words: status (HRESULT as i32) at internal+8, result size at
/// internal+16. Provider-data writes reuse the same offsets for their
/// buffer fields, so this is re-published after the final provider
/// invocation (Cleanup/GetResult) that rewrites them; guest code that
/// polls the internal status word instead of calling XAsyncGetStatus
/// must observe the terminal values and retain them after the host
/// operation leaves the table.
fn publish_async_status(
    memory: &mut GuestMemory,
    block: u64,
    result: u64,
    size: u64,
) -> Result<(), ExitReason> {
    let status = block_field(block, BLOCK_INTERNAL + 8)?;
    memory
        .write_bytes(status, &(result as u32 as i32).to_le_bytes())
        .map_err(ExitReason::MemoryFault)?;
    let size_at = block_field(block, BLOCK_INTERNAL + 16)?;
    memory
        .write_bytes(size_at, &size.to_le_bytes())
        .map_err(ExitReason::MemoryFault)?;
    Ok(())
}

/// The guest-visible status word (HRESULT as i32 at internal+8), for
/// queries that arrive after the operation left the host table: the word
/// the terminal publish left in the block is the only record left, and a
/// fresh zeroed block reads S_OK there exactly as the reference's acquire
/// of the same word does.
fn guest_status_word(memory: &GuestMemory, block: u64) -> Option<u64> {
    let address = block_field(block, BLOCK_INTERNAL + 8).ok()?;
    let mut bytes = [0u8; 4];
    memory.read_bytes(address, &mut bytes).ok()?;
    Some(u64::from(u32::from_le_bytes(bytes)))
}

/// The guest-visible result-size word at internal+16, the counterpart of
/// [`guest_status_word`] for `XAsyncGetResultSize` after table removal.
fn guest_size_word(memory: &GuestMemory, block: u64) -> Option<u64> {
    let address = block_field(block, BLOCK_INTERNAL + 16).ok()?;
    memory.read_u64(address).ok()
}

/// Re-publish an operation's recorded terminal status from the host table
/// (best-effort: the operation may already have left the table).
fn republish_async_status(state: &ServicesState, memory: &mut GuestMemory, block: u64) {
    let recorded = lock_ops(state).recorded_status(block);
    if let Some((result, size)) = recorded {
        let _ = publish_async_status(memory, block, result, size);
    }
}

/// The queue an operation schedules on: the block's own when it names one,
/// else the process queue, else the `E_NO_TASK_QUEUE` the documentation
/// promises. Validates the handle exists as a queue.
fn resolve_queue(state: &ServicesState, block_queue: u64) -> Result<u64, u64> {
    let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
    if block_queue != 0 {
        return if queues.contains(block_queue) {
            Ok(block_queue)
        } else {
            Err(E_INVALIDARG)
        };
    }
    let process = queues.ensure_process_queue();
    if process != 0 && queues.contains(process) {
        Ok(process)
    } else {
        Err(E_NO_TASK_QUEUE)
    }
}

struct BeginTask {
    state: Arc<ServicesState>,
    block: u64,
    provider: u64,
    context: u64,
    generation: u64,
    stage: u8,
    follow_up: FollowUpQueue,
    cleanup_pending: bool,
    cleanup_running: bool,
}

impl BeginTask {
    /// A provider Begin that returns a failure completes the operation with
    /// that failure (its Cleanup runs, then the completion routine is queued
    /// on the completion port) instead of leaving the block pending forever.
    /// XAsyncBegin itself still answers S_OK for the setup.
    fn fail_operation(
        &mut self,
        result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<(), ExitReason> {
        let pending = lock_ops(&self.state)
            .ops
            .get(&self.block)
            .is_some_and(|op| op.generation == self.generation && op.result.is_none());
        if !pending {
            return Ok(());
        }
        if let Some(mut outcome) = complete_from_run(&self.state, teb, memory, self.block, result)?
        {
            // This task chains Cleanup itself after the follow-up calls
            // (and clears the provider); drop complete_from_run's monitor.
            outcome
                .monitors
                .retain(|(entry, args)| !(*entry == self.provider && args[0] == OP_CLEANUP));
            for monitor in outcome.monitors {
                self.follow_up.push(monitor);
            }
            if let Some((entry, args, _)) = outcome.immediate {
                self.follow_up.push((entry, args));
            }
        }
        // complete_from_run's provisional Cleanup provider-data write
        // zeroed the status words; restore the terminal values before
        // the follow-up completion calls run. This task writes fresh
        // provider data again at Cleanup entry below.
        republish_async_status(&self.state, memory, self.block);
        self.cleanup_pending = self.provider != 0;
        Ok(())
    }
}

impl CallbackTask for BeginTask {
    fn resume(
        &mut self,
        result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if self.cleanup_running {
            self.cleanup_running = false;
            // Release the provider slot and read the recorded terminal
            // values under one hold, then restore the guest words.
            let recorded = {
                let mut ops = lock_ops(&self.state);
                if let Some(op) = ops.ops.get_mut(&self.block)
                    && op.generation == self.generation
                {
                    op.provider = 0;
                }
                ops.recorded_status(self.block)
            };
            // The Cleanup provider-data write reused (zeroed) the status
            // words fail_operation published; put the terminal values
            // back for guest-side pollers.
            if let Some((result, size)) = recorded {
                let _ = publish_async_status(memory, self.block, result, size);
            }
            return Ok(CallbackStep::Return(HResult::OK.guest_return()));
        }
        if self.stage == 0 {
            self.stage = 1;
            let hr = result & 0xffff_ffff;
            if (hr as u32 as i32) < 0 {
                self.fail_operation(hr, teb, memory)?;
            } else {
                // A non-failure Begin return leaves completion to the
                // provider's own DoWork/Complete calls, as before.
                return Ok(CallbackStep::Return(HResult::OK.guest_return()));
            }
        }
        if let Some((entry, args)) = self.follow_up.pop() {
            return Ok(CallbackStep::Call { entry, args });
        }
        if self.cleanup_pending {
            self.cleanup_pending = false;
            self.cleanup_running = true;
            // Fresh zeroed provider data for the Cleanup invocation: the
            // provider observes bufferSize 0, and the cleanup_running
            // resume above republishes the terminal status afterwards.
            let data = write_provider_data(memory, self.block, 0, 0, self.context)?;
            return Ok(CallbackStep::Call {
                entry: self.provider,
                args: [OP_CLEANUP, data, 0, 0],
            });
        }
        Ok(CallbackStep::Return(HResult::OK.guest_return()))
    }
}

fn xasync_begin_start(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> Result<CallbackStart, ExitReason> {
    let block = args.rcx;
    let context = args.rdx;
    let identity = args.r8;
    let provider = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
    if block == 0 || provider == 0 || memory.fetch_instruction_byte(provider).is_err() {
        return Ok(CallbackStart::Return(E_INVALIDARG));
    }
    let mut header = [[0; 8]; BLOCK_INTERNAL as usize / 8];
    memory
        .read_bytes(block, header.as_flattened_mut())
        .map_err(ExitReason::MemoryFault)?;
    // Validate the completion routine before resolving a queue, writing
    // provider data or publishing the operation. Match XAsyncRun's checks.
    let callback = u64::from_le_bytes(header[2]);
    if callback != 0 && memory.fetch_instruction_byte(callback).is_err() {
        return Ok(CallbackStart::Return(E_INVALIDARG));
    }
    let block_queue = u64::from_le_bytes(header[0]);
    let queue = match resolve_queue(state, block_queue) {
        Ok(queue) => queue,
        Err(error) => return Ok(CallbackStart::Return(error)),
    };
    // One critical section covers the reclaim check, the provider-data
    // write, the operation insert and the E_PENDING publish, so Begin
    // takes the table once instead of once per stage.
    let (data, generation) = {
        let mut ops = lock_ops(state);
        if let Some(old) = ops.ops.get(&block) {
            // A pending operation owns the block. A completed failure or
            // zero-size operation has no payload GetResult can consume
            // (those paths return without removing it), so a reused
            // stack block may Begin again: release the old entry first,
            // as the reference does for a done block. A completed
            // operation with a payload stays until GetResult removes it.
            let reclaimable = old
                .result
                .is_some_and(|result| (result as u32 as i32) < 0 || old.result_size == 0);
            if !reclaimable {
                return Ok(CallbackStart::Return(E_INVALIDARG));
            }
            ops.ops.remove(&block);
        }
        let data = write_provider_data(memory, block, 0, 0, context)?;
        let generation = ops.fresh_generation();
        ops.ops.insert(
            block,
            AsyncOp {
                provider,
                context,
                identity,
                result: None,
                result_size: 0,
                queue,
                generation,
            },
        );
        // Publish E_PENDING (size 0) into the guest-visible status words
        // right before the provider's OP_BEGIN runs, mirroring the
        // reference: the provider-data write above zeroed the slot it
        // aliases (bufferSize), so without this a raw poller would read
        // S_OK while pending. The provider sees these words through its
        // provider-data pointer.
        if let Err(error) = publish_async_status(memory, block, E_PENDING, 0) {
            ops.ops.remove(&block);
            return Err(error);
        }
        (data, generation)
    };
    Ok(CallbackStart::Call {
        task: Box::new(BeginTask {
            state: Arc::clone(state),
            block,
            provider,
            context,
            generation,
            stage: 0,
            follow_up: FollowUpQueue::default(),
            cleanup_pending: false,
            cleanup_running: false,
        }),
        entry: provider,
        args: [OP_BEGIN, data, 0, 0],
    })
}

/// XAsyncCancel's provider invocation. The provider may complete the
/// operation itself (E_ABORT through XAsyncComplete) during OP_CANCEL;
/// when it returns without doing so, this task completes the still-pending
/// operation with E_ABORT through the normal completion path instead of
/// leaving it pending forever, then chains the provider Cleanup after any
/// inline completion calls, mirroring the XAsyncComplete handler.
struct CancelTask {
    state: Arc<ServicesState>,
    block: u64,
    provider: u64,
    context: u64,
    generation: u64,
    attempted: bool,
    follow_up: FollowUpQueue,
    cleanup_pending: bool,
    cleanup_running: bool,
}

/// A terminal operation without a result payload has no GetResult phase.
/// Retain its final status for the caller while releasing provider context.
struct CompleteCleanupTask {
    state: Arc<ServicesState>,
    block: u64,
}

impl CallbackTask for CompleteCleanupTask {
    fn resume(
        &mut self,
        _result: u64,
        _teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let recorded = {
            let mut ops = lock_ops(&self.state);
            if let Some(op) = ops.ops.get_mut(&self.block) {
                op.provider = 0;
            }
            ops.recorded_status(self.block)
        };
        // The Cleanup provider-data write reused the status words; put
        // the terminal values back for guest-side pollers.
        if let Some((result, size)) = recorded {
            let _ = publish_async_status(memory, self.block, result, size);
        }
        Ok(CallbackStep::Return(0))
    }
}

struct CompleteCleanupChainTask {
    state: Arc<ServicesState>,
    block: u64,
    provider: u64,
    context: u64,
    started_cleanup: bool,
    answer: u64,
}

impl CallbackTask for CompleteCleanupChainTask {
    fn resume(
        &mut self,
        _result: u64,
        _teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if !self.started_cleanup {
            self.started_cleanup = true;
            // Write the Cleanup provider data only now, at Cleanup entry:
            // any completion calls chained before this task read the
            // terminal status words the completion published, the Cleanup
            // provider observes fresh zeroed buffer fields, and the
            // resume after Cleanup republishes the terminal status.
            let data = write_provider_data(memory, self.block, 0, 0, self.context)?;
            return Ok(CallbackStep::Call {
                entry: self.provider,
                args: [OP_CLEANUP, data, 0, 0],
            });
        }
        let recorded = {
            let mut ops = lock_ops(&self.state);
            if let Some(op) = ops.ops.get_mut(&self.block) {
                op.provider = 0;
            }
            ops.recorded_status(self.block)
        };
        if let Some((result, size)) = recorded {
            let _ = publish_async_status(memory, self.block, result, size);
        }
        Ok(CallbackStep::Return(self.answer))
    }
}

fn xasync_run_start(
    state: &Arc<ServicesState>,
    args: &Win64Args,
    teb: u64,
    memory: &mut GuestMemory,
) -> Result<CallbackStart, ExitReason> {
    let block = args.rcx;
    let work = args.rdx;
    if block == 0 || work == 0 || memory.fetch_instruction_byte(work).is_err() {
        return Ok(CallbackStart::Return(E_INVALIDARG));
    }
    let mut header = [0u8; 56];
    memory
        .read_bytes(block, &mut header)
        .map_err(ExitReason::MemoryFault)?;
    let callback = u64::from_le_bytes(header[16..24].try_into().unwrap());
    if callback != 0 && memory.fetch_instruction_byte(callback).is_err() {
        return Ok(CallbackStart::Return(E_INVALIDARG));
    }
    let block_queue = u64::from_le_bytes(header[..8].try_into().unwrap());
    let queue = match resolve_queue(state, block_queue) {
        Ok(queue) => queue,
        Err(error) => return Ok(CallbackStart::Return(error)),
    };
    {
        let mut ops = lock_ops(state);
        if ops.ops.contains_key(&block) || ops.ops.len() >= 256 {
            return Ok(CallbackStart::Return(E_INVALIDARG));
        }
        let generation = ops.fresh_generation();
        ops.ops.insert(
            block,
            AsyncOp {
                provider: 0,
                context: work,
                identity: 0,
                result: None,
                result_size: 0,
                queue,
                generation,
            },
        );
    }
    let submission = schedule_callback_plan(
        state,
        teb,
        memory,
        queue,
        0,
        work,
        [block, 0, 0, 0],
        Some([block, 0, 0, 0]),
        0,
        CallbackKind::XAsyncRunWork { block },
        guest_hresult_err(995),
    );
    finish_run_submission(state, block, submission)
}

// Only a successfully submitted operation may remain pending. Preserve the
// scheduler's original error on either failure path; do not fabricate success.
fn finish_run_submission(
    state: &Arc<ServicesState>,
    block: u64,
    submission: Result<Result<SubmissionOutcome, u64>, ExitReason>,
) -> Result<CallbackStart, ExitReason> {
    match submission {
        Ok(Ok(outcome)) => finish_submission(state, outcome, None, HResult::OK.guest_return()),
        failure => {
            lock_ops(state).ops.remove(&block);
            match failure {
                Ok(Err(hr)) => Ok(CallbackStart::Return(hr)),
                Err(reason) => Err(reason),
                Ok(Ok(_)) => unreachable!(),
            }
        }
    }
}

pub(super) fn complete_from_run(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    block: u64,
    result: u64,
) -> Result<Option<SubmissionOutcome>, ExitReason> {
    // One critical section records the terminal result and takes the
    // fields the completion needs; the guest-visible words are published
    // from those values afterwards, without re-locking the table.
    let (queue, provider, context, result_size) = {
        let mut ops = lock_ops(state);
        let Some(op) = ops.ops.get_mut(&block) else {
            return Ok(None);
        };
        if op.result.is_some() {
            return Ok(None);
        }
        op.result = Some(result);
        (op.queue, op.provider, op.context, op.result_size)
    };
    let _ = publish_async_status(memory, block, result, result_size);
    let callback = memory
        .read_u64(block_field(block, BLOCK_CALLBACK)?)
        .map_err(ExitReason::MemoryFault)?;
    // Whether the submission path already notified the scheduler. Queued
    // and pool deliveries do; an immediate outcome (or the refusal
    // fallback below) does not, so exactly one wake is issued per
    // completion either way.
    let (outcome, wake_already_signalled) = if callback != 0 {
        let scheduled = super::gdk_queue::schedule_async_callback(
            state,
            teb,
            memory,
            queue,
            1,
            callback,
            [block, 0, 0, 0],
            0,
        )?;
        match scheduled {
            Ok(outcome) => {
                let immediate = outcome.immediate.is_some();
                (Some(outcome), !immediate)
            }
            // The completion port refused the routine (terminated queue, no
            // pool attachment, closed handle): run it inline on the
            // completing thread instead of dropping it, matching the
            // reference completion submission fallback.
            Err(_) => (
                Some(SubmissionOutcome {
                    monitors: Vec::new(),
                    immediate: Some((callback, [block, 0, 0, 0], CallbackKind::XAsyncCompletion)),
                }),
                false,
            ),
        }
    } else {
        (None, false)
    };
    // Chain provider Cleanup onto this terminal auto-completion like the
    // XAsyncComplete handler does for a failure or zero-size result, when
    // no inline completion call will run first (immediate stays with the
    // completion routine; callers that chain their own Cleanup after an
    // inline completion strip this monitor and republish the terminal
    // words for the intervening completion calls themselves). Without it
    // a scheduled DoWork auto-completion stranded the provider forever:
    // GetResult returns early for failure/zero-size and never runs
    // Cleanup. The provider-data write reuses the status words and is
    // deliberately not followed by a republish here: the Cleanup
    // provider must observe the fresh zeroed buffer fields, and the
    // callers that strip this monitor restore the terminal words (and
    // write fresh provider data again) around their own chained Cleanup.
    let needs_cleanup = provider != 0 && (((result as u32 as i32) < 0) || result_size == 0);
    let outcome = if needs_cleanup
        && outcome
            .as_ref()
            .is_none_or(|outcome| outcome.immediate.is_none())
    {
        let data = write_provider_data(memory, block, 0, 0, context)?;
        let cleanup = (provider, [OP_CLEANUP, data, 0, 0]);
        match outcome {
            Some(mut outcome) => {
                outcome.monitors.push(cleanup);
                Some(outcome)
            }
            None => Some(SubmissionOutcome {
                monitors: vec![cleanup],
                immediate: None,
            }),
        }
    } else {
        outcome
    };
    if !wake_already_signalled {
        state.gdk_queue_changed.notify_all();
        state.hooks.signal();
    }
    Ok(outcome)
}

/// Whether the operation now recorded at `block` is still the pending
/// operation with `generation` that scheduled a piece of work. A completed
/// operation or one whose block was reused for a new call makes the
/// scheduled item stale.
pub(super) fn scheduled_work_is_current(
    state: &ServicesState,
    block: u64,
    generation: u64,
) -> bool {
    let ops = lock_ops(state);
    ops.ops
        .get(&block)
        .is_some_and(|op| op.generation == generation && op.result.is_none())
}

/// Prepare the provider Cleanup invocation for the operation at `block` and
/// release its provider slot, for delivery paths (the serialized pump) that
/// cannot chain a callback task. Returns the entry and arguments to call.
pub(super) fn provider_cleanup_call(
    state: &ServicesState,
    memory: &mut GuestMemory,
    block: u64,
) -> Result<Option<(u64, [u64; 4])>, ExitReason> {
    let (provider, context, recorded) = {
        let mut ops = lock_ops(state);
        let Some(op) = ops.ops.get_mut(&block) else {
            return Ok(None);
        };
        if op.provider == 0 {
            return Ok(None);
        }
        let provider = std::mem::replace(&mut op.provider, 0);
        let context = op.context;
        (provider, context, ops.recorded_status(block))
    };
    let data = write_provider_data(memory, block, 0, 0, context)?;
    // Audit note: this delivery path (serialized pump pool worker) has
    // no post-cleanup task in this module to restore the status words
    // the write reused, so they are republished right after the write,
    // before the spawned Cleanup worker runs. Unlike the task-chained
    // Cleanup paths, that leaves the terminal values in the alias slots
    // for this one worker delivery; the host table stays authoritative
    // for XAsyncGetStatus either way.
    if let Some((result, size)) = recorded {
        let _ = publish_async_status(memory, block, result, size);
    }
    Ok(Some((provider, [OP_CLEANUP, data, 0, 0])))
}

/// Complete the provider operation at `block` with `result` through the
/// normal completion path (status published, completion routine queued on
/// the completion port) and chain the provider's Cleanup invocation after
/// any inline completion calls, mirroring the XAsyncComplete handler. Used
/// when termination cancels scheduled DoWork, whose provider invocation
/// must not run.
pub(super) fn abort_provider_start(
    state: &Arc<ServicesState>,
    teb: u64,
    memory: &mut GuestMemory,
    block: u64,
    result: u64,
    return_value: u64,
) -> Result<CallbackStart, ExitReason> {
    let (provider, context) = {
        let ops = lock_ops(state);
        let Some(op) = ops.ops.get(&block) else {
            return Ok(CallbackStart::Return(return_value));
        };
        (op.provider, op.context)
    };
    let mut outcome = complete_from_run(state, teb, memory, block, result)?;
    if provider == 0 {
        return Ok(match outcome {
            Some(outcome) => finish_submission(state, outcome, None, return_value)
                .unwrap_or(CallbackStart::Return(return_value)),
            None => CallbackStart::Return(return_value),
        });
    }
    // This path chains Cleanup itself below; drop complete_from_run's monitor.
    if let Some(outcome) = outcome.as_mut() {
        outcome
            .monitors
            .retain(|(entry, args)| !(*entry == provider && args[0] == OP_CLEANUP));
    }
    let has_calls = outcome
        .as_ref()
        .is_some_and(|o| !o.monitors.is_empty() || o.immediate.is_some());
    if has_calls {
        // complete_from_run's provisional Cleanup write zeroed the
        // status words; restore the terminal values before the chained
        // completion calls run. The chain task writes fresh provider
        // data at Cleanup entry and republishes after Cleanup.
        republish_async_status(state, memory, block);
        let post = Box::new(CompleteCleanupChainTask {
            state: Arc::clone(state),
            block,
            provider,
            context,
            started_cleanup: false,
            answer: return_value,
        });
        finish_submission(state, outcome.unwrap(), Some(post), return_value)
    } else {
        let data = write_provider_data(memory, block, 0, 0, context)?;
        Ok(CallbackStart::Call {
            task: Box::new(CompleteCleanupTask {
                state: Arc::clone(state),
                block,
            }),
            entry: provider,
            args: [OP_CLEANUP, data, 0, 0],
        })
    }
}

impl CallbackTask for CancelTask {
    fn resume(
        &mut self,
        _result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if self.cleanup_running {
            self.cleanup_running = false;
            let recorded = {
                let mut ops = lock_ops(&self.state);
                if let Some(op) = ops.ops.get_mut(&self.block)
                    && op.generation == self.generation
                {
                    op.provider = 0;
                }
                ops.recorded_status(self.block)
            };
            // The Cleanup provider-data write reused the status words;
            // put the terminal E_ABORT values back for guest pollers.
            if let Some((result, size)) = recorded {
                let _ = publish_async_status(memory, self.block, result, size);
            }
            return Ok(CallbackStep::Return(0));
        }
        if !self.attempted {
            self.attempted = true;
            let (disposition, recorded) = {
                let ops = lock_ops(&self.state);
                match ops.ops.get(&self.block) {
                    Some(op) if op.generation == self.generation => (
                        if op.result.is_none() { 1 } else { 2 },
                        op.result.map(|result| (result, op.result_size)),
                    ),
                    _ => (0, None),
                }
            };
            if disposition == 0 {
                // Gone, or the block now serves a different operation:
                // a stale cancel must not complete the new operation.
                return Ok(CallbackStep::Return(0));
            }
            if disposition == 2 {
                // The provider (or a racing completion) already completed
                // this operation — first completion wins, so no E_ABORT
                // completion and no second Cleanup from this task.
                if let Some((result, size)) = recorded {
                    let _ = publish_async_status(memory, self.block, result, size);
                }
                return Ok(CallbackStep::Return(0));
            }
            if let Some(mut outcome) =
                complete_from_run(&self.state, teb, memory, self.block, E_ABORT)?
            {
                // This task chains Cleanup itself below; drop
                // complete_from_run's cleanup monitor to avoid running it twice.
                outcome
                    .monitors
                    .retain(|(entry, args)| !(*entry == self.provider && args[0] == OP_CLEANUP));
                for monitor in outcome.monitors {
                    self.follow_up.push(monitor);
                }
                if let Some((entry, args, _)) = outcome.immediate {
                    self.follow_up.push((entry, args));
                }
            }
            // complete_from_run's provisional Cleanup write zeroed the
            // status words; restore the terminal E_ABORT values before
            // the follow-up completion calls run. This task writes fresh
            // provider data again at Cleanup entry below.
            republish_async_status(&self.state, memory, self.block);
            self.cleanup_pending = self.provider != 0;
        }
        if let Some((entry, args)) = self.follow_up.pop() {
            return Ok(CallbackStep::Call { entry, args });
        }
        if self.cleanup_pending {
            self.cleanup_pending = false;
            self.cleanup_running = true;
            // Fresh zeroed provider data for Cleanup; the terminal
            // status is republished by the cleanup_running resume above
            // once the provider returns.
            let data = write_provider_data(memory, self.block, 0, 0, self.context)?;
            return Ok(CallbackStep::Call {
                entry: self.provider,
                args: [OP_CLEANUP, data, 0, 0],
            });
        }
        Ok(CallbackStep::Return(0))
    }
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let begin = Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "XAsyncBegin",
        ServiceStatus::Partial,
        move |args, _teb, memory, _scratch| xasync_begin_start(&begin, args, memory),
    );

    // XAsyncSchedule queues a DoWork provider invocation on the operation's
    // work port. The delay is the same millisecond delay the delayed task
    // queue submission models.
    let schedule = Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "XAsyncSchedule",
        ServiceStatus::Partial,
        move |args, teb, memory, _| {
            let block = args.rcx;
            let delay = args.rdx as u32;
            let (provider, queue, generation, context) = {
                let ops = lock_ops(&schedule);
                match ops.ops.get(&block) {
                    Some(op) if op.result.is_none() && op.provider != 0 => {
                        (op.provider, op.queue, op.generation, op.context)
                    }
                    _ => return Ok(CallbackStart::Return(E_INVALIDARG)),
                }
            };
            // Fresh zeroed provider data for the DoWork invocation, as
            // the reference builds per invocation: the queued provider
            // must observe bufferSize 0, not the E_PENDING (or last
            // terminal) status word Begin/the last completion published
            // into the alias slot. The guest-visible status words are
            // republished by the completion path when the provider's
            // DoWork return completes the operation, and API pollers
            // read the pending state from the host table meanwhile.
            let data = write_provider_data(memory, block, 0, 0, context)?;
            match schedule_callback_plan(
                &schedule,
                teb,
                memory,
                queue,
                0,
                provider,
                [OP_DO_WORK, data, 0, 0],
                Some([OP_DO_WORK, data, 0, 0]),
                delay,
                CallbackKind::XAsyncScheduleWork { block, generation },
                guest_hresult_err(995),
            )? {
                Ok(outcome) => {
                    schedule.gdk_queue_changed.notify_all();
                    finish_submission(&schedule, outcome, None, HResult::OK.guest_return())
                }
                Err(error) => Ok(CallbackStart::Return(error)),
            }
        },
    );

    let run_svc = Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "XAsyncRun",
        ServiceStatus::Partial,
        move |args, teb, memory, _| xasync_run_start(&run_svc, args, teb, memory),
    );

    // XAsyncComplete: E_PENDING keeps the operation running; anything else
    // completes it, and a completion callback on the block is queued on the
    // completion port with the block as its argument. The buffer size is
    // recorded for a success and ignored for an error, as the page states.
    let complete = Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "XAsyncComplete",
        ServiceStatus::Partial,
        move |args, teb, memory, _scratch| {
            let block = args.rcx;
            let result = args.rdx & 0xffff_ffff;
            let size = args.r8;
            if result == E_PENDING {
                return Ok(CallbackStart::Return(0));
            }
            let callback_address = block_field(block, BLOCK_CALLBACK)?;
            // One critical section records the terminal outcome and takes the
            // fields the completion needs; the callback word is read here too
            // so a completed operation never touches guest memory again.
            let (provider, context, queue, callback) = {
                let mut ops = lock_ops(&complete);
                let Some(op) = ops.ops.get_mut(&block) else {
                    return Ok(CallbackStart::Return(0));
                };
                if op.result.is_some() {
                    // A racing completion already published the outcome.
                    return Ok(CallbackStart::Return(0));
                }
                let callback = memory
                    .read_u64(callback_address)
                    .map_err(ExitReason::MemoryFault)?;
                op.result = Some(result);
                if (result as u32 as i32) >= 0 {
                    op.result_size = size;
                }
                (op.provider, op.context, op.queue, callback)
            };
            // Guest-visible terminal words, published before the routine
            // is submitted anywhere it could run.
            publish_async_status(
                memory,
                block,
                result,
                if (result as u32 as i32) >= 0 { size } else { 0 },
            )?;
            // Whether the submission path already notified the scheduler.
            // Queued and pool deliveries do; an immediate outcome (or the
            // refusal fallback below) does not, so exactly one wake is
            // issued per completion either way.
            let (outcome, wake_already_signalled) = if callback != 0 {
                let scheduled = super::gdk_queue::schedule_async_callback(
                    &complete,
                    teb,
                    memory,
                    queue,
                    1,
                    callback,
                    [block, 0, 0, 0],
                    0,
                )?;
                match scheduled {
                    Ok(outcome) => {
                        let immediate = outcome.immediate.is_some();
                        (Some(outcome), !immediate)
                    }
                    // The completion port refused the routine (terminated
                    // queue, closed handle, no pool attachment): run it
                    // inline on this thread instead of faulting the guest,
                    // matching the reference completion fallback.
                    Err(_) => (
                        Some(SubmissionOutcome {
                            monitors: Vec::new(),
                            immediate: Some((
                                callback,
                                [block, 0, 0, 0],
                                CallbackKind::XAsyncCompletion,
                            )),
                        }),
                        false,
                    ),
                }
            } else {
                (None, false)
            };
            if !wake_already_signalled {
                complete.gdk_queue_changed.notify_all();
                complete.hooks.signal();
            }
            let needs_cleanup = provider != 0 && ((result as u32 as i32) < 0 || size == 0);
            if needs_cleanup {
                // No provider-data write yet: an inline completion
                // routine chained before Cleanup must observe the
                // terminal words published above. The chain task writes
                // fresh zeroed provider data at Cleanup entry and
                // CompleteCleanupTask republishes after a direct Cleanup.
                let has_calls = outcome
                    .as_ref()
                    .is_some_and(|o| !o.monitors.is_empty() || o.immediate.is_some());
                if has_calls {
                    let post = Box::new(CompleteCleanupChainTask {
                        state: Arc::clone(&complete),
                        block,
                        provider,
                        context,
                        started_cleanup: false,
                        answer: 0,
                    });
                    finish_submission(&complete, outcome.unwrap(), Some(post), 0)
                } else {
                    let data = write_provider_data(memory, block, 0, 0, context)?;
                    Ok(CallbackStart::Call {
                        task: Box::new(CompleteCleanupTask {
                            state: Arc::clone(&complete),
                            block,
                        }),
                        entry: provider,
                        args: [OP_CLEANUP, data, 0, 0],
                    })
                }
            } else if let Some(outcome) = outcome {
                finish_submission(&complete, outcome, None, 0)
            } else {
                Ok(CallbackStart::Return(0))
            }
        },
    );

    // XAsyncGetStatus: the pending answer is E_PENDING; once complete, the
    // operation's own result. wait=true blocks only the calling guest thread:
    // the service returns GuestBlocked and the scheduler runs the call again
    // after XAsyncComplete signals, so another guest thread can complete the
    // operation meanwhile. A manual-queue operation that only the waiting
    // thread could pump never completes, which is the caller's protocol error
    // exactly as on Windows; it ends as a scheduler deadlock, not a host hang.
    let status = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XAsyncGetStatus",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let block = args.rcx;
            let wait = args.rdx != 0;
            if block == 0 {
                return Ok(E_INVALIDARG);
            }
            let recorded = {
                let ops = lock_ops(&status);
                ops.ops.get(&block).map(|op| op.result)
            };
            match recorded {
                // No operation is recorded (never begun, or GetResult
                // already removed it): answer from the guest-visible
                // status word the terminal publish left in the block,
                // exactly as the reference acquires that word. A fresh
                // zeroed block therefore reads S_OK, and a block whose
                // words cannot be read keeps the E_INVALIDARG answer.
                None => Ok(guest_status_word(memory, block).unwrap_or(E_INVALIDARG)),
                Some(Some(result)) => Ok(result),
                Some(None) if wait => Err(ExitReason::GuestBlocked),
                Some(None) => Ok(E_PENDING),
            }
        },
    );

    // XAsyncCancel invokes the provider with the Cancel operation code
    // synchronously; the provider completes the operation with E_ABORT
    // through XAsyncComplete, as the operation page documents. When the
    // provider returns without completing it, CancelTask completes the
    // still-pending operation with E_ABORT itself (see CancelTask).
    let cancel = Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "XAsyncCancel",
        ServiceStatus::Partial,
        move |args, _teb, memory, _scratch| {
            let block = args.rcx;
            let (provider, context, generation) = {
                let ops = lock_ops(&cancel);
                match ops.ops.get(&block) {
                    Some(op) if op.result.is_none() => (op.provider, op.context, op.generation),
                    _ => return Ok(CallbackStart::Return(0)),
                }
            };
            if provider == 0 {
                return Ok(CallbackStart::Return(0));
            }
            // Fresh zeroed provider data for OP_CANCEL: the provider
            // observes bufferSize 0. The operation stays pending in the
            // host table (XAsyncGetStatus still answers E_PENDING during
            // the call), and CancelTask republishes the terminal status
            // once the provider returns.
            let data = write_provider_data(memory, block, 0, 0, context)?;
            Ok(CallbackStart::Call {
                task: Box::new(CancelTask {
                    state: Arc::clone(&cancel),
                    block,
                    provider,
                    context,
                    generation,
                    attempted: false,
                    follow_up: FollowUpQueue::default(),
                    cleanup_pending: false,
                    cleanup_running: false,
                }),
                entry: provider,
                args: [OP_CANCEL, data, 0, 0],
            })
        },
    );

    // XAsyncGetResultSize answers the payload size the completion recorded,
    // as the caller sizes its retrieval buffer by it before asking.
    let result_size = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XAsyncGetResultSize",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let block = args.rcx;
            let output = args.rdx;
            if block == 0 {
                return Ok(E_INVALIDARG);
            }
            enum Lookup {
                Absent,
                Pending,
                Done(u64, u64),
            }
            let lookup = {
                let ops = lock_ops(&result_size);
                match ops.ops.get(&block) {
                    None => Lookup::Absent,
                    Some(op) => match op.result {
                        None => Lookup::Pending,
                        Some(result) => Lookup::Done(result, op.result_size),
                    },
                }
            };
            let (result, size) = match lookup {
                Lookup::Pending => return Ok(E_PENDING),
                Lookup::Done(result, size) => (result, size),
                // No operation is recorded (never begun, or GetResult
                // already removed it): answer from the guest-visible
                // words, mirroring the recorded-operation answers below
                // (failure status returns as-is, otherwise the size word
                // is published through the output). A block whose words
                // cannot be read keeps the E_INVALIDARG answer.
                Lookup::Absent => {
                    let Some(status) = guest_status_word(memory, block) else {
                        return Ok(E_INVALIDARG);
                    };
                    if (status as u32 as i32) < 0 {
                        return Ok(status);
                    }
                    let Some(size) = guest_size_word(memory, block) else {
                        return Ok(E_INVALIDARG);
                    };
                    (status, size)
                }
            };
            if (result as u32 as i32) < 0 {
                return Ok(result);
            }
            memory
                .write_u64(output, size)
                .map_err(ExitReason::MemoryFault)?;
            Ok(HResult::OK.guest_return())
        },
    );

    // XAsyncGetResult: a completed operation with a payload only. The
    // identity must match the one begin recorded when either names one, as
    // the page's mismatch contract states; the provider answers through its
    // own HRESULT, and bufferUsed is the size the completion recorded. A
    // failure result returns without invoking the provider: there is no
    // payload of a failed operation to produce. The operation ends here -
    // the block is no longer associated with the call, as the page states -
    // so the provider's Cleanup runs as the operation's last act.
    let get_result = Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "XAsyncGetResult",
        ServiceStatus::Partial,
        move |args, _teb, memory, _scratch| {
            let block = args.rcx;
            let identity = args.rdx;
            let buffer_size = args.r8;
            let buffer = args.r9;
            let buffer_used = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
            let (provider, context, result, result_size) = {
                let ops = lock_ops(&get_result);
                let Some(op) = ops.ops.get(&block) else {
                    return Ok(CallbackStart::Return(E_INVALIDARG));
                };
                if op.identity != 0 && identity != op.identity {
                    return Ok(CallbackStart::Return(E_INVALIDARG));
                }
                let Some(result) = op.result else {
                    return Ok(CallbackStart::Return(E_PENDING));
                };
                if (result as u32 as i32) < 0 {
                    return Ok(CallbackStart::Return(result));
                }
                if op.result_size == 0 {
                    return Ok(CallbackStart::Return(E_NOT_SUPPORTED));
                }
                (op.provider, op.context, result, op.result_size)
            };
            // A provider must never receive a result buffer smaller than
            // the recorded payload. Keep the operation intact for a retry.
            // ERROR_INSUFFICIENT_BUFFER is our bounded Win32-style error;
            // this is not a measured private runtime error contract.
            if buffer_size < result_size {
                return Ok(CallbackStart::Return(guest_hresult_err(122)));
            }
            if buffer == 0 || provider == 0 {
                return Ok(CallbackStart::Return(E_INVALIDARG));
            }
            let required = usize::try_from(result_size)
                .map_err(|_| ExitReason::MemoryFault(MemoryError::Overflow))?;
            memory
                .check_write(buffer, required)
                .map_err(ExitReason::MemoryFault)?;
            // Preflight both writable ranges before changing provider data
            // or publishing bufferUsed. No state changes on rejection.
            if buffer_used != 0 {
                memory
                    .check_write(buffer_used, 8)
                    .map_err(ExitReason::MemoryFault)?;
            }
            let _ = result;
            let data = write_provider_data(memory, block, buffer_size, buffer, context)?;
            if buffer_used != 0 {
                memory
                    .write_u64(buffer_used, result_size)
                    .map_err(ExitReason::MemoryFault)?;
            }
            Ok(CallbackStart::Call {
                task: Box::new(GetResultTask {
                    block,
                    provider,
                    context,
                    state: Arc::clone(&get_result),
                    step: 0,
                    answer: 0,
                }),
                entry: provider,
                args: [OP_GET_RESULT, data, 0, 0],
            })
        },
    );
}

/// GetResult is the operation's last interaction: the provider answers with
/// its own HRESULT, then retrieval continues to the Cleanup invocation
/// for either success or failure, and the operation leaves the table as the block ceases to be
/// associated with the call. The task carries its own step because the
/// callback machinery resumes the same task after each invocation.
struct GetResultTask {
    block: u64,
    provider: u64,
    context: u64,
    state: Arc<ServicesState>,
    step: u8,
    answer: u64,
}

impl CallbackTask for GetResultTask {
    fn resume(
        &mut self,
        result: u64,
        _teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if self.step == 0 {
            self.answer = result & 0xffff_ffff;
            // Cleanup is the operation's final provider invocation, with
            // fresh zeroed provider data; the recorded terminal words are
            // published below once the operation leaves the table.
            let data = write_provider_data(memory, self.block, 0, 0, self.context)?;
            self.step = 1;
            return Ok(CallbackStep::Call {
                entry: self.provider,
                args: [OP_CLEANUP, data, 0, 0],
            });
        }
        // Read the recorded terminal values and remove the operation in one
        // critical section: the two used to take the table separately.
        let recorded = {
            let mut ops = lock_ops(&self.state);
            let recorded = ops.recorded_status(self.block);
            ops.ops.remove(&self.block);
            recorded
        };
        // The operation leaves the host table here; guest-side pollers
        // keep reading the terminal words from the block itself.
        if let Some((result, size)) = recorded {
            let _ = publish_async_status(memory, self.block, result, size);
        }
        Ok(CallbackStep::Return(self.answer))
    }
}

fn guest_hresult_err(error: u32) -> u64 {
    HResult::from_win32(error).guest_return()
}

#[cfg(test)]
mod tests {
    #[test]
    fn wave80_duplicate_begin_preserves_original_operation() {
        let (state, mut memory, mut args, queue) = begin_fixture();

        let block = 0x1400;
        args.rcx = block;

        memory.write_u64(block, queue).unwrap();

        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call { .. })
        ));

        assert_eq!(
            state.xasync_ops.lock().unwrap().active_runtime_resources(),
            1
        );

        args.rdx = 0x9999;

        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Return(E_INVALIDARG))
        ));

        {
            let ops = state.xasync_ops.lock().unwrap();

            assert_eq!(ops.ops.len(), 1);
            assert_eq!(ops.ops.get(&block).unwrap().context, 0x55);
        }

        assert_eq!(memory.read_u64(block + 48).unwrap(), 0x55);
    }

    use super::*;
    use crate::cpu::CpuState;
    use crate::import_table::ImportName;
    use crate::memory::MemoryPermissions;
    use crate::services::{MockClock, register_standard_services};

    #[test]
    fn complete_refuses_an_overflowing_callback_address() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state);
        let args_cpu = CpuState::new(0, 0);
        let mut args = Win64Args::new(&args_cpu);
        args.rcx = u64::MAX;
        assert_eq!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XAsyncComplete".into()),
                    &args,
                    0,
                    &mut GuestMemory::new(),
                    0,
                )
                .err(),
            Some(ExitReason::MemoryFault(MemoryError::Overflow))
        );
    }

    fn begin_fixture() -> (Arc<ServicesState>, GuestMemory, Win64Args, u64) {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let create_queue = registry
            .resolve(MODULE, &ImportName::Name("XTaskQueueCreate".into()))
            .unwrap();

        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let provider = 0x3000;
        memory
            .map_region_with_data(provider, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();

        let mut cpu = CpuState::new(0, 0x1100);
        let mut args = Win64Args::new(&cpu);
        let queue_slot = 0x1200;
        args.r8 = queue_slot;
        assert_eq!((create_queue.handler)(&args, &mut cpu, &mut memory), Ok(0));
        let queue = memory.read_u64(queue_slot).unwrap();
        memory.write_u64(args.rsp + 40, provider).unwrap();
        args.rdx = 0x55;
        args.r8 = 0;
        (state, memory, args, queue)
    }

    #[test]
    fn lxxx_run_submission_errors_rollback_only_the_failed_operation() {
        let (state, _memory, _args, queue) = begin_fixture();
        let failed = 0x1400;
        let retained = 0x1500;
        let insert = |block| {
            state.xasync_ops.lock().unwrap().ops.insert(
                block,
                AsyncOp {
                    provider: 0,
                    context: 0x3000,
                    identity: 0,
                    result: None,
                    result_size: 0,
                    queue,
                    generation: 0,
                },
            );
        };
        insert(retained);
        insert(failed);
        let rejected = guest_hresult_err(995);
        assert!(matches!(
            finish_run_submission(&state, failed, Ok(Err(rejected))),
            Ok(CallbackStart::Return(hr)) if hr == rejected
        ));
        assert!(!state.xasync_ops.lock().unwrap().ops.contains_key(&failed));
        insert(failed);
        assert!(matches!(
            finish_run_submission(&state, failed, Err(ExitReason::ServiceAbiViolation)),
            Err(ExitReason::ServiceAbiViolation)
        ));
        let ops = state.xasync_ops.lock().unwrap();
        assert!(!ops.ops.contains_key(&failed));
        assert!(ops.ops.contains_key(&retained));
        assert_eq!(ops.active_runtime_resources(), 1);
    }

    #[test]
    fn lxxx_run_invalid_completion_callback_never_publishes_operation() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        args.rdx = 0x3000;
        memory.write_u64(block, queue).unwrap();
        memory
            .write_u64(block + BLOCK_CALLBACK, 0xdead0000)
            .unwrap();
        assert!(matches!(
            xasync_run_start(&state, &args, 0, &mut memory),
            Ok(CallbackStart::Return(E_INVALIDARG))
        ));
        assert!(!state.xasync_ops.lock().unwrap().ops.contains_key(&block));
        // The same block is usable after correcting the invalid pointer.
        memory.write_u64(block + BLOCK_CALLBACK, 0).unwrap();
        assert!(matches!(
            xasync_run_start(&state, &args, 0, &mut memory),
            Ok(CallbackStart::Return(0))
        ));
        assert!(state.xasync_ops.lock().unwrap().ops.contains_key(&block));
    }

    #[test]
    fn lxxxi_begin_rejects_invalid_completion_without_mutation() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        memory.write_u64(block, queue).unwrap();
        let sentinel = [0xa5; 32];
        memory
            .write_bytes(block + BLOCK_INTERNAL, &sentinel)
            .unwrap();
        // One mapped but non-executable address and one unmapped address.
        for invalid in [0x1500, 0xdead0000] {
            memory.write_u64(block + BLOCK_CALLBACK, invalid).unwrap();
            assert!(matches!(
                xasync_begin_start(&state, &args, &mut memory),
                Ok(CallbackStart::Return(E_INVALIDARG))
            ));
            assert!(!state.xasync_ops.lock().unwrap().ops.contains_key(&block));
            let mut observed = [0; 32];
            memory
                .read_bytes(block + BLOCK_INTERNAL, &mut observed)
                .unwrap();
            assert_eq!(observed, sentinel);
        }
        // Correct the pointer and reuse the exact same block.
        memory.write_u64(block + BLOCK_CALLBACK, 0x3000).unwrap();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call { entry: 0x3000, .. })
        ));
        assert_eq!(
            state.xasync_ops.lock().unwrap().active_runtime_resources(),
            1
        );
        assert_eq!(memory.read_u64(block + BLOCK_INTERNAL).unwrap(), block);
    }

    #[test]
    fn waiting_status_blocks_only_pending_operations() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1300;
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let status = registry
            .resolve(MODULE, &ImportName::Name("XAsyncGetStatus".into()))
            .unwrap();
        let complete = |args: &Win64Args, memory: &mut GuestMemory| {
            registry.start_callback_task(
                MODULE,
                &ImportName::Name("XAsyncComplete".into()),
                args,
                0,
                memory,
                0,
            )
        };
        let mut cpu = CpuState::new(0, args.rsp);
        memory.write_u64(block, queue).unwrap();
        args.rcx = block;
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call { .. })
        ));
        args.rdx = 0;
        assert_eq!(
            (status.handler)(&args, &mut cpu, &mut memory),
            Ok(E_PENDING)
        );
        args.rdx = 1;
        assert_eq!(
            (status.handler)(&args, &mut cpu, &mut memory),
            Err(ExitReason::GuestBlocked)
        );
        args.rcx = block + 64;
        // No operation is recorded there: the answer comes from the
        // guest-visible status word, and this fresh zeroed block reads
        // S_OK, as the reference's acquire of the same word does.
        assert_eq!((status.handler)(&args, &mut cpu, &mut memory), Ok(0));
        args.rcx = block;
        args.rdx = E_PENDING;
        assert!(matches!(
            complete(&args, &mut memory),
            Ok(CallbackStart::Return(0))
        ));
        args.rdx = 1;
        assert_eq!(
            (status.handler)(&args, &mut cpu, &mut memory),
            Err(ExitReason::GuestBlocked)
        );
        args.rdx = E_INVALIDARG;
        let CallbackStart::Call {
            mut task,
            args: callback_args,
            ..
        } = complete(&args, &mut memory).unwrap()
        else {
            panic!("failed operation must invoke Cleanup");
        };
        assert_eq!(callback_args[0], OP_CLEANUP);
        assert!(matches!(
            task.resume(0, 0, &mut memory),
            Ok(CallbackStep::Return(0))
        ));
        for wait in [0, 1] {
            args.rdx = wait;
            assert_eq!(
                (status.handler)(&args, &mut cpu, &mut memory),
                Ok(E_INVALIDARG)
            );
        }
    }

    #[test]
    fn begin_failure_completes_operation_and_runs_cleanup() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        memory.write_u64(block, queue).unwrap();
        memory.write_u64(block + BLOCK_CALLBACK, 0x3000).unwrap();
        let CallbackStart::Call {
            mut task,
            entry,
            args: begin_args,
        } = xasync_begin_start(&state, &args, &mut memory).unwrap()
        else {
            panic!("expected provider Begin call");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(begin_args[0], OP_BEGIN);
        // The provider's Begin returns a failure: the operation completes
        // with that failure and the provider sees Cleanup, its last call.
        let CallbackStep::Call { entry, args } = task.resume(E_INVALIDARG, 0, &mut memory).unwrap()
        else {
            panic!("failed Begin must invoke Cleanup");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args[0], OP_CLEANUP);
        assert!(matches!(
            task.resume(0, 0, &mut memory),
            Ok(CallbackStep::Return(0))
        ));
        let ops = state.xasync_ops.lock().unwrap();
        let op = ops.ops.get(&block).unwrap();
        assert_eq!(op.result, Some(E_INVALIDARG));
        assert_eq!(op.provider, 0);
        drop(ops);
        // The Cleanup provider-data write must not clobber the terminal
        // status words fail_operation published: guest pollers still see
        // the failure after Cleanup returns.
        let mut status_bytes = [0u8; 4];
        memory
            .read_bytes(block + BLOCK_INTERNAL + 8, &mut status_bytes)
            .unwrap();
        assert_eq!(i32::from_le_bytes(status_bytes), E_INVALIDARG as u32 as i32);
        assert_eq!(memory.read_u64(block + BLOCK_INTERNAL + 16).unwrap(), 0);
    }

    #[test]
    fn begin_publishes_e_pending_before_provider_begin() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        memory.write_u64(block, queue).unwrap();
        let CallbackStart::Call {
            task: _provider_not_yet_run,
            entry,
            args: begin_args,
        } = xasync_begin_start(&state, &args, &mut memory).unwrap()
        else {
            panic!("expected provider Begin call");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(begin_args[0], OP_BEGIN);
        // The memory the provider is about to read through its
        // provider-data pointer carries E_PENDING / size 0 in the status
        // words (at +8/+16, aliasing bufferSize/buffer), not the zeroed
        // provider-data fields — so a raw poller never sees S_OK here.
        let data = begin_args[1];
        assert_eq!(data, block + BLOCK_INTERNAL);
        let mut status_bytes = [0u8; 4];
        memory.read_bytes(data + 8, &mut status_bytes).unwrap();
        assert_eq!(i32::from_le_bytes(status_bytes), E_PENDING as u32 as i32);
        assert_eq!(memory.read_u64(data + 8).unwrap(), E_PENDING);
        assert_eq!(memory.read_u64(data + 16).unwrap(), 0);
        assert_eq!(
            state
                .xasync_ops
                .lock()
                .unwrap()
                .ops
                .get(&block)
                .unwrap()
                .result,
            None
        );
    }

    #[test]
    fn cancel_without_self_complete_completes_e_abort_and_queues_completion() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        memory.write_u64(block, queue).unwrap();
        memory.write_u64(block + BLOCK_CALLBACK, 0x3000).unwrap();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call { .. })
        ));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let CallbackStart::Call {
            mut task,
            entry,
            args: cancel_args,
        } = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XAsyncCancel".into()),
                &Win64Args {
                    rcx: block,
                    rdx: 0,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap()
        else {
            panic!("pending provider operation must invoke OP_CANCEL");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(cancel_args[0], OP_CANCEL);
        // The provider returns without self-completing (no XAsyncComplete
        // in between): drive any inline completion/Cleanup calls it
        // chains, feeding success answers.
        loop {
            match task.resume(0, 0, &mut memory).unwrap() {
                CallbackStep::Call { .. } => continue,
                CallbackStep::Return(answer) => {
                    assert_eq!(answer, 0);
                    break;
                }
            }
        }
        {
            let ops = state.xasync_ops.lock().unwrap();
            let op = ops.ops.get(&block).unwrap();
            assert_eq!(op.result, Some(E_ABORT));
            assert_eq!(op.provider, 0);
        }
        // Guest-visible words carry the terminal E_ABORT, retained after
        // the Cleanup provider-data write.
        let mut status_bytes = [0u8; 4];
        memory
            .read_bytes(block + BLOCK_INTERNAL + 8, &mut status_bytes)
            .unwrap();
        assert_eq!(i32::from_le_bytes(status_bytes), E_ABORT as u32 as i32);
        assert_eq!(memory.read_u64(block + BLOCK_INTERNAL + 16).unwrap(), 0);
        // The completion routine was queued on the completion port
        // (manual queue, port 1): dispatching it runs it with the block.
        let CallbackStart::Call {
            task: mut dispatch_task,
            entry,
            args: dispatch_args,
        } = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XTaskQueueDispatch".into()),
                &Win64Args {
                    rcx: queue,
                    rdx: 1,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap()
        else {
            panic!("E_ABORT completion must be queued on the completion port");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(dispatch_args, [block, 0, 0, 0]);
        assert!(matches!(
            dispatch_task.resume(0, 0, &mut memory),
            Ok(CallbackStep::Return(1))
        ));
    }

    #[test]
    fn begin_reclaims_completed_failure_block_for_reuse() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        memory.write_u64(block, queue).unwrap();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call { .. })
        ));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        // Complete with a failure and zero size, driving Cleanup to done.
        let start = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XAsyncComplete".into()),
                &Win64Args {
                    rcx: block,
                    rdx: E_INVALIDARG,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap();
        let CallbackStart::Call { mut task, .. } = start else {
            panic!("failed completion must invoke Cleanup");
        };
        assert!(matches!(
            task.resume(0, 0, &mut memory),
            Ok(CallbackStep::Return(0))
        ));
        // The reused stack block may Begin again instead of E_INVALIDARG.
        let CallbackStart::Call {
            entry,
            args: begin_again,
            ..
        } = xasync_begin_start(&state, &args, &mut memory).unwrap()
        else {
            panic!("completed failure block must be reclaimable by Begin");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(begin_again[0], OP_BEGIN);
        let ops = state.xasync_ops.lock().unwrap();
        assert_eq!(ops.ops.get(&block).unwrap().result, None);
    }

    #[test]
    fn complete_on_terminated_queue_runs_completion_inline() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        memory.write_u64(block, queue).unwrap();
        memory.write_u64(block + BLOCK_CALLBACK, 0x3000).unwrap();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call { .. })
        ));
        state
            .gdk_queues
            .lock()
            .unwrap()
            .terminate(queue, 0, 0, std::time::Instant::now(), None, None)
            .unwrap();
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let start = registry.start_callback_task(
            MODULE,
            &ImportName::Name("XAsyncComplete".into()),
            &Win64Args {
                rcx: block,
                rdx: 0,
                r8: 0,
                r9: 0,
                rsp: 0x1800,
            },
            0,
            &mut memory,
            0,
        );
        let CallbackStart::Call {
            mut task,
            entry,
            args: complete_args,
        } = start.unwrap()
        else {
            panic!("completion routine must run inline on a terminated queue");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(complete_args, [block, 0, 0, 0]);
        let CallbackStep::Call { entry, args } = task.resume(0, 0, &mut memory).unwrap() else {
            panic!("expected provider Cleanup after inline completion");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args[0], OP_CLEANUP);
        assert!(matches!(
            task.resume(0, 0, &mut memory),
            Ok(CallbackStep::Return(0))
        ));
        assert_eq!(
            state
                .xasync_ops
                .lock()
                .unwrap()
                .ops
                .get(&block)
                .unwrap()
                .result,
            Some(0)
        );
    }

    #[test]
    fn complete_publishes_terminal_status_words_to_guest_block() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        memory.write_u64(block, queue).unwrap();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call { .. })
        ));
        let failure: u64 = 0x8000_4005;
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let start = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XAsyncComplete".into()),
                &Win64Args {
                    rcx: block,
                    rdx: failure,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap();
        // Drive provider Cleanup to completion, feeding success answers.
        let mut start = start;
        for _ in 0..8 {
            match start {
                CallbackStart::Call { mut task, .. } => {
                    start = match task.resume(0, 0, &mut memory).unwrap() {
                        CallbackStep::Call { entry, args } => {
                            CallbackStart::Call { task, entry, args }
                        }
                        CallbackStep::Return(_) => break,
                    };
                }
                CallbackStart::Return(_) => break,
            }
        }
        let mut status_bytes = [0u8; 4];
        memory
            .read_bytes(block + BLOCK_INTERNAL + 8, &mut status_bytes)
            .unwrap();
        let status = i32::from_le_bytes(status_bytes);
        let size = memory.read_u64(block + BLOCK_INTERNAL + 16).unwrap();
        assert_eq!(status, failure as u32 as i32);
        assert_eq!(size, 0);
    }

    #[test]
    fn schedule_dowork_provider_observes_zero_buffer_size() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        memory.write_u64(block, queue).unwrap();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call { .. })
        ));
        // Begin published E_PENDING into the alias slot; scheduling must
        // hand the DoWork provider fresh zeroed provider data instead.
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XAsyncSchedule".into()),
                    &Win64Args {
                        rcx: block,
                        rdx: 0,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));
        assert_eq!(memory.read_u64(block + BLOCK_INTERNAL).unwrap(), block);
        assert_eq!(memory.read_u64(block + BLOCK_INTERNAL + 8).unwrap(), 0);
        assert_eq!(memory.read_u64(block + BLOCK_INTERNAL + 16).unwrap(), 0);
        assert_eq!(memory.read_u64(block + BLOCK_INTERNAL + 24).unwrap(), 0x55);
        // At provider entry on dispatch the same fields still read zero.
        let CallbackStart::Call {
            task: _dispatch_task,
            entry,
            args: dowork_args,
        } = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XTaskQueueDispatch".into()),
                &Win64Args {
                    rcx: queue,
                    rdx: 0,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap()
        else {
            panic!("scheduled DoWork must be dispatched to the provider");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(dowork_args[0], OP_DO_WORK);
        assert_eq!(memory.read_u64(dowork_args[1] + 8).unwrap(), 0);
    }

    #[test]
    fn cancel_and_cleanup_providers_observe_zero_buffer_size() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        memory.write_u64(block, queue).unwrap();
        memory.write_u64(block + BLOCK_CALLBACK, 0x3000).unwrap();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call { .. })
        ));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let status = registry
            .resolve(MODULE, &ImportName::Name("XAsyncGetStatus".into()))
            .unwrap();
        let mut cpu = CpuState::new(0, 0x1800);
        let CallbackStart::Call {
            mut task,
            entry,
            args: cancel_args,
        } = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XAsyncCancel".into()),
                &Win64Args {
                    rcx: block,
                    rdx: 0,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap()
        else {
            panic!("pending provider operation must invoke OP_CANCEL");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(cancel_args[0], OP_CANCEL);
        // The Cancel provider observes fresh zeroed buffer fields...
        assert_eq!(memory.read_u64(cancel_args[1] + 8).unwrap(), 0);
        assert_eq!(memory.read_u64(cancel_args[1] + 16).unwrap(), 0);
        // ...while an API poller during the call still sees the pending
        // operation, not the zeroed alias words.
        let poll = Win64Args {
            rcx: block,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0x1800,
        };
        assert_eq!(
            (status.handler)(&poll, &mut cpu, &mut memory),
            Ok(E_PENDING)
        );
        // Drive the provider returns: the chained Cleanup provider must
        // also observe zeroed buffer fields.
        let mut saw_cleanup = false;
        loop {
            match task.resume(0, 0, &mut memory).unwrap() {
                CallbackStep::Call {
                    args: call_args, ..
                } => {
                    if call_args[0] == OP_CLEANUP {
                        saw_cleanup = true;
                        assert_eq!(memory.read_u64(call_args[1] + 8).unwrap(), 0);
                        assert_eq!(memory.read_u64(call_args[1] + 16).unwrap(), 0);
                    }
                }
                CallbackStep::Return(answer) => {
                    assert_eq!(answer, 0);
                    break;
                }
            }
        }
        assert!(saw_cleanup, "cancel must chain provider Cleanup");
        // After the calls return, the terminal E_ABORT words are back.
        let mut status_bytes = [0u8; 4];
        memory
            .read_bytes(block + BLOCK_INTERNAL + 8, &mut status_bytes)
            .unwrap();
        assert_eq!(i32::from_le_bytes(status_bytes), E_ABORT as u32 as i32);
        assert_eq!(memory.read_u64(block + BLOCK_INTERNAL + 16).unwrap(), 0);
        assert_eq!((status.handler)(&poll, &mut cpu, &mut memory), Ok(E_ABORT));
    }

    #[test]
    fn status_and_size_after_get_result_read_terminal_guest_words() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        let buffer = 0x1500;
        let used = 0x1600;
        let out = 0x1700;
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        state.xasync_ops.lock().unwrap().ops.insert(
            block,
            AsyncOp {
                provider: 0x3000,
                context: 0x55,
                identity: 0,
                result: Some(0),
                result_size: 16,
                queue,
                generation: 0,
            },
        );
        memory.write_u64(args.rsp + 40, used).unwrap();
        args.rcx = block;
        args.rdx = 0;
        args.r8 = 16;
        args.r9 = buffer;
        let CallbackStart::Call {
            mut task,
            args: call_args,
            ..
        } = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XAsyncGetResult".into()),
                &args,
                0,
                &mut memory,
                0,
            )
            .unwrap()
        else {
            panic!("valid GetResult must invoke the provider");
        };
        // The meaningful-buffer GetResult write stays: bufferSize and
        // buffer carry the caller's retrieval buffer.
        assert_eq!(call_args[0], OP_GET_RESULT);
        assert_eq!(memory.read_u64(call_args[1] + 8).unwrap(), 16);
        assert_eq!(memory.read_u64(call_args[1] + 16).unwrap(), buffer);
        // The chained Cleanup provider observes zeroed buffer fields.
        let CallbackStep::Call {
            args: cleanup_args, ..
        } = task.resume(0, 0, &mut memory).unwrap()
        else {
            panic!("GetResult must chain provider Cleanup");
        };
        assert_eq!(cleanup_args[0], OP_CLEANUP);
        assert_eq!(memory.read_u64(cleanup_args[1] + 8).unwrap(), 0);
        assert!(matches!(
            task.resume(0, 0, &mut memory),
            Ok(CallbackStep::Return(0))
        ));
        assert!(!state.xasync_ops.lock().unwrap().ops.contains_key(&block));
        // The operation has left the table; status and size now answer
        // from the terminal guest words: S_OK and the payload size 16.
        let status = registry
            .resolve(MODULE, &ImportName::Name("XAsyncGetStatus".into()))
            .unwrap();
        let result_size = registry
            .resolve(MODULE, &ImportName::Name("XAsyncGetResultSize".into()))
            .unwrap();
        let mut cpu = CpuState::new(0, 0x1800);
        let query = Win64Args {
            rcx: block,
            rdx: out,
            r8: 0,
            r9: 0,
            rsp: 0x1800,
        };
        assert_eq!(
            (status.handler)(&query, &mut cpu, &mut memory),
            Ok(0),
            "GetStatus after GetResult must return the terminal status"
        );
        memory.write_u64(out, u64::MAX).unwrap();
        assert_eq!((result_size.handler)(&query, &mut cpu, &mut memory), Ok(0));
        assert_eq!(memory.read_u64(out).unwrap(), 16);
        // A terminal failure word left in the block answers as-is, and
        // GetResultSize returns it without touching the output.
        memory
            .write_bytes(
                block + BLOCK_INTERNAL + 8,
                &(E_ABORT as u32 as i32).to_le_bytes(),
            )
            .unwrap();
        memory.write_u64(out, u64::MAX).unwrap();
        assert_eq!((status.handler)(&query, &mut cpu, &mut memory), Ok(E_ABORT));
        assert_eq!(
            (result_size.handler)(&query, &mut cpu, &mut memory),
            Ok(E_ABORT)
        );
        assert_eq!(memory.read_u64(out).unwrap(), u64::MAX);
        // A fresh zeroed block reads S_OK / size 0 from its words; a
        // null block keeps E_INVALIDARG.
        let fresh = Win64Args {
            rcx: 0x1900,
            rdx: out,
            r8: 0,
            r9: 0,
            rsp: 0x1800,
        };
        assert_eq!((status.handler)(&fresh, &mut cpu, &mut memory), Ok(0));
        memory.write_u64(out, u64::MAX).unwrap();
        assert_eq!((result_size.handler)(&fresh, &mut cpu, &mut memory), Ok(0));
        assert_eq!(memory.read_u64(out).unwrap(), 0);
        let null_block = Win64Args {
            rcx: 0,
            rdx: out,
            r8: 0,
            r9: 0,
            rsp: 0x1800,
        };
        assert_eq!(
            (status.handler)(&null_block, &mut cpu, &mut memory),
            Ok(E_INVALIDARG)
        );
        assert_eq!(
            (result_size.handler)(&null_block, &mut cpu, &mut memory),
            Ok(E_INVALIDARG)
        );
    }

    #[test]
    fn stale_scheduled_work_is_dropped_without_invoking_provider() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        memory.write_u64(block, queue).unwrap();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call { .. })
        ));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XAsyncSchedule".into()),
                    &Win64Args {
                        rcx: block,
                        rdx: 0,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));
        // The block is completed and reused for a new operation generation
        // before the scheduled DoWork is ever dispatched.
        {
            let mut ops = state.xasync_ops.lock().unwrap();
            ops.ops.remove(&block);
            ops.ops.insert(
                block,
                AsyncOp {
                    provider: 0x3000,
                    context: 0x66,
                    identity: 0,
                    result: None,
                    result_size: 0,
                    queue,
                    generation: 999,
                },
            );
        }
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XTaskQueueDispatch".into()),
                    &Win64Args {
                        rcx: queue,
                        rdx: 0,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(1)
        ));
        let ops = state.xasync_ops.lock().unwrap();
        let op = ops.ops.get(&block).unwrap();
        assert_eq!(op.generation, 999);
        assert_eq!(op.result, None);
    }

    #[test]
    fn cancelled_scheduled_work_aborts_instead_of_running_dowork() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        memory.write_u64(block, queue).unwrap();
        memory.write_u64(block + BLOCK_CALLBACK, 0x3000).unwrap();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call { .. })
        ));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XAsyncSchedule".into()),
                    &Win64Args {
                        rcx: block,
                        rdx: 0,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));
        state
            .gdk_queues
            .lock()
            .unwrap()
            .terminate(queue, 0, 0, std::time::Instant::now(), None, None)
            .unwrap();
        let CallbackStart::Call {
            mut task,
            entry,
            args: dispatch_args,
        } = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XTaskQueueDispatch".into()),
                &Win64Args {
                    rcx: queue,
                    rdx: 0,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap()
        else {
            panic!("cancelled scheduled work must complete, not run DoWork");
        };
        // First the completion routine (inline, the port is terminated),
        // then the provider's Cleanup; DoWork never runs.
        assert_eq!(entry, 0x3000);
        assert_eq!(dispatch_args, [block, 0, 0, 0]);
        let CallbackStep::Call { entry, args } = task.resume(0, 0, &mut memory).unwrap() else {
            panic!("expected provider Cleanup after abort");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args[0], OP_CLEANUP);
        assert!(matches!(
            task.resume(0, 0, &mut memory),
            Ok(CallbackStep::Return(1))
        ));
        let ops = state.xasync_ops.lock().unwrap();
        let op = ops.ops.get(&block).unwrap();
        assert_eq!(op.result, Some(0x8000_4004));
        assert_eq!(op.provider, 0);
    }

    #[test]
    fn lxxix_result_buffer_rejection_preserves_operation() {
        for provider_result in [0u64, E_INVALIDARG] {
            let (state, mut memory, mut args, queue) = begin_fixture();
            let block = 0x1400;
            let buffer = 0x1500;
            let used = 0x1600;
            let mut registry = ImportRegistry::new();
            register_standard_services(&mut registry, Arc::clone(&state));
            state.xasync_ops.lock().unwrap().ops.insert(
                block,
                AsyncOp {
                    provider: 0x3000,
                    context: 0x55,
                    identity: 0,
                    result: Some(0),
                    result_size: 16,
                    queue,
                    generation: 0,
                },
            );
            memory.write_u64(args.rsp + 40, used).unwrap();
            memory.write_u64(used, u64::MAX).unwrap();
            let sentinel = [0xa5; 32];
            memory
                .write_bytes(block + BLOCK_INTERNAL, &sentinel)
                .unwrap();
            args.rcx = block;
            args.rdx = 0;
            args.r8 = 8;
            args.r9 = buffer;
            let invoke = |args: &Win64Args, memory: &mut GuestMemory| {
                registry.start_callback_task(
                    MODULE,
                    &ImportName::Name("XAsyncGetResult".into()),
                    args,
                    0,
                    memory,
                    0,
                )
            };
            assert!(matches!(
                invoke(&args, &mut memory),
                Ok(CallbackStart::Return(0x8007_007a))
            ));
            assert_eq!(memory.read_u64(used).unwrap(), u64::MAX);
            let mut observed = [0; 32];
            memory
                .read_bytes(block + BLOCK_INTERNAL, &mut observed)
                .unwrap();
            assert_eq!(observed, sentinel);
            assert_eq!(
                state.xasync_ops.lock().unwrap().active_runtime_resources(),
                1
            );
            args.r8 = 16;
            args.r9 = 0;
            assert!(matches!(
                invoke(&args, &mut memory),
                Ok(CallbackStart::Return(E_INVALIDARG))
            ));
            args.r9 = 0xdead0000;
            assert!(matches!(
                invoke(&args, &mut memory),
                Err(ExitReason::MemoryFault(_))
            ));
            assert_eq!(memory.read_u64(used).unwrap(), u64::MAX);
            args.r9 = buffer;
            let CallbackStart::Call {
                mut task, args: cb, ..
            } = invoke(&args, &mut memory).unwrap()
            else {
                panic!("valid retry must invoke provider")
            };
            assert_eq!(cb[0], OP_GET_RESULT);
            assert_eq!(memory.read_u64(used).unwrap(), 16);
            // A preflight rejection must not retire the operation. Once the
            // provider is invoked, its result is terminal, including failure.
            assert!(matches!(
                task.resume(provider_result, 0, &mut memory),
                Ok(CallbackStep::Call {
                    args: [OP_CLEANUP, _, _, _],
                    ..
                })
            ));
            assert_eq!(
                state.xasync_ops.lock().unwrap().active_runtime_resources(),
                1
            );
            assert!(matches!(
                task.resume(0, 0, &mut memory),
                Ok(CallbackStep::Return(hr)) if hr == provider_result
            ));
            assert!(!state.xasync_ops.lock().unwrap().ops.contains_key(&block));
            assert_eq!(
                state.xasync_ops.lock().unwrap().active_runtime_resources(),
                0
            );
        }
    }

    #[test]
    fn begin_does_not_publish_or_write_partially_when_provider_data_is_unmapped() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1fd8;
        let data = 0x1ff0;
        memory.write_u64(block, queue).unwrap();
        let sentinel = [0xa5; 16];
        memory.write_bytes(data, &sentinel).unwrap();
        args.rcx = block;

        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
                0x2000
            )))
        ));
        let mut observed = [0; 16];
        memory.read_bytes(data, &mut observed).unwrap();
        assert_eq!(observed, sentinel);
        assert!(!state.xasync_ops.lock().unwrap().ops.contains_key(&block));

        memory
            .map_region(0x2000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call {
                entry: 0x3000,
                args: [OP_BEGIN, 0x1ff0, 0, 0],
                ..
            })
        ));
        assert_eq!(memory.read_u64(data).unwrap(), block);
        assert_eq!(memory.read_u64(data + 24).unwrap(), args.rdx);
        assert!(state.xasync_ops.lock().unwrap().ops.contains_key(&block));
    }

    #[test]
    fn begin_validates_the_header_before_writing_provider_data() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x4000;
        let context = 0x4008;
        let data = 0x4018;
        let sentinel = [0xa5; 32];
        args.rcx = block;
        memory
            .map_region_with_data(block, 8, MemoryPermissions::READ_ONLY, &queue.to_le_bytes())
            .unwrap();
        memory
            .map_region_with_data(data, 32, MemoryPermissions::READ_WRITE, &sentinel)
            .unwrap();

        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(address))) if address == context
        ));
        let mut observed = [0; 32];
        memory.read_bytes(data, &mut observed).unwrap();
        assert_eq!(observed, sentinel);
        assert!(!state.xasync_ops.lock().unwrap().ops.contains_key(&block));

        memory
            .map_region(context, 16, MemoryPermissions::READ_ONLY)
            .unwrap();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call {
                entry: 0x3000,
                args: [OP_BEGIN, 0x4018, 0, 0],
                ..
            })
        ));
        assert_eq!(memory.read_u64(data).unwrap(), block);
        assert!(state.xasync_ops.lock().unwrap().ops.contains_key(&block));
    }

    #[test]
    fn begin_takes_the_operation_table_once() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        memory.write_u64(block, queue).unwrap();

        reset_ops_lock_acquisitions();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call { .. })
        ));
        assert_eq!(
            ops_lock_acquisitions(),
            1,
            "Begin must enter the table once"
        );

        // A duplicate Begin rejects from the same single critical section.
        reset_ops_lock_acquisitions();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Return(E_INVALIDARG))
        ));
        assert_eq!(
            ops_lock_acquisitions(),
            1,
            "a rejected Begin must still enter the table once"
        );

        // Re-publishing the recorded words is one lookup under one hold.
        reset_ops_lock_acquisitions();
        republish_async_status(&state, &mut memory, block);
        assert_eq!(
            ops_lock_acquisitions(),
            1,
            "republish must enter the table once"
        );
    }

    #[test]
    fn get_result_takes_the_operation_table_once_per_stage() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        let buffer = 0x1500;
        let used = 0x1600;
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        state.xasync_ops.lock().unwrap().ops.insert(
            block,
            AsyncOp {
                provider: 0x3000,
                context: 0x55,
                identity: 0,
                result: Some(0),
                result_size: 16,
                queue,
                generation: 0,
            },
        );
        memory.write_u64(args.rsp + 40, used).unwrap();
        args.rcx = block;
        args.rdx = 0;
        args.r8 = 16;
        args.r9 = buffer;

        reset_ops_lock_acquisitions();
        let CallbackStart::Call { mut task, .. } = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XAsyncGetResult".into()),
                &args,
                0,
                &mut memory,
                0,
            )
            .unwrap()
        else {
            panic!("valid GetResult must invoke the provider");
        };
        assert_eq!(
            ops_lock_acquisitions(),
            1,
            "the GetResult entry must take the table once"
        );

        // Entering provider Cleanup does not need the table.
        reset_ops_lock_acquisitions();
        assert!(matches!(
            task.resume(0, 0, &mut memory),
            Ok(CallbackStep::Call { .. })
        ));
        assert_eq!(
            ops_lock_acquisitions(),
            0,
            "Cleanup entry must not take the table"
        );

        // Retiring the operation reads the recorded words and removes it
        // under one hold.
        reset_ops_lock_acquisitions();
        assert!(matches!(
            task.resume(0, 0, &mut memory),
            Ok(CallbackStep::Return(0))
        ));
        assert_eq!(
            ops_lock_acquisitions(),
            1,
            "GetResult retirement must take the table once"
        );
    }

    #[test]
    fn complete_takes_the_operation_table_once_and_wakes_once() {
        for immediate in [false, true] {
            let (state, mut memory, mut args, manual_queue) = begin_fixture();
            let mut registry = ImportRegistry::new();
            register_standard_services(&mut registry, Arc::clone(&state));
            let queue = if immediate {
                let create = registry
                    .resolve(MODULE, &ImportName::Name("XTaskQueueCreate".into()))
                    .unwrap();
                let mut cpu = CpuState::new(0, 0x1100);
                let create_args = Win64Args {
                    rcx: 3,
                    rdx: 3,
                    r8: 0x1200,
                    r9: 0,
                    rsp: 0x1100,
                };
                assert_eq!((create.handler)(&create_args, &mut cpu, &mut memory), Ok(0));
                memory.read_u64(0x1200).unwrap()
            } else {
                manual_queue
            };
            let block = 0x1400;
            args.rcx = block;
            memory.write_u64(block, queue).unwrap();
            memory.write_u64(block + BLOCK_CALLBACK, 0x3000).unwrap();
            assert!(matches!(
                xasync_begin_start(&state, &args, &mut memory),
                Ok(CallbackStart::Call { .. })
            ));

            let before = state.hooks.wake_generation();
            reset_ops_lock_acquisitions();
            let _ = registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XAsyncComplete".into()),
                    &Win64Args {
                        rcx: block,
                        rdx: 0,
                        r8: 16,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap();
            assert_eq!(
                ops_lock_acquisitions(),
                1,
                "Complete must enter the table once (immediate={immediate})"
            );
            assert_eq!(
                state.hooks.wake_generation() - before,
                1,
                "Complete must wake once (immediate={immediate})"
            );
        }
    }

    #[test]
    fn complete_from_run_takes_the_operation_table_once_and_wakes_once() {
        let (state, mut memory, mut args, queue) = begin_fixture();
        let block = 0x1400;
        args.rcx = block;
        memory.write_u64(block, queue).unwrap();
        memory.write_u64(block + BLOCK_CALLBACK, 0x3000).unwrap();
        assert!(matches!(
            xasync_begin_start(&state, &args, &mut memory),
            Ok(CallbackStart::Call { .. })
        ));

        let before = state.hooks.wake_generation();
        reset_ops_lock_acquisitions();
        assert!(
            complete_from_run(&state, 0, &mut memory, block, 0)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            ops_lock_acquisitions(),
            1,
            "a completion must enter the table once"
        );
        assert_eq!(
            state.hooks.wake_generation() - before,
            1,
            "a completion must wake once"
        );
    }
}

/// The status a native offline completion left at `block`, for result
/// retrievals that carry no payload: the recorded result, `E_PENDING`
/// while the operation is still recorded pending, or `E_INVALIDARG` when
/// no operation is recorded at the block at all.
pub(super) fn native_offline_status(state: &ServicesState, block: u64) -> u64 {
    let ops = lock_ops(state);
    match ops.ops.get(&block) {
        None => E_INVALIDARG,
        Some(op) => op.result.unwrap_or(E_PENDING),
    }
}

pub(super) fn complete_native_offline(
    state: &ServicesState,
    memory: &mut GuestMemory,
    block: u64,
    result: u64,
) -> Result<u64, ExitReason> {
    if block == 0 {
        return Ok(E_INVALIDARG);
    }
    memory
        .validate_access(block, 56, "write")
        .map_err(ExitReason::MemoryFault)?;
    let queue = match resolve_queue(
        state,
        memory.read_u64(block).map_err(ExitReason::MemoryFault)?,
    ) {
        Ok(queue) => queue,
        Err(error) => return Ok(error),
    };
    let callback = memory
        .read_u64(block_field(block, BLOCK_CALLBACK)?)
        .map_err(ExitReason::MemoryFault)?;
    if callback != 0 && memory.fetch_instruction_byte(callback).is_err() {
        return Ok(E_INVALIDARG);
    }
    {
        let mut ops = lock_ops(state);
        // A completed native-offline op has no payload GetResult can
        // consume (result_size == 0, terminal result published), so a
        // reused stack block may Begin again: reclaim it instead of
        // wedging every retry on this block with E_INVALIDARG forever
        // (mirrors the provider begin reclaim above). A still-pending
        // op owns the block and keeps rejecting.
        if let Some(old) = ops.ops.get(&block) {
            let reclaimable = old
                .result
                .is_some_and(|result| (result as u32 as i32) < 0 || old.result_size == 0);
            if !reclaimable {
                return Ok(E_INVALIDARG);
            }
            ops.ops.remove(&block);
        }
        if ops.ops.len() >= 256 {
            // At the cap, evict one completed op (any reclaimable entry)
            // rather than failing every later offline completion for the
            // life of the process; pending ops are never evicted.
            let victim = ops.ops.iter().find_map(|(key, old)| {
                old.result
                    .is_some_and(|result| (result as u32 as i32) < 0 || old.result_size == 0)
                    .then_some(*key)
            });
            match victim {
                Some(key) => {
                    ops.ops.remove(&key);
                }
                None => return Ok(E_INVALIDARG),
            }
        }
        // Publish the completed operation before the completion routine can
        // run anywhere, whatever port mode delivers it.
        let generation = ops.fresh_generation();
        ops.ops.insert(
            block,
            AsyncOp {
                provider: 0,
                context: 0,
                identity: 0,
                result: Some(result),
                result_size: 0,
                queue,
                generation,
            },
        );
    }
    // Publish terminal status/results-size into the guest block before any
    // completion routine can run, matching the ordinary completion path;
    // guest code polling the block words must observe completion here too.
    // The values are the ones just recorded, so this needs no second lock.
    let _ = publish_async_status(memory, block, result, 0);
    if callback != 0 {
        let mut queues = state.gdk_queues.lock().expect("GDK queue handle table");
        if let Err(error) = queues.schedule_completion(block, queue, callback) {
            drop(queues);
            // Mirror complete_from_run's refusal fallback as far as this
            // synchronous, task-less path can: retain the published
            // completed operation (terminal status words are already in
            // the block for pollers/GetStatus) instead of removing it and
            // dropping all trace of the completion, signal waiters, and
            // still return the scheduling error to the caller. Truly
            // inline-running the routine needs a CallbackStep/teb this
            // signature does not carry (its callers are synchronous
            // handlers in other modules), so it cannot be run here.
            state.gdk_queue_changed.notify_all();
            state.hooks.signal();
            return Ok(guest_hresult_err(error));
        }
    }
    state.gdk_queue_changed.notify_all();
    state.hooks.signal();
    Ok(0)
}

#[cfg(test)]
mod wave75_tests {
    use super::*;
    use crate::services::MockClock;

    #[test]
    fn wave75_default_fallback_resolves_live_queue() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));

        let first = resolve_queue(&state, 0).unwrap();
        assert_ne!(first, 0);
        assert_eq!(resolve_queue(&state, 0), Ok(first));

        assert!(state.gdk_queues.lock().unwrap().contains(first));
    }

    #[test]
    fn wave75_disabled_fallback_stays_disabled() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));

        state.gdk_queues.lock().unwrap().set_process_queue(0);

        assert_eq!(resolve_queue(&state, 0), Err(E_NO_TASK_QUEUE));
    }

    #[test]
    fn wave75_invalid_explicit_queue_is_rejected() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));

        assert_eq!(resolve_queue(&state, 0xdeadbeef), Err(E_INVALIDARG));
    }

    #[test]
    fn xasync_run_executes_work_and_completion_on_manual_and_immediate_ports() {
        use crate::cpu::CpuState;
        use crate::import_table::ImportName;
        use crate::memory::MemoryPermissions;
        use crate::services::register_standard_services;

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region_with_data(0x3000, 0x1000, MemoryPermissions::READ_EXECUTE, &[0xc3])
            .unwrap();
        let mut cpu = CpuState::new(0x1000, 0x1800);
        let create = registry
            .binding(MODULE, "XTaskQueueCreate")
            .unwrap()
            .handler
            .clone();
        let get_status = registry
            .binding(MODULE, "XAsyncGetStatus")
            .unwrap()
            .handler
            .clone();

        // 1) MANUAL queue: XAsyncRun queues work on port 0, completion on port 1.
        assert_eq!(
            create(
                &Win64Args {
                    rcx: 0,
                    rdx: 0,
                    r8: 0x1000,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let q_manual = memory.read_u64(0x1000).unwrap();
        let block = 0x1200;
        memory.write_u64(block, q_manual).unwrap();
        memory.write_u64(block + 16, 0x3000).unwrap();

        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XAsyncRun".into()),
                    &Win64Args {
                        rcx: block,
                        rdx: 0x3000,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));
        assert_eq!(
            get_status(
                &Win64Args {
                    rcx: block,
                    rdx: 0,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            E_PENDING
        );
        // XAsyncCancel on XAsyncRun is safe and does not fault.
        assert!(matches!(
            registry
                .start_callback_task(
                    MODULE,
                    &ImportName::Name("XAsyncCancel".into()),
                    &Win64Args {
                        rcx: block,
                        rdx: 0,
                        r8: 0,
                        r9: 0,
                        rsp: 0x1800,
                    },
                    0,
                    &mut memory,
                    0,
                )
                .unwrap(),
            CallbackStart::Return(0)
        ));

        // Dispatch port 0 -> runs work(block), returns 0x80004005 (E_FAIL) -> queues completion on port 1.
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XTaskQueueDispatch".into()),
                &Win64Args {
                    rcx: q_manual,
                    rdx: 0,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap()
        else {
            panic!("expected XAsyncRun work callback");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args, [block, 0, 0, 0]);
        assert!(matches!(
            task.resume(0x8000_4005, 0, &mut memory).unwrap(),
            CallbackStep::Return(1)
        ));
        assert_eq!(
            get_status(
                &Win64Args {
                    rcx: block,
                    rdx: 0,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0x8000_4005
        );
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XTaskQueueDispatch".into()),
                &Win64Args {
                    rcx: q_manual,
                    rdx: 1,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap()
        else {
            panic!("expected completion callback on port 1");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args, [block, 0, 0, 0]);
        assert!(matches!(
            task.resume(0, 0, &mut memory).unwrap(),
            CallbackStep::Return(1)
        ));

        // 2) IMMEDIATE queue: XAsyncRun invokes work then completion synchronously.
        assert_eq!(
            create(
                &Win64Args {
                    rcx: 3,
                    rdx: 3,
                    r8: 0x1008,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
        let q_imm = memory.read_u64(0x1008).unwrap();
        let block2 = 0x1280;
        memory.write_u64(block2, q_imm).unwrap();
        memory.write_u64(block2 + 16, 0x3000).unwrap();
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = registry
            .start_callback_task(
                MODULE,
                &ImportName::Name("XAsyncRun".into()),
                &Win64Args {
                    rcx: block2,
                    rdx: 0x3000,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                0,
                &mut memory,
                0,
            )
            .unwrap()
        else {
            panic!("expected immediate XAsyncRun work call");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args, [block2, 0, 0, 0]);
        let CallbackStep::Call { entry, args } = task.resume(0, 0, &mut memory).unwrap() else {
            panic!("expected immediate completion callback after work");
        };
        assert_eq!(entry, 0x3000);
        assert_eq!(args, [block2, 0, 0, 0]);
        assert!(matches!(
            task.resume(0, 0, &mut memory).unwrap(),
            CallbackStep::Return(0)
        ));
        assert_eq!(
            get_status(
                &Win64Args {
                    rcx: block2,
                    rdx: 0,
                    r8: 0,
                    r9: 0,
                    rsp: 0x1800,
                },
                &mut cpu,
                &mut memory,
            )
            .unwrap(),
            0
        );
    }
}
