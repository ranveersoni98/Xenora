// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded MSVC exception data and pure-call helpers. No exception unwinding.
use crate::cpu::ExitReason;
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use std::sync::{Arc, Mutex};
const DLL: &str = "vcruntime140.dll";
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);
const MAX_TEXT: u64 = 65536;
fn fault(e: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
fn at(base: u64, offset: u64) -> Result<u64, ExitReason> {
    base.checked_add(offset)
        .ok_or_else(|| fault(MemoryError::Overflow))
}
fn string(mem: &GuestMemory, ptr: u64) -> Result<Vec<u8>, ExitReason> {
    let mut out = Vec::new();
    for i in 0..MAX_TEXT {
        let byte = mem.read_u8(at(ptr, i)?).map_err(fault)?;
        out.push(byte);
        if byte == 0 {
            return Ok(out);
        }
    }
    Err(LIMIT)
}
// The x64 exception-data record contains a pointer followed by a bool.
// A borrowed message is shared; an owned message is copied to the guest heap.
fn copy_exception(mem: &mut GuestMemory, from: u64, to: u64, heap: u64) -> Result<u64, ExitReason> {
    if from == 0 || to == 0 || from == to {
        return Err(LIMIT);
    }
    mem.validate_access(from, 16, "read").map_err(fault)?;
    mem.validate_access(to, 16, "write").map_err(fault)?;
    let ptr = mem.read_u64(from).map_err(fault)?;
    let owned = mem.read_u8(at(from, 8)?).map_err(fault)? != 0;
    let (new_ptr, new_owned) = if ptr == 0 {
        (0, false)
    } else if !owned {
        (ptr, false)
    } else {
        let bytes = string(mem, ptr)?;
        let dest = mem.map_heap_allocation(heap, bytes.len()).map_err(fault)?;
        if let Err(e) = mem.write_bytes(dest, &bytes) {
            mem.release_heap_allocation(heap, dest);
            return Err(fault(e));
        }
        (dest, true)
    };
    mem.write_u64(to, new_ptr).map_err(fault)?;
    mem.write_u8(at(to, 8)?, u8::from(new_owned))
        .map_err(fault)?;
    Ok(0)
}
fn destroy_exception(mem: &mut GuestMemory, obj: u64, heap: u64) -> Result<u64, ExitReason> {
    if obj == 0 {
        return Err(LIMIT);
    }
    mem.validate_access(obj, 16, "read").map_err(fault)?;
    mem.validate_access(obj, 16, "write").map_err(fault)?;
    let ptr = mem.read_u64(obj).map_err(fault)?;
    let owned = mem.read_u8(at(obj, 8)?).map_err(fault)? != 0;
    if owned && ptr != 0 && !mem.release_heap_allocation(heap, ptr) {
        return Err(fault(MemoryError::UnmappedAddress(ptr)));
    }
    mem.write_u64(obj, 0).map_err(fault)?;
    mem.write_u8(at(obj, 8)?, 0).map_err(fault)?;
    Ok(0)
}
// __std_type_info_data starts with the cached name pointer, not a vptr.
// Compare the decorated names after their leading marker, as in the x64 ABI.
fn compare_types(mem: &GuestMemory, lhs: u64, rhs: u64) -> Result<u64, ExitReason> {
    if lhs == 0 || rhs == 0 {
        return Err(LIMIT);
    }
    if lhs == rhs {
        return Ok(0);
    }
    let a = at(lhs, 9)?;
    let b = at(rhs, 9)?;
    for i in 0..MAX_TEXT {
        let x = mem.read_u8(at(a, i)?).map_err(fault)?;
        let y = mem.read_u8(at(b, i)?).map_err(fault)?;
        if x != y {
            return Ok((i32::from(x) - i32::from(y)) as u32 as u64);
        }
        if x == 0 {
            return Ok(0);
        }
    }
    Err(LIMIT)
}
struct PureCallStop;
impl CallbackTask for PureCallStop {
    fn resume(&mut self, _: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        // The handler may report the failure but cannot make a pure virtual
        // call valid. Abort the synthetic process if it returns.
        Err(ExitReason::ProcessExit(3))
    }
}
pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_with_status(
        DLL,
        "__std_exception_copy",
        ServiceStatus::Partial,
        |args, _, mem| copy_exception(mem, args.rcx, args.rdx, PROCESS_HEAP),
    );
    registry.register_with_status(
        DLL,
        "__std_exception_destroy",
        ServiceStatus::Partial,
        |args, _, mem| destroy_exception(mem, args.rcx, PROCESS_HEAP),
    );
    registry.register_with_status(
        DLL,
        "__std_type_info_compare",
        ServiceStatus::Partial,
        |args, _, mem| compare_types(mem, args.rcx, args.rdx),
    );
    // __std_type_info_destroy_list: walks and frees the type-info name
    // list at DLL detach. Xenora's synthetic type names are never
    // heap-owned by the guest, so destroying is a no-op here (the
    // api-ms-win-crt-private `_o_` spelling keeps the tracked cleanup).
    registry.register_with_status(
        DLL,
        "__std_type_info_destroy_list",
        ServiceStatus::Partial,
        |_, _, _| Ok(0),
    );
    let handler = Arc::new(Mutex::new(0u64));
    let h = Arc::clone(&handler);
    registry.register_with_status(
        DLL,
        "_set_purecall_handler",
        ServiceStatus::Partial,
        move |args, _, _| {
            let mut slot = h.lock().expect("purecall handler");
            Ok(std::mem::replace(&mut *slot, args.rcx))
        },
    );
    let h = Arc::clone(&handler);
    registry.register_with_status(
        DLL,
        "_get_purecall_handler",
        ServiceStatus::Partial,
        move |_, _, _| Ok(*h.lock().expect("purecall handler")),
    );
    registry.register_callback_task(
        DLL,
        "_purecall",
        ServiceStatus::Partial,
        move |_, _, _, _| {
            let entry = *handler.lock().expect("purecall handler");
            if entry == 0 {
                return Err(ExitReason::ProcessExit(3));
            }
            Ok(CallbackStart::Call {
                task: Box::new(PureCallStop),
                entry,
                args: [0; 4],
            })
        },
    );
}

pub(super) fn register_phoenix_private_exception(registry: &mut ImportRegistry) {
    const P: &str = "api-ms-win-crt-private-l1-1-0.dll";
    registry.register_with_status(
        P,
        "_o___std_exception_copy",
        ServiceStatus::Partial,
        |a, _, m| {
            let heap = m
                .phoenix_private_heap(false)
                .ok_or(fault(MemoryError::AllocationFailed))?;
            copy_exception(m, a.rcx, a.rdx, heap)
        },
    );
    registry.register_with_status(
        P,
        "_o___std_exception_destroy",
        ServiceStatus::Partial,
        |a, _, m| {
            let heap = m
                .phoenix_private_heap(false)
                .ok_or(fault(MemoryError::AllocationFailed))?;
            destroy_exception(m, a.rcx, heap)
        },
    );
}
