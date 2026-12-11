// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic cooperative scheduler for guest threads.
//!
//! One host thread runs one guest thread at a time, in first-in, first-out
//! order, for a bounded number of instructions. The same program, quantum and
//! clock always interleave the same way. Guest threads never run concurrently,
//! so nothing here relies on a guest memory-ordering model.
//!
//! A service that has to wait returns [`ExitReason::GuestBlocked`] with RIP
//! still on its trampoline. The scheduler runs that call again when something it
//! may wait for has changed, oldest waiter first, until it completes.

use crate::cpu::{CpuState, ExecutionResult, ExitReason, Interpreter, Register};
use crate::dbt::DbtEngine;
use crate::imports::ImportRegistry;
use crate::memory::GuestMemory;
use crate::services::ServicesState;
use crate::services::threads::{RunState, THREAD_RETURN, ThreadNotification, prepare_worker_exit};
use std::sync::{Arc, Mutex};

/// Default instructions a thread runs before the next one gets a turn.
pub const DEFAULT_QUANTUM: usize = 1024;

/// Why scheduling stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The main thread executed HLT, the synthetic process exit.
    Halted,
    /// Every thread ended.
    AllThreadsExited,
    /// No thread can run and no wait has a deadline.
    Deadlock {
        blocked: Vec<u32>,
        suspended: Vec<u32>,
    },
    BudgetExhausted,
    /// A thread stopped for a reason the guest cannot handle.
    Fault {
        thread: u32,
        reason: ExitReason,
        rip: u64,
    },
}

/// Result of one scheduled run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduleReport {
    pub outcome: Outcome,
    /// Guest instructions and service calls, including repeated waits.
    pub instructions: usize,
    /// Turns given to threads.
    pub turns: usize,
    /// Largest number of guest threads alive at once.
    pub peak_threads: usize,
    /// Main thread state when it last stopped.
    pub main: CpuState,
}

pub struct Scheduler {
    state: Arc<ServicesState>,
    quantum: usize,
    // PHOENIX_CIX_SCHEDULER: diagnostic counters are host-side only.
    cix_trace: bool,
    // PHOENIX_CX_WAIT_SITES: observational, bounded per scheduled run.
    cx_wait_trace: bool,
    cx_wait_sites: Mutex<std::collections::BTreeSet<(u32, u64, u64, u64)>>,
    cix_coalesce: bool,
    cix_steps: Mutex<std::collections::BTreeMap<u32, usize>>,
    interpreter_exit: Mutex<Option<u32>>,
}

enum Turn {
    Continue,
    Stop(Outcome),
}

/// Only instruction execution differs between engines. The scheduler owns all
/// thread state, wait retries, and termination decisions.
enum SliceEngine<'a> {
    Dbt(&'a mut DbtEngine),
    Interpreter {
        registry: &'a ImportRegistry,
        state: &'a ServicesState,
        exit_latch: &'a Mutex<Option<u32>>,
    },
}

