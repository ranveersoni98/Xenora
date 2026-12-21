// SPDX-License-Identifier: GPL-3.0-or-later

//! Windows x64 structured exception dispatch for guest programs (#447).
//!
//! The guest's own language runtime finds the handlers and decides what to
//! do: a statically linked mingw-w64 C++ program carries GCC's unwinder and
//! personality as guest code. This module is the operating-system side that
//! runtime calls: function lookup over the image's exception directory,
//! virtual unwinding, context capture, `RaiseException` with a search phase
//! and `RtlUnwindEx` with an unwind phase. Guest CPU faults enter the same
//! search ([`faults`], #453), and `__C_specific_handler` runs MSVC-style C
//! scope tables ([`scope`]).
//!
//! The layouts and constants come from Microsoft's public x64
//! exception-handling pages and were checked against the mingw-w64 14.0.0
//! headers; docs/research/exception-handling.md lists the sources and the
//! behaviour those pages leave unknown. Nothing here was compared with Windows
//! or with an Xbox console.

use crate::cpu::{CpuState, ExitReason, Mxcsr, Register};
use crate::imports::{CALLBACK_RETURN, ENTRY_RETURN, ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, MemoryError};
use crate::pe::{MappedImageBacking, ParsedPe};

mod faults;
mod msvc_class_throw;
mod vectored;
pub(crate) use msvc_class_throw::RuntimeClassException;
mod msvc_eh3;
mod msvc_eh3_metadata;
mod msvc_eh4;
mod scope;

pub(crate) use faults::dispatch_fault;
pub(crate) use msvc_eh3::{EH3_CATCH, EH3_RETURN, Eh3Catch, Eh3Frame, eh3_catch, eh3_resume};
pub(crate) use scope::{SCOPE_RETURN, ScopeWalk, scope_resume};
pub(crate) use vectored::{
    VectoredCall, VectoredFallback, VectoredHandler, dispatch_vectored, vectored_resume,
};

const KERNEL32: &str = "kernel32.dll";

/// Return address under a language handler the dispatcher calls. Reaching it
/// hands the handler's disposition back to [`resume`].
pub(crate) const EXCEPTION_RETURN: u64 = ENTRY_RETURN - crate::imports::IMPORT_TRAMPOLINE_STRIDE;
const _: () = assert!(EXCEPTION_RETURN & !0xFFF == crate::imports::RETURN_SENTINEL_PAGE);

/// Return address under the unhandled-exception filter the dispatcher calls
/// at the end of a search. Reaching it hands the filter's result to
/// [`filter_resume`].
pub(crate) const FILTER_RETURN: u64 = SCOPE_RETURN - crate::imports::IMPORT_TRAMPOLINE_STRIDE;
const _: () = assert!(FILTER_RETURN & !0xFFF == crate::imports::RETURN_SENTINEL_PAGE);

/// Return address under a vectored exception handler. Reaching it continues
/// [`vectored_resume`].
pub(crate) const VECTORED_RETURN: u64 = EH3_CATCH - crate::imports::IMPORT_TRAMPOLINE_STRIDE;
const _: () = assert!(VECTORED_RETURN & !0xFFF == crate::imports::RETURN_SENTINEL_PAGE);

/// `UnhandledExceptionFilter` results (`SetUnhandledExceptionFilter`).
const FILTER_CONTINUE_EXECUTION: i32 = -1;
const FILTER_CONTINUE_SEARCH: i32 = 0;
const FILTER_EXECUTE_HANDLER: i32 = 1;

const UNW_FLAG_EHANDLER: u8 = 0x1;
const UNW_FLAG_UHANDLER: u8 = 0x2;
const UNW_FLAG_CHAININFO: u8 = 0x4;

