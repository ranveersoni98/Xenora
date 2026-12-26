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
//
// Enhanced-barrier layout (larp R4 scout; no Windows SDK headers on this
// host): an array of 16-byte group headers {NumBarriers u32, Type u32,
// pBarriers u64}, each pointing at NumBarriers 40-byte barrier structs.
// TEXTURE_BARRIER has six u32 sync/access/layout fields, then Subresources
// u32 and padding, so pResource is at offset 32. BUFFER_BARRIER has four
// u32 sync/access fields before pResource (offset 16), then Offset/Size.
// Type: 0=BUFFER, 1=TEXTURE, 2=GLOBAL.
const PHOENIX_V36_2_GROUP_HEADER_LEN: usize = 16;
const PHOENIX_V36_2_BARRIER_LEN: usize = 40;
const PHOENIX_V36_2_MAX_GROUPS: usize = 64;
const PHOENIX_V36_2_MAX_PER_GROUP: u32 = 1024;
const PHOENIX_V36_2_TYPE_BUFFER: u32 = 0;
const PHOENIX_V36_2_TYPE_TEXTURE: u32 = 1;
const PHOENIX_V36_2_TYPE_GLOBAL: u32 = 2;
const PHOENIX_V36_2_TYPE_EXTENDED_GLOBAL: u32 = 3;

// Pre-enhanced single record: word0 == 2 and every following byte zero.
// Read as a group header this is NumBarriers=2, Type=BUFFER, pBarriers=0,
// which would fault as a null buffer array, so it is special-cased before
// group parsing. Admitted as a global barrier regardless of opt-in.
fn phoenix_v36_2_is_legacy_record(raw: &[u8; 32]) -> bool {
    read32(raw, 0) == 2 && raw[4..].iter().all(|b| *b == 0)
}

