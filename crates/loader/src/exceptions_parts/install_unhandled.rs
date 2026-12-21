/// Continue at the unwind target with `frame`'s registers, and forget the
/// dispatch and callback frames on the stack that is being discarded.
fn install(
    mut frame: CpuState,
    target: Target,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let teb = cpu.gs_base;
    if target.ip == EH3_CATCH {
        memory
            .eh3_catches
            .get_mut(&(teb, target.frame))
            .ok_or(ExitReason::InvalidUnwind)?
            .remember_parent(&frame)?;
    } else {
        memory.fetch_instruction_byte(target.ip).map_err(fault)?;
    }
    frame.rip = target.ip;
    frame.set(Register::Rax, target.value);
    let rsp = frame.get(Register::Rsp);
    memory
        .exception_frames
        .retain(|&(t, key), _| t != teb || key >= rsp);
    memory
        .callback_frames
        .retain(|&(t, key), _| t != teb || key >= rsp);
    memory
        .scope_frames
        .retain(|&(t, key), _| t != teb || key >= rsp);
    memory
        .vectored_frames
        .retain(|&(t, key), _| t != teb || key >= rsp);
    let mut retired_catches = Vec::new();
    memory.eh3_frames.retain(|&(t, key), pending| {
        let keep = t != teb || key >= rsp;
        if !keep
            && t == teb
            && let Some(catch_frame) = pending.catch_frame()
        {
            retired_catches.push(catch_frame);
        }
        keep
    });
    for catch_frame in retired_catches {
        if let Some(catch) = memory.eh3_catches.remove(&(teb, catch_frame)) {
            catch.release_abandoned(teb, memory)?;
        }
    }
    *cpu = frame;
    Ok(())
}

