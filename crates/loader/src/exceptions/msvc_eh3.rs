// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft x64 C++ EH3 for the bounded scalar and simple-class subset Xenora supports.
//!
//! Clang emits `ThrowInfo` for `_CxxThrowException` and image-relative EH3
//! tables for `__CxxFrameHandler3`. This implementation is original: it
//! follows the public Microsoft catch-selection rules and LLVM's public
//! emitter layout, while reusing Xenora's own two-phase x64 dispatcher.
//! Scalar rethrow and nested scalar handlers share canonical exception storage.
//! Nested class throws, copy constructors, inherited or virtual-base object
//! shapes, and dynamic exception specifications remain explicit boundaries.

use super::msvc_eh3_metadata as metadata;
use super::{
    EXCEPTION_EXIT_UNWIND, EXCEPTION_NONCONTINUABLE, EXCEPTION_UNWINDING, Target, at, fault,
    lookup, raise_record, read_u64, scratch_below, unwind,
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
    /// Parent function frame whose object slots and EH state the funclet uses.
    object_frame: u64,
    funclet: u64,
    target_state: i32,
    unwind_help: i32,
    /// Canonical scalar storage, shared by all live handlers of one object.
    owned_object: Option<u64>,
    /// Exact context of the frame at catch transfer, before EH3_CATCH
    /// replaced its instruction pointer to enter a synthetic funclet.
    parent_context: Option<CpuState>,
    catch_rsp: u64,
    exception_object: u64,
    exception_destructor: u64,
    throw_info: u64,
    image_base: u64,
    object_size: u32,
    class_object: bool,
    /// Private standard-library exception object constructed by the recovered
    /// MSVC `_Throw_C_error`/`_X...` helpers, owned by Xenora.
    runtime_object: Option<u64>,
}

impl Eh3Catch {
    pub(super) fn remember_parent(&mut self, context: &CpuState) -> Result<(), ExitReason> {
        if self.parent_context.is_some() {
            return Err(ExitReason::InvalidUnwind);
        }
        self.parent_context = Some(context.clone());
        Ok(())
    }

    pub(super) fn parent_context(&self) -> Result<CpuState, ExitReason> {
        self.parent_context.clone().ok_or(ExitReason::InvalidUnwind)
    }

    /// The calling record must have been removed before this check. An
    /// exception object belongs to every live or selected handler of that
    /// same exception, including a handler which catches a nested rethrow
    /// and later resumes its enclosing handler.
    fn release_scalar(&self, teb: u64, memory: &mut GuestMemory) -> Result<(), ExitReason> {
        if let Some(owned) = self.owned_object
            && !memory
                .eh3_catches
                .range((teb, 0)..=(teb, u64::MAX))
                .any(|(_, catch)| catch.owned_object == Some(owned))
            && !memory.release_heap_allocation(PROCESS_HEAP, owned)
        {
            return Err(ExitReason::InvalidUnwind);
        }
        Ok(())
    }

    pub(super) fn runtime_object(&self) -> Option<u64> {
        self.runtime_object
    }

