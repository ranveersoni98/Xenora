// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft x64 C++ EH3 for the scalar subset Xenora supports.
//!
//! Clang emits `ThrowInfo` for `_CxxThrowException` and image-relative EH3
//! tables for `__CxxFrameHandler3`. This implementation is original: it
//! follows the public Microsoft catch-selection rules and LLVM's public
//! emitter layout, while reusing Xenora's own two-phase x64 dispatcher.
//! Rethrow, non-scalar objects, copy constructors, nontrivial destructors,
//! dynamic exception specifications and nested C++ exceptions remain explicit
//! boundaries rather than silent no-ops.

use super::msvc_eh3_metadata as metadata;
use super::{
    EXCEPTION_EXIT_UNWIND, EXCEPTION_NONCONTINUABLE, EXCEPTION_UNWINDING, Target, at, fault,
    raise_record, read_u64, scratch_below, unwind,
};
use crate::cpu::{CpuState, ExitReason, Register};
use crate::imports::{
    IMPORT_TRAMPOLINE_STRIDE, ImportRegistry, RETURN_SENTINEL_PAGE, ServiceStatus, Win64Args,
};
use crate::memory::{GuestMemory, PROCESS_HEAP};

/// Return address under an EH3 cleanup or catch funclet. Reaching it continues
/// [`eh3_resume`]. The chain must continue below the thread and TLS callback
/// sentinels: colliding with them would route ordinary thread and TLS frames
/// into the EH3 walk.
pub(crate) const EH3_RETURN: u64 =
    crate::services::threads::THREAD_RETURN - IMPORT_TRAMPOLINE_STRIDE;
const _: () = assert!(EH3_RETURN & !0xFFF == RETURN_SENTINEL_PAGE);

/// Synthetic unwind target meaning "enter the catch selected by the EH3
/// personality". It is never fetched as guest code; the dispatcher hands it to
/// [`eh3_catch`].
pub(crate) const EH3_CATCH: u64 = EH3_RETURN - IMPORT_TRAMPOLINE_STRIDE;
const _: () = assert!(EH3_CATCH & !0xFFF == RETURN_SENTINEL_PAGE);

const DISPOSITION_CONTINUE_SEARCH: u64 = 1;
const MAX_FUNCLET_DEPTH: usize = 64;

/// A catch selected in the search phase. It must survive the unwind because a
/// scalar reference catch binds to owned storage rather than to the temporary
/// in the throwing frame.
#[derive(Clone, Debug)]
pub(crate) struct Eh3Catch {
    frame: u64,
    funclet: u64,
    target_state: i32,
    unwind_help: i32,
    owned_object: Option<u64>,
}

#[derive(Clone, Debug)]
struct CleanupWalk {
    info: metadata::FuncInfo,
    image_base: u64,
    state: i32,
    target_state: i32,
}

#[derive(Clone, Debug)]
enum Eh3Kind {
    Cleanup(CleanupWalk),
    Catch { frame: u64, target_rsp: u64 },
}

/// One EH3 funclet call waiting to return.
#[derive(Clone, Debug)]
pub(crate) struct Eh3Frame {
    entry: CpuState,
    establisher: u64,
    kind: Eh3Kind,
}

impl Eh3Frame {
    /// The context of the code that called the personality, used when a
    /// nested exception walk passes through this funclet frame.
    pub(crate) fn caller(&self, memory: &GuestMemory) -> Result<CpuState, ExitReason> {
        let rsp = self.entry.get(Register::Rsp);
        let mut caller = self.entry.clone();
        caller.rip = read_u64(memory, rsp)?;
        caller.set(Register::Rsp, at(rsp, 8)?);
        Ok(caller)
    }
}

fn caller_of(entry: &CpuState, memory: &GuestMemory) -> Result<CpuState, ExitReason> {
    let rsp = entry.get(Register::Rsp);
    let mut caller = entry.clone();
    caller.rip = read_u64(memory, rsp)?;
    caller.set(Register::Rsp, at(rsp, 8)?);
    Ok(caller)
}

fn finish(
    entry: &CpuState,
    disposition: u64,
    cpu: &mut CpuState,
    memory: &GuestMemory,
) -> Result<(), ExitReason> {
    let mut caller = caller_of(entry, memory)?;
    caller.set(Register::Rax, disposition);
    *cpu = caller;
    Ok(())
}

fn frame_offset(frame: u64, offset: i32) -> Result<u64, ExitReason> {
    if offset < 0 {
        frame
            .checked_sub((-i64::from(offset)) as u64)
            .ok_or(ExitReason::InvalidUnwind)
    } else {
        at(frame, offset as u64)
    }
}