impl SliceEngine<'_> {
    fn imports(&self) -> Option<&ImportRegistry> {
        match self {
            Self::Dbt(engine) => engine.import_registry.as_ref(),
            Self::Interpreter { registry, .. } => Some(registry),
        }
    }

    fn run_slice(
        &mut self,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
        limit: usize,
    ) -> ExecutionResult {
        match self {
            Self::Dbt(engine) => engine.run_slice(cpu, memory, limit),
            Self::Interpreter {
                registry,
                state,
                exit_latch,
            } => {
                let prior_exit = *exit_latch.lock().expect("interpreter exit latch");
                if let Some(status) = prior_exit.or_else(|| state.exit_status()) {
                    return ExecutionResult {
                        instructions_executed: 0,
                        final_state: cpu.clone(),
                        exit_reason: ExitReason::ProcessExit(status),
                    };
                }
                let mut interpreter = Interpreter::new(cpu.clone(), memory, limit);
                let reason = loop {
                    if interpreter.instructions_executed == limit {
                        break ExitReason::StepLimitExceeded;
                    }
                    let rip = interpreter.cpu.rip;
                    if registry.is_service_trampoline(rip) {
                        if let Err(reason) =
                            registry.dispatch(rip, &mut interpreter.cpu, interpreter.memory)
                        {
                            break reason;
                        }
                        interpreter.instructions_executed += 1;
                        continue;
                    }
                    match interpreter.step() {
                        Ok(None) => interpreter.instructions_executed += 1,
                        Ok(Some(reason)) => {
                            interpreter.instructions_executed += 1;
                            break reason;
                        }
                        Err(reason) => {
                            // Decode failed if the current instruction cannot be
                            // fetched or decoded. Exception dispatch needs to
                            // distinguish instruction fetch from data access.
                            let fetch = crate::x86_decode::decode(rip, |address| {
                                interpreter.memory.fetch_instruction_byte(address)
                            })
                            .is_err();
                            match crate::exceptions::dispatch_fault(
                                reason,
                                fetch,
                                &mut interpreter.cpu,
                                interpreter.memory,
                            ) {
                                Ok(()) => {
                                    interpreter.instructions_executed += usize::from(fetch);
                                }
                                Err(stop) => break stop,
                            }
                        }
                    }
                };
                *cpu = interpreter.cpu;
                if let ExitReason::ProcessExit(status) = reason {
                    let mut exited = exit_latch.lock().expect("interpreter exit latch");
                    exited.get_or_insert(status);
                }
                ExecutionResult {
                    instructions_executed: interpreter.instructions_executed,
                    final_state: cpu.clone(),
                    exit_reason: reason,
                }
            }
        }
    }
}

impl Scheduler {
    /// `quantum` is at least one instruction; a turn ends at the first block
    /// boundary that reaches it.
    pub fn new(state: Arc<ServicesState>, quantum: usize) -> Self {
        Self {
            state,
            quantum: quantum.max(1),
            cix_trace: std::env::var_os("XENORA_CIX_SCHED_TRACE").is_some(),
            cx_wait_trace: std::env::var_os("XENORA_CX_WAIT_TRACE").is_some(),
            cx_wait_sites: Mutex::new(std::collections::BTreeSet::new()),
            cix_coalesce: std::env::var("XENORA_CIX_SLEEP_COALESCE").ok().as_deref() == Some("1"),
            cix_steps: Mutex::new(std::collections::BTreeMap::new()),
            interpreter_exit: Mutex::new(None),
        }
    }

    /// Run `main` and every thread it creates. Only one scheduler may be
    /// attached to a service state at a time. Created threads still alive at
    /// the end are terminated with code 0 and reclaimed, so a run that had any
    /// cannot be continued.
    pub fn run(
        &self,
        engine: &mut DbtEngine,
        memory: &mut GuestMemory,
        main: &CpuState,
        budget: usize,
    ) -> Result<ScheduleReport, ExitReason> {
        self.run_with_engine(&mut SliceEngine::Dbt(engine), memory, main, budget)
    }

    /// Run the same cooperative scheduler using the x86-64 interpreter and
    /// the guest import registry, without allocating a native translation cache.
    /// Each interpreted turn stops exactly at its instruction budget.
    /// The registry must be bound to the same service state as this scheduler.
    /// This scheduler instance retains the first process exit, including
    /// terminal exceptions that bypass the service-state exit status.
    pub fn run_interpreter(
        &self,
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        main: &CpuState,
        budget: usize,
    ) -> Result<ScheduleReport, ExitReason> {
        self.run_with_engine(
            &mut SliceEngine::Interpreter {
                registry,
                state: &self.state,
                exit_latch: &self.interpreter_exit,
            },
            memory,
            main,
            budget,
        )
    }