    /// Class-object destruction for an abandoned nested handler is outside
    /// the bounded scalar contract. Refuse rather than silently skip it.
    pub(crate) fn release_abandoned(
        self,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<(), ExitReason> {
        if let Some(object) = self.runtime_object {
            super::msvc_class_throw::retire_if_unused(memory, teb, object)?;
        } else if self.class_object && self.exception_object != 0 {
            return Err(ExitReason::InvalidUnwind);
        }
        self.release_scalar(teb, memory)
    }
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
    Eh4Cleanup(Vec<(u64, u8, u64)>),
    Cleanup(CleanupWalk),
    Catch {
        frame: u64,
        target_rsp: u64,
        funclet: u64,
    },
    Destroy {
        target_rsp: u64,
        continuation: u64,
    },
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

    /// The invocation frame key whose catch this funclet is executing, when it is one.
    pub(crate) fn catch_frame(&self) -> Option<u64> {
        match self.kind {
            Eh3Kind::Catch { frame, .. } => Some(frame),
            _ => None,
        }
    }

    /// The funclet address of a catch frame, used to find the parent function's
    /// shared EH metadata while unwinding out of it.
    pub(crate) fn catch_funclet(&self) -> Option<u64> {
        match self.kind {
            Eh3Kind::Catch { funclet, .. } => Some(funclet),
            _ => None,
        }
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

/// Whether `control_pc` is inside the exact catch funclet whose parent frame
/// EH3 cleanup must receive in RDX. A nested exception can start in a callee
/// while a catch is active; that callee is an ordinary frame and must keep its
/// own establisher. Only code executing in the catch funclet itself shares the
/// parent frame's EH object storage.
fn in_catch_funclet(
    memory: &GuestMemory,
    funclet: u64,
    control_pc: u64,
) -> Result<bool, ExitReason> {
    let Some((base, entry)) = lookup(memory, funclet)? else {
        return Err(ExitReason::InvalidUnwind);
    };
    let begin = at(base, u64::from(memory.read_u32(entry).map_err(fault)?))?;
    let end = at(
        base,
        u64::from(memory.read_u32(at(entry, 4)?).map_err(fault)?),
    )?;
    Ok(control_pc >= begin && control_pc < end)
}

/// The parent object frame for EH metadata evaluated inside a catch funclet.
/// `establisher` is the synthetic frame of the funclet invocation and remains
/// the correct boundary for stack collapse, but Clang's funclets address catch
/// objects and cleanup slots through the parent function frame they receive in
/// RDX. A nested catch inside that funclet inherits the same object frame.
fn object_frame_at(
    memory: &GuestMemory,
    teb: u64,
    control_pc: u64,
    establisher: u64,
) -> Result<u64, ExitReason> {
    let mut parent = None;
    for frame in memory
        .eh3_frames
        .range((teb, 0)..=(teb, u64::MAX))
        .map(|(_, frame)| frame)
    {
        let (Some(catch_key), Some(funclet)) = (frame.catch_frame(), frame.catch_funclet()) else {
            continue;
        };
        if in_catch_funclet(memory, funclet, control_pc)? {
            let Some(catch) = memory.eh3_catches.get(&(teb, catch_key)) else {
                return Err(ExitReason::InvalidUnwind);
            };
            // A recursive invocation can have the same code address but a
            // different object frame. Until invocation identity is available
            // here, a PC alone must never choose one of those two frames.
            if parent.replace(catch.object_frame).is_some() {
                return Err(ExitReason::InvalidUnwind);
            }
        }
    }
    Ok(parent.unwrap_or(establisher))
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

/// Keys of handlers on this thread, innermost stack invocation first.
fn active_catch_keys(memory: &GuestMemory, teb: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
    memory
        .eh3_frames
        .range((teb, 0)..=(teb, u64::MAX))
        .filter_map(move |(_, frame)| frame.catch_frame().map(|key| (teb, key)))
}

fn require_scalar_nesting(
    memory: &GuestMemory,
    teb: u64,
    throw: &metadata::ThrowInfo,
) -> Result<(), ExitReason> {
    for key in active_catch_keys(memory, teb) {
        let catch = memory
            .eh3_catches
            .get(&key)
            .ok_or(ExitReason::InvalidUnwind)?;
        if catch.class_object
            || catch.exception_destructor != 0
            || throw.types.len() != 1
            || throw.types[0].class_object
            || throw.destructor != 0
        {
            return Err(ExitReason::InvalidUnwind);
        }
    }
    Ok(())
}

/// `_CxxThrowException(object, throw_info)`. The Microsoft x64 exception is
/// noncontinuable and carries the EH magic, object, ThrowInfo address and the
/// base of the image containing that ThrowInfo.
fn cxx_throw_exception(
    args: &Win64Args,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let (object, throw_info, base) = if args.rcx == 0 && args.rdx == 0 {
        rethrow_parameters(cpu, memory)?
    } else {
        if args.rcx == 0 || args.rdx == 0 {
            return Err(ExitReason::InvalidUnwind);
        }
        let Some(base) = throw_base_for(memory, args.rdx) else {
            return Err(ExitReason::InvalidUnwind);
        };
        // Validate supported metadata and nested lifetime shape before a
        // raise can mutate any handler or exception storage. An ordinary
        // throw constructs a fresh object; only the null form may reuse a
        // canonical object owned by an already-active handler.
        let throw = metadata::throw_info(memory, args.rdx, base)?;
        require_scalar_nesting(memory, cpu.gs_base, &throw)?;
        for key in active_catch_keys(memory, cpu.gs_base) {
            let active = memory
                .eh3_catches
                .get(&key)
                .ok_or(ExitReason::InvalidUnwind)?;
            if active.owned_object == Some(args.rcx) {
                return Err(ExitReason::InvalidUnwind);
            }
        }
        (args.rcx, args.rdx, base)
    };
    let parameters = [metadata::CXX_MAGIC, object, throw_info, base];
    raise_record(
        metadata::CXX_EXCEPTION,
        EXCEPTION_NONCONTINUABLE,
        &parameters,
        cpu,
        memory,
    )
}

/// Resolve the currently handled scalar exception for operandless rethrow.
/// The innermost active funclet has the smallest sentinel stack key. A
/// by-value or catch-all handler may not yet have allocated canonical
/// storage; allocate and retain it before the throwing frame can be lost.
fn rethrow_parameters(
    cpu: &CpuState,
    memory: &mut GuestMemory,
) -> Result<(u64, u64, u64), ExitReason> {
    let teb = cpu.gs_base;
    let key = active_catch_keys(memory, teb)
        .next()
        .ok_or(ExitReason::InvalidUnwind)?;
    let Some(catch) = memory.eh3_catches.get(&key).cloned() else {
        return Err(ExitReason::InvalidUnwind);
    };
    if catch.class_object
        || catch.object_size == 0
        || catch.object_size > 16
        || catch.exception_destructor != 0
    {
        return Err(ExitReason::InvalidUnwind);
    }
    let throw = metadata::throw_info(memory, catch.throw_info, catch.image_base)?;
    require_scalar_nesting(memory, teb, &throw)?;
    if throw.destructor != 0
        || throw.types.len() != 1
        || throw.types[0].class_object
        || throw.types[0].size != catch.object_size
    {
        return Err(ExitReason::InvalidUnwind);
    }
    let object = if let Some(owned) = catch.owned_object {
        owned
    } else {
        let size = catch.object_size as usize;
        let mut bytes = [0; 16];
        memory
            .read_bytes(catch.exception_object, &mut bytes[..size])
            .map_err(fault)?;
        let owned = memory
            .map_heap_allocation(PROCESS_HEAP, size)
            .map_err(|_| ExitReason::InvalidUnwind)?;
        if let Err(error) = memory.write_bytes(owned, &bytes[..size]) {
            memory.release_heap_allocation(PROCESS_HEAP, owned);
            return Err(fault(error));
        }
        let Some(stored) = memory.eh3_catches.get_mut(&key) else {
            memory.release_heap_allocation(PROCESS_HEAP, owned);
            return Err(ExitReason::InvalidUnwind);
        };
        stored.owned_object = Some(owned);
        stored.exception_object = owned;
        owned
    };
    Ok((object, catch.throw_info, catch.image_base))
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
    let mut canonical = None;
    let mut runtime = None;
    if is_cxx {
        if parameters.len() != 4
            || parameters[0] != metadata::CXX_MAGIC
            || parameters[1] == 0
            || parameters[2] == 0
        {
            return Err(ExitReason::InvalidUnwind);
        }
        let throw = metadata::throw_info(memory, parameters[2], parameters[3])?;
        runtime = super::msvc_class_throw::identify(memory, cpu.gs_base, &parameters)?;
        require_scalar_nesting(memory, cpu.gs_base, &throw)?;
        for key in active_catch_keys(memory, cpu.gs_base) {
            let catch = memory
                .eh3_catches
                .get(&key)
                .ok_or(ExitReason::InvalidUnwind)?;
            if catch.owned_object == Some(parameters[1]) {
                if catch.throw_info != parameters[2] || catch.image_base != parameters[3] {
                    return Err(ExitReason::InvalidUnwind);
                }
                canonical = Some(parameters[1]);
            }
        }
        thrown = Some((parameters[1], throw));
    }

    let object_frame = object_frame_at(memory, cpu.gs_base, control_pc, establisher)?;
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
            let matched = if handler.type_descriptor == 0 {
                if !(is_cxx || info.flags & metadata::EH_SYNCHRONOUS == 0) {
                    continue;
                }
                None
            } else {
                let Some((_, throw)) = &thrown else {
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
                // A private standard-library exception owns its message and
                // virtual table inside Xenora. Match its host-side class
                // hierarchy rather than trusting guest-writable arena names,
                // and refuse by-value catches, which would duplicate ownership
                // without a guest copy constructor.
                if let Some(exception) = &runtime {
                    let name = metadata::type_name(memory, handler.type_descriptor)?;
                    if !exception.matches(&name) {
                        continue;
                    }
                    if handler.object_offset != 0
                        && handler.adjectives & metadata::HANDLER_REFERENCE == 0
                    {
                        return Err(ExitReason::InvalidUnwind);
                    }
                }
                Some(catchable)
            };
            let key = (cpu.gs_base, establisher);
            if memory.eh3_catches.contains_key(&key) {
                return Err(ExitReason::InvalidUnwind);
            }
            let origin = caller_of(&entry, memory)?;
            let scratch = scratch_below(entry.get(Register::Rsp), memory)?;
            let mut owned_object = canonical;
            if let Some(catchable) = matched {
                let (object, _) = thrown.as_ref().ok_or(ExitReason::InvalidUnwind)?;
                let allocated = prepare_catch(
                    memory,
                    object_frame,
                    handler,
                    catchable,
                    *object,
                    canonical.is_some(),
                )?;
                if allocated.is_some() {
                    owned_object = allocated;
                }
            }
            // Keep canonical ownership on all handlers still in flight.
            // The installer retires abandoned records, and normal catch
            // return releases only the last record for that object.
            memory.eh3_catches.insert(
                key,
                Eh3Catch {
                    object_frame,
                    funclet: handler.funclet,
                    target_state: try_block.low,
                    unwind_help: info.unwind_help,
                    owned_object,
                    parent_context: None,
                    catch_rsp: entry.get(Register::Rsp),
                    exception_object: owned_object
                        .or_else(|| thrown.as_ref().map(|(object, _)| *object))
                        .unwrap_or(0),
                    exception_destructor: thrown
                        .as_ref()
                        .map(|(_, throw)| throw.destructor)
                        .unwrap_or(0),
                    throw_info: parameters.get(2).copied().unwrap_or(0),
                    image_base: parameters.get(3).copied().unwrap_or(0),
                    object_size: thrown
                        .as_ref()
                        .and_then(|(_, throw)| {
                            (throw.types.len() == 1).then_some(throw.types[0].size)
                        })
                        .unwrap_or(0),
                    class_object: thrown
                        .as_ref()
                        .and_then(|(_, throw)| {
                            (throw.types.len() == 1).then_some(throw.types[0].class_object)
                        })
                        .unwrap_or(true),
                    runtime_object: runtime.as_ref().map(|exception| exception.object()),
                },
            );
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

/// Bind a matched catch before any frame is collapsed. Scalar by-value catches
/// receive the scalar bytes in their frame slot. Scalar reference catches receive
/// a pointer to heap-owned storage so the object outlives the throwing frame.
/// A simple class reference receives the exception object address directly. A
/// simple class value receives a byte copy in its frame slot; the compiler's
/// catch funclet destroys that copy, while Xenora destroys the original
/// exception object after the funclet returns. EH3 funclets run below the
/// throwing frame until then. An unused parameter has offset zero and needs no
/// slot at all.
fn prepare_catch(
    memory: &mut GuestMemory,
    establisher: u64,
    handler: metadata::Handler,
    catchable: metadata::CatchableType,
    object: u64,
    canonical_object: bool,
) -> Result<Option<u64>, ExitReason> {
    if handler.object_offset == 0 {
        return Ok(None);
    }
    if catchable.class_object {
        let destination = frame_offset(establisher, handler.object_offset)?;
        if handler.adjectives & metadata::HANDLER_REFERENCE != 0 {
            memory.write_u64(destination, object).map_err(fault)?;
        } else {
            let size = catchable.size as usize;
            let mut bytes = vec![0; size];
            memory.read_bytes(object, &mut bytes).map_err(fault)?;
            memory.write_bytes(destination, &bytes).map_err(fault)?;
        }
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
    if canonical_object {
        memory.write_u64(destination, object).map_err(fault)?;
        return Ok(None);
    }
    memory.check_write(destination, 8).map_err(fault)?;
    let owned = memory
        .map_heap_allocation(PROCESS_HEAP, size)
        .map_err(|_| ExitReason::InvalidUnwind)?;
    if let Err(error) = memory
        .write_bytes(owned, &bytes[..size])
        .and_then(|_| memory.write_u64(destination, owned))
    {
        memory.release_heap_allocation(PROCESS_HEAP, owned);
        return Err(fault(error));
    }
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
    // A catch funclet is a synthetic call frame in Xenora, but the objects it
    // destroys belong to the parent function frame whose slots its code uses.
    // Ordinary frames and callees keep their own establisher unchanged.
    let cleanup_establisher = object_frame_at(memory, cpu.gs_base, control_pc, establisher)?;
    let walk = CleanupWalk {
        info,
        image_base,
        state,
        target_state,
    };
    step_cleanup(
        Eh3Frame {
            entry,
            establisher: cleanup_establisher,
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
    call_funclet_with_argument(frame, funclet, establisher, funclet, cpu, memory)
}

fn call_funclet_with_argument(
    frame: Eh3Frame,
    funclet: u64,
    establisher: u64,
    argument: u64,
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
    callee.set(Register::Rcx, argument);
    callee.set(Register::Rdx, establisher);
    callee.set(Register::Rsp, slot);
    callee.rip = funclet;
    memory.eh3_frames.insert(key, frame);
    *cpu = callee;
    Ok(())
}

/// Call the destructor of the exception object after its catch funclet returns.
/// The object is the exception object passed to `_CxxThrowException`. Catch
/// and destructor funclets run below the throwing frame, so its storage remains
/// intact until this bounded lifetime end.
#[allow(clippy::too_many_arguments)]
fn call_exception_destructor(
    mut frame: Eh3Frame,
    destructor: u64,
    object: u64,
    target_rsp: u64,
    continuation: u64,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    memory.fetch_instruction_byte(destructor).map_err(fault)?;
    if object == 0 {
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
    callee.set(Register::Rcx, object);
    callee.set(Register::Rsp, slot);
    callee.rip = destructor;
    frame.kind = Eh3Kind::Destroy {
        target_rsp,
        continuation,
    };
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
    let mut entry = cpu.clone();
    let target_rsp = entry.get(Register::Rsp);
    if catch.catch_rsp >= target_rsp {
        return Err(ExitReason::InvalidUnwind);
    }
    entry.set(Register::Rsp, catch.catch_rsp);
    call_funclet(
        Eh3Frame {
            entry,
            establisher: frame,
            kind: Eh3Kind::Catch {
                frame,
                target_rsp,
                funclet: catch.funclet,
            },
        },
        catch.funclet,
        catch.object_frame,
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
        Eh3Kind::Eh4Cleanup(_) => step_eh4_cleanup(frame, cpu, memory),
        Eh3Kind::Cleanup(_) => step_cleanup(frame, cpu, memory),
        Eh3Kind::Destroy {
            target_rsp,
            continuation,
        } => {
            cpu.set(Register::Rsp, target_rsp);
            cpu.rip = continuation;
            Ok(())
        }
        Eh3Kind::Catch {
            frame: catch_frame,
            target_rsp,
            ..
        } => {
            let key = (cpu.gs_base, catch_frame);
            let Some(catch) = memory.eh3_catches.remove(&key) else {
                return Err(ExitReason::InvalidUnwind);
            };
            if let Some(object) = catch.runtime_object {
                super::msvc_class_throw::retire_if_unused(memory, cpu.gs_base, object)?;
            }
            catch.release_scalar(cpu.gs_base, memory)?;
            write_unwind_help(memory, catch.object_frame, catch.unwind_help, -2, -1)?;
            let continuation = cpu.get(Register::Rax);
            memory.fetch_instruction_byte(continuation).map_err(fault)?;
            if catch.exception_destructor != 0 {
                return call_exception_destructor(
                    frame,
                    catch.exception_destructor,
                    catch.exception_object,
                    target_rsp,
                    continuation,
                    cpu,
                    memory,
                );
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::startup::{StartupLayout, run_synthetic_startup};
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::OnceLock;

    fn witness(name: &str) -> Vec<u8> {
        static OUTPUT: OnceLock<PathBuf> = OnceLock::new();
        let directory = OUTPUT.get_or_init(|| {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let output =
                std::env::temp_dir().join(format!("xenora-eh3-class-{}", std::process::id()));
            let build = Command::new("sh")
                .arg(root.join("fixtures/pe/msvc-exception-witness/build.sh"))
                .arg(&output)
                .output()
                .expect("build the Microsoft class exception witness");
            assert!(
                build.status.success(),
                "{}{}",
                String::from_utf8_lossy(&build.stdout),
                String::from_utf8_lossy(&build.stderr)
            );
            output
        });
        std::fs::read(directory.join(name)).expect("read class witness")
    }

    fn rethrow_witness(name: &str) -> Vec<u8> {
        static OUTPUT: OnceLock<PathBuf> = OnceLock::new();
        let directory = OUTPUT.get_or_init(|| {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let output =
                std::env::temp_dir().join(format!("xenora-eh3-rethrow-{}", std::process::id()));
            let build = Command::new("sh")
                .arg(root.join("fixtures/pe/msvc-eh3-rethrow/build.sh"))
                .arg(&output)
                .output()
                .expect("build the Microsoft EH3 rethrow witness");
            assert!(
                build.status.success(),
                "{}{}",
                String::from_utf8_lossy(&build.stdout),
                String::from_utf8_lossy(&build.stderr)
            );
            output
        });
        std::fs::read(directory.join(name)).expect("read rethrow witness")
    }

    fn registry() -> ImportRegistry {
        let mut registry = ImportRegistry::new();
        super::register(&mut registry);
        registry.register("kernel32.dll", "ExitProcess", |args, _, _| {
            Err::<u64, ExitReason>(ExitReason::ProcessExit(args.rcx as u32))
        });
        registry
    }

    fn run(name: &str) -> Result<crate::startup::StartupResult, Box<dyn std::error::Error>> {
        run_synthetic_startup(
            &witness(name),
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
            registry(),
            500_000,
        )
    }

    fn run_rethrow(
        name: &str,
    ) -> Result<crate::startup::StartupResult, Box<dyn std::error::Error>> {
        run_synthetic_startup(
            &rethrow_witness(name),
            StartupLayout {
                image_base: 0x1_4000_0000,
                stack_top: 0x2_0001_0000,
                tls_base: 0x3_0000_0000,
            },
            registry(),
            500_000,
        )
    }

    #[test]
    fn ordinary_class_reference_exception_is_caught_and_destroyed() {
        let result = run("class.exe").expect("class witness startup");
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
        assert_eq!(result.bound_imports, 3);
    }

    #[test]
    fn ordinary_class_value_exception_is_copied_caught_and_destroyed() {
        let result = run("class-value.exe").expect("class-by-value witness startup");
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
        assert_eq!(result.bound_imports, 3);
    }

    #[test]
    fn class_copy_constructor_metadata_is_an_explicit_boundary() {
        let result = run("class-copy.exe").expect("class-copy witness startup");
        assert_eq!(result.execution.exit_reason, ExitReason::InvalidUnwind);
    }

    #[test]
    fn scalar_rethrow_preserves_object_identity_and_cleanup_order() {
        let result = run_rethrow("msvc-eh3-rethrow.exe").expect("rethrow witness startup");
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
        assert!(result.dbt_metrics.native_bytes_emitted > 0);
    }

    #[test]
    fn nested_scalar_exceptions_keep_the_first_object_live() {
        let result = run_rethrow("msvc-eh3-nested.exe").expect("nested witness startup");
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    }

    #[test]
    fn nested_scalar_exceptions_cross_a_function_boundary() {
        let result =
            run_rethrow("msvc-eh3-nested-function.exe").expect("nested function witness startup");
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    }

    #[test]
    fn returning_from_a_nested_handler_releases_its_scalar_object() {
        let result = run_rethrow("msvc-eh3-nested-return-release.exe")
            .expect("nested return release witness startup");
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    }

    #[test]
    fn operandless_rethrow_selects_the_innermost_active_scalar() {
        let result =
            run_rethrow("msvc-eh3-inner-rethrow.exe").expect("inner rethrow witness startup");
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    }

    #[test]
    fn escaping_a_nested_handler_releases_the_abandoned_scalar_object() {
        let result = run_rethrow("msvc-eh3-abandoned.exe").expect("abandoned witness startup");
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    }

    #[test]
    fn rethrow_from_callee_unwinds_its_own_raii_before_catch_cleanup() {
        let result = run_rethrow("msvc-eh3-helper-rethrow.exe").expect("helper rethrow startup");
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
        assert!(result.dbt_metrics.native_bytes_emitted > 0);
    }

    #[test]
    fn same_object_nested_rethrow_retains_storage_until_last_handler() {
        let result = run_rethrow("msvc-eh3-same-object.exe").expect("same object startup");
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
        assert!(result.dbt_metrics.native_bytes_emitted > 0);
    }

    #[test]
    fn nested_class_throws_and_escapes_are_explicit_boundaries() {
        for name in [
            "msvc-eh3-nested-class-throw.exe",
            "msvc-eh3-nested-class-active.exe",
        ] {
            let result = run_rethrow(name).expect("nested class startup");
            assert_eq!(
                result.execution.exit_reason,
                ExitReason::InvalidUnwind,
                "{name}"
            );
            let gate = result
                .image
                .pe
                .sections
                .iter()
                .find(|section| section.name == ".gate")
                .expect("nested-class progress section");
            let progress = result
                .image
                .memory
                .read_u32(0x1_4000_0000 + u64::from(gate.virtual_address))
                .expect("guest progress marker");
            assert_eq!(progress, 2, "{name} did not reach the nested throw");
        }
    }

    #[test]
    fn scalar_rethrow_from_helper_unwinds_each_distinct_frame() {
        let result = run_rethrow("msvc-eh3-rethrow-helper.exe").expect("helper rethrow startup");
        assert_eq!(result.execution.exit_reason, ExitReason::ProcessExit(0));
    }

    #[test]
    fn fresh_throw_from_class_catch_is_an_explicit_boundary() {
        let control =
            run_rethrow("msvc-eh3-fresh-nested-control.exe").expect("class catch startup");
        assert_eq!(control.execution.exit_reason, ExitReason::ProcessExit(11));
        let result = run_rethrow("msvc-eh3-fresh-nested.exe").expect("nested throw startup");
        assert_eq!(result.execution.exit_reason, ExitReason::InvalidUnwind);
    }

    #[test]
    fn scalar_rethrow_refuses_destructor_metadata() {
        let cpu = CpuState::default();
        let mut memory = GuestMemory::new();
        let frame = 0x2000;
        memory.eh3_frames.insert(
            (cpu.gs_base, 0x1000),
            Eh3Frame {
                entry: cpu.clone(),
                establisher: frame,
                kind: Eh3Kind::Catch {
                    frame,
                    target_rsp: frame,
                    funclet: 0x3000,
                },
            },
        );
        memory.eh3_catches.insert(
            (cpu.gs_base, frame),
            Eh3Catch {
                object_frame: frame,
                parent_context: None,
                funclet: 0x3000,
                target_state: 0,
                unwind_help: 0,
                owned_object: None,
                catch_rsp: 0x1000,
                exception_object: 0x4000,
                exception_destructor: 0x5000,
                throw_info: 0x6000,
                image_base: 0x6000,
                object_size: 4,
                class_object: false,
                runtime_object: None,
            },
        );
        assert_eq!(
            rethrow_parameters(&cpu, &mut memory),
            Err(ExitReason::InvalidUnwind)
        );
        assert_eq!(memory.eh3_catches[&(cpu.gs_base, frame)].owned_object, None);
    }

    #[test]
    fn null_rethrow_without_an_active_catch_is_an_explicit_boundary() {
        let result = run_rethrow("msvc-eh3-noactive.exe").expect("no-active witness startup");
        assert_eq!(result.execution.exit_reason, ExitReason::InvalidUnwind);
    }
}

// Wave 22 uses the existing EH3 return sentinel to resume an EH4 cleanup
// sequence. It never changes an EH3 catch plan or its unwind-help storage.
pub(super) fn begin_eh4_cleanup(
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    establisher: u64,
    mut actions: Vec<(u64, u8, u64)>,
) -> Result<(), ExitReason> {
    // Pop from the end to preserve the already validated unwind order.
    actions.reverse();
    let frame = Eh3Frame {
        entry: cpu.clone(),
        establisher,
        kind: Eh3Kind::Eh4Cleanup(actions),
    };
    step_eh4_cleanup(frame, cpu, memory)
}

fn step_eh4_cleanup(
    mut frame: Eh3Frame,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let Eh3Kind::Eh4Cleanup(mut actions) = frame.kind.clone() else {
        return Err(ExitReason::InvalidUnwind);
    };
    let Some((function, kind, offset)) = actions.pop() else {
        return finish(&frame.entry, DISPOSITION_CONTINUE_SEARCH, cpu, memory);
    };
    let establisher = frame.establisher;
    let argument = match kind {
        1 => at(establisher, offset)?,
        2 => read_u64(memory, at(establisher, offset)?)?,
        3 => 0,
        _ => return Err(ExitReason::InvalidUnwind),
    };
    if kind != 3 && argument == 0 {
        return Err(ExitReason::InvalidUnwind);
    }
    frame.kind = Eh3Kind::Eh4Cleanup(actions);
    call_funclet_with_argument(frame, function, establisher, argument, cpu, memory)
}