pub(crate) const EXCEPTION_NONCONTINUABLE: u32 = 0x1;
const EXCEPTION_UNWINDING: u32 = 0x2;
const EXCEPTION_EXIT_UNWIND: u32 = 0x4;
const EXCEPTION_TARGET_UNWIND: u32 = 0x20;
const EXCEPTION_COLLIDED_UNWIND: u32 = 0x40;
const PHASE_FLAGS: u32 = EXCEPTION_UNWINDING
    | EXCEPTION_EXIT_UNWIND
    | EXCEPTION_TARGET_UNWIND
    | EXCEPTION_COLLIDED_UNWIND;
const STATUS_UNWIND: u32 = 0xC000_0027;
const EXCEPTION_MAXIMUM_PARAMETERS: u64 = 15;

const DISPOSITION_CONTINUE_EXECUTION: u32 = 0;
const DISPOSITION_CONTINUE_SEARCH: u32 = 1;

// Layouts, checked with offsetof against the mingw-w64 headers.
const CONTEXT_SIZE: u64 = 0x4D0;
const CONTEXT_FULL: u32 = 0x0010_000B;
const DISPATCHER_SIZE: u64 = 0x50;
const RECORD_SIZE: u64 = 0x98;
/// Guest stack the dispatcher uses below its caller: the CONTEXT of the frame
/// being looked at, a DISPATCHER_CONTEXT, the EXCEPTION_RECORD and, 16-byte
/// aligned, the CONTEXT of the raise or fault itself.
const SCRATCH: u64 = EXCEPTION_CONTEXT_AT + CONTEXT_SIZE;
const DISPATCHER_AT: u64 = CONTEXT_SIZE;
const RECORD_AT: u64 = CONTEXT_SIZE + DISPATCHER_SIZE;
const EXCEPTION_CONTEXT_AT: u64 = (RECORD_AT + RECORD_SIZE + 15) & !15;

/// Frames one dispatch may walk, and chained unwind entries one frame may have.
const MAX_FRAMES: u32 = 4096;
const MAX_CHAIN: u32 = 32;

/// Frames the synthetic `RtlCaptureStackBackTrace` walk will examine.
///
/// The guest stack here is a bounded synthetic object. 64 frames keep the
/// import useful for diagnostics without letting a corrupt return-address
/// chain walk the address space.
const MAX_BACKTRACE_FRAMES: u32 = 64;
const BACKTRACE_HASH_BASIS: u32 = 0x811C_9DC5;
const BACKTRACE_HASH_PRIME: u32 = 0x0100_0193;

/// API sets documented as hosts for `RtlCaptureStackBackTrace`.
const CAPTURE_STACK_BACKTRACE_APIS: &[&str] = &[
    "api-ms-win-core-rtlsupport-l1-1-0.dll",
    "api-ms-win-core-rtlsupport-l1-2-0.dll",
    "api-ms-win-core-rtlsupport-l1-2-1.dll",
    "api-ms-win-core-rtlsupport-l1-2-2.dll",
    "ntdll.dll",
];

include!("exceptions_parts/function_table.rs");
include!("exceptions_parts/unwind.rs");
include!("exceptions_parts/context.rs");
// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub(crate) struct Target {
    pub(crate) frame: u64,
    pub(crate) ip: u64,
    pub(crate) value: u64,
}

/// A dispatch waiting for a guest language handler to return.
#[derive(Clone)]
pub(crate) struct Dispatch {
    /// `None` in the search phase.
    unwind: Option<Target>,
    /// The context of the code that called the service. A walk that reaches
    /// this dispatch's own frame continues from here.
    origin: CpuState,
    /// The next frame to look at.
    next: CpuState,
    establisher: u64,
    /// Guest address of the CONTEXT, DISPATCHER_CONTEXT and EXCEPTION_RECORD.
    scratch: u64,
    frames: u32,
    /// The search started from an instruction-fetch fault, whose address can
    /// be outside every image: that first frame is unwound as a leaf.
    fetch_fault: bool,
    /// The next frame may be outside every image (see `fetch_fault`).
    leaf: bool,
    /// The search is waiting for the unhandled-exception filter.
    filter: bool,
    /// The search started from `RaiseException`, not from a CPU fault.
    raised: bool,
}

