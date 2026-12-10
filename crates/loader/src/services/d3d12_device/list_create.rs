// This slice admits only default flags, null PSO, and one-list submissions.
// It does not claim shader, resource, draw, or DXGI support.
// CXX: bounded Xbox list descriptor ABI.
// Descriptor words 1..3 are observed values, not a fully decoded GDK contract.
// This implements only process-local recording; unmodeled extended calls trap.
// CXXI: conservative process-local cache ordering.
// No claims about native RDNA cache controls, address ranges or cross-queue visibility.
// Keep the full ABI for tracing; serialize through the existing global UAV barrier.
fn cxxi_cache_order(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    slot: usize,
    a: &Win64Args,
    m: &GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    if !enabled || !matches!(slot, 131 | 132) {
        return Err(FAULT);
    }
    let fifth = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let trace = std::env::var_os("XENORA_CXXI_CACHE_TRACE").is_some();
    if trace {
        eprintln!(
            "[phoenix-cxxi] slot={slot} this={:#x} args=[{:#x},{:#x},{:#x},{:#x}]",
            a.rcx, a.rdx, a.r8, a.r9, fifth
        );
    }
    // Narrow contract: only the two observed direct/compute initialization pairs.
    // The range/control words remain opaque; a global barrier is conservative.
    let o = objects.lock().unwrap();
    let list =
        o.0.get(&a.rcx)
            .filter(|v| v.kind == Kind::List)
            .ok_or(FAULT)?;
    let desc = list.cxx_list_desc.as_ref().ok_or(FAULT)?;
    let ty = read32(desc, 0);
    // The recorded operation is a conservative global UAV barrier for any
    // range, so admission keys on the shape (list type, slot, range-size
    // bound, alignment word, zero control word, sentinel fifth argument)
    // rather than the exact observed sizes: the size word tracks the
    // guest allocation the flush covers (0xc380 at list creation vs
    // 0xc280 for a later flush over a placed resource) and varies.
    let supported = a.r9 == 0
        && fifth == 0xffffffffff00
        && a.rdx != 0
        && a.rdx <= 0x1000000
        && matches!(ty, 0 | 2)
        && match (slot, a.r8) {
            // Slot 131 alignment words observed: 0x80020000 on early
            // type-0 lists (garbage upper bits in the guest register) and
            // clean 0x20000 on type-2 lists — and on a type-0 list later
            // in the same boot. The recorded barrier is global regardless.
            (131, 0x20000 | 0x80020000) => true,
            (132, 0) => true,
            _ => false,
        };
    if !supported {
        return Err(FAULT);
    }
    state
        .graphics
        .lock()
        .unwrap()
        .cmd_uav_barrier(list.handle, None)
        .map_err(|_| FAULT)?;
    if trace {
        eprintln!("[phoenix-cxxi] slot={slot} recorded global UAV barrier (software ordering)");
    }
    Ok(0)
}

