// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded private CRT C-locale conversions.

use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError};

const MODULE: &str = "api-ms-win-crt-private-l1-1-0.dll";

const LIMIT: u64 = 1_048_576;
const ERANGE: u32 = 34;

type Outcome<T> = Result<T, ExitReason>;

fn errno(memory: &mut GuestMemory, teb: u64) -> Outcome<u64> {
    memory
        .private_crt_errno_address(teb)
        .map_err(ExitReason::MemoryFault)
}

pub(super) fn set_errno(memory: &mut GuestMemory, teb: u64, value: u32) -> Outcome<u64> {
    let address = errno(memory, teb)?;
    memory
        .write_u32(address, value)
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

fn unit(memory: &GuestMemory, base: u64, index: u64, wide: bool) -> Outcome<u16> {
    if index >= LIMIT {
        return Err(ExitReason::IllegalInstruction(0xfe));
    }

    let address = base
        .checked_add(index * if wide { 2 } else { 1 })
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;

    if wide {
        memory.read_u16(address).map_err(ExitReason::MemoryFault)
    } else {
        memory
            .read_u8(address)
            .map(u16::from)
            .map_err(ExitReason::MemoryFault)
    }
}

fn decimal(memory: &mut GuestMemory, teb: u64, text: u64, wide: bool) -> Outcome<u64> {
    let mut pos = 0;

    while matches!(unit(memory, text, pos, wide)?, 9..=13 | 32) {
        pos += 1;
    }

    let sign = unit(memory, text, pos, wide)?;
    let negative = sign == 45;

    if sign == 43 || sign == 45 {
        pos += 1;
    }

    let max = if negative {
        2_147_483_648u64
    } else {
        2_147_483_647u64
    };

    let mut value = 0u64;
    let mut overflow = false;

    loop {
        let digit = unit(memory, text, pos, wide)?;

        if !(48..=57).contains(&digit) {
            break;
        }

        let next = value * 10 + u64::from(digit - 48);

        if next > max {
            overflow = true;
            value = max;
        } else {
            value = next;
        }

        pos += 1;
    }

    if overflow {
        set_errno(memory, teb, ERANGE)?;
    }

    let result = if negative {
        -(value as i64)
    } else {
        value as i64
    };

    Ok(u64::from(result as u32))
}

fn wide_compare(memory: &GuestMemory, left: u64, right: u64) -> Outcome<u64> {
    let fold = |v: u16| {
        if (65..=90).contains(&v) { v + 32 } else { v }
    };

    for i in 0..LIMIT {
        let a = fold(unit(memory, left, i, true)?);
        let b = fold(unit(memory, right, i, true)?);

        if a != b {
            return Ok(u64::from((i32::from(a) - i32::from(b)) as u32));
        }
        if a == 0 {
            return Ok(0);
        }
    }

    Err(ExitReason::IllegalInstruction(0xfe))
}

pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_with_status(
        MODULE,
        "_o__errno",
        ServiceStatus::Partial,
        |_, cpu, memory| errno(memory, cpu.gs_base),
    );

    registry.register_with_status(
        MODULE,
        "_o__set_errno",
        ServiceStatus::Partial,
        |a, cpu, memory| set_errno(memory, cpu.gs_base, a.rcx as u32),
    );

    registry.register_with_status(
        MODULE,
        "_o_atol",
        ServiceStatus::Partial,
        |a, cpu, memory| decimal(memory, cpu.gs_base, a.rcx, false),
    );

    registry.register_with_status(
        MODULE,
        "_o__wtoi",
        ServiceStatus::Partial,
        |a, cpu, memory| decimal(memory, cpu.gs_base, a.rcx, true),
    );

    registry.register_with_status(
        MODULE,
        "_o__wcsicmp",
        ServiceStatus::Partial,
        |a, _, memory| wide_compare(memory, a.rcx, a.rdx),
    );
}

// Bounded independent private heap and string contracts.
use super::ServicesState;
use std::sync::Arc;

