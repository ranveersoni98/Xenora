// Sampled per-call service tracing: first 200 calls per symbol, then every
// 10,000th. The map/counter is only touched when a trace gate is on
// (the gates themselves are OnceLock-cached in trace_flags.rs), so the
// tracing-off hot path stays allocation-free apart from that cached check.
static SERVICE_TRACE_COUNTS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::BTreeMap<usize, u64>>,
> = std::sync::OnceLock::new();

thread_local! {
    /// Guest TEB of the service call being dispatched on this thread (0
    /// outside one). Diagnostic only: lets a service handler's trace line
    /// name the guest thread that made the call.
    static CURRENT_TEB: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The guest TEB of the service call currently dispatching on this
/// thread, or 0 outside a service call. Diagnostic only.
pub fn current_teb() -> u64 {
    CURRENT_TEB.with(std::cell::Cell::get)
}

fn service_trace_sampled(service_idx: usize) -> bool {
    let counts = SERVICE_TRACE_COUNTS
        .get_or_init(|| std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let mut counts = counts.lock().expect("service trace counters");
    let count = counts.entry(service_idx).or_default();
    *count = count.saturating_add(1);
    *count <= 200 || *count % 10_000 == 0
}

/// Bounded park trace: `XENORA_PARK_TRACE_TEB=<hex guest TEB>` logs the
/// first `XENORA_PARK_TRACE_MAX` (default 4) wait-service calls made by
/// that guest thread - registers, the top of its guest stack, and the
/// first 16 bytes at every stack word that resolves in guest memory - so
/// the futex object and its packed lock word behind a parked waiter can be
/// read from the log. `XENORA_PARK_TRACE_RCX=<hex>` narrows to calls whose
/// RCX matches (and widens from wait/sleep to every service), for tracing
/// one semaphore's waits and releases without knowing the caller TEB.
/// `XENORA_PARK_TRACE_ALL=1` traces every wait/sleep call with no TEB or
/// RCX filter, for a run where the parked thread is not known yet; the cap
/// keeps the record count bounded. Diagnostic only; off unless one of the
/// three switches is set.
struct ParkTrace {
    teb: Option<u64>,
    rcx: Option<u64>,
    all: bool,
    max: usize,
    /// Extra guest addresses whose first 16 bytes are logged with each
    /// record (`XENORA_PARK_TRACE_ADDR`, comma-separated hex), e.g. a known
    /// critical section or futex object.
    extra: Vec<u64>,
    seen: std::sync::atomic::AtomicUsize,
}

fn parse_hex(value: &str) -> Option<u64> {
    let hex = value
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X");
    u64::from_str_radix(hex, 16).ok()
}

/// Parse the park-trace settings: an optional traced TEB and RCX filter
/// (hex; at least one required unless `all`), the record cap (decimal,
/// default 4) and extra addresses to dereference (comma-separated hex).
/// Pure, so the env plumbing stays testable.
fn parse_park_trace(
    teb: Option<&str>,
    max: Option<&str>,
    extra: Option<&str>,
    rcx: Option<&str>,
    all: bool,
) -> Option<(Option<u64>, usize, Vec<u64>, Option<u64>, bool)> {
    let teb = teb.and_then(parse_hex);
    let rcx = rcx.and_then(parse_hex);
    if teb.is_none() && rcx.is_none() && !all {
        return None;
    }
    let max = max.and_then(|value| value.parse().ok()).unwrap_or(4);
    let extra = extra
        .map(|spec| spec.split(',').filter_map(parse_hex).collect())
        .unwrap_or_default();
    Some((teb, max, extra, rcx, all))
}

fn park_trace() -> Option<&'static ParkTrace> {
    static TRACE: std::sync::OnceLock<Option<ParkTrace>> = std::sync::OnceLock::new();
    TRACE
        .get_or_init(|| {
            let teb = std::env::var("XENORA_PARK_TRACE_TEB").ok();
            let max = std::env::var("XENORA_PARK_TRACE_MAX").ok();
            let extra = std::env::var("XENORA_PARK_TRACE_ADDR").ok();
            let rcx = std::env::var("XENORA_PARK_TRACE_RCX").ok();
            let all = std::env::var_os("XENORA_PARK_TRACE_ALL").is_some_and(|v| v == "1");
            let (teb, max, extra, rcx, all) = parse_park_trace(
                teb.as_deref(),
                max.as_deref(),
                extra.as_deref(),
                rcx.as_deref(),
                all,
            )?;
            Some(ParkTrace {
                teb,
                rcx,
                all,
                max,
                extra,
                seen: std::sync::atomic::AtomicUsize::new(0),
            })
        })
        .as_ref()
}

/// One `[park-trace]` record per matching call, up to the cap.
fn log_park_trace(cpu: &CpuState, memory: &GuestMemory, descriptor: &ServiceDescriptor) {
    let Some(trace) = park_trace() else {
        return;
    };
    if !trace.all {
        if trace.teb.is_some_and(|teb| cpu.gs_base != teb) {
            return;
        }
        match trace.rcx {
            Some(want) if cpu.get(Register::Rcx) != want => return,
            Some(_) => {}
            None if !(descriptor.symbol.starts_with("WaitFor") || descriptor.symbol == "Sleep") => {
                return;
            }
            None => {}
        }
    }
    let n = trace
        .seen
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        + 1;
    if n > trace.max {
        return;
    }
    let rsp = cpu.get(Register::Rsp);
    let mut registers = Vec::with_capacity(16);
    for index in 0..16u8 {
        let register = Register::from_index(index);
        registers.push(cpu.get(register));
    }
    let names = [
        "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12",
        "r13", "r14", "r15",
    ];
    let registers_line: Vec<String> = names
        .iter()
        .zip(&registers)
        .map(|(name, value)| format!("{name}={value:#x}"))
        .collect();
    eprintln!(
        "[park-trace] n={n} service={}!{} teb={:#x} rip={:#x}",
        descriptor.module, descriptor.symbol, cpu.gs_base, cpu.rip,
    );
    eprintln!("[park-trace] regs: {}", registers_line.join(" "));
    let mut stack = [0u64; 40];
    let mut words = 0;
    for (index, word) in stack.iter_mut().enumerate() {
        let Some(address) = rsp.checked_add(8 * index as u64) else {
            break;
        };
        let Ok(value) = memory.read_u64(address) else {
            break;
        };
        *word = value;
        words += 1;
    }
    let stack_line: Vec<String> = stack[..words]
        .iter()
        .map(|word| format!("{word:016x}"))
        .collect();
    eprintln!("[park-trace] stack: {}", stack_line.join(" "));
    let mut seen = std::collections::BTreeSet::new();
    let candidates = registers
        .iter()
        .copied()
        .chain(std::iter::once(cpu.gs_base))
        .chain(trace.extra.iter().copied())
        .chain(stack[..words].iter().copied())
        .filter(|address| *address >= 0x10000 && seen.insert(*address));
    for address in candidates {
        let mut bytes = [0u8; 16];
        if memory.read_bytes(address, &mut bytes).is_ok() {
            let low = u64::from_le_bytes(bytes[..8].try_into().expect("eight bytes"));
            let high = u64::from_le_bytes(bytes[8..].try_into().expect("eight bytes"));
            eprintln!("[park-trace] mem@{address:#x}: w0={low:#x} w1={high:#x}");
        }
    }
}

/// The `[fe-fault]` line naming the Xenora service behind an
/// `IllegalInstruction(0xFE)` trap, or `None` for any other outcome. Both
/// dispatch paths (traced and untraced) emit it through
/// `log_dispatch_faults`, so enabling service tracing never suppresses the
/// service name on a fault.
#[allow(clippy::too_many_arguments)]
fn fe_fault_line(
    module: &str,
    symbol: &str,
    status: ServiceStatus,
    rip: u64,
    teb: u64,
    rcx: u64,
    rdx: u64,
    r8: u64,
    r9: u64,
    reason: &ExitReason,
) -> Option<String> {
    if !matches!(reason, ExitReason::IllegalInstruction(0xFE)) {
        return None;
    }
    Some(format!(
        "[fe-fault] module={module} symbol={symbol:?} status={status:?} rip={rip:#x} teb={teb:#x} rcx={rcx:#x} rdx={rdx:#x} r8={r8:#x} r9={r9:#x}"
    ))
}

impl ImportRegistry {
    /// Enter a guest callback from the task frame whose return slot is `slot`.
    fn enter_task_callback(
        &self,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
        frame: CallbackFrame,
        slot: u64,
        entry: u64,
        args: [u64; 4],
    ) -> Result<(), ExitReason> {
        let key = (cpu.gs_base, slot + 8);
        if callback_depth_limit_reached(memory, cpu.gs_base)
            || memory.callback_frames.contains_key(&key)
        {
            return Err(ExitReason::ServiceAbiViolation);
        }
        // A callback entry can be an imported function's resolved address:
        // the mingw runtime registers WSACleanup through `_onexit` this way
        // after WSAStartup, which is valid on Windows because the pointer
        // the import address table holds is the callable function. Service
        // trampolines are synthetic and have no guest bytes to pre-flight;
        // the dispatcher recognizes them when execution reaches them. Any
        // other entry must be backed by guest memory, exactly as jumping to
        // unmapped memory faults on Windows.
        if self.trampoline_index(entry).is_none() {
            memory
                .fetch_instruction_byte(entry)
                .map_err(ExitReason::MemoryFault)?;
        }
        memory
            .write_u64(slot, CALLBACK_RETURN)
            .map_err(ExitReason::MemoryFault)?;
        // Write any Win64 stack arguments the task queued for this call.
        // The fixed task frame reserves five stack-argument slots at
        // slot+40..slot+80; more is an ABI violation rather than a
        // silently spilled argument.
        if !frame.register_only
            && let Some(task) = &frame.task
        {
            let task = task.lock().expect("guest callback task");
            let stack_arguments = task.stack_arguments();
            if stack_arguments.len() > 5 {
                return Err(ExitReason::ServiceAbiViolation);
            }
            for (index, argument) in stack_arguments.iter().enumerate() {
                memory
                    .write_u64(slot + 40 + index as u64 * 8, *argument)
                    .map_err(ExitReason::MemoryFault)?;
            }
        }
        memory.callback_frames.insert(key, frame);
        for (register, value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(register, value);
        }
        cpu.set(Register::Rsp, slot);
        cpu.rip = entry;
        Ok(())
    }

    /// Check if target RIP matches a synthetic service trampoline.
    pub fn is_service_trampoline(&self, rip: u64) -> bool {
        // Range gate before any hash/lock lookup: this runs at every DBT
        // block entry and almost every guest RIP is plain guest code.
        // Every trampoline address is arithmetic from
        // `IMPORT_TRAMPOLINE_BASE_VA`: the return sentinels below it are
        // one stride apart down to `VECTORED_RETURN`, and both bound
        // trampolines (`bind_slot`) and dynamic ones (`trampoline_address`)
        // sit at `BASE + index * STRIDE` for a service index. `handlers` only
        // ever grows (registration appends), so `handlers.len()` is a
        // conservative high-water bound on those indices — stale-high
        // after a revoke is fine, it only admits a hash lookup that then
        // misses. The bound is also an invariant `dispatch` itself relies
        // on, indexing `handlers[service_idx]`.
        if rip < crate::exceptions::VECTORED_RETURN {
            return false;
        }
        if rip < IMPORT_TRAMPOLINE_BASE_VA {
            // Every return sentinel sits exactly one stride below the next,
            // from `VECTORED_RETURN` up to `CALLBACK_RETURN` (the constants
            // are defined as that chain), so the comparison chain is one
            // arithmetic test. A non-sentinel in the page is either below
            // `VECTORED_RETURN` (rejected above) or off the stride grid.
            return (rip - crate::exceptions::VECTORED_RETURN)
                .is_multiple_of(IMPORT_TRAMPOLINE_STRIDE);
        }
        self.trampoline_index(rip).is_some()
    }

    fn trampoline_exposed(&self, index: usize) -> bool {
        self.trampoline_to_service.contains(index) || self.dynamic_trampolines.contains_index(index)
    }

    /// Dispatch a service call from a slice that may hold guest memory
    /// shared.
    ///
    /// A plain service with a region-locked [`SharedServiceHandler`] runs over
    /// [`SharedMemory`] without an exclusive window, so the other concurrent
    /// slices keep executing. Every other call - return sentinels, exception
    /// resume, callback frames, context services, method guards, and services
    /// that only have the exclusive handler - keeps the exclusive path.
    /// Returns `None` when an exclusive window could not be taken; the caller
    /// retries the instruction on a later slice.
    pub(crate) fn dispatch_with_access(
        &self,
        rip: u64,
        cpu: &mut CpuState,
        access: &mut crate::dbt::GuestAccess<'_>,
    ) -> Option<Result<(), ExitReason>> {
        // Check immutable eligibility first. Exclusive calls validate exposure
        // inside the window, after any revocation while waiting for access.
        if let Some(index) = trampoline_index(rip)
            && let Some(handler) = self.handlers.get(index)
            && handler.shared_handler.is_some()
            && self.callback_task(index).is_none()
            && self.method_entry(index).is_none()
            && !self.is_context_service(index)
            && self.trampoline_exposed(index)
        {
            let memory = access.shared_memory();
            let _service = crate::dbt::SharedServiceGuard::enter();
            let result = self.dispatch_shared(index, cpu, &memory);
            if matches!(
                result,
                Err(ExitReason::MemoryFault(
                    MemoryError::PermissionViolation {
                        required: "dense-shared",
                        ..
                    }
                ))
            ) {
                return access.measured_exclusive(crate::dbt::windows::Source::DenseFallback(rip), |memory| {
                    self.dispatch(rip, cpu, memory)
                });
            }
            if let Err(reason @ (ExitReason::MemoryFault(_) | ExitReason::IllegalInstruction(0xFE))) = &result {
                self.log_dispatch_faults(index, cpu, access.read(), reason);
            }
            return Some(result);
        }
        access.measured_exclusive(crate::dbt::windows::Source::Import(rip), |memory| {
            self.dispatch(rip, cpu, memory)
        })
    }

    /// Human-readable service or callback-return label,
    /// for diagnostics that sample a parked or spinning thread's RIP.
    pub(crate) fn trampoline_label(&self, rip: u64) -> Option<String> {
        if rip == CALLBACK_RETURN {
            return Some("callback-return".into());
        }
        let index = self.trampoline_index(rip)?;
        let descriptor = self.handlers.get(index)?;
        Some(format!("{}!{}", descriptor.module, descriptor.symbol))
    }

    /// Resolve a RIP in the trampoline range to its service index, without
    /// accepting return sentinels (those are below the base).
    fn trampoline_index(&self, rip: u64) -> Option<usize> {
        let index = trampoline_index(rip)?;
        (index < self.handlers.len() && self.trampoline_exposed(index)).then_some(index)
    }

    /// Run one plain service over the region-locked memory view. Mirrors the
    /// tail of [`Self::dispatch_service`] for a service with no method guard,
    /// callback task or context-service behavior.
    fn dispatch_shared(
        &self,
        service_idx: usize,
        cpu: &mut CpuState,
        memory: &SharedMemory<'_>,
    ) -> Result<(), ExitReason> {
        CURRENT_TEB.with(|cell| cell.set(cpu.gs_base));
        let descriptor = &self.handlers[service_idx];
        let shared_handler = descriptor
            .shared_handler
            .as_ref()
            .expect("shared dispatch has a shared handler");
        let rsp = cpu.get(Register::Rsp);
        let ret_addr = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
        let after = rsp
            .checked_add(8)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        let args = Win64Args::new(cpu);
        let preserved = Nonvolatile::of(cpu);
        let value = shared_handler(&args, cpu, memory)?;
        if !preserved.matches(cpu) {
            return Err(ExitReason::ServiceAbiViolation);
        }
        record_service_provenance(
            &descriptor.module,
            &descriptor.symbol,
            ret_addr,
            &args,
            value,
        );
        cpu.set(Register::Rax, value);
        cpu.set(Register::Rsp, after);
        cpu.rip = ret_addr;
        self.end_call()
    }

    /// Dispatch a service call when guest RIP hits a service trampoline.
    pub fn dispatch(
        &self,
        rip: u64,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
    ) -> Result<(), ExitReason> {
        CURRENT_TEB.with(|cell| cell.set(cpu.gs_base));
        // Every return sentinel lives in the reserved page below the
        // trampoline base, so a service call skips this chain entirely.
        if rip >= IMPORT_TRAMPOLINE_BASE_VA {
            return self.dispatch_trampoline(rip, cpu, memory);
        }
        if rip == ENTRY_RETURN {
            // The entry point returned. Its result is the exit status, and it
            // goes through ExitProcess when that is registered so both ways of
            // ending do the same cleanup.
            let status = cpu.get(Register::Rax) as u32;
            let exit = ExitReason::ProcessExit(status);
            let Some(index) = self.index("kernel32.dll", &ImportName::Name("ExitProcess".into()))
            else {
                return Err(exit);
            };
            if self.has_callback_task(index) {
                // RET popped the root return slot. Restore the Win64 call
                // frame so a callback-driven ExitProcess can use the same
                // dispatch path as an explicit guest call.
                let rsp = cpu
                    .get(Register::Rsp)
                    .checked_sub(8)
                    .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
                memory
                    .write_u64(rsp, ENTRY_RETURN)
                    .map_err(ExitReason::MemoryFault)?;
                cpu.set(Register::Rsp, rsp);
                cpu.set(Register::Rcx, u64::from(status));
                return self.dispatch_service(index, cpu, memory);
            }
            let mut args = Win64Args::new(cpu);
            args.rcx = u64::from(status);
            return Err((self.handlers[index].handler)(&args, cpu, memory)
                .err()
                .unwrap_or(exit));
        }
        if rip == crate::exceptions::EXCEPTION_RETURN {
            return crate::exceptions::resume(cpu, memory);
        }
        if rip == crate::exceptions::SCOPE_RETURN {
            return crate::exceptions::scope_resume(cpu, memory);
        }
        if rip == crate::exceptions::FILTER_RETURN {
            return crate::exceptions::filter_resume(cpu, memory);
        }
        if rip == crate::exceptions::EH3_RETURN {
            return crate::exceptions::eh3_resume(cpu, memory);
        }
        if rip == crate::exceptions::EH3_CATCH {
            return crate::exceptions::eh3_catch(cpu, memory);
        }
        if rip == crate::exceptions::VECTORED_RETURN {
            return crate::exceptions::vectored_resume(cpu, memory);
        }
        if rip == crate::tls::TLS_CALLBACK_RETURN || rip == crate::services::threads::THREAD_RETURN
        {
            return Err(ExitReason::CallbackReturned);
        }
        if rip == CALLBACK_RETURN {
            let key = (cpu.gs_base, cpu.get(Register::Rsp));
            let frame = memory
                .callback_frames
                .remove(&key)
                .ok_or(ExitReason::IllegalInstruction(0xff))?;
            if !frame.preserved.matches(cpu) {
                return Err(ExitReason::ServiceAbiViolation);
            }
            let Some(task) = frame.task.as_ref() else {
                cpu.set(Register::Rax, 1);
                cpu.rip = frame.resume;
                return Ok(());
            };
            let result = cpu.get(Register::Rax);
            // Borrow the task and release the lock before moving the
            // frame back into the table or locking it for stack arguments.
            let resumed = task
                .lock()
                .expect("guest callback task")
                .resume(result, cpu.gs_base, memory);
            let step = match resumed {
                Ok(step) => step,
                Err(reason @ ExitReason::GuestBlocked) => {
                    // The task parked itself (e.g. a threadpool drain
                    // waiting for escape-parallel workers). Restore the
                    // frame this dispatch removed so the woken thread
                    // re-enters `resume` at CALLBACK_RETURN instead of
                    // faulting on a missing frame; tasks that park must
                    // make their re-entry idempotent.
                    memory.callback_frames.insert(key, frame);
                    return Err(reason);
                }
                Err(reason) => return Err(reason),
            };
            return match step {
                CallbackStep::Call { entry, args } => {
                    let slot = key.1 - 8;
                    self.enter_task_callback(cpu, memory, frame, slot, entry, args)
                }
                CallbackStep::Return(value) => {
                    cpu.set(Register::Rax, value);
                    cpu.set(Register::Rsp, frame.after);
                    cpu.rip = frame.resume;
                    self.end_call()
                }
            };
        }
        Err(ExitReason::IllegalInstruction(0xFF))
    }

    /// Dispatch a call that landed on a synthetic service trampoline: the
    /// per-call hot path after the range check.
    fn dispatch_trampoline(
        &self,
        rip: u64,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
    ) -> Result<(), ExitReason> {
        let service_idx = self
            .trampoline_index(rip)
            .ok_or(ExitReason::IllegalInstruction(0xFF))?;
        let descriptor = &self.handlers[service_idx];
        log_park_trace(cpu, memory, descriptor);

        let (service_trace, graphics_trace) = dispatch_trace_enabled();
        let cxciii_trace = graphics_trace
            && (descriptor.module.contains("d3d12")
                || descriptor.module.contains("dxgi")
                || descriptor.module.contains("D3D12")
                || descriptor.module.contains("DXGI")
                || descriptor.module.contains("xmem")
                // Input/user surfaces boot titles poll before the
                // opening movie: name them in the same sampled trace
                // so a stall there is attributable by symbol, not
                // only by trampoline index.
                || descriptor.module.contains("xgameruntime")
                || descriptor.module.contains("gameinput")
                || descriptor.module.contains("xinput"));

        if service_trace || cxciii_trace {
            // Sampled trace: one decision per call (first 200 per symbol,
            // then every 10,000th) gates enter/leave and the nested
            // CXCIII/phoenix-lv lines together, so pairs stay correlated.
            let sampled = service_trace_sampled(service_idx);
            if sampled && cxciii_trace {
                eprintln!(
                    "[CXCIII] module={} symbol={:?} caller={:x?} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x} context={:x?}",
                    descriptor.module,
                    descriptor.symbol,
                    memory.read_u64(cpu.get(Register::Rsp)).ok(),
                    cpu.get(Register::Rcx),
                    cpu.get(Register::Rdx),
                    cpu.get(Register::R8),
                    cpu.get(Register::R9),
                    memory.read_u64(0x1575d59c0).ok(),
                );
            }
            if sampled {
                eprintln!(
                    "[service-enter] module={} symbol={:?} status={:?}",
                    descriptor.module, descriptor.symbol, descriptor.status,
                );
            }
            let phoenix_lv_trace = sampled && config_trace_enabled();
            let phoenix_lv_rsp = cpu.get(Register::Rsp);
            let phoenix_lv_caller = if phoenix_lv_trace {
                memory.read_u64(phoenix_lv_rsp).ok()
            } else {
                None
            };
            if phoenix_lv_trace {
                eprintln!(
                    "[phoenix-lv-call] module={} symbol={:?} teb={:#x} caller={:?} rsp={:#x}",
                    descriptor.module,
                    descriptor.symbol,
                    cpu.gs_base,
                    phoenix_lv_caller,
                    phoenix_lv_rsp,
                );
            }
            let result = self.dispatch_service(service_idx, cpu, memory);

            if sampled && cxciii_trace {
                eprintln!(
                    "[CXCIII-return] module={} symbol={:?} result={result:?} rax={:#x} context={:x?}",
                    descriptor.module,
                    descriptor.symbol,
                    cpu.get(Register::Rax),
                    memory.read_u64(0x1575d59c0).ok(),
                );
            }

            if phoenix_lv_trace {
                let returned = phoenix_lv_caller == Some(cpu.rip)
                    && phoenix_lv_rsp.checked_add(8) == Some(cpu.get(Register::Rsp));
                eprintln!(
                    "[phoenix-lv-return] module={} symbol={:?} teb={:#x} direct_return={} next_rip={:#x} raw_rax={:#x} result={result:?}",
                    descriptor.module,
                    descriptor.symbol,
                    cpu.gs_base,
                    returned,
                    cpu.rip,
                    cpu.get(Register::Rax),
                );
            }
            if sampled {
                eprintln!(
                    "[service-leave] result={result:?} rax={:#x}",
                    cpu.get(Register::Rax),
                );
            }
            if let Err(reason) = &result {
                self.log_exclusive_fault(service_idx, cpu, memory, reason);
            }
            return result;
        }
        let result = self.dispatch_service(service_idx, cpu, memory);
        if let Err(reason) = &result {
            self.log_exclusive_fault(service_idx, cpu, memory, reason);
        }
        result
    }

    fn log_exclusive_fault(
        &self,
        service_idx: usize,
        cpu: &CpuState,
        memory: &mut GuestMemory,
        reason: &ExitReason,
    ) {
        // Normal scheduler stops have no fault diagnostics, even with tracing.
        if matches!(
            reason,
            ExitReason::GuestYield | ExitReason::GuestBlocked | ExitReason::ProcessExit(_)
        ) {
            return;
        }
        self.log_dispatch_faults(service_idx, cpu, memory, reason);
        // The scheduler may collect the worker before reporting the stop.
        // Walk the live return chain while the exclusive permit still holds.
        if matches!(reason, ExitReason::MemoryFault(_)) && fault_trace_enabled() {
            crate::stack_walk::dump_context(memory, cpu, "service-fault");
        }
    }

    /// Name the Xenora service behind a failed dispatch: the unconditional
    /// `[fe-fault]` line for an `IllegalInstruction(0xFE)` trap, plus the
    /// fault-trace-gated `[xcviii-service-fail]` line for other failures.
    /// Called on both the traced and untraced dispatch paths so a trap
    /// cannot lose its service name merely because tracing was enabled.
    fn log_dispatch_faults(
        &self,
        service_idx: usize,
        cpu: &CpuState,
        memory: &GuestMemory,
        reason: &ExitReason,
    ) {
        let descriptor = &self.handlers[service_idx];
        if let Some(line) = fe_fault_line(
            &descriptor.module,
            &descriptor.symbol,
            descriptor.status,
            cpu.rip,
            cpu.gs_base,
            cpu.get(Register::Rcx),
            cpu.get(Register::Rdx),
            cpu.get(Register::R8),
            cpu.get(Register::R9),
            reason,
        ) {
            eprintln!("{line}");
        }
        if fault_trace_enabled()
            && !matches!(
                reason,
                ExitReason::GuestYield | ExitReason::GuestBlocked | ExitReason::ProcessExit(_)
            )
        {
            let rsp = cpu.get(Register::Rsp);
            eprintln!(
                "[xcviii-service-fail] module={} symbol={:?} status={:?} reason={reason:?} rip={:#x} stack_top={:?} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                descriptor.module,
                descriptor.symbol,
                descriptor.status,
                cpu.rip,
                memory.read_u64(rsp).ok(),
                cpu.get(Register::Rcx),
                cpu.get(Register::Rdx),
                cpu.get(Register::R8),
                cpu.get(Register::R9)
            );
        }
    }

    fn dispatch_service(
        &self,
        service_idx: usize,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
    ) -> Result<(), ExitReason> {
        let descriptor = &self.handlers[service_idx];
        if descriptor.status == ServiceStatus::Stub && descriptor.status_explicit {
            // Sampled name log: a stub dispatch otherwise faults the run
            // anonymously (wr16 thread 16648 IllegalInstruction(0xFE) at
            // trampoline index 1860 with no fault trace enabled).
            static STUB_LOGGED: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = STUB_LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n <= 64 || n % 1024 == 0 {
                eprintln!(
                    "[stub-dispatch] module={} symbol={:?} rip={:#x} teb={:#x} occurrence={n}",
                    descriptor.module,
                    descriptor.symbol,
                    cpu.rip,
                    cpu.gs_base
                );
            }
            // Record the invocation without changing the call: the registered
            // handler still decides whether to refuse, and no return value is
            // synthesized for a contract we do not implement. The entry is
            // shared after the first call, so this path allocates no strings
            // while tracing is off (or on: only a snapshot copies them).
            self.record_stub_diagnostic(service_idx, descriptor);
        }

        // Read the return address first, so a call that cannot return has no effect.
        let rsp = cpu.get(Register::Rsp);
        let ret_addr = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
        let after = rsp
            .checked_add(8)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;

        let mut args = Win64Args::new(cpu);
        if let Some(entry) = self.method_entry(service_idx) {
            if let Err(value) = (entry.guard)(args.rcx, memory) {
                cpu.set(Register::Rax, value);
                cpu.set(Register::Rsp, after);
                cpu.rip = ret_addr;
                return self.end_call();
            }
            args = method_arguments(&args, memory, entry.arity)?;
        }
        if self.is_context_service(service_idx) {
            return (descriptor.handler)(&args, cpu, memory).map(|_| ());
        }
        if let Some(start) = self.callback_task(service_idx) {
            let slot = after
                .checked_sub(TASK_FRAME)
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
            memory
                .check_write(slot, (TASK_FRAME - 8) as usize)
                .map_err(ExitReason::MemoryFault)?;
            match start(&args, cpu.gs_base, memory, slot + TASK_SCRATCH)? {
                CallbackStart::Return(value) => {
                    record_service_provenance(
                        &descriptor.module,
                        &descriptor.symbol,
                        ret_addr,
                        &args,
                        value,
                    );
                    cpu.set(Register::Rax, value);
                    cpu.set(Register::Rsp, after);
                    cpu.rip = ret_addr;
                    return self.end_call();
                }
                CallbackStart::Call { task, entry, args } => {
                    // Task starters receive no CPU access. An immediate return
                    // needs no saved registers.
                    let mut preserved = Nonvolatile::of(cpu);
                    preserved.gpr[4] = slot + 8;
                    let frame = Arc::new(CallbackState {
                        register_only: task.register_only(),
                        resume: ret_addr,
                        preserved,
                        task: Some(Mutex::new(task)),
                        after,
                    });
                    self.enter_task_callback(cpu, memory, frame, slot, entry, args)?;
                }
            }
            return Ok(());
        }
        let preserved = Nonvolatile::of(cpu);
        let value = (descriptor.handler)(&args, cpu, memory)?;
        if !preserved.matches(cpu) {
            return Err(ExitReason::ServiceAbiViolation);
        }
        record_service_provenance(
            &descriptor.module,
            &descriptor.symbol,
            ret_addr,
            &args,
            value,
        );

        cpu.set(Register::Rax, value);
        cpu.set(Register::Rsp, after);
        cpu.rip = ret_addr;
        self.end_call()
    }

    /// Stop a guest thread whose completed call asked the scheduler for a turn.
    #[inline]
    fn end_call(&self) -> Result<(), ExitReason> {
        if self.hooks.as_ref().is_some_and(|h| h.switch_requested()) {
            return Err(ExitReason::GuestYield);
        }
        Ok(())
    }
}

#[cfg(test)]
mod shared_dispatch_tests {
    use super::*;
    use crate::dbt::GuestAccess;
    use crate::memory::MemoryPermissions;
    use std::time::{Duration, Instant};

    #[test]
    fn callback_return_label_does_not_resolve_as_a_service() {
        let registry = ImportRegistry::new();
        assert_eq!(
            registry.trampoline_label(CALLBACK_RETURN).as_deref(),
            Some("callback-return")
        );
        assert_eq!(registry.trampoline_index(CALLBACK_RETURN), None);
        assert_eq!(registry.trampoline_label(CALLBACK_RETURN + 1), None);
    }

    #[test]
    fn revoked_shared_handler_cannot_run_from_its_encoded_index() {
        let mut registry = ImportRegistry::new();
        registry.register("test.dll", "Revoked", |_, _, _| panic!("exclusive call"));
        registry.set_shared_handler("test.dll", "Revoked", |_, _, _| panic!("shared call"));
        let index = registry.service_index("test.dll", "Revoked").unwrap();
        let table = registry.dynamic_trampolines();
        let address = table.expose(index);
        table.revoke(std::iter::once(index));
        let memory = GuestMemory::new();
        let mut access = GuestAccess::shared(&memory).unwrap();
        let mut cpu = CpuState::new(address, 0x1000);
        assert!(matches!(
            registry.dispatch_with_access(address, &mut cpu, &mut access),
            Some(Err(ExitReason::IllegalInstruction(0xff)))
        ));
    }

    #[test]
    fn callback_depth_limit_counts_only_the_current_thread() {
        let mut memory = GuestMemory::new();
        let frame = Arc::new(CallbackState {
            register_only: false,
            resume: 0,
            preserved: Nonvolatile::of(&CpuState::new(0, 0)),
            task: None,
            after: 0,
        });
        for slot in 0..MAX_CALLBACK_DEPTH as u64 - 1 {
            memory.callback_frames.insert((1, slot), frame.clone());
        }
        assert!(!callback_depth_limit_reached(&memory, 1));
        memory.callback_frames.insert((2, 0), frame.clone());
        assert!(!callback_depth_limit_reached(&memory, 1));
        memory.callback_frames.insert((1, u64::MAX), frame);
        assert!(callback_depth_limit_reached(&memory, 1));
        assert!(!callback_depth_limit_reached(&memory, 2));
    }

    #[test]
    fn callback_return_rejects_changed_nonvolatile_registers() {
        let registry = ImportRegistry::new();
        for vector in [false, true] {
            let mut memory = GuestMemory::new();
            let mut cpu = CpuState::new(CALLBACK_RETURN, 0x1800);
            memory.callback_frames.insert(
                (cpu.gs_base, 0x1800),
                Arc::new(CallbackState {
                    register_only: false,
                    resume: 0x4000,
                    preserved: Nonvolatile::of(&cpu),
                    task: None,
                    after: 0x1900,
                }),
            );
            if vector {
                cpu.xmm[15] ^= 1;
            } else {
                cpu.set(Register::R15, cpu.get(Register::R15) ^ 1);
            }
            assert!(matches!(
                registry.dispatch(CALLBACK_RETURN, &mut cpu, &mut memory),
                Err(ExitReason::ServiceAbiViolation)
            ));
            assert!(memory.callback_frames.is_empty());
        }
    }

    #[test]
    fn chained_callback_reuses_frame_and_revalidates_entry() {
        struct Repeat(u64);
        impl CallbackTask for Repeat {
            fn resume(
                &mut self,
                result: u64,
                _: u64,
                _: &mut GuestMemory,
            ) -> Result<CallbackStep, ExitReason> {
                Ok(CallbackStep::Call {
                    entry: self.0,
                    args: [result, 2, 3, 4],
                })
            }
        }

        let mut registry = ImportRegistry::new();
        registry.register("test.dll", "Compare", |_, _, _| Ok(0));
        let index = registry.service_index("test.dll", "Compare").unwrap();
        let table = registry.dynamic_trampolines();
        let entry = table.expose(index);
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut cpu = CpuState::new(CALLBACK_RETURN, 0x1800);
        cpu.set(Register::Rax, 41);
        let key = (cpu.gs_base, 0x1800);
        let frame = Arc::new(CallbackState {
            register_only: true,
            resume: 0x4000,
            preserved: Nonvolatile::of(&cpu),
            task: Some(Mutex::new(Box::new(Repeat(entry)))),
            after: 0x1900,
        });
        memory.callback_frames.insert(key, Arc::clone(&frame));
        registry.dispatch(CALLBACK_RETURN, &mut cpu, &mut memory).unwrap();
        assert!(Arc::ptr_eq(&memory.callback_frames[&key], &frame));
        assert_eq!(cpu.rip, entry);
        assert_eq!(cpu.get(Register::Rcx), 41);
        assert_eq!(cpu.get(Register::Rsp), 0x17f8);
        assert_eq!(memory.read_u64(0x17f8).unwrap(), CALLBACK_RETURN);
        registry.dispatch(entry, &mut cpu, &mut memory).unwrap();
        table.revoke(std::iter::once(index));
        assert!(matches!(
            registry.dispatch(CALLBACK_RETURN, &mut cpu, &mut memory),
            Err(ExitReason::MemoryFault(_))
        ));
        assert!(memory.callback_frames.is_empty());
    }

    #[test]
    fn parked_callback_resumes_once_per_dispatch_and_consumes_its_frame() {
        struct ParkOnce(bool);
        impl CallbackTask for ParkOnce {
            fn resume(
                &mut self,
                result: u64,
                _: u64,
                _: &mut GuestMemory,
            ) -> Result<CallbackStep, ExitReason> {
                if std::mem::replace(&mut self.0, true) {
                    Ok(CallbackStep::Return(result + 1))
                } else {
                    Err(ExitReason::GuestBlocked)
                }
            }
        }
        let registry = ImportRegistry::new();
        let mut memory = GuestMemory::new();
        let mut cpu = CpuState::new(CALLBACK_RETURN, 0x1800);
        cpu.set(Register::Rax, 41);
        memory.callback_frames.insert(
            (cpu.gs_base, 0x1800),
            Arc::new(CallbackState {
                register_only: false,
                resume: 0x4000,
                preserved: Nonvolatile::of(&cpu),
                task: Some(Mutex::new(Box::new(ParkOnce(false)))),
                after: 0x1900,
            }),
        );
        assert!(matches!(
            registry.dispatch(CALLBACK_RETURN, &mut cpu, &mut memory),
            Err(ExitReason::GuestBlocked)
        ));
        assert_eq!(memory.callback_frames.len(), 1);
        registry.dispatch(CALLBACK_RETURN, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.get(Register::Rax), 42);
        assert_eq!(cpu.get(Register::Rsp), 0x1900);
        assert_eq!(cpu.rip, 0x4000);
        assert!(memory.callback_frames.is_empty());
        assert!(matches!(
            registry.dispatch(CALLBACK_RETURN, &mut cpu, &mut memory),
            Err(ExitReason::IllegalInstruction(0xff))
        ));
    }

    #[test]
    fn shared_release_mutex_preserves_ownership_and_thread_errors() {
        const STACK: u64 = 0x1800;
        const OWNER: u64 = 0x5000;
        const OTHER: u64 = 0x6000;
        let clock = Arc::new(crate::MockClock::new(0));
        let state = Arc::new(crate::ServicesState::new(clock));
        state.set_direct_bodies(true);
        let mut registry = ImportRegistry::new();
        crate::register_standard_services(&mut registry, state.clone());
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(STACK, 0x4000).unwrap();
        let create = registry
            .service_index("kernel32.dll", "CreateMutexW")
            .unwrap();
        let address = registry.dynamic_trampolines().expose(create);
        let mut cpu = CpuState::new(address, STACK);
        cpu.gs_base = OWNER;
        cpu.set(Register::Rdx, 1);
        registry.dispatch(address, &mut cpu, &mut memory).unwrap();
        let handle = cpu.get(Register::Rax);
        assert_ne!(handle, 0);

        let access = GuestAccess::shared(&memory).unwrap();
        let shared = access.shared_memory();
        let call = |symbol: &str, teb, arg| {
            let index = registry.service_index("kernel32.dll", symbol).unwrap();
            let mut cpu = CpuState::new(registry.dynamic_trampolines().expose(index), STACK);
            cpu.gs_base = teb;
            cpu.set(Register::Rcx, arg);
            cpu.set(Register::Rdx, 0);
            let result = registry.dispatch_shared(index, &mut cpu, &shared);
            assert!(matches!(result, Ok(()) | Err(ExitReason::GuestYield)));
            assert_eq!(cpu.rip, 0x4000);
            assert_eq!(cpu.get(Register::Rsp), STACK + 8);
            cpu.get(Register::Rax)
        };
        assert_eq!(call("WaitForSingleObject", OWNER, handle), 0);
        assert_eq!(call("ReleaseMutex", OTHER, handle), 0);
        assert_eq!(state.last_error(OTHER), 288); // ERROR_NOT_OWNER
        assert_eq!(call("ReleaseMutex", OWNER, 0), 0);
        assert_eq!(state.last_error(OWNER), 6); // ERROR_INVALID_HANDLE
        assert_eq!(call("ReleaseMutex", OWNER, handle), 1);
        assert_eq!(call("WaitForSingleObject", OTHER, handle), 258); // WAIT_TIMEOUT
        assert_eq!(call("ReleaseMutex", OWNER, handle), 1);
        assert_eq!(state.last_error(OWNER), 6);
        assert_eq!(call("WaitForSingleObject", OTHER, handle), 0);
        assert_eq!(call("ReleaseMutex", OTHER, handle), 1);
    }

    /// A service with a shared handler must run while another thread is
    /// active in a shared slice. The exclusive path cannot: it waits for that
    /// thread's permit to park and gives up after 250 ms. The peer holds its
    /// shared access for longer than that, so a `Some` result and a fast
    /// completion prove the window was not taken.
    #[test]
    fn shared_service_runs_while_another_shared_slice_is_active() {
        const STACK: u64 = 0x1800;
        const RETURN: u64 = 0x4000;
        const OUT: u64 = 0x1100;
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(STACK, RETURN).unwrap();

        let mut registry = ImportRegistry::new();
        registry.register_with_status(
            "test.dll",
            "Shared",
            ServiceStatus::Implemented,
            |_, _, _| panic!("the exclusive handler ran for a shared service"),
        );
        registry.set_shared_handler("test.dll", "Shared", |_, _, memory| {
            memory
                .write_u64(OUT, 0x1234)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0x99)
        });
        let index = registry.service_index("test.dll", "Shared").unwrap();
        let address = registry.dynamic_trampolines().expose(index);
        let mut cpu = CpuState::new(address, STACK);

        std::thread::scope(|scope| {
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let memory = &memory;
            scope.spawn(move || {
                let access = GuestAccess::shared(memory).expect("shared access");
                ready_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(400));
                drop(access);
            });
            ready_rx.recv().unwrap();

            let mut access = GuestAccess::shared(&memory).expect("shared access");
            let started = Instant::now();
            let dispatched = registry.dispatch_with_access(address, &mut cpu, &mut access);
            let elapsed = started.elapsed();
            dispatched
                .expect("the shared dispatch took an exclusive window")
                .expect("shared service");
            assert!(
                elapsed < Duration::from_millis(250),
                "shared dispatch waited {elapsed:?} for a window"
            );
        });
        assert_eq!(cpu.get(Register::Rax), 0x99);
        assert_eq!(cpu.rip, RETURN);
        assert_eq!(memory.read_u64(OUT).unwrap(), 0x1234);
    }

    /// The per-call lookup reads the published bitmap without taking the
    /// table's writer lock, and a registration published concurrently is
    /// still visible afterwards. The read path has no lock of its own: the
    /// only lock in `TrampolineTable` is the writer's, counted by the test
    /// hook.
    #[test]
    fn repeated_dynamic_dispatch_takes_no_table_lock_and_sees_new_registration() {
        const STACK: u64 = 0x1000;
        const RETURN: u64 = 0x2000;
        let mut memory = GuestMemory::new();
        memory
            .map_region(STACK, 0x100, MemoryPermissions::READ_WRITE)
            .unwrap();

        let mut registry = ImportRegistry::new();
        registry.register("test.dll", "First", |_, _, _| Ok(0x11));
        registry.register("test.dll", "Second", |_, _, _| Ok(0x22));
        let first = registry.service_index("test.dll", "First").unwrap();
        let second = registry.service_index("test.dll", "Second").unwrap();
        let table = registry.dynamic_trampolines();
        let first_address = table.expose(first);
        let baseline = table.write_acquisitions();

        let mut cpu = CpuState::new(first_address, STACK);
        let mut call = |address: u64| {
            memory.write_u64(STACK, RETURN).unwrap();
            cpu.rip = address;
            cpu.set(Register::Rsp, STACK);
            registry
                .dispatch(address, &mut cpu, &mut memory)
                .unwrap();
            cpu.get(Register::Rax)
        };

        for _ in 0..1000 {
            assert_eq!(call(first_address), 0x11);
        }
        assert_eq!(
            table.write_acquisitions(),
            baseline,
            "the lookup path took the table's writer lock"
        );

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let table = table.clone();
            scope.spawn(move || {
                table.expose(second);
                ready_tx.send(()).unwrap();
            });
            let mut spins = 0u32;
            while ready_rx.try_recv().is_err() {
                assert_eq!(call(first_address), 0x11);
                spins += 1;
                assert!(spins < 1_000_000, "the concurrent registration never finished");
            }
        });

        // The concurrent expose took exactly one writer lock, and its bit is
        // now visible to an ordinary dispatch.
        assert_eq!(table.write_acquisitions(), baseline + 1);
        assert_eq!(call(trampoline_address(second)), 0x22);
    }
}

