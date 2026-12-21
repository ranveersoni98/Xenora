/// Cached `XENORA_EVENT_TRACE=1` gate (same env check the raise trace used
/// inline), so the raise path pays one OnceLock load, not an env lookup.
fn event_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|v| v == "1"))
}

// Sampled raise tracing: first 100 raises per exception code, then every
// 10,000th. Counters are only touched when the gate above is on.
static RAISE_TRACE_COUNTS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::BTreeMap<u32, u64>>,
> = std::sync::OnceLock::new();

fn raise_trace_sampled(code: u32) -> bool {
    if !event_trace_enabled() {
        return false;
    }
    let counts =
        RAISE_TRACE_COUNTS.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let mut counts = counts.lock().expect("raise trace counters");
    // Bound distinct codes (mirrors the event/futex trace caps): at
    // saturation clear before inserting a new key. Sampling only —
    // counters restart, which affects log volume, never guest behavior.
    const RAISE_TRACE_MAX_KEYS: usize = 4096;
    if !counts.contains_key(&code) && counts.len() >= RAISE_TRACE_MAX_KEYS {
        counts.clear();
    }
    let count = counts.entry(code).or_default();
    *count = count.saturating_add(1);
    *count <= 100 || *count % 10_000 == 0
}

/// `MS_VC_EXCEPTION`: the thread-naming signal libraries raise for a
/// debugger. With no debugger it returns to the caller.
const MS_VC_EXCEPTION: u32 = 0x406d_1388;

/// The unhandled-exception filter returned to [`FILTER_RETURN`] with its
/// result in EAX.
pub(crate) fn filter_resume(
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let key = (cpu.gs_base, cpu.get(Register::Rsp));
    let dispatch = match memory.exception_frames.get(&key) {
        Some(pending) if pending.filter => memory
            .exception_frames
            .remove(&key)
            .expect("the pending filter"),
        _ => return Err(ExitReason::InvalidUnwind),
    };
    let phoenix_lv_filter_result = cpu.get(Register::Rax) as u32 as i32;
    if std::env::var_os("XENORA_CONFIG_TRACE").is_some() {
        eprintln!("[phoenix-lv-filter] result={phoenix_lv_filter_result} origin={:#x}", dispatch.origin.rip);
    }
    match phoenix_lv_filter_result {
        // "Continue execution from the point of the exception", with the
        // filter's changes to the exception information.
        FILTER_CONTINUE_EXECUTION => continue_execution(dispatch, cpu, memory),
        // Continue-search goes on to the default handling, and execute-handler
        // "usually results in process termination": both end here in the
        // default action.
        FILTER_CONTINUE_SEARCH | FILTER_EXECUTE_HANDLER => default_action(&dispatch, cpu, memory),
        _ => Err(ExitReason::InvalidUnwind),
    }
}

/// Continue with the exception context the handler or filter was given,
/// including any change it made: after a raise this returns from the raise,
/// and after a fault it runs the faulting instruction again unless the
/// handler moved RIP. A noncontinuable exception is refused.
fn continue_execution(
    dispatch: Dispatch,
    cpu: &mut CpuState,
    memory: &GuestMemory,
) -> Result<(), ExitReason> {
    let flags = memory
        .read_u32(dispatch.scratch + RECORD_AT + 4)
        .map_err(fault)?;
    if flags & EXCEPTION_NONCONTINUABLE != 0 {
        return Err(ExitReason::InvalidUnwind);
    }
    let mut resumed = dispatch.origin;
    load_registers(
        memory,
        dispatch.scratch + EXCEPTION_CONTEXT_AT,
        &mut resumed,
    )?;
    *cpu = resumed;
    Ok(())
}

/// A language handler returned to [`EXCEPTION_RETURN`] with its disposition in EAX.
pub(crate) fn resume(cpu: &mut CpuState, memory: &mut GuestMemory) -> Result<(), ExitReason> {
    let key = (cpu.gs_base, cpu.get(Register::Rsp));
    let dispatch = match memory.exception_frames.get(&key) {
        Some(pending) if !pending.filter => memory
            .exception_frames
            .remove(&key)
            .expect("the pending dispatch"),
        _ => return Err(ExitReason::InvalidUnwind),
    };
    let disposition = cpu.get(Register::Rax) as u32;
    if std::env::var_os("XENORA_EXCEPTION_TRACE").is_some() {
        eprintln!("[seh-disposition] value={disposition}");
    }

    match (dispatch.unwind, disposition) {
        (Some(target), DISPOSITION_CONTINUE_SEARCH) => {
            if dispatch.establisher == target.frame {
                // The target's handler may have changed the context it was given.
                let mut frame = dispatch.origin.clone();
                load_registers(memory, dispatch.scratch, &mut frame)?;
                return install(frame, target, cpu, memory);
            }
            walk(dispatch, cpu, memory)
        }
        (None, DISPOSITION_CONTINUE_SEARCH) => walk(dispatch, cpu, memory),
        (None, DISPOSITION_CONTINUE_EXECUTION) => continue_execution(dispatch, cpu, memory),
        // ExceptionNestedException, ExceptionCollidedUnwind and any other
        // value: the public pages read do not describe how a dispatcher
        // handles the first two, so they are refused rather than guessed.
        _ => Err(ExitReason::InvalidUnwind),
    }
}