fn write_unwind_help(
    memory: &mut GuestMemory,
    frame: u64,
    displacement: i32,
    current: i32,
    preserved: i32,
) -> Result<(), ExitReason> {
    let address = frame_offset(frame, displacement)?;
    memory.write_u32(address, current as u32).map_err(fault)?;
    memory
        .write_u32(at(address, 4)?, preserved as u32)
        .map_err(fault)
}

fn read_dispatcher(memory: &GuestMemory, dispatcher: u64) -> Result<(u64, u64, u64), ExitReason> {
    Ok((
        read_u64(memory, at(dispatcher, 0x00)?)?,
        read_u64(memory, at(dispatcher, 0x08)?)?,
        read_u64(memory, at(dispatcher, 0x38)?)?,
    ))
}

fn throw_base_for(memory: &GuestMemory, throw_info: u64) -> Option<u64> {
    memory
        .function_tables
        .iter()
        .find(|table| throw_info >= table.base && throw_info - table.base < table.size)
        .map(|table| table.base)
}

/// `_CxxThrowException(object, throw_info)`. The Microsoft x64 exception is
/// noncontinuable and carries the EH magic, object, ThrowInfo address and the
/// base of the image containing that ThrowInfo.
fn cxx_throw_exception(
    args: &Win64Args,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    if args.rcx == 0 || args.rdx == 0 {
        // A rethrow is encoded as two null parameters. It needs the runtime's
        // active-exception chain, which is outside the scalar slice.
        return Err(ExitReason::InvalidUnwind);
    }
    let Some(base) = throw_base_for(memory, args.rdx) else {
        return Err(ExitReason::InvalidUnwind);
    };
    // Validate the complete scalar metadata before raising. Unsupported class
    // or nontrivially copied objects must not become partial catches later.
    metadata::throw_info(memory, args.rdx, base)?;
    let parameters = [metadata::CXX_MAGIC, args.rcx, args.rdx, base];
    raise_record(
        metadata::CXX_EXCEPTION,
        EXCEPTION_NONCONTINUABLE,
        &parameters,
        cpu,
        memory,
    )
}

fn record_parameters(
    memory: &GuestMemory,
    record: u64,
) -> Result<(u32, u32, Vec<u64>), ExitReason> {
    let code = memory.read_u32(record).map_err(fault)?;
    let flags = memory.read_u32(at(record, 4)?).map_err(fault)?;
    let count = memory.read_u32(at(record, 0x18)?).map_err(fault)?;
    if count > 15 {
        return Err(ExitReason::InvalidUnwind);
    }
    let mut parameters = Vec::with_capacity(count as usize);
    for index in 0..count {
        parameters.push(read_u64(memory, at(record, 0x20 + 8 * u64::from(index))?)?);
    }
    Ok((code, flags, parameters))
}

fn cxx_frame_handler(
    args: &Win64Args,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let entry = cpu.clone();
    let (control_pc, image_base, data) = read_dispatcher(memory, args.r9)?;
    let info = metadata::func_info(memory, data, image_base)?;
    let (code, flags, parameters) = record_parameters(memory, args.rcx)?;
    let is_cxx = code == metadata::CXX_EXCEPTION;
    if info.flags & metadata::EH_SYNCHRONOUS != 0 && !is_cxx {
        // /EHs catch(...) and C++ cleanup apply only to synchronous C++ throws.
        return finish(&entry, DISPOSITION_CONTINUE_SEARCH, cpu, memory);
    }
    if flags & (EXCEPTION_UNWINDING | EXCEPTION_EXIT_UNWIND) != 0 {
        return unwind_phase(
            entry, args.rcx, args.rdx, info, image_base, control_pc, cpu, memory,
        );
    }
    search_phase(
        entry, args.rcx, args.rdx, info, image_base, control_pc, is_cxx, parameters, cpu, memory,
    )
}

