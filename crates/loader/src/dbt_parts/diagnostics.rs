// PHOENIX XCIII: bounded instruction provenance witness.
// Only active when explicitly configured; never repair or suppress a fault.
fn phoenix_xciii_range() -> Option<(u64, u64, u64)> {
    static RANGE: std::sync::OnceLock<Option<(u64, u64, u64)>> = std::sync::OnceLock::new();
    *RANGE.get_or_init(|| {
        let raw = std::env::var("XENORA_PHOENIX_TRACE_RANGE").ok()?;
        let mut fields = raw.split(':');
        let parse = |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok();
        let lo = parse(fields.next()?)?;
        let hi = parse(fields.next()?)?;
        let fault = parse(fields.next()?)?;
        (fields.next().is_none() && lo < hi && hi - lo <= 0x10000)
            .then_some((lo, hi, fault))
    })
}

std::thread_local! {
    static PHOENIX_XCIII_RING: std::cell::RefCell<std::collections::VecDeque<String>> =
        std::cell::RefCell::new(std::collections::VecDeque::new());
}

// PHOENIX CV: focused resource lookup witness.
std::thread_local! {
    static PHOENIX_CV_OWNER: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn phoenix_cv_string(memory: &GuestMemory, ptr: u64) -> String {
    if ptr == 0 { return "<null>".into(); }
    // Bulk-read fast path (one guest read instead of up to 256
    // one-byte reads). On any bulk failure fall back to the original
    // byte loop so the reported unreadable address is unchanged.
    let mut bulk = [0u8; 256];
    if memory.read_bytes(ptr, &mut bulk).is_ok() {
        return match bulk.iter().position(|&byte| byte == 0) {
            Some(end) => String::from_utf8_lossy(&bulk[..end]).into_owned(),
            None => format!("{} <bounded>", String::from_utf8_lossy(&bulk)),
        };
    }
    let mut data = Vec::new();
    for i in 0..256u64 {
        let Some(address) = ptr.checked_add(i) else { break; };
        let mut byte = [0u8; 1];
        if memory.read_bytes(address, &mut byte).is_err() {
            return format!("{} <unreadable at {address:#x}>", String::from_utf8_lossy(&data));
        }
        if byte[0] == 0 { return String::from_utf8_lossy(&data).into_owned(); }
        data.push(byte[0]);
    }
    format!("{} <bounded>", String::from_utf8_lossy(&data))
}

std::thread_local! {
    static PHOENIX_PREDICATE_CTX: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn phoenix_predicate_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_PREDICATE_TRACE").is_some())
}

// Remaining env gates in this file, latched the same way (the previous
// per-call `env::var_os` reads allocated an `OsString` and locked the
// environment on every call; `phoenix_xciii_record` runs per
// instruction inside the trace range).
fn phoenix_cxcii_global_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_CXCII_GLOBAL_TRACE").is_some())
}

fn phoenix_clviii_callback_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_CLVIII_CALLBACK_TRACE").is_some())
}

fn phoenix_clv_accounting_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_CLV_ACCOUNTING_TRACE").is_some())
}

/// True when RIP is inside the GameInput device-callback acceptance
/// window (guest VAs at the measured 0x150000000 load base): the
/// zero-sentinel gate at 0x1506aec10 and the callback/dispatcher at
/// 0x152211c80..0x152212170. The DBT loop forces one-instruction
/// blocks there so the witness below actually observes these RIPs
/// instead of only block entries.
fn phoenix_predicate_watch(rip: u64) -> bool {
    // Range compares first: for the overwhelming majority of block
    // entries RIP is outside both windows, so neither the OnceLock
    // load nor anything downstream is touched.
    ((0x1506_aec00..0x1506_aed20).contains(&rip)
        || (0x1522_11c80..0x1522_12170).contains(&rip))
        && phoenix_predicate_trace_enabled()
}