impl Dispatch {
    fn search(origin: CpuState, scratch: u64, fetch_fault: bool) -> Self {
        Self {
            unwind: None,
            next: origin.clone(),
            origin,
            establisher: 0,
            scratch,
            frames: 0,
            fetch_fault,
            leaf: fetch_fault,
            filter: false,
            raised: false,
        }
    }
}

/// The caller's context at a service entry, and the scratch area below it.
fn caller(cpu: &CpuState, memory: &GuestMemory) -> Result<(CpuState, u64), ExitReason> {
    let rsp = cpu.get(Register::Rsp);
    let mut origin = cpu.clone();
    origin.rip = read_u64(memory, rsp)?;
    origin.set(Register::Rsp, at(rsp, 8)?);
    Ok((origin, scratch_below(rsp, memory)?))
}

/// A writable dispatcher scratch area, and room for a handler call, below `rsp`.
pub(crate) fn scratch_below(rsp: u64, memory: &GuestMemory) -> Result<u64, ExitReason> {
    let scratch = rsp
        .checked_sub(SCRATCH)
        .ok_or(fault(MemoryError::Overflow))?
        & !15;
    let call = scratch
        .checked_sub(40)
        .ok_or(fault(MemoryError::Overflow))?;
    memory
        .check_write(call, (SCRATCH + 40) as usize)
        .map_err(fault)?;
    Ok(scratch)
}

/// Whether `rip` is where a guest stack ends: the return address of the
/// entry point, of a thread's start routine, of a TLS callback, or of a
/// guest callback a host service made. No guest frame lies beyond it.
fn end_of_stack(rip: u64) -> bool {
    matches!(
        rip,
        0 | ENTRY_RETURN
            | CALLBACK_RETURN
            | crate::services::threads::THREAD_RETURN
            | crate::tls::TLS_CALLBACK_RETURN
    )
}

/// The nonzero language-handler and FuncInfo RVAs of an EH3 function entry.
/// Reject chained or absent handler metadata for this EH3 ABI.
fn eh3_handler_identity(
    memory: &GuestMemory,
    base: u64,
    entry: u64,
) -> Result<(u32, u32), ExitReason> {
    span(entry, 12)?;
    let info = at(
        base,
        u64::from(memory.read_u32(at(entry, 8)?).map_err(fault)?),
    )?;
    span(info, UNWIND_INFO_SPAN)?;
    let header = memory.read_u32(info).map_err(fault)?.to_le_bytes();
    let flags = header[0] >> 3;
    if header[0] & 7 != 1
        || flags & UNW_FLAG_CHAININFO != 0
        || flags & (UNW_FLAG_EHANDLER | UNW_FLAG_UHANDLER) == 0
    {
        return Err(ExitReason::InvalidUnwind);
    }
    let count = u64::from(header[2]);
    let slot = at(info, 4 + 2 * ((count + 1) & !1))?;
    let handler = memory.read_u32(slot).map_err(fault)?;
    let data = memory.read_u32(at(slot, 4)?).map_err(fault)?;
    if handler == 0 || data == 0 {
        return Err(ExitReason::InvalidUnwind);
    }
    Ok((handler, data))
}

