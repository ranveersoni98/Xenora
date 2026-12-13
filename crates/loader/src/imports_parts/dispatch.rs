// Sampled per-call service tracing: first 200 calls per symbol, then every
// 10,000th. The map/counter is only touched when a trace gate is on
// (the gates themselves are OnceLock-cached in trace_flags.rs), so the
// tracing-off hot path stays allocation-free apart from that cached check.
static SERVICE_TRACE_COUNTS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::BTreeMap<usize, u64>>,
> = std::sync::OnceLock::new();

fn service_trace_sampled(service_idx: usize) -> bool {
    let counts = SERVICE_TRACE_COUNTS
        .get_or_init(|| std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let mut counts = counts.lock().expect("service trace counters");
    let count = counts.entry(service_idx).or_default();
    *count = count.saturating_add(1);
    *count <= 200 || *count % 10_000 == 0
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
        if callback_depth(memory, cpu.gs_base) >= MAX_CALLBACK_DEPTH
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
        let trampoline = self.trampoline_to_service.contains_key(&entry)
            || self.dynamic_trampolines.get(entry).is_some();
        if !trampoline {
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
        if let Some(task) = &frame.task {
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
        // one stride apart down to `EH3_CATCH`, and both bound trampolines
        // (`bind_slot`) and dynamic ones (`trampoline_address`) sit at
        // `BASE + index * STRIDE` for a service index. `handlers` only
        // ever grows (registration appends), so `handlers.len()` is a
        // conservative high-water bound on those indices — stale-high
        // after a revoke is fine, it only admits a hash lookup that then
        // misses. The bound is also an invariant `dispatch` itself relies
        // on, indexing `handlers[service_idx]`.
        if rip < crate::exceptions::EH3_CATCH {
            return false;
        }
        if rip < IMPORT_TRAMPOLINE_BASE_VA {
            return rip == CALLBACK_RETURN
                || rip == ENTRY_RETURN
                || rip == crate::exceptions::EXCEPTION_RETURN
                || rip == crate::exceptions::SCOPE_RETURN
                || rip == crate::exceptions::FILTER_RETURN
                || rip == crate::exceptions::EH3_RETURN
                || rip == crate::exceptions::EH3_CATCH
                || rip == crate::tls::TLS_CALLBACK_RETURN
                || rip == crate::services::threads::THREAD_RETURN;
        }
        let offset = rip - IMPORT_TRAMPOLINE_BASE_VA;
        if offset % IMPORT_TRAMPOLINE_STRIDE != 0
            || offset / IMPORT_TRAMPOLINE_STRIDE >= self.handlers.len() as u64
        {
            return false;
        }
        self.trampoline_to_service.contains_key(&rip) || self.dynamic_trampolines.get(rip).is_some()
    }

    /// Dispatch a service call when guest RIP hits a service trampoline.
    pub fn dispatch(
        &self,
        rip: u64,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
    ) -> Result<(), ExitReason> {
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
            if self.callback_tasks.contains_key(&index) {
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
            if Nonvolatile::of(cpu) != frame.preserved {
                return Err(ExitReason::ServiceAbiViolation);
            }
            let Some(task) = frame.task.clone() else {
                cpu.set(Register::Rax, 1);
                cpu.rip = frame.resume;
                return Ok(());
            };
            let result = cpu.get(Register::Rax);
            let step =
                match task
                    .lock()
                    .expect("guest callback task")
                    .resume(result, cpu.gs_base, memory)
                {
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
        let service_idx = self
            .trampoline_to_service
            .get(&rip)
            .copied()
            .or_else(|| self.dynamic_trampolines.get(rip))
            .ok_or(ExitReason::IllegalInstruction(0xFF))?;
        let descriptor = &self.handlers[service_idx];

        let cxciii_trace = cxciii_graphics_trace_enabled()
            && (descriptor.module.contains("d3d12")
                || descriptor.module.contains("dxgi")
                || descriptor.module.contains("D3D12")
                || descriptor.module.contains("DXGI")
                || descriptor.module.contains("xmem"));

        if service_trace_enabled() || cxciii_trace {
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
            return result;
        }
        let result = self.dispatch_service(service_idx, cpu, memory);
        if let Err(reason) = &result {
            if matches!(reason, ExitReason::IllegalInstruction(0xFE)) {
                let descriptor = &self.handlers[service_idx];
                eprintln!(
                    "[fe-fault] module={} symbol={:?} status={:?} rip={:#x} teb={:#x} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x}",
                    descriptor.module,
                    descriptor.symbol,
                    descriptor.status,
                    cpu.rip,
                    cpu.gs_base,
                    cpu.get(Register::Rcx),
                    cpu.get(Register::Rdx),
                    cpu.get(Register::R8),
                    cpu.get(Register::R9)
                );
            }
            if fault_trace_enabled()
                && !matches!(
                    reason,
                    ExitReason::GuestYield | ExitReason::GuestBlocked | ExitReason::ProcessExit(_)
                )
            {
                let descriptor = &self.handlers[service_idx];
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
        result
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
            // synthesized for a contract we do not implement.
            self.record_diagnostic(ImportDiagnostic {
                module: descriptor.module.clone(),
                symbol: descriptor.symbol.clone(),
                kind: descriptor.kind,
                image: None,
                iat_rva: None,
                status: ImportDiagnosticStatus::UnsupportedStub,
            });
        }

        // Read the return address first, so a call that cannot return has no effect.
        let rsp = cpu.get(Register::Rsp);
        let ret_addr = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
        let after = rsp
            .checked_add(8)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;

        let mut args = Win64Args::new(cpu);
        if let Some(entry) = self.method_services.get(&service_idx) {
            if let Err(value) = (entry.guard)(args.rcx, memory) {
                cpu.set(Register::Rax, value);
                cpu.set(Register::Rsp, after);
                cpu.rip = ret_addr;
                return self.end_call();
            }
            args = method_arguments(&args, memory, entry.arity)?;
        }
        if self.context_services.contains(&service_idx) {
            return (descriptor.handler)(&args, cpu, memory).map(|_| ());
        }
        let preserved = Nonvolatile::of(cpu);
        if let Some(start) = self.callback_tasks.get(&service_idx) {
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
                    let mut preserved = preserved;
                    preserved.gpr[4] = slot + 8;
                    let frame = CallbackFrame {
                        resume: ret_addr,
                        preserved,
                        task: Some(Arc::new(Mutex::new(task))),
                        after,
                    };
                    self.enter_task_callback(cpu, memory, frame, slot, entry, args)?;
                }
            }
            return Ok(());
        }
        let value = (descriptor.handler)(&args, cpu, memory)?;
        if Nonvolatile::of(cpu) != preserved {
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
    fn end_call(&self) -> Result<(), ExitReason> {
        if self.hooks.as_ref().is_some_and(|h| h.switch_requested()) {
            return Err(ExitReason::GuestYield);
        }
        Ok(())
    }
}