/// Witness for the GameInput device-callback acceptance path.
/// Disassembly-verified shape: the gate at guest 0x1506aec10 compares
/// the 32-byte device id at holder+0x00 against an all-zero sentinel
/// (equal => discard); the dispatcher at 0x152211da0 branches on its
/// result. The older manager predicate at 0x1506aec70 (four
/// sub-objects at context+0x28/0xc8/0x168/0x208, vtable+0x18) is
/// logged as well when reached.
fn phoenix_predicate_witness(cpu: &CpuState, memory: &GuestMemory) {
    let rip = cpu.rip;
    // Prefilter on RIP before the env gate, register reads, or the
    // thread-local context slot: this runs at every DBT block entry,
    // and every witnessed RIP lies in the manager window
    // 0x1506aec10..=0x1506aecd2 or is the single dispatcher address.
    // (The former two-match structure had disjoint arm sets, so one
    // match emits identical lines.)
    if !(0x1506_aec10..=0x1506_aecd2).contains(&rip) && rip != 0x1522_11dc8 {
        return;
    }
    if !phoenix_predicate_trace_enabled() {
        return;
    }
    let rcx = cpu.get(Register::Rcx);
    let rax = cpu.get(Register::Rax);
    let teb = cpu.gs_base;
    let word = |address: u64| memory.read_u64(address).ok();
    match rip {
        0x1506aec10 => {
            let mut id = [0u8; 32];
            let read = memory.read_bytes(rcx, &mut id).is_ok();
            eprintln!(
                "[predicate] gate-enter teb={teb:#x} holder={rcx:#x} id_read={read} id={:02x?}",
                &id[..]
            );
        }
        0x1506aec35 => {
            eprintln!("[predicate] gate-compare equal_zero={}", rax as u8);
        }
        0x152211dc8 => {
            eprintln!("[predicate] dispatcher gate-result={}", rax as u8);
        }
        0x1506aec70 => {
            PHOENIX_PREDICATE_CTX.with(|slot| slot.set(Some(rcx)));
            eprintln!("[predicate] enter teb={teb:#x} ctx={rcx:#x}");
        }
        0x1506aec84 | 0x1506aeca5 | 0x1506aecba | 0x1506aecd2 => {
            let Some(ctx) = PHOENIX_PREDICATE_CTX.with(|slot| slot.get()) else {
                return;
            };
            let offset = match rip {
                0x1506aec84 => 0x28,
                0x1506aeca5 => 0xc8,
                0x1506aecba => 0x168,
                _ => 0x208,
            };
            let mgr = word(ctx + offset).unwrap_or(0);
            let vtable = word(mgr).unwrap_or(0);
            let method = word(vtable + 0x18).unwrap_or(0);
            eprintln!(
                "[predicate] mgr+{offset:#x} ptr={mgr:#x} vtable={vtable:#x} method={method:#x} result={}",
                rax as u8
            );
            if rip == 0x1506aecd2 {
                PHOENIX_PREDICATE_CTX.with(|slot| slot.set(None));
            }
        }
        _ => {}
    }
}