fn invalid(state: &ServicesState, memory: &mut GuestMemory, teb: u64, code: u32) -> Outcome<u64> {
    set_errno(memory, teb, code)?;
    // No private invalid-parameter handler registration is modeled. The
    // documented default path is nonreturning, never a fabricated success.
    Err(ExitReason::ProcessExit(state.exit_process(0xc0000417)))
}

fn alloc(
    memory: &mut GuestMemory,
    teb: u64,
    pointer: u64,
    size: u64,
    alignment: Option<u64>,
) -> Outcome<u64> {
    let aligned = alignment.is_some();
    let Some(heap) = memory.phoenix_private_heap(aligned) else {
        set_errno(memory, teb, 12)?;
        return Ok(0);
    };
    if pointer != 0 && memory.heap_allocation_size(heap, pointer).is_none() {
        return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
            pointer,
        )));
    }
    if pointer != 0 && size == 0 {
        if !memory.release_heap_allocation(heap, pointer) {
            return Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
                pointer,
            )));
        }
        return Ok(0);
    }
    let size = size.max(1) as usize;
    let result = if pointer != 0 {
        memory.resize_heap_allocation(heap, pointer, size, false)
    } else if let Some(alignment) = alignment {
        memory.map_heap_allocation_aligned(heap, size, alignment.max(8))
    } else {
        memory.map_heap_allocation(heap, size)
    };
    match result {
        Ok(base) => Ok(base),
        Err(MemoryError::AllocationFailed) => {
            set_errno(memory, teb, 12)?;
            Ok(0)
        }
        Err(error) => Err(ExitReason::MemoryFault(error)),
    }
}

fn free(memory: &mut GuestMemory, pointer: u64, aligned: bool) -> Outcome<u64> {
    if pointer == 0 {
        return Ok(0);
    }
    if let Some(heap) = memory.phoenix_private_heap(aligned) {
        if memory.release_heap_allocation(heap, pointer) {
            return Ok(0);
        }
    }
    Err(ExitReason::MemoryFault(MemoryError::UnmappedAddress(
        pointer,
    )))
}

fn put_units(memory: &mut GuestMemory, dst: u64, units: &[u16], wide: bool) -> Outcome<()> {
    let mut bytes = Vec::with_capacity((units.len() + 1) * if wide { 2 } else { 1 });
    for &v in units.iter().chain(std::iter::once(&0)) {
        if wide {
            bytes.extend_from_slice(&v.to_le_bytes());
        } else {
            bytes.push(v as u8);
        }
    }
    memory
        .write_bytes(dst, &bytes)
        .map_err(ExitReason::MemoryFault)
}

fn secure_copy(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    dst: u64,
    capacity: u64,
    source: u64,
    count: Option<u64>,
    wide: bool,
) -> Outcome<u64> {
    if count == Some(0) && dst == 0 && capacity == 0 {
        return Ok(0);
    }
    if dst == 0 || capacity == 0 {
        return invalid(state, memory, teb, 22);
    }
    if capacity > LIMIT {
        return Err(ExitReason::IllegalInstruction(0xfe));
    }
    if count == Some(0) {
        put_units(memory, dst, &[], wide)?;
        return Ok(0);
    }
    if source == 0 {
        put_units(memory, dst, &[], wide)?;
        return invalid(state, memory, teb, 22);
    }
    let truncate = count == Some(u64::MAX);
    let limit = if truncate {
        capacity - 1
    } else {
        count.unwrap_or(u64::MAX).min(capacity)
    };
    let mut units = Vec::new();
    for i in 0..limit {
        let value = unit(memory, source, i, wide)?;
        if value == 0 {
            put_units(memory, dst, &units, wide)?;
            return Ok(0);
        }
        units.push(value);
    }
    if truncate {
        let more = unit(memory, source, limit, wide)? != 0;
        put_units(memory, dst, &units, wide)?;
        return Ok(if more { 80 } else { 0 });
    }
    if units.len() as u64 >= capacity {
        put_units(memory, dst, &[], wide)?;
        return invalid(state, memory, teb, 34);
    }
    put_units(memory, dst, &units, wide)?;
    Ok(0)
}

