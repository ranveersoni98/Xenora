// V36.1: extend only the selected console queue layout. Preserve every
// existing slot until its separate ABI is established.
fn phoenix_v36_1_queue_table(queue: &mut Vec<u64>, unsupported: u64, execute_x: u64) {
    queue.resize(44, unsupported);
    queue[35] = execute_x;
}

#[cfg(test)]
#[test]
fn phoenix_v36_1_queue_slot35_layout() {
    let mut queue: Vec<u64> = (1..=20).collect();
    let previous = queue.clone();
    phoenix_v36_1_queue_table(&mut queue, 999, 12345);
    assert_eq!(&queue[..20], previous.as_slice());
    assert_eq!(queue.len(), 44);
    assert_eq!(queue[35], 12345);
    assert_eq!(queue[34], 999);
    assert_eq!(queue[36], 999);
}

// Slot 146 is a console ordering operation. The observed 1/1 record is
// not a desktop barrier. Admit only its observed shape under explicit opt-in;
// the full address-specific cache semantics are not established.
fn phoenix_v36_2_barrier_address(raw: &[u8; 32], enabled: bool) -> Result<Option<u64>, ExitReason> {
    if read32(raw, 0) == 2 && raw[4..].iter().all(|b| *b == 0) {
        return Ok(None);
    }
    // Enhanced-barrier group header shape: [NumBarriers][Type][pointer].
    // Type 2 (GLOBAL) carries no resource pointer semantics; admit the
    // observed shape (one barrier, trailing words zero) as a global
    // ordering barrier with no scoped address. Type 1 (TEXTURE) keeps the
    // scoped-address admission below.
    if enabled && read32(raw, 0) == 1 && read32(raw, 4) == 2 && raw[16..].iter().all(|b| *b == 0) {
        return Ok(None);
    }
    if enabled && read32(raw, 0) == 1 && read32(raw, 4) == 1 && raw[16..].iter().all(|b| *b == 0) {
        let p = read64(raw, 8);
        if p != 0 && p & 7 == 0 && p.checked_add(8).is_some() {
            return Ok(Some(p));
        }
    }
    Err(FAULT)
}
fn phoenix_v36_2_barrier146(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    let count = a.rdx as u32 as usize;
    if count == 0 || count > 64 || a.r8 == 0 || !m.can_read(a.r8, count * 32) {
        return Err(FAULT);
    }
    for i in 0..count {
        let at = a.r8.checked_add((i * 32) as u64).ok_or(FAULT)?;
        let mut raw = [0u8; 32];
        m.read_bytes(at, &mut raw)
            .map_err(ExitReason::MemoryFault)?;
        eprintln!("[PHOENIX-V36.2-BARRIER146] record={i} bytes={raw:02x?}");
        if let Some(p) = phoenix_v36_2_barrier_address(&raw, enabled)? {
            if !m.can_read(p, 8) {
                eprintln!("[PHOENIX-V36.2-BARRIER146] unmapped address={p:#x}");
                return Err(FAULT);
            }
        }
    }
    // Validate all records before changing the command list. Adjacent global
    // ordering barriers coalesce; do not invent resource state transitions.
    let o = objects.lock().map_err(|_| FAULT)?;
    let list =
        o.0.get(&a.rcx)
            .filter(|v| v.kind == Kind::List)
            .ok_or(FAULT)?;
    let scoped = if enabled
        && count == 1
        && std::env::var_os("XENORA_PHOENIX_V36_4_DISPLAY_CLEAR").is_some_and(|v| v == "1")
    {
        let mut raw = [0u8; 32];
        m.read_bytes(a.r8, &mut raw)
            .map_err(ExitReason::MemoryFault)?;
        let device = list_device(&o, a.rcx).ok_or(FAULT)?;
        if phoenix_v36_2_barrier_address(&raw, true)?.is_some() {
            o.0.get(&a.r9)
                .filter(|r| {
                    r.kind == Kind::Resource
                        && r.clxvi_backing.is_some()
                        && r.resource.as_ref().is_some_and(|i| {
                            i.device_ptr == device
                                && i.flags == 0x00300005
                                && i.dimension == ResourceDimension::Texture2D
                                && i.format == 28
                                && i.mip_levels == 1
                        })
                })
                .map(|r| r.handle)
        } else {
            None
        }
    } else {
        None
    };
    state
        .graphics
        .lock()
        .map_err(|_| FAULT)?
        .cmd_uav_barrier(list.handle, scoped)
        .map_err(|e| {
            eprintln!("[PHOENIX-V36.2-BARRIER146] record failed: {e:?}");
            FAULT
        })?;
    if let Some(h) = scoped {
        eprintln!(
            "[PHOENIX-V36.4-DISPLAY-BARRIER] resource={h:?}; candidate association from observed call, experimental"
        );
    }
    eprintln!(
        "[PHOENIX-V36.2-BARRIER146] recorded global UAV ordering count={count}; experimental console semantics"
    );
    Ok(0)
}
#[cfg(test)]
#[test]
fn phoenix_v36_2_barrier_shapes() {
    let mut b = [0u8; 32];
    b[0] = 1;
    b[4] = 1;
    b[8..16].copy_from_slice(&0x10080u64.to_le_bytes());
    assert!(phoenix_v36_2_barrier_address(&b, false).is_err());
    assert_eq!(
        phoenix_v36_2_barrier_address(&b, true).unwrap(),
        Some(0x10080)
    );
    b[16] = 1;
    assert!(phoenix_v36_2_barrier_address(&b, true).is_err());
    b[16] = 0;
    b[8] = 1;
    assert!(phoenix_v36_2_barrier_address(&b, true).is_err());
    b = [0u8; 32];
    b[0] = 2;
    assert_eq!(phoenix_v36_2_barrier_address(&b, false).unwrap(), None);
    // Type-2 (GLOBAL) group header: one barrier, pointer word ignored,
    // trailing words zero. Requires the same opt-in as type 1.
    b = [0u8; 32];
    b[0] = 1;
    b[4] = 2;
    b[8..16].copy_from_slice(&0x10080u64.to_le_bytes());
    assert!(phoenix_v36_2_barrier_address(&b, false).is_err());
    assert_eq!(phoenix_v36_2_barrier_address(&b, true).unwrap(), None);
    b[16] = 1;
    assert!(phoenix_v36_2_barrier_address(&b, true).is_err());
}