fn phoenix_cv_lookup(cpu: &CpuState, memory: &GuestMemory) {
    // Every witnessed RIP (entry, owner-gated arms, returns) lies in
    // 0x15056eb30..=0x15056ebf0; outside it the body below is a no-op,
    // so skip the env gate, register reads, and thread-local owner
    // access entirely. Called at every block entry via
    // `phoenix_xciii_record`.
    if !(0x1505_6eb30..=0x1505_6ebf0).contains(&cpu.rip) {
        return;
    }
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("XENORA_CV_LOOKUP_TRACE").is_some()) { return; }
    let rip = cpu.rip;
    let rcx = cpu.get(Register::Rcx);
    let rdx = cpu.get(Register::Rdx);
    let rax = cpu.get(Register::Rax);
    let r8 = cpu.get(Register::R8);
    let r9 = cpu.get(Register::R9);
    let teb = cpu.gs_base;
    PHOENIX_CV_OWNER.with(|owner| {
        // The exact caller supplies this path address in the observed image.
        // Do not attribute unrelated guest threads' lookups to this call.
        if rip == 0x15056eb30 && r8 == 0x1574539f6 {
            owner.set(Some(teb));
            eprintln!("[phoenix-cv-lookup] enter teb={teb:#x} context={rcx:#x} path={:?} extension={:?}",
                phoenix_cv_string(memory, r8), phoenix_cv_string(memory, r9));
        }
        if owner.get() != Some(teb) { return; }
        match rip {
            0x15056eb3f => {
                let word = |offset: u64| rcx.checked_add(offset).and_then(|p| memory.read_u32(p).ok());
                eprintln!("[phoenix-cv-lookup] context={rcx:#x} search_count={:?} field_c00={:?} field_c08={:?} field_c0c={:?}",
                    word(0xc04).map(|n| n as i32), word(0xc00), word(0xc08), word(0xc0c));
            }
            0x15056eb5e => {
                let candidate = cpu.get(Register::R13);
                let index = cpu.get(Register::R12);
                eprintln!("[phoenix-cv-lookup] candidate index={index} root={:?}", phoenix_cv_string(memory, candidate));
            }
            0x15056eba3 => eprintln!("[phoenix-cv-lookup] backend-select path={:?}", phoenix_cv_string(memory, rcx)),
            0x15056eba8 => eprintln!("[phoenix-cv-lookup] backend-object={rax:#x}"),
            0x15056ebb6 => {
                let method = r8.checked_add(0x168).and_then(|p| memory.read_u64(p).ok());
                eprintln!("[phoenix-cv-lookup] backend-call this={rcx:#x} method={method:?} path={:?}", phoenix_cv_string(memory, rdx));
            }
            0x15056ebbd => eprintln!("[phoenix-cv-lookup] backend-result={}", rax as u32 as i32),
            0x15056ebf0 => eprintln!("[phoenix-cv-lookup] failure-return-path"),
            0x15056ebd5 => {
                eprintln!("[phoenix-cv-lookup] return={}", rax as u8);
                owner.set(None);
            }
            _ => {}
        }
    });
}

fn phoenix_v77d_int3_witness(cpu: &CpuState, memory: &GuestMemory) {
    // The witnessed RIPs form two clusters (0x15034bed4..=0x15034c001
    // and 0x15193e1c5..=0x15193e310); outside them the match below is
    // a no-op, so skip the env gate for unrelated block entries.
    let rip = cpu.rip;
    if !(0x1503_4bed4..=0x1503_4c001).contains(&rip)
        && !(0x1519_3e1c5..=0x1519_3e310).contains(&rip)
    {
        return;
    }
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("XENORA_V77D_INT3_TRACE").is_some()) {
        return;
    }
    let bytes = |ptr: u64, len: usize| -> Vec<u8> {
        let mut buf = vec![0u8; len];
        if ptr == 0 || memory.read_bytes(ptr, &mut buf).is_err() {
            return Vec::new();
        }
        buf
    };
    match cpu.rip {
        0x15034bed4 => {
            // Just after the descriptor-gate call in 0x15034beb0; rdi holds
            // the descriptor pointer it tested.
            if cpu.get(Register::Rax) as u8 == 0 {
                let desc = cpu.get(Register::Rdi);
                eprintln!(
                    "[v77d-int3] gateA failed desc={desc:#x} bytes={:02x?}",
                    bytes(desc, 16)
                );
            }
        }
        0x15034c001 => {
            // Just after the second callee in 0x15034beb0 returned.
            if cpu.get(Register::Rax) as u8 == 0 {
                let obj = cpu.get(Register::Rsi);
                eprintln!(
                    "[v77d-int3] gateB failed obj={obj:#x} arg={:#x} bytes={:02x?}",
                    cpu.get(Register::R13),
                    bytes(obj, 32)
                );
            }
        }
        0x15193e248 => {
            // Just after the 152474690 lookup inside gate B returned.
            if cpu.get(Register::Rax) == 0 {
                let obj = cpu.get(Register::Rsi);
                let rsp = cpu.get(Register::Rsp);
                let bag = memory.read_u64(rsp + 0x70).unwrap_or(0);
                let bag2 = memory.read_u64(rsp + 0x78).unwrap_or(0);
                eprintln!(
                    "[v77d-int3] gateB lookup690 null obj={obj:#x} bag={bag:#x} bag2={bag2:#x} bytes={:02x?}",
                    bytes(obj, 96)
                );
            }
        }
        0x15193e2e4 => {
            // Just after gate B's vtable+0x428 call returned.
            let hr = cpu.get(Register::Rdi) as u32 as i32;
            if hr < 0 {
                let obj = cpu.get(Register::Rsi);
                eprintln!(
                    "[v77d-int3] gateB vtable428 hr={hr:#x} obj={obj:#x} bytes={:02x?}",
                    bytes(obj, 96)
                );
            }
        }
        0x15193e1c5 => {
            // Gate B byte+0x44&8 path: esi holds the vtable+0x3f8 result.
            let hr = cpu.get(Register::Rsi) as u32 as i32;
            if hr < 0 {
                let obj = cpu.get(Register::Rbx).wrapping_sub(0x38);
                eprintln!(
                    "[v77d-int3] gateB vtable3f8 hr={hr:#x} obj={obj:#x} bytes={:02x?}",
                    bytes(obj, 96)
                );
            }
        }
        0x15193e310 => {
            let obj = cpu.get(Register::Rsi);
            eprintln!(
                "[v77d-int3] gateB returning false obj={obj:#x} bytes={:02x?}",
                bytes(obj, 96)
            );
        }
        _ => {}
    }
}