#[cfg(test)]
mod dispatch_fault_naming_tests {
    use super::*;

    #[test]
    fn fe_fault_line_names_the_service_only_for_an_0xfe_trap() {
        let line = fe_fault_line(
            "kernel32.dll",
            "CreateEventW",
            ServiceStatus::Stub,
            0x1000,
            0x2000,
            1,
            2,
            3,
            4,
            &ExitReason::IllegalInstruction(0xFE),
        )
        .expect("an 0xFE trap is named");
        assert!(
            line.starts_with(
                "[fe-fault] module=kernel32.dll symbol=\"CreateEventW\" status=Stub"
            ),
            "{line}"
        );
        assert!(line.contains("rip=0x1000"), "{line}");
        assert!(line.contains("teb=0x2000"), "{line}");
        assert!(line.contains("rcx=0x1"), "{line}");
        // Ordinary outcomes and other traps are not [fe-fault]s: the line
        // must not fire for a refusal, a park, or the 0xFF sentinel.
        for reason in [
            ExitReason::GuestBlocked,
            ExitReason::GuestYield,
            ExitReason::ProcessExit(0),
            ExitReason::ServiceAbiViolation,
            ExitReason::IllegalInstruction(0xFF),
        ] {
            assert!(
                fe_fault_line(
                    "kernel32.dll",
                    "CreateEventW",
                    ServiceStatus::Stub,
                    0x1000,
                    0x2000,
                    1,
                    2,
                    3,
                    4,
                    &reason,
                )
                .is_none(),
                "{reason:?} must not produce an [fe-fault] line"
            );
        }
    }
}