    fn run_with_engine(
        &self,
        engine: &mut SliceEngine<'_>,
        memory: &mut GuestMemory,
        main: &CpuState,
        budget: usize,
    ) -> Result<ScheduleReport, ExitReason> {
        let main_id = self.state.attach_scheduler(main, memory)?;
        let mut report = ScheduleReport {
            outcome: Outcome::BudgetExhausted,
            instructions: 0,
            turns: 0,
            peak_threads: 1,
            main: main.clone(),
        };
        if self.cx_wait_trace {
            self.cx_wait_sites.lock().expect("CX sites").clear();
        }
        let mut cix_last = std::time::Instant::now();
        let mut cix_sample = 0usize;
        if self.cix_trace {
            self.cix_steps.lock().expect("CIX counters").clear();
            eprintln!("[phoenix-cix] start quantum={} coalesce={}", self.quantum, self.cix_coalesce);
        }
        while report.instructions < budget {
            if self.cix_trace {
                cix_sample = cix_sample.wrapping_add(1);
                if cix_sample % 256 == 0 && cix_last.elapsed().as_secs() >= 1 {
                    self.cix_snapshot("periodic", main_id, &report);
                    cix_last = std::time::Instant::now();
                }
            }
            match self.turn(engine, memory, main_id, budget, &mut report) {
                Turn::Continue => {}
                Turn::Stop(outcome) => {
                    report.outcome = outcome;
                    break;
                }
            }
        }
        if report.outcome == Outcome::BudgetExhausted && self.all_ended() {
            report.outcome = Outcome::AllThreadsExited;
        }
        if self.cix_trace { self.cix_snapshot("stop", main_id, &report); }
        let continues = report.outcome == Outcome::BudgetExhausted;
        self.state
            .detach_scheduler(memory, continues.then_some(&report.main));
        self.state.detach_audio_pump(continues);
        Ok(report)
    }

    fn turn(
        &self,
        engine: &mut SliceEngine<'_>,
        memory: &mut GuestMemory,
        main_id: u32,
        budget: usize,
        report: &mut ScheduleReport,
    ) -> Turn {
        // Thread notifications run on their own thread, but retain exclusive
        // scheduler turns until the module catalog can accept transitions.
        let notifying = engine
            .imports()
            .and_then(|registry| registry.module_catalog.get())
            .is_some_and(|modules| modules.notifying());
        if !notifying
            && let Err(reason) = crate::services::gdk_queue::pump_serialized_callback(
                &self.state,
                report.main.gs_base,
                memory,
            )
        {
            return Turn::Stop(Outcome::Fault {
                thread: main_id,
                reason,
                rip: report.main.rip,
            });
        }
        if !notifying
            && let Err(reason) =
                crate::services::threadpool::pump_legacy(&self.state, report.main.gs_base, memory)
        {
            return Turn::Stop(Outcome::Fault {
                thread: main_id,
                reason,
                rip: report.main.rip,
            });
        }
        if !notifying
            && !self.all_ended()
            && let Err(reason) = self.state.schedule_audio_pump(memory)
        {
            return Turn::Stop(Outcome::Fault {
                thread: main_id,
                reason,
                rip: report.main.rip,
            });
        }
        if !notifying
            && let Err(reason) = self.pump_graphics(memory)
        {
            return Turn::Stop(Outcome::Fault {
                thread: main_id,
                reason,
                rip: report.main.rip,
            });
        }
        if !notifying && let Some(outcome) = self.wake(engine, memory, main_id, budget, report) {
            return Turn::Stop(outcome);
        }
        let Some(id) = self.next_ready() else {
            // When not notifying, the graphics pump above and the wake
            // retries have already run this turn without freeing a waiter.
            // A spent budget may have left waiters untried, and must not sleep.
            if report.instructions >= budget {
                return Turn::Continue;
            }
            return self.idle();
        };
        report.turns += 1;
        let turn = self.take_credit(id).unwrap_or(self.quantum);
        let limit = turn.min(budget.saturating_sub(report.instructions));
        if limit == 0 {
            self.requeue(id);
            return Turn::Continue;
        }
        let before = report.instructions;
        let stop = self.run_thread(engine, memory, id, main_id, limit, report);
        match stop {
            Stop::Outcome(outcome) => Turn::Stop(outcome),
            Stop::Ended => Turn::Continue,
            Stop::Notification => {
                // Even when this quantum is exhausted the callback sequence
                // retains the next turn. The total run budget still applies.
                self.requeue(id);
                Turn::Continue
            }
            Stop::Blocked => {
                let mut table = self.state.threads.lock().expect("guest thread table");
                let sequence = table.ticket();
                if let Some(thread) = table.threads.get_mut(&id) {
                    thread.run = RunState::Blocked(sequence);
                }
                Turn::Continue
            }
            Stop::Preempted { front } => {
                // Signaling keeps the caller's turn, but never renews it.
                let left = turn.saturating_sub(report.instructions - before);
                let mut table = self.state.threads.lock().expect("guest thread table");
                if let Some(thread) = table.threads.get_mut(&id) {
                    if front && left > 0 {
                        thread.credit = Some(left);
                        table.queue.push_front(id);
                    } else {
                        table.queue.push_back(id);
                    }
                }
                Turn::Continue
            }
        }
    }