fn phoenix_xciii_record(cpu: &CpuState, memory: &GuestMemory) {
    phoenix_cv_lookup(cpu, memory);
    phoenix_predicate_witness(cpu, memory);
    phoenix_v77d_int3_witness(cpu, memory);
    let rip = cpu.rip;
    let insn = decode(rip, |address| memory.fetch_instruction_byte(address));
    let registers = guest_fault_context(cpu, memory);
    // Build the ring entry in one allocation: the former per-register
    // `format!` into a `Vec<String>` plus a join allocated up to
    // eight strings per record (this runs per instruction inside the
    // trace range). The trailing space and space-separated words are
    // byte-identical to `format!("... decoded={insn:?} {}", joined)`.
    use std::fmt::Write as _;
    let mut entry = format!("[xciii-before] {registers} decoded={insn:?} ");
    let mut first = true;
    let mut push_word = |entry: &mut String, first: &mut bool, text: std::fmt::Arguments<'_>| {
        if !*first {
            entry.push(' ');
        }
        *first = false;
        let _ = entry.write_fmt(text);
    };
    // Read a bounded set of possible object/stack sources, without changing memory.
    for (label, reg) in [("rcx", Register::Rcx), ("rdx", Register::Rdx),
        ("rsi", Register::Rsi), ("rdi", Register::Rdi), ("rbx", Register::Rbx),
        ("rax", Register::Rax)] {
        let ptr = cpu.get(reg);
        if let Ok(word) = memory.read_u64(ptr) {
            push_word(&mut entry, &mut first, format_args!("[{label}]={word:#x}"));
        }
    }

    if phoenix_cxcii_global_trace_enabled() {
        for (label, address) in [
            ("pool", 0x1571bfcc8u64),
            ("queue", 0x1571bfce8u64),
            ("context", 0x1575d59c0u64),
        ] {
            let value = memory.read_u64(address).ok();
            push_word(&mut entry, &mut first, format_args!("[CXCII-{label}]={value:x?}"));
        }
    }

    PHOENIX_XCIII_RING.with(|ring| {
        let mut ring = ring.borrow_mut();
        if ring.len() == 192 { ring.pop_front(); }
        ring.push_back(entry);
    });
}

