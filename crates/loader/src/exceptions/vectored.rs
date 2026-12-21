// SPDX-License-Identifier: GPL-3.0-or-later

//! Vectored exception handlers (`AddVectoredExceptionHandler`).
//!
//! A vectored handler is called before the structured-exception search, with
//! an `EXCEPTION_POINTERS` naming the exception record and the context of the
//! raise or fault. It returns `EXCEPTION_CONTINUE_EXECUTION` to resume from
//! that (possibly edited) context or `EXCEPTION_CONTINUE_SEARCH` to let the
//! next handler, and then the SEH search, look at the exception. The list is
//! process-wide and ordered: a handler added with a nonzero `first` runs
//! before the ones already registered, otherwise after them.
//!
//! The list lives in `GuestMemory`, like the unhandled-exception filter,
//! because the scheduler already gives exception dispatch and service calls
//! exclusive access to it. Dispatch takes an ordered snapshot of the function
//! addresses before calling anything, so a handler that registers or removes
//! handlers affects later exceptions, not the current one, and no service
//! lock is held while a title handler runs.

use super::{
    Dispatch, EXCEPTION_CONTEXT_AT, EXCEPTION_NONCONTINUABLE, RECORD_AT, VECTORED_RETURN, fault,
    load_registers, walk,
};
use crate::cpu::{CpuState, ExitReason, Register};
use crate::memory::GuestMemory;

/// Most vectored handlers one process may have registered at once. Windows
/// documents no limit; this bounds the per-exception snapshot and dispatch.
pub(crate) const MAX_VECTORED_HANDLERS: usize = 64;

/// Most vectored handler calls one thread may have in flight. A handler that
/// faults is dispatched like any other exception; without a bound, handlers
/// that fault in turn would grow the guest stack without limit.
const MAX_VECTORED_DEPTH: usize = 16;

/// One `AddVectoredExceptionHandler` registration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VectoredHandler {
    /// The opaque value returned to the guest, for removal.
    handle: u64,
    /// The guest function called with an `EXCEPTION_POINTERS`.
    function: u64,
}

/// What to do when every vectored handler declines an exception.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VectoredFallback {
    /// Continue with the structured-exception search, exactly as without a
    /// vectored handler.
    Search,
    /// Stop the guest with this reason. A fault that no exception directory
    /// could search keeps its original reason, as it did before handlers ran.
    Stop(ExitReason),
    /// Resume the caller from the exception context: the thread-naming raise
    /// (0x406d1388) returns when no debugger consumes it.
    Resume,
}

/// One vectored handler call waiting to return to [`VECTORED_RETURN`],
/// keyed by TEB and return slot.
#[derive(Clone)]
pub(crate) struct VectoredCall {
    /// The ordered function addresses this exception dispatches, snapshotted
    /// when it started.
    handlers: Vec<u64>,
    /// The handler now running.
    index: usize,
    /// The structured-exception search that follows a decline.
    dispatch: Dispatch,
    fallback: VectoredFallback,
    /// Guest address of the `CONTEXT` inside the `EXCEPTION_POINTERS`.
    context: u64,
}

impl GuestMemory {
    /// Register `function` and return its handle, or 0 when the list is full.
    /// `first` prepends it, so it runs before every handler registered so far.
    pub(crate) fn add_vectored_exception_handler(&mut self, first: bool, function: u64) -> u64 {
        if function == 0 || self.vectored_handlers.len() >= MAX_VECTORED_HANDLERS {
            return 0;
        }
        let handle = self.next_vectored_handle.max(1);
        self.next_vectored_handle = handle.wrapping_add(1).max(1);
        let handler = VectoredHandler { handle, function };
        if first {
            self.vectored_handlers.insert(0, handler);
        } else {
            self.vectored_handlers.push(handler);
        }
        handle
    }

    /// Remove the handler `handle` names; 1 when it was registered, else 0.
    pub(crate) fn remove_vectored_exception_handler(&mut self, handle: u64) -> u64 {
        let before = self.vectored_handlers.len();
        self.vectored_handlers
            .retain(|handler| handler.handle != handle);
        u64::from(self.vectored_handlers.len() != before)
    }
}

/// Give the registered vectored handlers the first chance at an exception.
///
/// `dispatch` carries the record, the exception context and the SEH search
/// that runs if every handler declines. Returns after a handler continued
/// execution (the CPU is reloaded from its edited context) or after the
/// fallback took over.
pub(crate) fn dispatch_vectored(
    dispatch: Dispatch,
    fallback: VectoredFallback,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let handlers: Vec<u64> = memory
        .vectored_handlers
        .iter()
        .map(|handler| handler.function)
        .collect();
    next_handler(handlers, 0, dispatch, fallback, cpu, memory)
}