/// A search reached the end of the stack with no frame accepting the
/// exception. Call the unhandled-exception filter, once per exception, or
/// take the default action.
///
/// `SetUnhandledExceptionFilter` documents that the filter takes an
/// `EXCEPTION_POINTERS` and runs on the thread that raised the exception, and
/// what each of its three results means. The filter is not called again for
/// an exception raised while a filter of the same thread runs: that one gets
/// the default action at once (a Xenora policy; the pages read are silent).
// PHOENIX_V52_DIAGNOSE
/// Registers, stack top and the code around RIP at the point of an exception,
/// so the guest check that precedes a deliberate int3 can be read directly.
fn phoenix_v52_exception_context(dispatch: &Dispatch, memory: &GuestMemory) {
    if std::env::var_os("XENORA_EXCEPTION_TRACE").is_none() {
        return;
    }
    let hex = |b: &[u8]| {
        b.iter()
            .map(|x| format!("{x:02x}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let code = memory.read_u32(dispatch.scratch + RECORD_AT).unwrap_or(0);
    let o = &dispatch.origin;
    let rip = o.rip;
    let rsp = o.get(Register::Rsp);
    let mut before = [0u8; 48];
    let mut after = [0u8; 16];
    let before_ok = memory
        .read_bytes(rip.saturating_sub(48), &mut before)
        .is_ok();
    let after_ok = memory.read_bytes(rip, &mut after).is_ok();
    let stack: Vec<String> = (0..6u64)
        .map(|i| {
            memory
                .read_u64(rsp.wrapping_add(i * 8))
                .map_or("?".to_string(), |v| format!("{v:#x}"))
        })
        .collect();
    eprintln!(
        "[PHOENIX-V52-EXC] code={code:#010x} rip={rip:#x} rsp={rsp:#x} rax={:#x} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x} frames={}",
        o.get(Register::Rax),
        o.get(Register::Rcx),
        o.get(Register::Rdx),
        o.get(Register::R8),
        o.get(Register::R9),
        dispatch.frames
    );
    // The faulting instruction often names a register the first line does
    // not print (a null descriptor in RDI, an index in RBX): give the rest
    // of the GPRs so the bad pointer is readable from the log alone.
    eprintln!(
        "[PHOENIX-V52-EXC] rbx={:#x} rsi={:#x} rdi={:#x} rbp={:#x} r10={:#x} r11={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x}",
        o.get(Register::Rbx),
        o.get(Register::Rsi),
        o.get(Register::Rdi),
        o.get(Register::Rbp),
        o.get(Register::R10),
        o.get(Register::R11),
        o.get(Register::R12),
        o.get(Register::R13),
        o.get(Register::R14),
        o.get(Register::R15)
    );
    eprintln!("[PHOENIX-V52-EXC] stack[rsp..]={}", stack.join(" "));
    eprintln!(
        "[PHOENIX-V52-EXC] code_before_rip({:#x})={}",
        rip.saturating_sub(48),
        if before_ok {
            hex(&before)
        } else {
            "unreadable".to_string()
        }
    );
    eprintln!(
        "[PHOENIX-V52-EXC] code_at_rip={}",
        if after_ok {
            hex(&after)
        } else {
            "unreadable".to_string()
        }
    );
}

fn unhandled(
    mut dispatch: Dispatch,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let filter = memory.unhandled_filter;
    let teb = cpu.gs_base;
    phoenix_v52_exception_context(&dispatch, &*memory);
    let filtering = memory
        .exception_frames
        .iter()
        .any(|(&(t, _), pending)| t == teb && pending.filter);
    if std::env::var_os("XENORA_EXCEPTION_TRACE").is_some() {
        eprintln!(
            "[seh-filter] address={filter:#x} nested={}",
            dispatch.filter || filtering
        );
    }
    if filter == 0 || dispatch.filter || filtering {
        return default_action(&dispatch, cpu, memory);
    }
    // EXCEPTION_POINTERS { ExceptionRecord, ContextRecord }, in the
    // DISPATCHER_CONTEXT slot, which no handler is using now.
    let s = dispatch.scratch;
    let pointers = s + DISPATCHER_AT;
    memory.write_u64(pointers, s + RECORD_AT).map_err(fault)?;
    memory
        .write_u64(pointers + 8, s + EXCEPTION_CONTEXT_AT)
        .map_err(fault)?;
    let call = s - 40;
    memory.write_u64(call, FILTER_RETURN).map_err(fault)?;
    memory.fetch_instruction_byte(filter).map_err(fault)?;
    let key = (teb, call + 8);
    if memory.exception_frames.contains_key(&key) {
        return Err(ExitReason::InvalidUnwind);
    }
    dispatch.filter = true;
    memory.exception_frames.insert(key, dispatch);
    cpu.set(Register::Rcx, pointers);
    cpu.set(Register::Rsp, call);
    cpu.rip = filter;
    Ok(())
}

/// Xenora's default action for an exception that nothing handled, a policy:
/// the guest process ends with the exception code as its exit status.
/// `RaiseException` names `ExitProcess` as the default action for most
/// exceptions but the pages read give no exit status. The guest's registers
/// are those of the raise or fault, so a fault's RIP is the faulting
/// instruction. The services' recorded exit status is not set: the
/// dispatcher has no access to them, only the guest's exit reason carries it.
fn default_action(
    dispatch: &Dispatch,
    cpu: &mut CpuState,
    memory: &GuestMemory,
) -> Result<(), ExitReason> {
    let code = memory
        .read_u32(dispatch.scratch + RECORD_AT)
        .map_err(fault)?;
    if std::env::var_os("XENORA_EXCEPTION_TRACE").is_some() {
        eprintln!(
            "[seh-default] code={code:#010x} origin={:#x} frames={} rax={:#x} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x} rsp={:#x}",
            dispatch.origin.rip,
            dispatch.frames,
            dispatch.origin.get(Register::Rax),
            dispatch.origin.get(Register::Rcx),
            dispatch.origin.get(Register::Rdx),
            dispatch.origin.get(Register::R8),
            dispatch.origin.get(Register::R9),
            dispatch.origin.get(Register::Rsp),
        );
        // V77-D diagnostic: stack qwords and the rcx pointee at the fault,
        // to identify the guest assert context from return addresses and
        // the checked object's first fields.
        let rsp = dispatch.origin.get(Register::Rsp);
        let mut stack_bytes = [0u8; 512];
        if memory.read_bytes(rsp, &mut stack_bytes).is_ok() {
            let words: Vec<u64> = stack_bytes
                .chunks_exact(8)
                .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
                .collect();
            eprintln!("[seh-stack] rsp={rsp:#x} words={words:08x?}");
            // V77-D: code-pointer-valued qwords in the stack window, as
            // likely return addresses for correlating the faulting call chain.
            for (i, w) in words.iter().enumerate() {
                let w = *w;
                if (0x140000000..0x180000000).contains(&w) {
                    eprintln!("[seh-ret] rsp+{:#x} = {w:#x}", i * 8);
                }
            }
        }
        let rcx = dispatch.origin.get(Register::Rcx);
        let mut obj_bytes = [0u8; 64];
        if rcx != 0 && memory.read_bytes(rcx, &mut obj_bytes).is_ok() {
            let words: Vec<u64> = obj_bytes
                .chunks_exact(8)
                .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
                .collect();
            eprintln!("[seh-rcx] rcx={rcx:#x} words={words:08x?}");
        }
        // V77-D: printable runs (ASCII and UTF-16LE) at the rcx object and
        // at stack-pointed buffers, to surface the guest assert text or
        // format context behind an INT3.
        let dump_strings = |label: &str, addr: u64, len: usize| {
            let mut buf = vec![0u8; len];
            if addr == 0 || memory.read_bytes(addr, &mut buf).is_err() {
                return;
            }
            let mut runs: Vec<String> = Vec::new();
            let mut cur: Vec<u8> = Vec::new();
            for &b in &buf {
                if (0x20..0x7f).contains(&b) {
                    cur.push(b);
                } else {
                    if cur.len() >= 4 {
                        runs.push(String::from_utf8_lossy(&cur).into_owned());
                    }
                    cur.clear();
                }
            }
            if cur.len() >= 4 {
                runs.push(String::from_utf8_lossy(&cur).into_owned());
            }
            let mut wide: Vec<String> = Vec::new();
            let mut cur16: Vec<u8> = Vec::new();
            for pair in buf.chunks_exact(2) {
                if (0x20..0x7f).contains(&pair[0]) && pair[1] == 0 {
                    cur16.push(pair[0]);
                } else {
                    if cur16.len() >= 4 {
                        wide.push(String::from_utf8_lossy(&cur16).into_owned());
                    }
                    cur16.clear();
                }
            }
            if cur16.len() >= 4 {
                wide.push(String::from_utf8_lossy(&cur16).into_owned());
            }
            for run in runs.iter().chain(wide.iter()).take(32) {
                eprintln!("[seh-strings] {label} @{addr:#x}: {run}");
            }
        };
        dump_strings("rcx", rcx, 1024);
        let mut stack_bytes2 = [0u8; 256];
        if memory.read_bytes(rsp, &mut stack_bytes2).is_ok() {
            for c in stack_bytes2.chunks_exact(8) {
                let ptr = u64::from_le_bytes(c.try_into().unwrap());
                if ptr > 0x10000 {
                    dump_strings("stack", ptr, 1024);
                }
            }
        }
        for reg in [Register::Rdx, Register::R8, Register::R9] {
            let ptr = dispatch.origin.get(reg);
            if ptr > 0x10000 {
                dump_strings("reg", ptr, 2048);
            }
        }
        for entry in crate::imports::dump_service_provenance() {
            eprintln!("[seh-provenance] {entry}");
        }
    }
    let mut stop = dispatch.origin.clone();
    if dispatch.raised {
        // As at the call into RaiseException: RSP on its return address, so
        // the nonvolatile registers are those the caller had.
        stop.set(Register::Rsp, stop.get(Register::Rsp) - 8);
    }
    *cpu = stop;
    Err(ExitReason::ProcessExit(code))
}