// V36.3: observed frame-associated submission, one list, nonzero token.
// Exact console flag semantics are unverified; ordered software submission
// is an opt-in compatibility hypothesis, not a full frame-pacing contract.
fn phoenix_v36_3_execute_flags(flags: u32, count: u64, token: u64, enabled: bool) -> bool {
    flags == 0 || (enabled && flags == 3 && count == 1 && token != 0)
}
fn phoenix_v36_3_execute_x(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &mut GuestMemory,
    flags: u32,
    enabled: bool,
) -> Result<u64, ExitReason> {
    if !phoenix_v36_3_execute_flags(flags, a.rdx, a.r9, enabled) {
        eprintln!(
            "[PHOENIX-V36.3-EXECUTE-REJECT] count={} token={:#x} flags={flags:#x}",
            a.rdx, a.r9
        );
        return Err(FAULT);
    }
    if flags == 3 {
        // Only the observed DIRECT queue shape is admitted. Never force a
        // fence, bypass a pending wait, or fabricate completion.
        let o = objects.lock().map_err(|_| FAULT)?;
        let q =
            o.0.get(&a.rcx)
                .filter(|q| q.kind == Kind::Queue)
                .ok_or(FAULT)?;
        let desc = q.cxviii_queue_desc.as_ref().ok_or(FAULT)?;
        if read32(desc, 0) != 0 {
            return Err(FAULT);
        }
        eprintln!(
            "[PHOENIX-V36.3-EXECUTE] token={:#x} flags=3; ordered submission, flag semantics experimental",
            a.r9
        );
    }
    let result = command_method("QueueExecute", state, objects, a, m);
    eprintln!("[PHOENIX-V36.3-EXECUTE] scheduler result={result:?}");
    result
}
#[cfg(test)]
#[test]
fn phoenix_v36_3_flag_admission() {
    assert!(phoenix_v36_3_execute_flags(0, 2, 0, false));
    assert!(phoenix_v36_3_execute_flags(3, 1, 1, true));
    for flags in [1, 2, 4, 7, u32::MAX] {
        assert!(!phoenix_v36_3_execute_flags(flags, 1, 1, true));
    }
    assert!(!phoenix_v36_3_execute_flags(3, 1, 1, false));
    assert!(!phoenix_v36_3_execute_flags(3, 1, 0, true));
    assert!(!phoenix_v36_3_execute_flags(3, 2, 1, true));
}

// Newer queue layout: Signal/Wait at 16/17, frequency/calibration 18/19.
// Do not reinterpret marker arguments as fence pointers. Keep old layout
// when the separate experimental layout flag is not enabled.
fn phoenix_v36_4_queue_sync(queue: &mut [u64], unsupported: u64) {
    assert!(queue.len() >= 44);
    queue[16] = queue[14];
    queue[17] = queue[15];
    queue[14] = unsupported;
    queue[15] = unsupported;
}
#[cfg(test)]
#[test]
fn phoenix_v36_4_queue_sync_slots() {
    let mut q: Vec<u64> = (0..44).collect();
    phoenix_v36_4_queue_sync(&mut q, 999);
    assert_eq!((q[14], q[15], q[16], q[17]), (999, 999, 14, 15));
    assert_eq!((q[10], q[18], q[19], q[35]), (10, 18, 19, 35));
}

// Console newer layout inserts two methods before Signal, so Signal and
// Wait also answer at 16/17. Desktop guests still use 14/15, so both
// layouts stay wired; the strict-newer opt-in above clears 14/15.
// ExecuteCommandLists is slot 10 in both layouts (12 is BeginEvent).
fn phoenix_queue_dual_layout_slots(queue: &mut [u64]) {
    assert!(queue.len() >= 18);
    queue[16] = queue[14];
    queue[17] = queue[15];
}
#[cfg(test)]
#[test]
fn phoenix_queue_dual_layout_slots_keep_desktop() {
    let mut q: Vec<u64> = (0..20).collect();
    phoenix_queue_dual_layout_slots(&mut q);
    assert_eq!(
        (q[10], q[12], q[14], q[15], q[16], q[17], q[18], q[19]),
        (10, 12, 14, 15, 14, 15, 18, 19)
    );
}