    /// Advance suspended V33/V36 graphics jobs at a turn boundary.
    ///
    /// A job can become runnable without any service call: a thread may
    /// spin in guest code on a guest-memory cell a suspended job writes
    /// once its `WaitValue` is satisfied, and observe the write only if a
    /// pump runs. Pumping before `wake` also covers the all-blocked case:
    /// `idle` can declare deadlock only after this pump and the wake
    /// retries following it in the same turn found no runnable thread.
    /// Each pump already runs until a pass makes no progress, so one call
    /// is maximal up to its internal bound.
    ///
    /// This advances fence completion inside the graphics context but does
    /// not write slot-12 completed-value cells; those addresses live in the
    /// D3D12 object table and only fence service calls sync them. A thread
    /// blocked in a fence or wait service still observes the new completion
    /// when `wake` re-dispatches that service.
    fn pump_graphics(&self, memory: &mut GuestMemory) -> Result<(), ExitReason> {
        let mut graphics = self.state.graphics.lock().expect("guest graphics state");
        // Same sentinel and logging as the fence service boundaries. Their
        // `FAULT` constant is module-private to `d3d12_device`.
        graphics.phoenix_v33_pump(memory).map_err(|error| {
            eprintln!("[PHOENIX-V33-PUMP] {error:?}");
            ExitReason::IllegalInstruction(0xfe)
        })?;
        graphics.phoenix_v36_pump(memory).map_err(|error| {
            eprintln!("[PHOENIX-V36-PUMP] {error:?}");
            ExitReason::IllegalInstruction(0xfe)
        })?;
        Ok(())
    }

    fn cix_snapshot(&self, phase: &str, main_id: u32, report: &ScheduleReport) {
        let now = self.state.clock.performance_count();
        let steps = self.cix_steps.lock().expect("CIX counters");
        let table = self.state.threads.lock().expect("guest thread table");
        eprintln!("[phoenix-cix] phase={phase} qpc={now} main_id={main_id} main_rip={:#x} total_steps={} turns={} live_threads={} ready_queue={:?} next_deadline={:?} outcome={:?}",
            report.main.rip, report.instructions, report.turns, table.threads.len(), table.queue, table.next_deadline(), report.outcome);
        table.cix_trace(now, &steps);
    }

    fn all_ended(&self) -> bool {
        let table = self.state.threads.lock().expect("guest thread table");
        table.threads.is_empty()
    }

    /// Put back a thread that got no turn.
    fn requeue(&self, id: u32) {
        let mut table = self.state.threads.lock().expect("guest thread table");
        table.queue.push_front(id);
    }

    fn take_credit(&self, id: u32) -> Option<usize> {
        let mut table = self.state.threads.lock().expect("guest thread table");
        table.threads.get_mut(&id)?.credit.take()
    }