fn phoenix_xciii_dump(cpu: &CpuState) {
    let clviii_dump =
        cpu.rip == 0x15247af2d && phoenix_clviii_callback_trace_enabled();

    if phoenix_xciii_range().is_some_and(|(_, _, fault)| cpu.rip == fault)
        || clviii_dump
    {
        if clviii_dump {
            eprintln!("[CLVIII] callback provenance");
        }
        PHOENIX_XCIII_RING.with(|ring| {
            let ring = ring.borrow();
            eprintln!("[xciii] provenance-start count={}", ring.len());
            for entry in ring.iter() { eprintln!("{entry}"); }
            eprintln!("[xciii] provenance-end");
        });
    }
}



fn emit_fault_diagnostics(phase: &str, reason: &ExitReason, cpu: &CpuState, memory: &GuestMemory) {
    // Sampled guest-`int3` observability, ahead of the env-gated fault
    // trace below: a deliberate guest `int3` (the title's deadlock-check
    // tripwire shape) must leave a log line with RIP + thread even when
    // fault tracing is off, exactly once per (RIP, thread), and alignment
    // padding must not spam it. This only records the sighting — the
    // caller still runs `exceptions::dispatch_fault` next, with RIP on
    // the `int3`, so nothing is silently stepped over. The check is one
    // enum compare on every fault and a byte fetch only for `0xCC`.
    if *reason == ExitReason::IllegalInstruction(0xCC) {
        crate::cpu::observe_guest_int3(cpu, memory);
    }
    static ALL_FAULTS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static NULL_FAULT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let all_faults =
        *ALL_FAULTS.get_or_init(|| std::env::var_os("XENORA_FAULT_TRACE").is_some());
    let null_fault = *NULL_FAULT.get_or_init(|| {
        std::env::var_os("XENORA_NULL_FAULT_TRACE").is_some()
    }) && matches!(reason, ExitReason::MemoryFault(MemoryError::UnmappedAddress(0)));
    if !all_faults && !null_fault {
        return;
    }
    let decoded = decode(cpu.rip, |address| memory.fetch_instruction_byte(address));
    eprintln!(
        "[guest-fault] phase={phase} reason={reason:?} rip={:#x} insn={decoded:?}",
        cpu.rip
    );
    eprintln!("{}", guest_fault_context(cpu, memory));
    print_guest_call_chain(cpu, memory);
    // Known crash-offset classifier (semantics ported from larp's
    // KNOWN_ENDS table, wording adapted to Xenora): only for the main
    // image, only for the boot-relevant RVAs below. Unknown offsets
    // print nothing extra.
    if let Some(main) = memory.main_image
        && let Some(rva) = cpu.rip.checked_sub(main.base)
        && (main.size == 0 || rva < u64::from(main.size))
    {
        let known: Option<(&str, &str)> = match rva {
            0x247af2d => Some((
                "UI render-target pool check failed after `resolution` was set to an output size this build has no pool for",
                "remove the custom `resolution` setting (delete the resolution line from data\\7952987A\\settings.ini if present) or use the console preset's native output size for the selected profile",
            )),
            0x2219650 => {
                // Gate the DLAA claim on the documented register
                // signature; this RVA is also reached with other
                // signatures whose cause is not established.
                if cpu.get(Register::Rdx) == 0x882000
                    && cpu.get(Register::Rdi) == 0x882000
                    && cpu.get(Register::R8) == 0x10000
                    && cpu.get(Register::Rsi) == 0x10000
                {
                    Some((
                        "Series S profile has no room for native 1920x1080 DLAA (`upscaler_mode = native`): rdx=rdi=0x882000 and r8=rsi=0x10000",
                        "lower the upscaler mode (e.g. quality/performance instead of native) or run with the Series X profile",
                    ))
                } else {
                    Some((
                        "boot-screen end reached without the DLAA register signature (rdx=rdi=0x882000, r8=rsi=0x10000), so the native-DLAA cause does not apply; cause for this signature is not established",
                        "use the registers and caller in the guest-context line above as the report witness; do not change the upscaler mode on this address alone",
                    ))
                }
            }
            0x2237178 | 0x2237320 => Some((
                "package mount failed: appdata0.rpf is missing, damaged or renamed, or the main executable is not in the folder of the .rpf files",
                "keep the main executable in the same folder as appdata0.rpf and the other .rpf files and verify the package folder is complete",
            )),
            0x2215c35 | 0x23cf683 => Some((
                "the title's 30-second watchdog ended the run because its main loop stood still (usually first-time pipeline compilation, stalled I/O, or a parked subsystem)",
                "rerun (work already compiled may be reused) and compare the scheduler/thread snapshot lines around this fault to see which thread stood still",
            )),
            0x2279daa => Some((
                "streaming deadlock check: paused for a scripted prestream while the stream pool was full, because the pool budget is far below what the title is sized for",
                "restore the stream budget to the automatic/title value (never below it), or lower texture/streaming demand; check earlier budget diagnostics for a lowered budget",
            )),
            0x4dcbc9d => Some((
                "default audio playback device setup failed, the title continued without an audio output, and its audio stream lock was held while an audio command buffer filled",
                "provide a usable guest audio output device and retry; check the earlier audio setup diagnostics for the failed device activation",
            )),
            0x1ce6e13 | 0x29defb1 => Some((
                "handle/resource registration/lookup sentinel: a lookup reached a handle that was not registered (its mount/registration/loading did not complete); this address alone does not prove a truncated .rpf (larp #3163 found that mapping misleading)",
                "trace the earlier mount/registration failures in the service provenance and preceding log lines, and verify the package files needed for this lookup are present alongside the executable; do not assume file truncation from this address alone",
            )),
            // Unknown offset: keep existing behavior unchanged.
            _ => None,
        };
        if let Some((cause, what_helps)) = known {
            eprintln!(
                "[guest-fault-known-end] rva={rva:#x} cause={cause} what-helps={what_helps}"
            );
        }
    }
    if cpu.rip == 0 { for line in phoenix_v26_null_call(cpu, memory) { eprintln!("{line}"); } }
    let ring = crate::imports::dump_service_provenance();
    eprintln!("[service-provenance] count={}", ring.len());
    for (idx, entry) in ring.iter().enumerate() {
        eprintln!("[service-provenance] [{idx}] {entry}");
    }
}