/// Raise a breakpoint from a DebugBreak service call.
pub(crate) fn debug_break(
    args: &Win64Args,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    const STATUS_BREAKPOINT: u64 = 0x8000_0003;
    let breakpoint = Win64Args {
        rcx: STATUS_BREAKPOINT,
        rdx: 0,
        r8: 0,
        r9: 0,
        rsp: args.rsp,
    };
    raise_exception(&breakpoint, cpu, memory)
}

/// Raise an exception with parameters already loaded into host memory.
pub(crate) fn raise_record(
    code: u32,
    flags: u32,
    parameters: &[u64],
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    if parameters.len() as u64 > EXCEPTION_MAXIMUM_PARAMETERS {
        return Err(ExitReason::InvalidUnwind);
    }
    let (origin, scratch) = caller(cpu, memory)?;
    // Sampled raise trace: first 100 per exception code, then every 10,000th.
    if raise_trace_sampled(code) {
        eprintln!(
            "[event-trace] raise code={code:#x} flags={flags:#x} rip={:#x} teb={:#x}",
            origin.rip, cpu.gs_base
        );
    }
    let record = scratch + RECORD_AT;
    memory
        .write_bytes(record, &[0; RECORD_SIZE as usize])
        .map_err(fault)?;
    // Bit 28 of the code is reserved for the system.
    memory
        .write_u32(record, code & !0x1000_0000)
        .map_err(fault)?;
    memory
        .write_u32(record + 4, flags & EXCEPTION_NONCONTINUABLE)
        .map_err(fault)?;
    memory.write_u64(record + 0x10, origin.rip).map_err(fault)?;
    memory
        .write_u32(record + 0x18, parameters.len() as u32)
        .map_err(fault)?;
    for (index, &value) in parameters.iter().enumerate() {
        memory
            .write_u64(record + 0x20 + index as u64 * 8, value)
            .map_err(fault)?;
    }
    write_context(memory, scratch + EXCEPTION_CONTEXT_AT, &origin)?;
    let mut dispatch = Dispatch::search(origin, scratch, false);
    dispatch.raised = true;
    // Vectored handlers run before the SEH search, as on Windows. The
    // thread-naming signal (MS_VC_EXCEPTION) returns to the caller when no
    // handler or debugger consumes it.
    let fallback = if code == MS_VC_EXCEPTION {
        VectoredFallback::Resume
    } else {
        VectoredFallback::Search
    };
    dispatch_vectored(dispatch, fallback, cpu, memory)
}

/// `RaiseException(code, flags, count, arguments)`.
fn raise_exception(
    args: &Win64Args,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    // The documented argument count is ignored when the array is null.
    let count = if args.r9 == 0 {
        0
    } else {
        args.r8 & 0xFFFF_FFFF
    };
    if count > EXCEPTION_MAXIMUM_PARAMETERS {
        return Err(ExitReason::InvalidUnwind);
    }
    let mut parameters = Vec::with_capacity(count as usize);
    for index in 0..count {
        parameters.push(read_u64(memory, at(args.r9, index * 8)?)?);
    }
    raise_record(args.rcx as u32, args.rdx as u32, &parameters, cpu, memory)
}

/// `RtlUnwindEx(target_frame, target_ip, record, return_value, context, history)`.
fn unwind_ex(
    args: &Win64Args,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    if args.rcx == 0 {
        // An exit unwind, which has no target frame. `RtlUnwindEx` says only
        // that a NULL target frame performs one and that the target IP is
        // then ignored; where it stops and what follows are not documented,
        // so it is refused rather than guessed.
        return Err(ExitReason::InvalidUnwind);
    }
    let (origin, scratch) = caller(cpu, memory)?;
    let target = Target {
        frame: args.rcx,
        ip: args.rdx,
        value: args.r9,
    };
    unwind(origin, scratch, target, args.r8, cpu, memory)
}

/// Start an unwind to `target` from `origin`, using the scratch area at
/// `scratch`, with a copy of the record at `source` (or a `STATUS_UNWIND`
/// record when it is 0).
pub(crate) fn unwind(
    origin: CpuState,
    scratch: u64,
    target: Target,
    source: u64,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let record = scratch + RECORD_AT;
    if source == 0 {
        memory
            .write_bytes(record, &[0; RECORD_SIZE as usize])
            .map_err(fault)?;
        memory.write_u32(record, STATUS_UNWIND).map_err(fault)?;
    } else {
        let mut copy = [0; RECORD_SIZE as usize];
        memory.read_bytes(source, &mut copy).map_err(fault)?;
        memory.write_bytes(record, &copy).map_err(fault)?;
    }
    let dispatch = Dispatch {
        unwind: Some(target),
        ..Dispatch::search(origin, scratch, false)
    };
    walk(dispatch, cpu, memory)
}