/// Restore linkage through the frame that selected this catch. Its saved
/// context still names the real instruction and physical stack frame, and
/// EH3 parent and catch funclet use the same FuncInfo. The catch funclet's
/// state machine already searched or unwound the shared scopes; unwind the
/// parent registers and stack without visiting its language handler again.
/// This also works when the saved parent is itself an outer catch funclet.
fn eh3_parent_caller(
    memory: &GuestMemory,
    teb: u64,
    catch_frame: u64,
    funclet: u64,
) -> Result<(CpuState, CpuState), ExitReason> {
    let parent = memory
        .eh3_catches
        .get(&(teb, catch_frame))
        .ok_or(ExitReason::InvalidUnwind)?
        .parent_context()?;
    let Some((base, parent_entry)) = lookup(memory, parent.rip)? else {
        return Err(ExitReason::InvalidUnwind);
    };
    let Some((funclet_base, funclet_entry)) = lookup(memory, funclet)? else {
        return Err(ExitReason::InvalidUnwind);
    };
    if base != funclet_base
        || eh3_handler_identity(memory, base, parent_entry)?
            != eh3_handler_identity(memory, base, funclet_entry)?
    {
        return Err(ExitReason::InvalidUnwind);
    }
    let mut caller = parent.clone();
    let found = virtual_unwind(memory, base, parent_entry, &mut caller, 0)?;
    if found.establisher != catch_frame || caller.get(Register::Rsp) <= parent.get(Register::Rsp) {
        return Err(ExitReason::InvalidUnwind);
    }
    Ok((parent, caller))
}