/// Image-relative offset of `pc` for the report, or `-` when no main image is
/// known or it does not cover the address.
fn guest_rva_text(memory: &GuestMemory, pc: u64) -> String {
    crate::cpu::guest_image_rva(memory, pc).map_or_else(|| "-".into(), |rva| format!("{rva:#x}"))
}

/// `.pdata` function span covering `pc` for the report, or `-` for leaf code
/// and addresses in no registered image.
fn guest_span_text(memory: &GuestMemory, pc: u64) -> String {
    crate::cpu::guest_function_span(memory, pc).map_or_else(
        || "-".into(),
        |(begin, end)| format!("[{begin:#x},{end:#x})"),
    )
}

/// Report the bounded guest caller chain for a fault: which guest function
/// faulted and which return addresses led to it.
///
/// The walk is [`crate::cpu::guest_call_chain`]; this only formats it. The
/// caller reaches it from `emit_fault_diagnostics` after the trace gate, so a
/// run without fault diagnostics neither walks the stack, reads guest memory
/// for it nor allocates for it. Frames produced by `.pdata` unwind metadata
/// are labelled `src=unwind`; the qword-at-RSP fallback is `src=leaf` because
/// a function without unwind data may keep locals below its return address.
/// When the walk stops before its depth cap, `[guest-callscan]` lists stack
/// qwords that are exactly the end of a `call` instruction — candidates only,
/// since the qword may be stale.
fn print_guest_call_chain(cpu: &CpuState, memory: &GuestMemory) {
    let chain = crate::cpu::guest_call_chain(cpu, memory);
    eprintln!(
        "[guest-callchain] count={} stop={} rip={:#x} rva={} fn={}",
        chain.frames.len(),
        chain.stop,
        cpu.rip,
        guest_rva_text(memory, cpu.rip),
        guest_span_text(memory, cpu.rip),
    );
    for (index, frame) in chain.frames.iter().enumerate() {
        eprintln!(
            "[guest-callchain] [{}] ret={:#x} rva={} fn={} rsp={:#x} src={}",
            index + 1,
            frame.return_address,
            guest_rva_text(memory, frame.return_address),
            guest_span_text(memory, frame.return_address),
            frame.frame_rsp,
            if frame.from_unwind_metadata {
                "unwind"
            } else {
                "leaf"
            },
        );
    }
    if chain.scan.is_empty() {
        return;
    }
    eprintln!(
        "[guest-callscan] count={} note=call-preceded-qwords-unproven",
        chain.scan.len()
    );
    for (index, candidate) in chain.scan.iter().enumerate() {
        eprintln!(
            "[guest-callscan] [{}] ret={:#x} rva={} fn={} slot={:#x}",
            index + 1,
            candidate.return_address,
            guest_rva_text(memory, candidate.return_address),
            guest_span_text(memory, candidate.return_address),
            candidate.stack_slot,
        );
    }
}