fn ultow(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    value: u32,
    dst: u64,
    capacity: u64,
    radix: u32,
) -> Outcome<u64> {
    if dst == 0 || capacity == 0 {
        return invalid(state, memory, teb, 22);
    }
    if !(2..=36).contains(&radix) {
        put_units(memory, dst, &[], true)?;
        return invalid(state, memory, teb, 22);
    }
    let mut n = value;
    let mut digits = Vec::new();
    loop {
        digits.push(u16::from(
            b"0123456789abcdefghijklmnopqrstuvwxyz"[(n % radix) as usize],
        ));
        n /= radix;
        if n == 0 {
            break;
        }
    }
    digits.reverse();
    if digits.len() as u64 >= capacity {
        put_units(memory, dst, &[], true)?;
        return invalid(state, memory, teb, 34);
    }
    put_units(memory, dst, &digits, true)?;
    Ok(0)
}

pub(super) fn register_batch(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    registry.register_with_status(MODULE, "_o_malloc", ServiceStatus::Partial, |a, c, m| {
        alloc(m, c.gs_base, 0, a.rcx, None)
    });
    registry.register_with_status(MODULE, "_o_realloc", ServiceStatus::Partial, |a, c, m| {
        alloc(m, c.gs_base, a.rcx, a.rdx, None)
    });
    registry.register_with_status(MODULE, "_o_free", ServiceStatus::Partial, |a, _, m| {
        free(m, a.rcx, false)
    });
    let st = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_o__aligned_malloc",
        ServiceStatus::Partial,
        move |a, c, m| {
            if a.rcx == 0 || !a.rdx.is_power_of_two() {
                return invalid(&st, m, c.gs_base, 22);
            }
            alloc(m, c.gs_base, 0, a.rcx, Some(a.rdx))
        },
    );
    registry.register_with_status(
        MODULE,
        "_o__aligned_free",
        ServiceStatus::Partial,
        |a, _, m| free(m, a.rcx, true),
    );
    for (name, wide, bounded) in [
        ("_o_strcpy_s", false, false),
        ("_o_wcscpy_s", true, false),
        ("_o_strncpy_s", false, true),
    ] {
        let st = Arc::clone(state);
        registry.register_with_status(MODULE, name, ServiceStatus::Partial, move |a, c, m| {
            secure_copy(
                &st,
                m,
                c.gs_base,
                a.rcx,
                a.rdx,
                a.r8,
                bounded.then_some(a.r9),
                wide,
            )
        });
    }
    let st = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_o__ultow_s",
        ServiceStatus::Partial,
        move |a, c, m| ultow(&st, m, c.gs_base, a.rcx as u32, a.rdx, a.r8, a.r9 as u32),
    );
    let st = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_o__mktime64",
        ServiceStatus::Partial,
        move |a, c, m| st.crt_clock().compose_time_private(m, c.gs_base, a.rcx),
    );
    // The private family's default fatal paths are separate from application
    // handler registration. No application handler is silently invoked.
    for name in ["_o__purecall", "_o_terminate"] {
        let st = Arc::clone(state);
        registry.register_with_status(MODULE, name, ServiceStatus::Partial, move |_, _, _| {
            Err(ExitReason::ProcessExit(st.exit_process(3)))
        });
    }
    for name in [
        "_o__invalid_parameter_noinfo",
        "_o__invalid_parameter_noinfo_noreturn",
    ] {
        let st = Arc::clone(state);
        registry.register_with_status(MODULE, name, ServiceStatus::Partial, move |_, _, _| {
            Err(ExitReason::ProcessExit(st.exit_process(0xc0000417)))
        });
    }
}

