// Xbox extended command-list reset. The zero-flags, null-initial-PSO ABI
// is observed in the runtime. Reparent the COM object along with the recording.
fn phoenix_v29_reset_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if a.r8 != 0 || a.r9 as u32 != 0 {
        return Ok(UNSUPPORTED);
    }
    let old_parent = {
        let mut o = objects.lock().map_err(|_| FAULT)?;
        let Some(list) =
            o.0.get(&a.rcx)
                .filter(|x| x.kind == Kind::List && x.cxx_list_desc.is_some())
        else {
            return Ok(INVALID);
        };
        let Some(old) = list.parent else {
            return Ok(INVALID);
        };
        let Some(previous) = o.0.get(&old).filter(|x| x.kind == Kind::Allocator) else {
            return Ok(INVALID);
        };
        let Some(next) = o.0.get(&a.rdx).filter(|x| x.kind == Kind::Allocator) else {
            return Ok(INVALID);
        };
        if previous.parent != next.parent || previous.parent.is_none() {
            return Ok(INVALID);
        }
        if old != a.rdx && next.references == u32::MAX {
            return Ok(OUT_OF_MEMORY);
        }
        let (lh, ah) = (list.handle, next.handle);
        let mut g = state.graphics.lock().map_err(|_| FAULT)?;
        if g.phoenix_v29_reset_closed_list(lh, ah).is_err() {
            return Ok(INVALID);
        }
        if old != a.rdx {
            o.0.get_mut(&a.rdx).ok_or(FAULT)?.references += 1;
        }
        let list = o.0.get_mut(&a.rcx).ok_or(FAULT)?;
        list.parent = Some(a.rdx);
        list.dxil_mode = false;
        list.dxil_suppressed = false;
        list.multi_target = false;
        (old != a.rdx).then_some(old)
    };
    // release acquires the object and graphics locks itself.
    if let Some(old) = old_parent {
        release(objects, state, m, old)?;
    }
    trace_command!(
        "[PHOENIX-V29-RESETX] list={:#x} allocator={:#x} previous={old_parent:x?} flags=0x0",
        a.rcx, a.rdx
    );
    Ok(0)
}

// V30: bounded console ABI for the legacy command-list synchronization slots.
// PHOENIX_FIRST_LIGHT_V33B: the newer console ABI differs from desktop
// and from legacy extension slots. Reuse only implementations whose
// argument and recording contracts are already supported. All other slots trap.
fn phoenix_v33b_console_base(list: &[u64], vt: &mut [u64], unsupported: u64) {
    // Clear the desktop-specific mappings that would misinterpret the
    // console query/root/heap/view calls. Leave common slots 0..27 intact.
    vt[28..55].fill(unsupported);
    for (old, new) in [
        (28usize, 32usize),
        (30, 34),
        (32, 36),
        (34, 38),
        (36, 40),
        (38, 42),
        (40, 44),
        (43, 47),
        (44, 48),
        (46, 50),
        (47, 51),
        (48, 52),
    ] {
        vt[new] = list[old];
    }
}

#[cfg(test)]
#[test]
fn phoenix_v33b_console_layout() {
    let desktop: Vec<u64> = (0..60).collect();
    let mut console = vec![999; 160];
    console[..60].copy_from_slice(&desktop);
    phoenix_v33b_console_base(&desktop, &mut console, 999);
    for (slot, expected) in [
        (9, 9),
        (25, 25),
        (28, 999),
        (30, 999),
        (32, 28),
        (34, 30),
        (36, 32),
        (38, 34),
        (40, 36),
        (42, 38),
        (44, 40),
        (47, 43),
        (48, 44),
        (50, 46),
        (51, 47),
        (52, 48),
    ] {
        assert_eq!(console[slot], expected);
    }
}

fn phoenix_v30_memory_method(
    name: &str,
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
) -> Result<u64, ExitReason> {
    let o = objects.lock().map_err(|_| FAULT)?;
    let list =
        o.0.get(&a.rcx)
            .filter(|x| x.kind == Kind::List && x.cxx_list_desc.is_some())
            .ok_or(FAULT)?;
    let mut g = state.graphics.lock().map_err(|_| FAULT)?;
    let result = match name {
        "ListWait32BitValueX" | "ListWait64BitValueX" => {
            let is32 = name == "ListWait32BitValueX";
            let stack4 = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            let flags = if is32 {
                a.get(5, m).map_err(ExitReason::MemoryFault)? as u32
            } else {
                stack4 as u32
            };
            let mask = if is32 {
                u64::from(stack4 as u32)
            } else {
                u64::MAX
            };
            let value = if is32 { u64::from(a.r9 as u32) } else { a.r9 };
            let op = a.r8 as u32;
            trace_command!(
                "[PHOENIX-V30-WAIT-ABI] list={:#x} address={:#x} op={op} value={value:#x} mask={mask:#x} flags={flags:#x} stack4={stack4:#x}",
                a.rcx, a.rdx
            );
            if !phoenix_v36_wait_flags(is32, op, flags) {
                eprintln!("[guest-wait] compatibility flags={flags:#x} op={op} address={:#x}", a.rdx);
            }
            g.record_guest_wait(
                list.handle,
                a.rdx,
                if is32 { 4 } else { 8 },
                op,
                value,
                mask,
            )
        }
        "ListWrite32BottomX" | "ListWrite64BottomX" | "ListWrite32TopX" | "ListWrite64TopX" => {
            let bottom = matches!(name, "ListWrite32BottomX" | "ListWrite64BottomX");
            let is32 = matches!(name, "ListWrite32BottomX" | "ListWrite32TopX");
            let flags = if bottom {
                a.get(4, m).map_err(ExitReason::MemoryFault)? as u32
            } else {
                a.r9 as u32
            };
            let flush = if bottom { a.r9 as u32 } else { 0 };
            trace_command!(
                "[PHOENIX-V30-WRITE-ABI] name={name} address={:#x} flush={flush:#x} flags={flags:#x}",
                a.rdx
            );
            // Flush is advisory. Timestamps are sampled by the executor,
            // using the same 100 MHz domain as queue clock calibration.
            if bottom && matches!(flags, 1 | 2) {
                g.record_guest_timestamp(list.handle, m, a.rdx, if is32 { 4 } else { 8 })
                    .map_err(|_| FAULT)?;
                return Ok(0);
            }
            if flags != 0 {
                return Err(FAULT);
            }
            g.phoenix_v30_record_write(
                list.handle,
                m,
                a.rdx,
                if is32 { 4 } else { 8 },
                if is32 { u64::from(a.r8 as u32) } else { a.r8 },
            )
        }
        _ => return Err(FAULT),
    };
    result.map_err(|err| {
        eprintln!("[PHOENIX-V30-MEMORY-REJECT] {name}: {err:?}");
        FAULT
    })?;
    Ok(0)
}