fn phoenix_v36_2_barrier_address(raw: &[u8; 32], enabled: bool) -> Result<Option<u64>, ExitReason> {
    if phoenix_v36_2_is_legacy_record(raw) {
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

struct PhoenixV362BarrierGroup {
    num_barriers: u32,
    barrier_type: u32,
    ptr: u64,
}

// Parse `count` 16-byte group headers. GLOBAL ignores its pointer word and
// carries no per-resource array; BUFFER/TEXTURE must name a non-null,
// 8-aligned array. Unknown types fail closed before anything is recorded.
fn phoenix_v36_2_parse_group_headers(
    bytes: &[u8],
    count: usize,
) -> Result<Vec<PhoenixV362BarrierGroup>, ExitReason> {
    let need = count
        .checked_mul(PHOENIX_V36_2_GROUP_HEADER_LEN)
        .ok_or(FAULT)?;
    if count == 0 || count > PHOENIX_V36_2_MAX_GROUPS || bytes.len() < need {
        return Err(FAULT);
    }
    let mut groups = Vec::with_capacity(count);
    for i in 0..count {
        let at = i * PHOENIX_V36_2_GROUP_HEADER_LEN;
        let num_barriers = read32(bytes, at);
        let barrier_type = read32(bytes, at + 4);
        let ptr = read64(bytes, at + 8);
        match barrier_type {
            PHOENIX_V36_2_TYPE_GLOBAL | PHOENIX_V36_2_TYPE_EXTENDED_GLOBAL => {
                if num_barriers > PHOENIX_V36_2_MAX_PER_GROUP {
                    eprintln!(
                        "[PHOENIX-V36.2-BARRIER146] group={i} GLOBAL type={barrier_type} num_barriers={num_barriers} exceeds max={PHOENIX_V36_2_MAX_PER_GROUP}"
                    );
                    return Err(FAULT);
                }
            }
            PHOENIX_V36_2_TYPE_BUFFER | PHOENIX_V36_2_TYPE_TEXTURE => {
                if num_barriers == 0
                    || num_barriers > PHOENIX_V36_2_MAX_PER_GROUP
                    || ptr == 0
                    || ptr & 7 != 0
                {
                    eprintln!(
                        "[PHOENIX-V36.2-BARRIER146] group={i} bad header type={barrier_type} num_barriers={num_barriers} ptr={ptr:#x}"
                    );
                    return Err(FAULT);
                }
            }
            _ => {
                eprintln!(
                    "[PHOENIX-V36.2-BARRIER146] group={i} unknown barrier_type={barrier_type} num_barriers={num_barriers} ptr={ptr:#x}"
                );
                return Err(FAULT);
            }
        }
        groups.push(PhoenixV362BarrierGroup {
            num_barriers,
            barrier_type,
            ptr,
        });
    }
    Ok(groups)
}

// Extract pResource from each 40-byte barrier struct: offset 32 for
// TEXTURE, offset 16 for BUFFER (see layout note above).
fn phoenix_v36_2_parse_barrier_array(
    bytes: &[u8],
    barrier_type: u32,
    num_barriers: u32,
) -> Result<Vec<u64>, ExitReason> {
    let offset = match barrier_type {
        PHOENIX_V36_2_TYPE_TEXTURE => 32,
        PHOENIX_V36_2_TYPE_BUFFER => 16,
        _ => return Err(FAULT),
    };
    let need = (num_barriers as usize)
        .checked_mul(PHOENIX_V36_2_BARRIER_LEN)
        .ok_or(FAULT)?;
    if num_barriers == 0 || bytes.len() < need {
        return Err(FAULT);
    }
    let mut resources = Vec::with_capacity(num_barriers as usize);
    for j in 0..num_barriers as usize {
        let p = read64(bytes, j * PHOENIX_V36_2_BARRIER_LEN + offset);
        if p == 0 || p & 7 != 0 {
            eprintln!(
                "[PHOENIX-V36.2-BARRIER146] bad pResource type={barrier_type} barrier={j} offset={offset} p={p:#x}"
            );
            return Err(FAULT);
        }
        resources.push(p);
    }
    Ok(resources)
}

fn phoenix_v36_2_barrier146(
    state: &ServicesState,
    objects: &Mutex<Objects>,
    a: &Win64Args,
    m: &GuestMemory,
    enabled: bool,
) -> Result<u64, ExitReason> {
    let count = a.rdx as u32 as usize;
    if count == 0
        || count > PHOENIX_V36_2_MAX_GROUPS
        || a.r8 == 0
        || !m.can_read(a.r8, count * PHOENIX_V36_2_GROUP_HEADER_LEN)
    {
        eprintln!(
            "[PHOENIX-V36.2-BARRIER146] rejected entry count={count} r8={:#x} can_read={}",
            a.r8,
            a.r8 != 0 && m.can_read(a.r8, count * PHOENIX_V36_2_GROUP_HEADER_LEN)
        );
        return Err(FAULT);
    }
    // Legacy and single TEXTURE shapes keep their exact 32-byte admission,
    // checked before group parsing (see phoenix_v36_2_is_legacy_record).
    // The scoped candidate is only ever set here: count == 1, NumBarriers
    // == 1, Type == TEXTURE, trailing words zero, pointer readable.
    let mut legacy_global = false;
    let mut scoped_candidate: Option<u64> = None;
    if count == 1 && m.can_read(a.r8, 32) {
        let mut raw = [0u8; 32];
        m.read_bytes(a.r8, &mut raw)
            .map_err(ExitReason::MemoryFault)?;
        trace_command!("[PHOENIX-V36.2-BARRIER146] record=0 bytes={raw:02x?}");
        if phoenix_v36_2_is_legacy_record(&raw) {
            legacy_global = true;
        } else if enabled {
            if let Ok(Some(p)) = phoenix_v36_2_barrier_address(&raw, true) {
                if !m.can_read(p, 8) {
                    eprintln!("[PHOENIX-V36.2-BARRIER146] unmapped address={p:#x}");
                    return Err(FAULT);
                }
                scoped_candidate = Some(p);
            }
        }
    }
    if !legacy_global && scoped_candidate.is_none() {
        // Proper enhanced-barrier groups at 16-byte stride. Type 2 GLOBAL
        // already admitted via 32-byte shape also lands here and is
        // admitted with no array read. Everything is validated before the
        // command list is touched; recording below stays global UAV
        // ordering only (scoped=None), as before for buffer/global.
        if !enabled {
            return Err(FAULT);
        }
        let mut headers = vec![0u8; count * PHOENIX_V36_2_GROUP_HEADER_LEN];
        m.read_bytes(a.r8, &mut headers)
            .map_err(ExitReason::MemoryFault)?;
        let groups = phoenix_v36_2_parse_group_headers(&headers, count)?;
        for (i, group) in groups.iter().enumerate() {
            trace_command!(
                "[PHOENIX-V36.2-BARRIER146] group={i} barriers={} type={} ptr={:#x}",
                group.num_barriers, group.barrier_type, group.ptr
            );
            match group.barrier_type {
                PHOENIX_V36_2_TYPE_GLOBAL | PHOENIX_V36_2_TYPE_EXTENDED_GLOBAL => {}
                PHOENIX_V36_2_TYPE_BUFFER | PHOENIX_V36_2_TYPE_TEXTURE => {
                    let len = group.num_barriers as usize * PHOENIX_V36_2_BARRIER_LEN;
                    if !m.can_read(group.ptr, len) {
                        eprintln!(
                            "[PHOENIX-V36.2-BARRIER146] truncated barrier array group={i} ptr={:#x} len={len}",
                            group.ptr
                        );
                        return Err(FAULT);
                    }
                    let mut raw_barriers = vec![0u8; len];
                    m.read_bytes(group.ptr, &mut raw_barriers)
                        .map_err(ExitReason::MemoryFault)?;
                    let resources = phoenix_v36_2_parse_barrier_array(
                        &raw_barriers,
                        group.barrier_type,
                        group.num_barriers,
                    )?;
                    for (j, p) in resources.iter().enumerate() {
                        if !m.can_read(*p, 8) {
                            eprintln!(
                                "[PHOENIX-V36.2-BARRIER146] unmapped resource group={i} barrier={j} pResource={p:#x}"
                            );
                            return Err(FAULT);
                        }
                        trace_command!(
                            "[PHOENIX-V36.2-BARRIER146] group={i} barrier={j} pResource={p:#x}"
                        );
                    }
                    if group.barrier_type == PHOENIX_V36_2_TYPE_TEXTURE && group.num_barriers > 1 {
                        eprintln!(
                            "[BARRIER146] texture group barriers={} recorded global (scoped association unsupported for multi)",
                            group.num_barriers
                        );
                    }
                }
                _ => return Err(FAULT),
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
        && scoped_candidate.is_some()
        && std::env::var_os("XENORA_PHOENIX_V36_4_DISPLAY_CLEAR").is_some_and(|v| v == "1")
    {
        // Existing display association heuristic, preserved exactly: it
        // applies only to the single TEXTURE shape above, keyed by r9.
        let device = list_device(&o, a.rcx).ok_or(FAULT)?;
        o.0.get(&a.r9)
            .filter(|r| {
                r.kind == Kind::Resource
                    && r.clxvi_backing.is_some()
                    && r.resource.as_ref().is_some_and(|i| {
                        i.device_ptr == device
                            && display_texture_flags_supported(i.flags)
                            && i.dimension == ResourceDimension::Texture2D
                            && i.format == 28
                            && i.mip_levels == 1
                    })
            })
            .map(|r| r.handle)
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
        // Sampled like PHOENIX-V36.3-TOKEN below: this fires per scoped
        // barrier (multiple per frame), so log the first handful and
        // every thousandth only.
        static DISPLAY_BARRIER_SEQ: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let seq = DISPLAY_BARRIER_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if seq <= 20 || seq % 1000 == 0 {
            eprintln!(
                "[PHOENIX-V36.4-DISPLAY-BARRIER] resource={h:?}; candidate association from observed call, experimental"
            );
        }
    }
    trace_command!(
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

#[cfg(test)]
#[test]
fn phoenix_v36_2_barrier_group_headers_two_groups() {
    // 16-byte stride: the second header occupies bytes 16..32, which the
    // old 32-byte record shape required to be zero.
    let mut headers = [0u8; 32];
    headers[0..4].copy_from_slice(&1u32.to_le_bytes());
    headers[4..8].copy_from_slice(&2u32.to_le_bytes()); // GLOBAL
    headers[8..16].copy_from_slice(&0x123u64.to_le_bytes()); // ignored
    headers[16..20].copy_from_slice(&2u32.to_le_bytes());
    headers[20..24].copy_from_slice(&0u32.to_le_bytes()); // BUFFER
    headers[24..32].copy_from_slice(&0x20000u64.to_le_bytes());
    let groups = phoenix_v36_2_parse_group_headers(&headers, 2).unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(
        (
            groups[0].num_barriers,
            groups[0].barrier_type,
            groups[0].ptr
        ),
        (1, 2, 0x123)
    );
    assert_eq!(
        (
            groups[1].num_barriers,
            groups[1].barrier_type,
            groups[1].ptr
        ),
        (2, 0, 0x20000)
    );
}

#[cfg(test)]
#[test]
fn phoenix_v36_2_barrier_texture_array_num2_reads_ptrs() {
    // TEXTURE_BARRIER: pResource at offset 32 within each 40-byte struct.
    let mut barriers = [0u8; 80];
    barriers[32..40].copy_from_slice(&0x30000u64.to_le_bytes());
    barriers[72..80].copy_from_slice(&0x40008u64.to_le_bytes());
    assert_eq!(
        phoenix_v36_2_parse_barrier_array(&barriers, PHOENIX_V36_2_TYPE_TEXTURE, 2).unwrap(),
        vec![0x30000, 0x40008]
    );
    // BUFFER_BARRIER: pResource after the four sync/access words (offset 16).
    let mut buffers = [0u8; 80];
    buffers[16..24].copy_from_slice(&0x50000u64.to_le_bytes());
    buffers[56..64].copy_from_slice(&0x60000u64.to_le_bytes());
    assert_eq!(
        phoenix_v36_2_parse_barrier_array(&buffers, PHOENIX_V36_2_TYPE_BUFFER, 2).unwrap(),
        vec![0x50000, 0x60000]
    );
}

#[cfg(test)]
#[test]
fn phoenix_v36_2_barrier_group_rejects() {
    // Unknown type > 2.
    let mut headers = [0u8; 16];
    headers[0..4].copy_from_slice(&1u32.to_le_bytes());
    headers[4..8].copy_from_slice(&3u32.to_le_bytes());
    headers[8..16].copy_from_slice(&0x20000u64.to_le_bytes());
    assert!(phoenix_v36_2_parse_group_headers(&headers, 1).is_err());
    headers[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(phoenix_v36_2_parse_group_headers(&headers, 1).is_err());
    // Truncated group-header array: one header present, two claimed.
    headers[4..8].copy_from_slice(&0u32.to_le_bytes());
    assert!(phoenix_v36_2_parse_group_headers(&headers, 2).is_err());
    // Truncated barrier array: one struct present, two claimed.
    let one = [0u8; 40];
    assert!(phoenix_v36_2_parse_barrier_array(&one, PHOENIX_V36_2_TYPE_TEXTURE, 2).is_err());
    assert!(phoenix_v36_2_parse_barrier_array(&one[..39], PHOENIX_V36_2_TYPE_TEXTURE, 1).is_err());
    // Legacy predicate: word0 == 2 with all following bytes zero, only.
    let mut legacy = [0u8; 32];
    legacy[0] = 2;
    assert!(phoenix_v36_2_is_legacy_record(&legacy));
    legacy[4] = 1;
    assert!(!phoenix_v36_2_is_legacy_record(&legacy));
}

// V36.3: observed frame-associated submission, one list, nonzero token.
// Exact console flag semantics are unverified; ordered software submission
// is an opt-in compatibility hypothesis, not a full frame-pacing contract.
fn phoenix_v36_3_execute_flags(flags: u32, count: u64, token: u64, enabled: bool) -> bool {
    // flags==3 batches may submit multiple lists (bounded by the 4096-list
    // submission cap enforced downstream); token must be nonzero.
    flags == 0 || (enabled && flags == 3 && (1..=crate::graphics::MAX_SUBMISSION_LISTS as u64).contains(&count) && token != 0)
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
    let token_trace = std::env::var_os("XENORA_QUEUE_TOKEN_TRACE").is_some();
    let mut token_queue = None;
    if token_trace {
        eprintln!(
            "[queue-token-trace] execute-enter queue={:#x} count={} token={:#x} flags={flags:#x}",
            a.rcx, a.rdx, a.r9
        );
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
        token_queue = Some(q.handle);
        // Sampled like PHOENIX-V36.3-TOKEN below: this fires once per
        // flags=3 submission (per frame), so log the first handful and
        // every thousandth only.
        static EXECUTE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = EXECUTE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if seq <= 20 || seq % 1000 == 0 {
            eprintln!(
                "[PHOENIX-V36.3-EXECUTE] token={:#x} flags=3; ordered submission, flag semantics experimental",
                a.r9
            );
        }
    }
    let result = match command_method("QueueExecute", state, objects, a, m) {
        // The Xenora fault sentinel (`IllegalInstruction(0xFE)`) is a
        // debugger trap, not console behaviour: hardware answers a
        // refused ExecuteCommandLists with an HRESULT the title handles
        // (close/reset the list and retry). Delivering E_FAIL keeps the
        // guest's own recovery in charge instead of ending the process;
        // memory faults still propagate (they model guest AVs).
        Err(ExitReason::IllegalInstruction(0xfe)) => Ok(0x8000_4005),
        other => other,
    };
    if !matches!(result, Ok(0)) || command_trace_enabled() {
        eprintln!("[PHOENIX-V36.3-EXECUTE] scheduler result={result:?}");
    }
    // The flags=3 token is the handle of a Win32 event the guest signals
    // when this batch finishes: the observed guest parks in
    // `WaitForSingleObject(token, INFINITE)` right after the execute.
    // Registering the queue-drain condition is what releases it. A token
    // that is not a signallable event is left alone, so a plain non-zero
    // token keeps its previous (inert) behaviour instead of being guessed
    // at.
    if matches!(result, Ok(0)) && flags == 3 && a.r9 != 0
        && super::events::validate_event_handle(state, a.r9)
        && let Some(queue) = token_queue
    {
        let mut ready = Vec::new();
        if let Ok(mut g) = state.graphics.lock() {
            match g.set_queue_completion_event(queue, a.r9) {
                Ok(true) => ready.push(a.r9),
                Ok(false) => {
                    if let Ok(mut polled) = g.poll_ready_fence_events() {
                        ready.append(&mut polled);
                    }
                }
                Err(error) => eprintln!(
                    "[PHOENIX-V36.3-TOKEN] queue={queue:?} token={:#x} registration refused: {error:?}",
                    a.r9
                ),
            }
        }
        let fired = !ready.is_empty();
        // Bounded trace: the first handful of tokens and every thousandth
        // name the registration, whether it fired at submit time or was
        // deferred until the batch retired. Silent once warmed up so a
        // long boot does not log per frame.
        static TOKEN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TOKEN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if seq <= 20 || seq % 1000 == 0 {
            eprintln!(
                "[PHOENIX-V36.3-TOKEN] queue={queue:?} token={:#x} deferred={} fired={fired} seq={seq}",
                a.r9,
                !fired
            );
        }
        for event in ready {
            super::events::signal_event_handle(state, event);
        }
    }
    if token_trace && let Some(queue) = token_queue {
        let detail = state
            .graphics
            .lock()
            .ok()
            .and_then(|g| g.queue_token_trace_detail(queue, a.r9));
        eprintln!(
            "[queue-token-trace] execute-exit queue={queue:?} token={:#x} result={result:?} detail={}",
            a.r9,
            detail.unwrap_or_else(|| "none".to_string())
        );
    }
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
    assert!(phoenix_v36_3_execute_flags(3, 2, 1, true));
    assert!(phoenix_v36_3_execute_flags(3, 64, 1, true));
    assert!(phoenix_v36_3_execute_flags(3, 65, 1, true));
    assert!(phoenix_v36_3_execute_flags(3, 88, 1, true));
    assert!(phoenix_v36_3_execute_flags(3, 4096, 1, true));
    assert!(!phoenix_v36_3_execute_flags(3, 4097, 1, true));
    assert!(!phoenix_v36_3_execute_flags(3, 0, 1, true));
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