pub(super) fn register_phoenix_multibyte(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
) {
    let st = Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "_o_mbstowcs_s",
        ServiceStatus::Partial,
        move |a, c, m| {
            let (out, dst, cap, src) = (a.rcx, a.rdx, a.r8, a.r9);
            let count = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            if out != 0 {
                m.validate_access(out, 8, "write")
                    .map_err(ExitReason::MemoryFault)?;
            }
            if dst != 0 && cap != 0 {
                m.validate_access(dst, 2, "write")
                    .map_err(ExitReason::MemoryFault)?;
            }
            if out != 0 {
                m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
            }
            if src == 0 || (dst == 0) != (cap == 0) {
                if dst != 0 && cap != 0 {
                    put_units(m, dst, &[], true)?;
                }
                return invalid(&st, m, c.gs_base, 22);
            }
            if cap > LIMIT {
                return Err(ExitReason::IllegalInstruction(0xfe));
            }
            // The existing narrow runtime models the C locale only, with byte
            // values converted to the corresponding zero-extended UTF-16 unit.
            let truncate = count == u64::MAX;
            let query = dst == 0;
            let limit = if query {
                LIMIT
            } else if truncate {
                cap - 1
            } else {
                count.min(cap)
            };
            let mut units = Vec::new();
            let mut ended = false;
            for i in 0..limit {
                let value = unit(m, src, i, false)?;
                if value == 0 {
                    ended = true;
                    break;
                }
                units.push(value);
            }
            if query {
                if !ended {
                    return Err(ExitReason::IllegalInstruction(0xfe));
                }
            } else if !truncate && units.len() as u64 >= cap {
                put_units(m, dst, &[], true)?;
                return invalid(&st, m, c.gs_base, 34);
            }
            let truncated = if !query && truncate && !ended {
                unit(m, src, units.len() as u64, false)? != 0
            } else {
                false
            };
            if !query {
                put_units(m, dst, &units, true)?;
            }
            if out != 0 {
                m.write_u64(out, units.len() as u64 + 1)
                    .map_err(ExitReason::MemoryFault)?;
            }
            Ok(if truncated { 80 } else { 0 })
        },
    );
}

pub(super) fn register_phoenix_new_handler(registry: &mut ImportRegistry) {
    use crate::imports::{CallbackStart, CallbackStep, CallbackTask};
    struct NewResult;
    impl CallbackTask for NewResult {
        fn resume(
            &mut self,
            value: u64,
            _: u64,
            _: &mut GuestMemory,
        ) -> Result<CallbackStep, ExitReason> {
            Ok(CallbackStep::Return(u64::from(value as u32 != 0)))
        }
    }
    let handler = Arc::new(std::sync::Mutex::new(0u64));
    let slot = Arc::clone(&handler);
    registry.register_with_status(
        MODULE,
        "_o__set_new_handler",
        ServiceStatus::Partial,
        move |a, _, m| {
            if a.rcx != 0 && m.fetch_instruction_byte(a.rcx).is_err() {
                return Err(ExitReason::IllegalInstruction(0xfe));
            }
            Ok(std::mem::replace(
                &mut *slot.lock().expect("private new handler"),
                a.rcx,
            ))
        },
    );
    let slot = Arc::clone(&handler);
    registry.register_with_status(
        MODULE,
        "_o__query_new_handler",
        ServiceStatus::Partial,
        move |_, _, _| Ok(*slot.lock().expect("private new handler")),
    );
    registry.register_callback_task(
        MODULE,
        "_o__callnewh",
        ServiceStatus::Partial,
        move |a, _, m, _| {
            let entry = *handler.lock().expect("private new handler");
            if entry == 0 {
                return Ok(CallbackStart::Return(0));
            }
            if m.fetch_instruction_byte(entry).is_err() {
                return Err(ExitReason::IllegalInstruction(0xfe));
            }
            Ok(CallbackStart::Call {
                task: Box::new(NewResult),
                entry,
                args: [a.rcx, 0, 0, 0],
            })
        },
    );
}