#[allow(clippy::too_many_arguments)]
fn search_phase(
    entry: CpuState,
    record: u64,
    establisher: u64,
    info: metadata::FuncInfo,
    image_base: u64,
    control_pc: u64,
    is_cxx: bool,
    parameters: Vec<u64>,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let state = metadata::state_at(memory, &info, image_base, control_pc)?;
    let mut thrown = None;
    if is_cxx {
        if parameters.len() != 4 || parameters[0] != metadata::CXX_MAGIC {
            return Err(ExitReason::InvalidUnwind);
        }
        if parameters[1] == 0 && parameters[2] == 0 {
            return Err(ExitReason::InvalidUnwind);
        }
        thrown = Some((
            parameters[1],
            metadata::throw_info(memory, parameters[2], parameters[3])?,
        ));
    }

    for try_index in 0..info.try_count {
        let try_block = metadata::try_block(memory, &info, try_index)?;
        if try_block.low < 0
            || try_block.low > try_block.high
            || try_block.high >= try_block.catch_high
            || state < try_block.low
            || state > try_block.high
        {
            continue;
        }
        for handler_index in 0..try_block.catch_count {
            let handler = metadata::handler(memory, try_block, handler_index, image_base)?;
            let mut owned_object = None;
            if handler.type_descriptor == 0 {
                if !(is_cxx || info.flags & metadata::EH_SYNCHRONOUS == 0) {
                    continue;
                }
            } else {
                let Some((object, throw)) = &thrown else {
                    continue;
                };
                let mut matched = None;
                for catchable in &throw.types {
                    if metadata::qualifications_match(throw.attributes, handler.adjectives)
                        && metadata::same_type(
                            memory,
                            handler.type_descriptor,
                            catchable.type_descriptor,
                        )?
                    {
                        matched = Some(*catchable);
                        break;
                    }
                }
                let Some(catchable) = matched else {
                    continue;
                };
                owned_object = prepare_catch(memory, establisher, handler, catchable, *object)?;
            }
            let key = (cpu.gs_base, establisher);
            if memory.eh3_catches.contains_key(&key) {
                return Err(ExitReason::InvalidUnwind);
            }
            memory.eh3_catches.insert(
                key,
                Eh3Catch {
                    frame: establisher,
                    funclet: handler.funclet,
                    target_state: try_block.low,
                    unwind_help: info.unwind_help,
                    owned_object,
                },
            );
            let origin = caller_of(&entry, memory)?;
            let scratch = scratch_below(entry.get(Register::Rsp), memory)?;
            let target = Target {
                frame: establisher,
                ip: EH3_CATCH,
                value: establisher,
            };
            return unwind(origin, scratch, target, record, cpu, memory);
        }
    }
    finish(&entry, DISPOSITION_CONTINUE_SEARCH, cpu, memory)
}

/// Bind a matched scalar catch before any frame is collapsed. By-value catches
/// receive the scalar bytes in their frame slot. Reference catches receive a
/// pointer to heap-owned storage so the object outlives the throwing frame;
/// an unused scalar parameter has offset zero and needs no slot at all.
fn prepare_catch(
    memory: &mut GuestMemory,
    establisher: u64,
    handler: metadata::Handler,
    catchable: metadata::CatchableType,
    object: u64,
) -> Result<Option<u64>, ExitReason> {
    if handler.object_offset == 0 {
        return Ok(None);
    }
    let size = catchable.size as usize;
    let mut bytes = [0; 16];
    memory
        .read_bytes(object, &mut bytes[..size])
        .map_err(fault)?;
    let destination = frame_offset(establisher, handler.object_offset)?;
    if handler.adjectives & metadata::HANDLER_REFERENCE == 0 {
        memory
            .write_bytes(destination, &bytes[..size])
            .map_err(fault)?;
        return Ok(None);
    }
    let owned = memory
        .map_heap_allocation(PROCESS_HEAP, size)
        .map_err(|_| ExitReason::InvalidUnwind)?;
    memory.write_bytes(owned, &bytes[..size]).map_err(fault)?;
    memory.write_u64(destination, owned).map_err(fault)?;
    Ok(Some(owned))
}

#[allow(clippy::too_many_arguments)]
fn unwind_phase(
    entry: CpuState,
    record: u64,
    establisher: u64,
    info: metadata::FuncInfo,
    image_base: u64,
    control_pc: u64,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let _ = record;
    let state = metadata::state_at(memory, &info, image_base, control_pc)?;
    let target_state = memory
        .eh3_catches
        .get(&(cpu.gs_base, establisher))
        .map_or(-1, |catch| catch.target_state);
    let walk = CleanupWalk {
        info,
        image_base,
        state,
        target_state,
    };
    step_cleanup(
        Eh3Frame {
            entry,
            establisher,
            kind: Eh3Kind::Cleanup(walk),
        },
        cpu,
        memory,
    )
}