/// Call handler `index` of the snapshot, or take the fallback when none is left.
fn next_handler(
    handlers: Vec<u64>,
    index: usize,
    dispatch: Dispatch,
    fallback: VectoredFallback,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let Some(&handler) = handlers.get(index) else {
        return match fallback {
            VectoredFallback::Search => walk(dispatch, cpu, memory),
            VectoredFallback::Stop(reason) => Err(reason),
            VectoredFallback::Resume => {
                let mut resumed = dispatch.origin.clone();
                load_registers(
                    memory,
                    dispatch.scratch + EXCEPTION_CONTEXT_AT,
                    &mut resumed,
                )?;
                *cpu = resumed;
                Ok(())
            }
        };
    };
    let scratch = dispatch.scratch;
    // EXCEPTION_POINTERS { ExceptionRecord, ContextRecord } at the start of
    // the dispatcher scratch; the record and context follow it.
    let pointers = scratch;
    memory
        .write_u64(pointers, scratch + RECORD_AT)
        .map_err(fault)?;
    memory
        .write_u64(pointers + 8, scratch + EXCEPTION_CONTEXT_AT)
        .map_err(fault)?;
    let call = scratch - 40;
    memory.write_u64(call, VECTORED_RETURN).map_err(fault)?;
    memory.fetch_instruction_byte(handler).map_err(fault)?;
    let teb = cpu.gs_base;
    if memory
        .vectored_frames
        .keys()
        .filter(|(thread, _)| *thread == teb)
        .count()
        >= MAX_VECTORED_DEPTH
    {
        return Err(ExitReason::InvalidUnwind);
    }
    let key = (teb, call + 8);
    if memory.vectored_frames.contains_key(&key) {
        return Err(ExitReason::InvalidUnwind);
    }
    memory.vectored_frames.insert(
        key,
        VectoredCall {
            handlers,
            index,
            dispatch,
            fallback,
            context: scratch + EXCEPTION_CONTEXT_AT,
        },
    );
    cpu.set(Register::Rcx, pointers);
    cpu.set(Register::Rsp, call);
    cpu.rip = handler;
    Ok(())
}

/// A vectored handler returned to [`VECTORED_RETURN`] with its result in EAX.
///
/// Only `EXCEPTION_CONTINUE_EXECUTION` (-1) claims the exception;
/// `EXCEPTION_CONTINUE_SEARCH` (0) and any other value move on, as Wine's
/// dispatcher does for a value that is not continue-execution.
pub(crate) fn vectored_resume(
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let key = (cpu.gs_base, cpu.get(Register::Rsp));
    let call = memory
        .vectored_frames
        .remove(&key)
        .ok_or(ExitReason::InvalidUnwind)?;
    if cpu.get(Register::Rax) as u32 as i32 == -1 {
        let flags = memory
            .read_u32(call.dispatch.scratch + RECORD_AT + 4)
            .map_err(fault)?;
        if flags & EXCEPTION_NONCONTINUABLE != 0 {
            return Err(ExitReason::InvalidUnwind);
        }
        let mut resumed = call.dispatch.origin.clone();
        load_registers(memory, call.context, &mut resumed)?;
        *cpu = resumed;
        return Ok(());
    }
    next_handler(
        call.handlers,
        call.index + 1,
        call.dispatch,
        call.fallback,
        cpu,
        memory,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(memory: &GuestMemory) -> Vec<u64> {
        memory
            .vectored_handlers
            .iter()
            .map(|handler| handler.function)
            .collect()
    }

    #[test]
    fn handlers_are_ordered_prepended_removed_and_bounded() {
        let mut memory = GuestMemory::new();
        let a = memory.add_vectored_exception_handler(false, 0x1000);
        let b = memory.add_vectored_exception_handler(false, 0x2000);
        let c = memory.add_vectored_exception_handler(true, 0x3000);
        assert_eq!((a, b, c), (1, 2, 3));
        // first=1 prepends; first=0 appends.
        assert_eq!(order(&memory), [0x3000, 0x1000, 0x2000]);
        // A null handler is refused, and removal is by handle, once.
        assert_eq!(memory.add_vectored_exception_handler(true, 0), 0);
        assert_eq!(memory.remove_vectored_exception_handler(b), 1);
        assert_eq!(memory.remove_vectored_exception_handler(b), 0);
        assert_eq!(order(&memory), [0x3000, 0x1000]);
        while memory.vectored_handlers.len() < MAX_VECTORED_HANDLERS {
            assert_ne!(memory.add_vectored_exception_handler(false, 0x4000), 0);
        }
        assert_eq!(memory.add_vectored_exception_handler(false, 0x4000), 0);
    }
}