    /// Remove and return the first thread that can run.
    fn next_ready(&self) -> Option<u32> {
        let mut table = self.state.threads.lock().expect("guest thread table");
        let position = table
            .queue
            .iter()
            .position(|id| table.threads.get(id).is_some_and(|t| t.suspend == 0))?;
        table.queue.remove(position)
    }

    /// Run the pending call of every blocked thread, oldest first. A thread that
    /// ends with its call may be what an older one waits for, so that repeats
    /// the pass.
    fn wake(
        &self,
        engine: &mut SliceEngine<'_>,
        memory: &mut GuestMemory,
        main_id: u32,
        budget: usize,
        report: &mut ScheduleReport,
    ) -> Option<Outcome> {
        loop {
            let mut ended = false;
            for id in self.blocked(report) {
                if report.instructions >= budget {
                    return None;
                }
                let stop = self.run_thread(engine, memory, id, main_id, 1, report);
                match stop {
                    Stop::Outcome(outcome) => return Some(outcome),
                    Stop::Blocked => {}
                    Stop::Ended => ended = true,
                    Stop::Notification | Stop::Preempted { .. } => {
                        let mut table = self.state.threads.lock().expect("guest thread table");
                        if let Some(thread) = table.threads.get_mut(&id) {
                            thread.run = RunState::Ready;
                            if matches!(stop, Stop::Notification) {
                                table.queue.push_front(id);
                                return None;
                            }
                            table.queue.push_back(id);
                        }
                    }
                }
            }
            if !ended {
                return None;
            }
        }
    }

    /// Blocked threads that are not suspended, oldest first.
    fn blocked(&self, report: &mut ScheduleReport) -> Vec<u32> {
        let table = self.state.threads.lock().expect("guest thread table");
        report.peak_threads = report.peak_threads.max(table.threads.len());
        let now = if self.cix_coalesce { self.state.clock.performance_count() } else { 0 };
        let mut blocked: Vec<(u64, u32)> = table
            .threads
            .iter()
            .filter(|(_, thread)| thread.suspend == 0)
            .filter_map(|(&id, thread)| match thread.run {
                RunState::Blocked(sequence) if !self.cix_coalesce || !table.cix_defer_sleep(id, now) => Some((sequence, id)),
                RunState::Blocked(_) | RunState::Ready => None,
            })
            .collect();
        blocked.sort_unstable();
        blocked.into_iter().map(|(_, id)| id).collect()
    }

    /// Nothing can run: advance to the next deadline or stop.
    fn idle(&self) -> Turn {
        let table = self.state.threads.lock().expect("guest thread table");
        if table.threads.is_empty() {
            return Turn::Stop(Outcome::AllThreadsExited);
        }
        let thread_deadline = table.next_deadline();
        drop(table);
        // A blocked guest can be woken by an audio callback, even if its own
        // wait has no deadline. The audio clock uses the same injected clock.
        if let Some(deadline) = thread_deadline
            .into_iter()
            .chain(self.state.audio_deadline())
            .chain(crate::services::gdk_queue::serialized_deadline(&self.state))
            .chain(crate::services::threadpool::legacy_deadline(&self.state))
            .min()
        {
            let now = self.state.clock.performance_count();
            self.state.clock.sleep(deadline.saturating_sub(now));
            return Turn::Continue;
        }
        let table = self.state.threads.lock().expect("guest thread table");
        let mut blocked = Vec::new();
        let mut suspended = Vec::new();
        for (&id, thread) in &table.threads {
            if thread.suspend > 0 {
                suspended.push(id);
            } else {
                blocked.push(id);
            }
        }
        Turn::Stop(Outcome::Deadlock { blocked, suspended })
    }