/// Walk frames from `dispatch.next` until a handler must run or the dispatch ends.
fn walk(
    mut dispatch: Dispatch,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let teb = cpu.gs_base;
    loop {
        let frame = dispatch.next.clone();
        if frame.rip == EXCEPTION_RETURN || frame.rip == FILTER_RETURN {
            // An outer dispatch's handler or unhandled-exception filter frame: the stack continues at the
            // code that called that dispatch.
            let outer = memory
                .exception_frames
                .get(&(teb, frame.get(Register::Rsp)))
                .ok_or(ExitReason::InvalidUnwind)?;
            dispatch.next = outer.origin.clone();
            dispatch.leaf = outer.fetch_fault;
            continue;
        }
        if frame.rip == SCOPE_RETURN {
            // A filter or termination handler `__C_specific_handler` called:
            // the stack continues at that handler's own caller.
            let walk = memory
                .scope_frames
                .get(&(teb, frame.get(Register::Rsp)))
                .ok_or(ExitReason::InvalidUnwind)?;
            dispatch.next = walk.caller(memory)?;
            continue;
        }
        if frame.rip == EH3_RETURN {
            // An EH3 cleanup funclet continues at the language-handler call
            // that entered it. A catch funclet is different: EH3_CATCH is a
            // synthetic transfer, so unwinding out of the catch reconstructs
            // its still-intact logical parent frame instead.
            let walk = memory
                .eh3_frames
                .get(&(teb, frame.get(Register::Rsp)))
                .ok_or(ExitReason::InvalidUnwind)?;
            if let (Some(catch_frame), Some(funclet)) = (walk.catch_frame(), walk.catch_funclet()) {
                let (parent, caller) = eh3_parent_caller(memory, teb, catch_frame, funclet)?;
                dispatch.frames += 1;
                if dispatch.frames > MAX_FRAMES {
                    return Err(ExitReason::InvalidUnwind);
                }
                if let Some(target) = dispatch.unwind {
                    if catch_frame > target.frame {
                        return Err(ExitReason::InvalidUnwind);
                    }
                    if catch_frame == target.frame {
                        return install(parent, target, cpu, memory);
                    }
                }
                dispatch.next = caller;
                dispatch.leaf = false;
            } else {
                dispatch.next = walk.caller(memory)?;
            }
            continue;
        }
        if end_of_stack(frame.rip) {
            if dispatch.unwind.is_some() {
                return Err(ExitReason::InvalidUnwind);
            }
            return unhandled(dispatch, cpu, memory);
        }
        dispatch.frames += 1;
        if dispatch.frames > MAX_FRAMES {
            return Err(ExitReason::InvalidUnwind);
        }
        let mut next = frame.clone();
        let handler_type = if dispatch.unwind.is_some() {
            UNW_FLAG_UHANDLER
        } else {
            UNW_FLAG_EHANDLER
        };
        let (found, image) = match lookup(memory, frame.rip)? {
            Some((base, entry)) => (
                virtual_unwind(memory, base, entry, &mut next, handler_type)?,
                Some((base, entry)),
            ),
            None if !dispatch.leaf && !in_image(memory, frame.rip) => {
                return Err(ExitReason::InvalidUnwind);
            }
            None => {
                let establisher = next.get(Register::Rsp);
                next.rip = pop(memory, &mut next)?;
                (
                    Frame {
                        handler: None,
                        establisher,
                    },
                    None,
                )
            }
        };
        let mut phase = 0;
        if let Some(target) = dispatch.unwind {
            if found.establisher > target.frame {
                return Err(ExitReason::InvalidUnwind);
            }
            phase = EXCEPTION_UNWINDING;
            if found.establisher == target.frame {
                phase |= EXCEPTION_TARGET_UNWIND;
            }
        }
        if std::env::var_os("XENORA_EXCEPTION_TRACE").is_some() {
            eprintln!(
                "[seh-frame] frame={} rip={:#x} rsp={:#x} next_rip={:#x} handler={:?}",
                dispatch.frames,
                frame.rip,
                frame.get(Register::Rsp),
                next.rip,
                found.handler
            );
        }
        dispatch.establisher = found.establisher;
        dispatch.next = next;
        dispatch.leaf = false;
        match (found.handler, image) {
            (Some((handler, data)), Some((base, entry))) => {
                return enter(
                    dispatch, &frame, base, entry, handler, data, phase, cpu, memory,
                );
            }
            _ if phase & EXCEPTION_TARGET_UNWIND != 0 => {
                let target = dispatch.unwind.expect("unwind phase");
                return install(frame, target, cpu, memory);
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn enter(
    dispatch: Dispatch,
    frame: &CpuState,
    base: u64,
    entry: u64,
    handler: u64,
    data: u64,
    phase: u32,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let s = dispatch.scratch;
    let record = s + RECORD_AT;
    let flags = memory.read_u32(record + 4).map_err(fault)?;
    memory
        .write_u32(record + 4, flags & !PHASE_FLAGS | phase)
        .map_err(fault)?;
    write_context(memory, s, frame)?;
    // Exception handlers get the context of the raise or fault, which they
    // may change before continuing execution; termination handlers get the
    // context of the frame being unwound (Microsoft Learn, x64 exception
    // handling, "Language-specific handler").
    let context = if dispatch.unwind.is_some() {
        s
    } else {
        s + EXCEPTION_CONTEXT_AT
    };
    let d = s + DISPATCHER_AT;
    let target_ip = dispatch.unwind.map_or(0, |t| t.ip);
    for (offset, value) in [
        (0x00, frame.rip),
        (0x08, base),
        (0x10, entry),
        (0x18, dispatch.establisher),
        (0x20, target_ip),
        (0x28, s),
        (0x30, handler),
        (0x38, data),
        (0x40, 0),
        (0x48, 0),
    ] {
        memory.write_u64(d + offset, value).map_err(fault)?;
    }
    let call = s - 40;
    memory.write_u64(call, EXCEPTION_RETURN).map_err(fault)?;
    memory.fetch_instruction_byte(handler).map_err(fault)?;
    let key = (cpu.gs_base, call + 8);
    if memory.exception_frames.contains_key(&key) {
        return Err(ExitReason::InvalidUnwind);
    }
    let establisher = dispatch.establisher;
    memory.exception_frames.insert(key, dispatch);
    cpu.set(Register::Rcx, record);
    cpu.set(Register::Rdx, establisher);
    cpu.set(Register::R8, context);
    cpu.set(Register::R9, d);
    cpu.set(Register::Rsp, call);
    cpu.rip = handler;
    Ok(())
}

include!("exceptions_parts/install_unhandled.rs");
include!("exceptions_parts/raise_resume.rs");
include!("exceptions_parts/backtrace_register.rs");
include!("exceptions_parts/tests.rs");