/// A bounded, read-only fault snapshot. Failed stack reads are explicit and
/// guest instruction bytes are never copied into diagnostics.
fn guest_fault_context(cpu: &CpuState, memory: &GuestMemory) -> String {
    let rsp = cpu.get(Register::Rsp);

    if cpu.rip == 0x15247af2d && phoenix_clv_accounting_trace_enabled() {
        let start = rsp.checked_add(0x70)
            .and_then(|at| memory.read_u64(at).ok());

        let end = rsp.checked_add(0x78)
            .and_then(|at| memory.read_u64(at).ok());

        let global = memory.read_u64(0x1575e6ff0).ok();

        let expected = rsp.checked_add(0x70);
        let head = memory.read_u64(0x156843770).ok();
        let free = memory.read_u64(0x156843360).ok();

        eprintln!(
            "[CLVII] tracker head={head:016x?} free={free:016x?} expected_account={expected:016x?}"
        );

        let mut node = head.unwrap_or(0);
        let mut seen = Vec::new();

        for index in 0..16 {
            if node == 0 || seen.contains(&node) {
                break;
            }

            seen.push(node);

            let read = |offset: u64| {
                node.checked_add(offset)
                    .and_then(|at| memory.read_u64(at).ok())
            };

            let key = read(0);
            let account = read(8);
            let thread = read(16);
            let next = read(24);

            eprintln!(
                "[CLVII] tracker index={index} node={node:#x} key={key:016x?} account={account:016x?} thread={thread:016x?} next={next:016x?} matching={}",
                account.is_some() && account == expected
            );

            node = next.unwrap_or(0);
        }


        eprintln!(
            "[CLV] accounting start={start:016x?} end={end:016x?} global={global:016x?}"
        );

        if let (Some(start), Some(end), Some(global)) =
            (start, end, global)
        {
            let calculated = end
                .wrapping_sub(start)
                .wrapping_add(global);

            eprintln!(
                "[CLV] accounting delta={:#x} calculated={calculated:#x} actual_rax={:#x} limit={:#x}",
                end.wrapping_sub(start),
                cpu.get(Register::Rax),
                0x1fffffu64
            );
        }
    }


    // One allocation instead of four per-word strings plus a join:
    // write the stack slots straight into the result string. The
    // emitted text is identical (`stack=[0x..,unreadable,...]`).
    use std::fmt::Write as _;
    let mut report = format!(
        "[guest-context] rip={:#x} rsp={rsp:#x} rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rbp={:#x} rsi={:#x} rdi={:#x} r8={:#x} r9={:#x} r10={:#x} r11={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x} flags={:?} stack=[",
        cpu.rip,
        cpu.get(Register::Rax), cpu.get(Register::Rbx), cpu.get(Register::Rcx),
        cpu.get(Register::Rdx), cpu.get(Register::Rbp), cpu.get(Register::Rsi),
        cpu.get(Register::Rdi), cpu.get(Register::R8), cpu.get(Register::R9),
        cpu.get(Register::R10), cpu.get(Register::R11), cpu.get(Register::R12),
        cpu.get(Register::R13), cpu.get(Register::R14), cpu.get(Register::R15),
        cpu.flags
    );
    for index in 0..4u64 {
        if index > 0 {
            report.push(',');
        }
        match rsp
            .checked_add(index * 8)
            .and_then(|at| memory.read_u64(at).ok())
        {
            Some(word) => {
                let _ = write!(report, "{word:#x}");
            }
            None => report.push_str("unreadable"),
        }
    }
    report.push(']');
    report
}