fn step_cleanup(
    mut frame: Eh3Frame,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let Eh3Kind::Cleanup(mut walk) = frame.kind.clone() else {
        return Err(ExitReason::InvalidUnwind);
    };
    while walk.state > walk.target_state {
        let current = walk.state;
        let entry = metadata::unwind_entry(memory, &walk.info, current, walk.image_base)?;
        if entry.to_state >= current && entry.to_state != -1 {
            return Err(ExitReason::InvalidUnwind);
        }
        write_unwind_help(
            memory,
            frame.establisher,
            walk.info.unwind_help,
            current,
            walk.target_state,
        )?;
        walk.state = entry.to_state;
        if entry.action != 0 {
            frame.kind = Eh3Kind::Cleanup(walk);
            let establisher = frame.establisher;
            return call_funclet(frame, entry.action, establisher, cpu, memory);
        }
    }
    write_unwind_help(
        memory,
        frame.establisher,
        walk.info.unwind_help,
        walk.target_state,
        walk.target_state,
    )?;
    finish(&frame.entry, DISPOSITION_CONTINUE_SEARCH, cpu, memory)
}

/// Call an EH3 funclet. x64 funclets receive the parent establisher frame in
/// RDX; their return address is Xenora's EH3 sentinel.
fn call_funclet(
    frame: Eh3Frame,
    funclet: u64,
    establisher: u64,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    memory.fetch_instruction_byte(funclet).map_err(fault)?;
    let depth = memory
        .eh3_frames
        .range((cpu.gs_base, 0)..=(cpu.gs_base, u64::MAX))
        .count();
    if depth >= MAX_FUNCLET_DEPTH {
        return Err(ExitReason::InvalidUnwind);
    }
    let rsp = frame.entry.get(Register::Rsp);
    let area = rsp.checked_sub(0x40).ok_or(ExitReason::InvalidUnwind)? & !15;
    let slot = area.checked_sub(8).ok_or(ExitReason::InvalidUnwind)?;
    memory.check_write(slot, 0x38).map_err(fault)?;
    memory.write_u64(slot, EH3_RETURN).map_err(fault)?;
    let key = (cpu.gs_base, slot + 8);
    if memory.eh3_frames.contains_key(&key) {
        return Err(ExitReason::InvalidUnwind);
    }
    let mut callee = frame.entry.clone();
    callee.set(Register::Rcx, funclet);
    callee.set(Register::Rdx, establisher);
    callee.set(Register::Rsp, slot);
    callee.rip = funclet;
    memory.eh3_frames.insert(key, frame);
    *cpu = callee;
    Ok(())
}

/// The unwind reached the synthetic catch target. Enter the selected catch
/// funclet with the parent establisher frame in RDX.
pub(crate) fn eh3_catch(cpu: &mut CpuState, memory: &mut GuestMemory) -> Result<(), ExitReason> {
    let frame = cpu.get(Register::Rax);
    let key = (cpu.gs_base, frame);
    let Some(catch) = memory.eh3_catches.get(&key).cloned() else {
        return Err(ExitReason::InvalidUnwind);
    };
    let entry = cpu.clone();
    let target_rsp = entry.get(Register::Rsp);
    call_funclet(
        Eh3Frame {
            entry,
            establisher: frame,
            kind: Eh3Kind::Catch { frame, target_rsp },
        },
        catch.funclet,
        frame,
        cpu,
        memory,
    )
}

/// A cleanup or catch funclet returned to [`EH3_RETURN`].
pub(crate) fn eh3_resume(cpu: &mut CpuState, memory: &mut GuestMemory) -> Result<(), ExitReason> {
    let key = (cpu.gs_base, cpu.get(Register::Rsp));
    let frame = memory
        .eh3_frames
        .remove(&key)
        .ok_or(ExitReason::InvalidUnwind)?;
    match frame.kind.clone() {
        Eh3Kind::Cleanup(_) => step_cleanup(frame, cpu, memory),
        Eh3Kind::Catch {
            frame: catch_frame,
            target_rsp,
        } => {
            let key = (cpu.gs_base, catch_frame);
            let Some(catch) = memory.eh3_catches.remove(&key) else {
                return Err(ExitReason::InvalidUnwind);
            };
            if let Some(owned) = catch.owned_object
                && !memory.release_heap_allocation(PROCESS_HEAP, owned)
            {
                return Err(ExitReason::InvalidUnwind);
            }
            write_unwind_help(memory, catch.frame, catch.unwind_help, -2, -1)?;
            let continuation = cpu.get(Register::Rax);
            memory.fetch_instruction_byte(continuation).map_err(fault)?;
            cpu.set(Register::Rsp, target_rsp);
            cpu.rip = continuation;
            Ok(())
        }
    }
}

pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_context_service(
        "vcruntime140.dll",
        "_CxxThrowException",
        ServiceStatus::Partial,
        cxx_throw_exception,
    );
    registry.register_context_service(
        "vcruntime140.dll",
        "__CxxFrameHandler3",
        ServiceStatus::Partial,
        cxx_frame_handler,
    );
}