    fn run_thread(
        &self,
        engine: &mut SliceEngine<'_>,
        memory: &mut GuestMemory,
        id: u32,
        main_id: u32,
        limit: usize,
        report: &mut ScheduleReport,
    ) -> Stop {
        let (mut cpu, attach_cutoff) = {
            let mut table = self.state.threads.lock().expect("guest thread table");
            let Some(thread) = table.threads.get_mut(&id) else {
                return Stop::Ended;
            };
            let Some(cpu) = thread.cpu.take() else {
                return Stop::Ended;
            };
            (cpu, thread.attach_cutoff.take())
        };
        let catalog = engine
            .imports()
            .map(|registry| registry.module_catalog.clone());
        let modules = catalog.as_ref().and_then(|catalog| catalog.get());
        let started = if let (Some(cutoff), Some(modules)) = (attach_cutoff, modules) {
            match begin_notification(modules, &mut cpu, memory, Some(cutoff), None) {
                Ok(notification) => notification,
                Err(reason) => {
                    return Stop::Outcome(Outcome::Fault {
                        thread: id,
                        reason,
                        rip: cpu.rip,
                    });
                }
            }
        } else {
            None
        };
        if let Some(notification) = started {
            let mut table = self.state.threads.lock().expect("guest thread table");
            table
                .threads
                .get_mut(&id)
                .expect("running guest thread")
                .notification = Some(notification);
        }
        self.state.hooks.take_switch();
        let result = engine.run_slice(&mut cpu, memory, limit);
        if self.cx_wait_trace && result.exit_reason == ExitReason::GuestBlocked {
            let rsp = cpu.get(Register::Rsp);
            let caller = memory.read_u64(rsp).ok();
            let rcx = cpu.get(Register::Rcx);
            let key = (id, cpu.rip, caller.unwrap_or(0), rcx);
            let mut sites = self.cx_wait_sites.lock().expect("CX sites");
            // Bound unique sites, including waits with different first arguments.
            if sites.len() < 256 && sites.insert(key) {
                let stack: Vec<Option<u64>> = (0..16u64)
                    .map(|i| rsp.checked_add(i * 8).and_then(|p| memory.read_u64(p).ok()))
                    .collect();
                eprintln!("[phoenix-cx-wait] id={id} main={} teb={:#x} service={:#x} caller={:#x} rsp={rsp:#x} rcx={rcx:#x} rdx={:#x} r8={:#x} r9={:#x} qpc={} stack={stack:x?}",
                    id == main_id, cpu.gs_base, cpu.rip, caller.unwrap_or(0),
                    cpu.get(Register::Rdx), cpu.get(Register::R8), cpu.get(Register::R9),
                    self.state.clock.performance_count());
            }
        }
        // The engine does not count a call that stops it.
        let stopped = matches!(
            result.exit_reason,
            ExitReason::GuestYield
                | ExitReason::GuestBlocked
                | ExitReason::GuestThreadExited
                | ExitReason::CallbackReturned
                | ExitReason::PersistentCacheRejected
        );
        let consumed = result.instructions_executed + usize::from(stopped);
        report.instructions += consumed;
        if self.cix_trace {
            let mut steps = self.cix_steps.lock().expect("CIX counters");
            let count = steps.entry(id).or_default();
            *count = count.saturating_add(consumed);
        }
        let rip = cpu.rip;
        let returned =
            (rip == THREAD_RETURN && id != main_id).then(|| cpu.get(Register::Rax) as u32);
        let run_fls_cleanup =
            returned.is_some() && self.state.has_thread_fls_callbacks(cpu.gs_base);
        if id == main_id {
            report.main = cpu.clone();
        }
        {
            let mut table = self.state.threads.lock().expect("guest thread table");
            let Some(thread) = table.threads.get_mut(&id) else {
                return Stop::Ended;
            };
            if let Some(mut notification) = thread.notification.take() {
                if let Some(code) = thread.exit {
                    if let Some(modules) = modules {
                        modules.end_thread_notification();
                    }
                    drop(table);
                    self.state.end_thread(id, code, memory);
                    return Stop::Ended;
                }
                if rip == crate::tls::TLS_CALLBACK_RETURN {
                    if thread.suspend != 0 || !notification.valid_return(&cpu) {
                        return Stop::Outcome(Outcome::Fault {
                            thread: id,
                            reason: ExitReason::ServiceAbiViolation,
                            rip,
                        });
                    }
                    match notification.next(&mut cpu, memory) {
                        Ok(true) => {}
                        Ok(false) => {
                            if let Some(modules) = modules {
                                modules.end_thread_notification();
                            }
                            if id == main_id {
                                report.main = cpu.clone();
                            }
                            if let Some(code) = notification.exit {
                                drop(table);
                                self.state.end_thread(id, code, memory);
                                return Stop::Ended;
                            }
                            thread.cpu = Some(cpu);
                            return Stop::Preempted { front: true };
                        }
                        Err(reason) => {
                            return Stop::Outcome(Outcome::Fault {
                                thread: id,
                                reason,
                                rip,
                            });
                        }
                    }
                } else if !matches!(
                    result.exit_reason,
                    ExitReason::StepLimitExceeded | ExitReason::GuestYield
                ) || thread.suspend != 0
                {
                    let reason = if matches!(
                        result.exit_reason,
                        ExitReason::GuestBlocked
                            | ExitReason::GuestYield
                            | ExitReason::StepLimitExceeded
                    ) {
                        ExitReason::ServiceAbiViolation
                    } else {
                        result.exit_reason
                    };
                    return Stop::Outcome(Outcome::Fault {
                        thread: id,
                        reason,
                        rip,
                    });
                }
                thread.notification = Some(notification);
                if id == main_id {
                    report.main = cpu.clone();
                }
                thread.cpu = Some(cpu);
                return Stop::Notification;
            }

            if let Some(code) = thread.exit.or(returned.filter(|_| !run_fls_cleanup)) {
                if (thread.clean_exit || returned.is_some())
                    && let Some(modules) = modules
                {
                    match begin_notification(modules, &mut cpu, memory, None, Some(code)) {
                        Ok(Some(notification)) => {
                            thread.notification = Some(notification);
                            thread.exit = None;
                            if id == main_id {
                                report.main = cpu.clone();
                            }
                            thread.cpu = Some(cpu);
                            return Stop::Notification;
                        }
                        Ok(None) => {}
                        Err(reason) => {
                            return Stop::Outcome(Outcome::Fault {
                                thread: id,
                                reason,
                                rip,
                            });
                        }
                    }
                }
                drop(table);
                self.state.end_thread(id, code, memory);
                return Stop::Ended;
            }
            if let Some(code) = returned {
                if let Err(reason) = prepare_worker_exit(engine.imports(), &mut cpu, memory, code) {
                    return Stop::Outcome(Outcome::Fault {
                        thread: id,
                        reason,
                        rip,
                    });
                }
                thread.cpu = Some(cpu);
                return Stop::Preempted { front: true };
            }
            thread.cpu = Some(cpu);
        }
        match result.exit_reason {
            ExitReason::StepLimitExceeded => Stop::Preempted { front: false },
            ExitReason::GuestYield => Stop::Preempted {
                front: !self.state.hooks.take_switch(),
            },
            ExitReason::GuestBlocked => Stop::Blocked,
            ExitReason::Halt if id == main_id => Stop::Outcome(Outcome::Halted),
            reason => Stop::Outcome(Outcome::Fault {
                thread: id,
                reason,
                rip,
            }),
        }
    }
}

fn begin_notification(
    modules: &crate::services::modules::Modules,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    attach_cutoff: Option<u64>,
    exit: Option<u32>,
) -> Result<Option<ThreadNotification>, ExitReason> {
    let calls = modules.begin_thread_notification(attach_cutoff)?;
    if calls.is_empty() {
        return Ok(None);
    }
    let mut notification = ThreadNotification::new(cpu, calls, exit)?;
    notification.next(cpu, memory)?;
    Ok(Some(notification))
}

enum Stop {
    Notification,
    Blocked,
    Ended,
    Preempted { front: bool },
    Outcome(Outcome),
}