#[cfg(test)]
mod guest_int3_tests {
    use super::emit_fault_diagnostics;
    use crate::cpu::{
        CpuState, ExitReason, GuestInt3Observation, guest_int3_sightings_for_test,
        observe_guest_int3,
    };
    use crate::memory::{GuestMemory, MemoryPermissions};

    // Unique RIP/TEB keys (the sighting registry is process-global and
    // parallel tests share it), distinct from the cpu.rs guest-int3 tests.
    const CODE_BASE: u64 = 0x3_0000;
    const TEB: u64 = 0x7E57_3001;
    const TEB_PAD: u64 = 0x7E57_3002;

    fn memory_with(writes: &[(u64, &[u8])]) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(CODE_BASE, 0x2000, MemoryPermissions::READ_WRITE_EXECUTE)
            .expect("code region");
        for &(address, bytes) in writes {
            memory.write_bytes(address, bytes).expect("code bytes");
        }
        memory
    }

    fn cpu_at(rip: u64, teb: u64) -> CpuState {
        let mut cpu = CpuState::new(rip, 0x8000_0000);
        cpu.gs_base = teb;
        cpu
    }

    /// The DBT decode-fault path reaches `emit_fault_diagnostics` before
    /// exception dispatch: a non-padding guest `int3` must be recorded
    /// (logged once) there even with the fault-trace env gates off, and
    /// a repeat fault at the same RIP/thread must not log again.
    #[test]
    fn dbt_int3_fault_logs_once_per_rip_and_thread() {
        let rip = CODE_BASE + 0x101;
        let memory = memory_with(&[(rip - 1, &[0x90]), (rip, &[0xCC]), (rip + 1, &[0x90])]);
        let cpu = cpu_at(rip, TEB);

        emit_fault_diagnostics(
            "decode",
            &ExitReason::IllegalInstruction(0xCC),
            &cpu,
            &memory,
        );
        assert_eq!(guest_int3_sightings_for_test(rip, TEB), Some(1));

        // Second fault at the same RIP/thread: counted as a duplicate
        // sighting, not a second log line.
        emit_fault_diagnostics(
            "decode",
            &ExitReason::IllegalInstruction(0xCC),
            &cpu,
            &memory,
        );
        assert_eq!(guest_int3_sightings_for_test(rip, TEB), Some(2));
        assert_eq!(
            observe_guest_int3(&cpu, &memory),
            GuestInt3Observation::SuppressedDuplicate
        );

        // Alignment padding (a 0xCC run ending on the next 16-byte
        // boundary) reached through the same path records nothing.
        let pad_rip = CODE_BASE + 0xFFD;
        let memory = memory_with(&[(pad_rip, &[0xCC, 0xCC, 0xCC])]);
        let cpu = cpu_at(pad_rip, TEB_PAD);
        emit_fault_diagnostics(
            "decode",
            &ExitReason::IllegalInstruction(0xCC),
            &cpu,
            &memory,
        );
        assert_eq!(guest_int3_sightings_for_test(pad_rip, TEB_PAD), None);
        assert_eq!(
            observe_guest_int3(&cpu, &memory),
            GuestInt3Observation::SuppressedPadding
        );
    }
}