fn cxx_new_command_list_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    let iid = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let out = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    if out == 0 || a.rdx == 0 || iid == 0 {
        return Ok(INVALID);
    }
    let end = out.checked_add(8).ok_or(FAULT)?;
    for p in [a.rdx, iid] {
        if out < p.checked_add(16).ok_or(FAULT)? && p < end {
            return Ok(INVALID);
        }
    }
    let mut o = objects.lock().unwrap();
    // Never let an output pointer overwrite a live COM allocation.
    for &p in o.0.keys() {
        let size = m.heap_allocation_size(PROCESS_HEAP, p).ok_or(FAULT)?;
        if out < p.checked_add(size as u64).ok_or(FAULT)? && p < end {
            return Ok(INVALID);
        }
    }
    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;
    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    let requested = read_iid(m, iid)?;
    let mut raw = [0u8; 16];
    m.read_bytes(a.rdx, &mut raw)
        .map_err(ExitReason::MemoryFault)?;
    let words = [
        read32(&raw, 0),
        read32(&raw, 4),
        read32(&raw, 8),
        read32(&raw, 12),
    ];
    let trace = std::env::var_os("XENORA_CXX_LIST_TRACE").is_some();
    if trace {
        eprintln!(
            "[phoenix-cxx] CreateCommandListX this={:#x} desc={words:x?} allocator={:#x} pso={:#x} iid={requested:02x?} out={out:#x}",
            a.rcx, a.r8, a.r9
        );
    }
    // CXXIV: observed DIRECT and COMPUTE base-interface descriptors on Xbox slot 73.
    // The extra descriptor bits are preserved, not claimed as fully implemented.
    let base_list = requested == Some(LIST) && matches!(words, [0, 6, 1, 0] | [2, 6, 1, 0]);
    if requested != Some(CXX_LIST_X) && !base_list {
        return Ok(NO_INTERFACE);
    }
    if !enabled || a.r9 != 0 {
        return Ok(UNSUPPORTED);
    }
    let ty = match words {
        [0, 2, 1, 0] => CommandListType::Direct,
        [2, 2, 1, 0] => CommandListType::Compute,
        [0, 6, 1, 0] if base_list => CommandListType::Direct,
        [2, 6, 1, 0] if base_list => CommandListType::Compute,
        _ => return Ok(UNSUPPORTED),
    };
    if trace && base_list {
        eprintln!("[phoenix-cxxiv] admitted base list descriptor {:?}", words);
    }
    let Some(d) = o.0.get(&a.rcx) else {
        return Ok(INVALID);
    };
    let Some(alloc) = o.0.get(&a.r8) else {
        return Ok(INVALID);
    };
    if d.kind != Kind::Device || alloc.kind != Kind::Allocator || alloc.parent != Some(a.rcx) {
        return Ok(INVALID);
    }
    if alloc.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
    let mut g = state.graphics.lock().unwrap();
    let Ok(h) = g.create_command_list(d.handle, alloc.handle, ty) else {
        return Ok(INVALID);
    };
    match allocate(m, &mut o, Kind::List, h, Some(a.r8), vt) {
        Ok(Some(at)) => {
            o.0.get_mut(&at).ok_or(FAULT)?.cxx_list_desc = Some(raw);
            m.write_u64(out, at).map_err(ExitReason::MemoryFault)?;
            if trace {
                eprintln!(
                    "[phoenix-cxx] CreateCommandListX created object={at:#x} slots={}",
                    vt.len()
                );
            }
            Ok(0)
        }
        result => {
            g.close_command_list(h).map_err(|_| FAULT)?;
            g.destroy_command_list(h).map_err(|_| FAULT)?;
            match result {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}

fn new_command_list(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    vt: &[u64],
    a: &Win64Args,
    m: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let pso = a.get(4, m).map_err(ExitReason::MemoryFault)?;
    let iid = a.get(5, m).map_err(ExitReason::MemoryFault)?;
    let out = a.get(6, m).map_err(ExitReason::MemoryFault)?;
    if out == 0 {
        return Ok(INVALID);
    }
    m.check_write(out, 8).map_err(ExitReason::MemoryFault)?;
    let requested = read_iid(m, iid)?;
    m.write_u64(out, 0).map_err(ExitReason::MemoryFault)?;
    if requested != Some(LIST) {
        return Ok(NO_INTERFACE);
    }
    if a.rdx as u32 > 1 || pso != 0 {
        return Ok(UNSUPPORTED);
    }
    let ty = match a.r8 as u32 {
        0 => CommandListType::Direct,
        2 => CommandListType::Compute,
        3 => CommandListType::Copy,
        _ => return Ok(UNSUPPORTED),
    };
    let mut o = objects.lock().unwrap();
    let Some(d) = o.0.get(&a.rcx) else {
        return Ok(INVALID);
    };
    let Some(alloc) = o.0.get(&a.r9) else {
        return Ok(INVALID);
    };
    if d.kind != Kind::Device || alloc.kind != Kind::Allocator || alloc.parent != Some(a.rcx) {
        return Ok(INVALID);
    }
    if alloc.references == u32::MAX {
        return Ok(OUT_OF_MEMORY);
    }
    let mut g = state.graphics.lock().unwrap();
    // Backend validation enforces same device and command-list type.
    let Ok(h) = g.create_command_list(d.handle, alloc.handle, ty) else {
        return Ok(INVALID);
    };
    match allocate(m, &mut o, Kind::List, h, Some(a.r9), vt) {
        Ok(Some(at)) => {
            m.write_u64(out, at).map_err(ExitReason::MemoryFault)?;
            Ok(0)
        }
        result => {
            g.close_command_list(h).map_err(|_| FAULT)?;
            g.destroy_command_list(h).map_err(|_| FAULT)?;
            match result {
                Err(e) => Err(e),
                _ => Ok(OUT_OF_MEMORY),
            }
        }
    }
}
