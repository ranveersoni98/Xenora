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
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
    interpreter_exit: Mutex<Option<u32>>,
}

enum Turn {
    Continue,
    Idle(Option<u64>),
    Stop(Outcome),
}

/// Only instruction execution differs between engines. The scheduler owns all
/// thread state, wait retries, and termination decisions.
enum SliceEngine<'a> {
    Dbt(&'a mut DbtEngine),
    Interpreter {
        registry: &'a ImportRegistry,
        state: Option<&'a ServicesState>,
        exit_latch: &'a Mutex<Option<u32>>,
    },
}

impl SliceEngine<'_> {
    fn imports(&self) -> Option<&ImportRegistry> {
        match self {
            Self::Dbt(engine) => engine.import_registry.as_deref(),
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
                if let Some(status) =
                    prior_exit.or_else(|| state.and_then(ServicesState::exit_status))
                {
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

/// Execute one bounded unscheduled package initializer or shutdown callback
/// through the same interpreter dispatch and exception path as the scheduler.
/// Package cleanup deliberately runs even after the main process exit is latched.
pub(crate) fn run_interpreted_callback_slice(
    registry: &ImportRegistry,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    limit: usize,
) -> ExecutionResult {
    SliceEngine::Interpreter {
        registry,
        state: None,
        exit_latch: &Mutex::new(None),
    }
    .run_slice(cpu, memory, limit)
}

/// A raw shared guest-memory pointer for the opt-in parallel runner. Every
/// access is mediated by the same conservative lock used by DBT helpers.
#[derive(Clone, Copy)]
struct SharedMemoryPtr {
    pointer: *mut GuestMemory,
}

// SAFETY: the pointer is only an opaque capability. Parallel code materializes
// references solely while holding the structural write side of the page-lock table.
unsafe impl Send for SharedMemoryPtr {}
// SAFETY: as for Send; shared ownership of the capability does not itself
// permit unsynchronized access.
unsafe impl Sync for SharedMemoryPtr {}

fn with_parallel_memory<R>(
    memory: SharedMemoryPtr,
    operation: impl FnOnce(&mut GuestMemory) -> R,
) -> R {
    let _guard = crate::parallel::page_locks::PARALLEL_PAGE_LOCKS.structural();
    // SAFETY: the guard above is the shared-memory exclusion boundary and the
    // scheduler keeps the addressed GuestMemory alive for the scoped run.
    unsafe { operation(&mut *memory.pointer) }
}

/// Per-turn reporting state used by the parallel copy of the scheduler's
/// thread-ending logic. Counts are merged into atomics by the worker.
struct ParallelTurn {
    instructions: usize,
    main: CpuState,
    wake_generation: u64,
}

/// Send wrapper for a worker-owned DBT engine. Each engine is moved to exactly
/// one worker and never shared; its raw JIT pointers therefore do not cross a
/// concurrent mutable access boundary.
struct SendEngine(DbtEngine);

// SAFETY: ownership is unique for the lifetime of the worker thread.
unsafe impl Send for SendEngine {}

/// Counters and terminal state shared by the bounded native workers of one
/// opt-in parallel run.
struct ParallelShared {
    dispatch: Arc<crate::parallel::dispatch::Dispatch>,
    memory: SharedMemoryPtr,
    instructions: AtomicUsize,
    turns: AtomicUsize,
    peak_threads: AtomicUsize,
    clock_started: Instant,
    clock_advanced: AtomicU64,
    outcome: Mutex<Option<Outcome>>,
    main: Mutex<CpuState>,
    /// Guest thread currently running a module thread-notification chain, or 0.
    notifying_thread: AtomicU32,
}

impl ParallelShared {
    fn try_begin_notification(&self, thread_id: u32) -> bool {
        self.notifying_thread
            .compare_exchange(0, thread_id, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn end_notification(&self, thread_id: u32) {
        let _ = self.notifying_thread.compare_exchange(
            thread_id,
            0,
            Ordering::Release,
            Ordering::Relaxed,
        );
    }
    fn record(&self, outcome: Outcome) {
        let mut terminal = self.outcome.lock().expect("parallel outcome");
        if terminal.is_none() {
            *terminal = Some(outcome);
        }
    }

    fn terminal(&self) -> bool {
        self.outcome.lock().expect("parallel outcome").is_some()
    }
}

impl Scheduler {
    /// `quantum` is at least one instruction; a turn ends at the first block
    /// boundary that reaches it.
    pub fn new(state: Arc<ServicesState>, quantum: usize) -> Self {
        Self {
            state,
            quantum: quantum.max(1),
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
        self.state.set_child_execution_mode(false, self.quantum);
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
        self.state.set_child_execution_mode(true, self.quantum);
        self.run_with_engine(
            &mut SliceEngine::Interpreter {
                registry,
                state: Some(&self.state),
                exit_latch: &self.interpreter_exit,
            },
            memory,
            main,
            budget,
        )
    }

    /// Run guest threads on independent native workers. This is explicitly
    /// opt-in and is not schedule-deterministic: ready-thread order, wait
    /// retry timing and the aggregate instruction cutoff may differ between
    /// runs. The deterministic cooperative [`Self::run`] remains unchanged.
    ///
    /// Every worker owns an independent DBT engine and JIT arena. Guest-memory
    /// access, service dispatch, translation probes and fault transitions use
    /// the conservative checked shared-memory boundary; register-only native
    /// translation execution proceeds outside that lock. Runtime service calls
    /// remain serialized internally by their existing state locks.
    ///
    /// `template` supplies the import registry and execution-policy settings
    /// cloned into worker-local engines. Persistent-cache state is not shared.
    pub fn run_parallel(
        &self,
        template: &DbtEngine,
        memory: &mut GuestMemory,
        main: &CpuState,
        budget: usize,
        worker_count: usize,
    ) -> Result<ScheduleReport, ExitReason> {
        if worker_count == 0 || worker_count > crate::parallel::dispatch::MAX_WORKERS {
            return Err(ExitReason::ServiceAbiViolation);
        }
        if !self.state.attach_job_memory(memory) {
            return Err(ExitReason::MemoryFault(
                crate::memory::MemoryError::AllocationFailed,
            ));
        }
        let dispatch = Arc::new(
            crate::parallel::dispatch::Dispatch::new(worker_count)
                .map_err(|_| ExitReason::ServiceAbiViolation)?,
        );
        let mut engines = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            engines.push(SendEngine(
                template
                    .new_parallel_worker()
                    .map_err(|_| ExitReason::JitCacheExhausted)?,
            ));
        }

        let main_id = self.state.attach_scheduler(main, memory)?;
        dispatch
            .submit(main_id, 0, dispatch.affinity_mask())
            .map_err(|_| ExitReason::ServiceAbiViolation)?;
        self.state.activate_process();
        let shared = Arc::new(ParallelShared {
            dispatch,
            memory: SharedMemoryPtr {
                pointer: memory as *mut GuestMemory,
            },
            instructions: AtomicUsize::new(0),
            turns: AtomicUsize::new(0),
            peak_threads: AtomicUsize::new(1),
            clock_started: Instant::now(),
            clock_advanced: AtomicU64::new(0),
            outcome: Mutex::new(None),
            main: Mutex::new(main.clone()),
            notifying_thread: AtomicU32::new(0),
        });

        std::thread::scope(|scope| {
            for (worker, engine) in engines.into_iter().enumerate() {
                let shared = Arc::clone(&shared);
                scope.spawn(move || {
                    self.parallel_worker(worker, engine, shared, main_id, budget);
                });
            }
        });

        let instructions = shared.instructions.load(Ordering::Relaxed);
        let outcome = shared
            .outcome
            .lock()
            .expect("parallel outcome")
            .clone()
            .unwrap_or(Outcome::AllThreadsExited);
        let outcome = if instructions >= budget
            && matches!(
                outcome,
                Outcome::AllThreadsExited | Outcome::Deadlock { .. } | Outcome::BudgetExhausted
            ) {
            Outcome::BudgetExhausted
        } else {
            outcome
        };
        let report = ScheduleReport {
            outcome,
            instructions,
            turns: shared.turns.load(Ordering::Relaxed),
            peak_threads: shared.peak_threads.load(Ordering::Relaxed),
            main: shared.main.lock().expect("parallel main state").clone(),
        };
        let continues = report.outcome == Outcome::BudgetExhausted;
        self.state
            .detach_scheduler(memory, continues.then_some(&report.main));
        self.state.detach_audio_pump(continues);
        Ok(report)
    }

    /// Mirror service-side thread creation into bounded native dispatch. The
    /// service table remains authoritative for CPU state and suspension;
    /// dispatch only owns admission and exclusive leases.
    fn parallel_mirror_threads(&self, shared: &ParallelShared) {
        let table = self.state.threads.lock().expect("guest thread table");
        shared
            .peak_threads
            .fetch_max(table.threads.len(), Ordering::Relaxed);
        for (&id, thread) in &table.threads {
            if thread.suspend == 0 && matches!(thread.run, RunState::Ready) {
                match shared
                    .dispatch
                    .submit(id, 0, shared.dispatch.affinity_mask())
                {
                    Ok(()) => {}
                    Err(crate::parallel::dispatch::DispatchError::DuplicateGuest)
                    | Err(crate::parallel::dispatch::DispatchError::Closed) => {}
                    Err(_) => {
                        shared.record(Outcome::Fault {
                            thread: id,
                            reason: ExitReason::ServiceAbiViolation,
                            rip: thread.cpu.as_ref().map_or(0, |cpu| cpu.rip),
                        });
                        let _ = shared.dispatch.cancel();
                    }
                }
            }
        }
    }

    /// Keep deterministic injected clocks moving in parallel mode. The guest
    /// clock is deliberately host-time based in this nondeterministic mode:
    /// one worker wins each advancement and all workers observe the same
    /// monotonic count, rather than jumping directly to a deadline while a
    /// signal retry is still pending.
    /// Seal admission when only untimed externally wakeable work remains. The
    /// dispatch primitive still owns the resulting deadlock observation.
    /// Reactive rather than polled: the idle transition can only happen when
    /// a lease is returned, and the returning worker always passes through
    /// this tick before parking, waking every parked claimer through the
    /// sealing notification.
    fn parallel_idle_tick(&self, shared: &ParallelShared) {
        if shared.dispatch.idle().unwrap_or(false) {
            let _ = shared.dispatch.seal_if_idle();
        }
    }

    /// Advance the audio model when its quantum is due, mirroring the
    /// cooperative scheduler's per-turn pump. The pump thread it creates is
    /// an ordinary service-side guest thread: the mirroring pass in the same
    /// worker iteration admits it to dispatch.
    fn parallel_audio_tick(&self, shared: &ParallelShared) {
        let due = self
            .state
            .audio_deadline()
            .is_some_and(|deadline| self.state.clock.performance_count() >= deadline);
        if !due {
            return;
        }
        let fault = with_parallel_memory(shared.memory, |memory| {
            self.state.schedule_audio_pump(memory)
        })
        .err();
        if let Some(reason) = fault {
            shared.record(Outcome::Fault {
                thread: 0,
                reason,
                rip: 0,
            });
            let _ = shared.dispatch.cancel();
        }
    }

    /// Host instant of the next audio quantum, so a parked worker wakes in
    /// time to pump even when no guest thread is runnable.
    fn parallel_audio_host_deadline(&self) -> Option<Instant> {
        let deadline = self.state.audio_deadline()?;
        let now = self.state.clock.performance_count();
        let remaining = deadline.saturating_sub(now);
        Some(Instant::now() + Duration::from_nanos(remaining.saturating_mul(100)))
    }

    fn parallel_clock_tick(&self, shared: &ParallelShared) {
        let elapsed =
            u64::try_from(shared.clock_started.elapsed().as_nanos() / 100).unwrap_or(u64::MAX);
        loop {
            let advanced = shared.clock_advanced.load(Ordering::SeqCst);
            if elapsed <= advanced {
                return;
            }
            let delta = elapsed - advanced;
            if shared
                .clock_advanced
                .compare_exchange(advanced, elapsed, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                let before = {
                    let table = self.state.threads.lock().expect("guest thread table");
                    (table.next_deadline(), self.state.clock.performance_count())
                };
                self.state.clock.advance_parallel(delta);
                let after = self.state.clock.performance_count();
                if before
                    .0
                    .is_some_and(|deadline| before.1 < deadline && deadline <= after)
                {
                    self.parallel_wake_waiters(shared);
                }
                return;
            }
        }
    }

    /// Wake every admitted waiter after the service boundary observed a
    /// signal. Extra wakeups are safe: every wait is a checked retry probe.
    fn parallel_wake_waiters(&self, shared: &ParallelShared) {
        let table = self.state.threads.lock().expect("guest thread table");
        for &id in table.threads.keys() {
            let _ = shared.dispatch.wake(id);
        }
    }

    /// Dispatch completion only means that every admitted lease ended. A
    /// thread created suspended is intentionally not admitted, so the service
    /// table remains authoritative for that terminal distinction.
    fn parallel_dispatch_complete_outcome(&self) -> Outcome {
        let table = self.state.threads.lock().expect("guest thread table");
        if table.threads.is_empty() {
            return Outcome::AllThreadsExited;
        }
        if table
            .threads
            .values()
            .any(|thread| thread.suspend == 0 && thread.run == RunState::Ready)
        {
            return Outcome::Fault {
                thread: table
                    .threads
                    .iter()
                    .find(|(_, thread)| thread.suspend == 0 && thread.run == RunState::Ready)
                    .map_or(0, |(&id, _)| id),
                reason: ExitReason::ServiceAbiViolation,
                rip: 0,
            };
        }
        let mut blocked = Vec::new();
        let mut suspended = Vec::new();
        for (&id, thread) in &table.threads {
            if thread.suspend > 0 {
                suspended.push(id);
            } else {
                blocked.push(id);
            }
        }
        Outcome::Deadlock { blocked, suspended }
    }

    fn parallel_worker(
        &self,
        worker: usize,
        engine: SendEngine,
        shared: Arc<ParallelShared>,
        main_id: u32,
        budget: usize,
    ) {
        let mut engine = engine.0;
        loop {
            if shared.terminal() {
                let _ = shared.dispatch.cancel();
                return;
            }
            self.parallel_clock_tick(&shared);
            self.parallel_audio_tick(&shared);
            self.parallel_mirror_threads(&shared);
            self.parallel_idle_tick(&shared);
            // Park reactively: every event that can produce work — submit,
            // wake, lease return, cancel — notifies the dispatch condvar;
            // timed retries wake claimers at their own deadlines; terminal
            // sealing happens inside the claim evaluation itself. The distant
            // caller deadline is only a safety net, never a polling loop; an
            // audio quantum due sooner tightens it so the pump keeps time
            // even with every guest thread parked.
            let mut deadline = Instant::now() + Duration::from_secs(3600);
            if let Some(audio) = self.parallel_audio_host_deadline() {
                deadline = deadline.min(audio);
            }
            let claim = shared.dispatch.claim(worker, deadline);
            let lease = match claim {
                Ok(crate::parallel::dispatch::Claim::Work(lease)) => lease,
                Ok(crate::parallel::dispatch::Claim::Timeout) => continue,
                Ok(crate::parallel::dispatch::Claim::Deadlocked) => {
                    let (blocked, suspended) = {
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
                        (blocked, suspended)
                    };
                    shared.record(Outcome::Deadlock { blocked, suspended });
                    return;
                }
                Ok(crate::parallel::dispatch::Claim::Complete) => {
                    shared.record(self.parallel_dispatch_complete_outcome());
                    return;
                }
                Ok(crate::parallel::dispatch::Claim::Cancelled) | Err(_) => return,
            };

            if shared.instructions.load(Ordering::Relaxed) >= budget {
                shared.record(Outcome::BudgetExhausted);
                let _ = shared.dispatch.cancel();
                let _ = lease.complete();
                return;
            }

            let id = lease.id();
            let suspended = {
                let table = self.state.threads.lock().expect("guest thread table");
                table
                    .threads
                    .get(&id)
                    .is_none_or(|thread| thread.suspend != 0)
            };
            if suspended {
                let _ = lease.block(None);
                continue;
            }

            shared.turns.fetch_add(1, Ordering::Relaxed);
            let mut turn = ParallelTurn {
                instructions: 0,
                main: shared.main.lock().expect("parallel main state").clone(),
                wake_generation: 0,
            };
            let stop = self.run_parallel_thread(
                &mut engine,
                &shared,
                id,
                main_id,
                self.quantum,
                &mut turn,
            );
            shared
                .instructions
                .fetch_add(turn.instructions, Ordering::Relaxed);
            if id == main_id {
                *shared.main.lock().expect("parallel main state") = turn.main;
            }

            // Retry waiters only when a service-side signal or yield happened
            // during this slice. The monotonic generation is never consumed by
            // another worker, unlike the cooperative scalar switch latch.
            if self.state.hooks.wake_generation() != turn.wake_generation {
                self.parallel_wake_waiters(&shared);
            }
            self.parallel_mirror_threads(&shared);

            match stop {
                Stop::Outcome(outcome) => {
                    shared.record(outcome);
                    let _ = shared.dispatch.cancel();
                    let _ = lease.complete();
                    return;
                }
                Stop::Ended => {
                    let _ = lease.complete();
                }
                Stop::Blocked => {
                    let deadline = {
                        let mut table = self.state.threads.lock().expect("guest thread table");
                        let sequence = table.ticket();
                        if let Some(thread) = table.threads.get_mut(&id) {
                            thread.run = RunState::Blocked(sequence);
                        }
                        table.deadline_of(id).map(|deadline| {
                            let now = self.state.clock.performance_count();
                            let remaining = deadline.saturating_sub(now);
                            Instant::now() + Duration::from_nanos(remaining.saturating_mul(100))
                        })
                    };
                    let _ = lease.block(deadline);
                }
                Stop::Notification | Stop::Preempted { .. } => {
                    let _ = lease.yield_ready();
                }
            }
        }
    }

    fn run_with_engine(
        &self,
        engine: &mut SliceEngine<'_>,
        memory: &mut GuestMemory,
        main: &CpuState,
        budget: usize,
    ) -> Result<ScheduleReport, ExitReason> {
        let pid = self.state.process_id;
        let session = &self.state.session_schedule;
        let Some(owns_session_registration) = session.register_with_ownership(pid) else {
            return Err(ExitReason::ServiceAbiViolation);
        };
        session.claim(pid);
        self.state.activate_process();
        if !self.state.attach_job_memory(memory) {
            if !self.state.managed_child && owns_session_registration {
                session.leave(pid);
            }
            return Err(ExitReason::MemoryFault(
                crate::memory::MemoryError::AllocationFailed,
            ));
        }
        let main_id = match self.state.attach_scheduler(main, memory) {
            Ok(id) => id,
            Err(reason) => {
                if !self.state.managed_child && owns_session_registration {
                    session.leave(pid);
                }
                return Err(reason);
            }
        };
        let mut report = ScheduleReport {
            outcome: Outcome::BudgetExhausted,
            instructions: 0,
            turns: 0,
            peak_threads: 1,
            main: main.clone(),
        };
        while report.instructions < budget {
            let ready = session.claim(pid);
            self.state.activate_process();
            if let Some(status) = self
                .state
                .requested_process_exit()
                .or_else(|| self.state.exit_status())
            {
                let status = self.state.exit_process(status);
                report.outcome = Outcome::Fault {
                    thread: main_id,
                    reason: ExitReason::ProcessExit(status),
                    rip: report.main.rip,
                };
                break;
            }
            if !ready {
                report.outcome = self.deadlock();
                break;
            }
            let before = report.instructions;
            let wake = self.state.hooks.wake_generation();
            let turn = self.turn(engine, memory, main_id, budget, &mut report);
            let delta = report.instructions - before;
            self.state.record_process_instructions(delta as u64);
            self.state.update_job_memory(memory);
            self.state.reap_requested_processes();
            let idle = match turn {
                Turn::Continue => None,
                Turn::Idle(deadline) => Some(deadline),
                Turn::Stop(outcome) => {
                    report.outcome = outcome;
                    break;
                }
            };
            if report.instructions >= budget {
                break;
            }
            session.yield_turn(
                pid,
                idle,
                self.state.hooks.wake_generation() != wake,
                self.state.clock.as_ref(),
            );
        }
        if report.outcome == Outcome::BudgetExhausted && self.all_ended() {
            report.outcome = Outcome::AllThreadsExited;
        }
        let continues = report.outcome == Outcome::BudgetExhausted;
        self.state
            .detach_scheduler(memory, continues.then_some(&report.main));
        self.state.detach_audio_pump(continues);
        // A managed child holds its final turn through startup teardown; its
        // native worker releases the registration after closing its handles.
        if !self.state.managed_child {
            let root = self.state.is_session_root();
            if root
                && !matches!(
                    report.outcome,
                    Outcome::Fault {
                        reason: ExitReason::ProcessExit(_),
                        ..
                    }
                )
            {
                self.state.cancel_session_children();
            }
            if owns_session_registration {
                session.leave(pid);
            }
            if root {
                session.wait_empty();
                self.state.activate_process();
            }
        }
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
            && !self.all_ended()
            && let Err(reason) = self
                .state
                .schedule_audio_pump(memory)
                .and_then(|()| self.state.schedule_legacy_audio(memory))
        {
            return Turn::Stop(Outcome::Fault {
                thread: main_id,
                reason,
                rip: report.main.rip,
            });
        }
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
        if !notifying && let Some(outcome) = self.wake(engine, memory, main_id, budget, report) {
            return Turn::Stop(outcome);
        }
        let Some(id) = self.next_ready() else {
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
        let mut blocked: Vec<(u64, u32)> = table
            .threads
            .iter()
            .filter(|(_, thread)| thread.suspend == 0)
            .filter_map(|(&id, thread)| match thread.run {
                RunState::Blocked(sequence) => Some((sequence, id)),
                RunState::Ready => None,
            })
            .collect();
        blocked.sort_unstable();
        blocked.into_iter().map(|(_, id)| id).collect()
    }

    /// Nothing can run in this process. The session queue will consider
    /// every other process before advancing time or declaring deadlock.
    fn idle(&self) -> Turn {
        let table = self.state.threads.lock().expect("guest thread table");
        if table.threads.is_empty() {
            return Turn::Stop(Outcome::AllThreadsExited);
        }
        let thread_deadline = table.next_deadline();
        drop(table);
        Turn::Idle(
            thread_deadline
                .into_iter()
                .chain(self.state.audio_deadline())
                .chain(self.state.legacy_audio_deadline())
                .chain(
                    self.state
                        .threadpool()
                        .lock()
                        .expect("threadpool state")
                        .next_deadline(),
                )
                .chain(crate::services::gdk_queue::serialized_deadline(&self.state))
                .min(),
        )
    }

    fn deadlock(&self) -> Outcome {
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
        Outcome::Deadlock { blocked, suspended }
    }

    fn run_parallel_thread(
        &self,
        engine: &mut DbtEngine,
        shared: &ParallelShared,
        id: u32,
        main_id: u32,
        limit: usize,
        report: &mut ParallelTurn,
    ) -> Stop {
        let memory = shared.memory;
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
            .import_registry
            .as_deref()
            .map(|registry| registry.module_catalog.clone());
        let modules = catalog.as_ref().and_then(|catalog| catalog.get());
        let started = if let (Some(cutoff), Some(modules)) = (attach_cutoff, modules) {
            if !shared.try_begin_notification(id) {
                let mut table = self.state.threads.lock().expect("guest thread table");
                if let Some(thread) = table.threads.get_mut(&id) {
                    thread.attach_cutoff = Some(cutoff);
                    thread.cpu = Some(cpu);
                }
                return Stop::Preempted { front: false };
            }
            match with_parallel_memory(memory, |memory| {
                begin_notification(modules, &mut cpu, memory, Some(cutoff), None)
            }) {
                Ok(Some(notification)) => Some(notification),
                Ok(None) => {
                    shared.end_notification(id);
                    None
                }
                Err(reason) => {
                    shared.end_notification(id);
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
        report.wake_generation = self.state.hooks.wake_generation();
        let result = engine.run_slice_parallel(&mut cpu, memory.pointer, limit);
        // The engine does not count a call that stops it.
        let stopped = matches!(
            result.exit_reason,
            ExitReason::GuestYield
                | ExitReason::GuestBlocked
                | ExitReason::GuestThreadExited
                | ExitReason::CallbackReturned
                | ExitReason::PersistentCacheRejected
        );
        report.instructions += result.instructions_executed + usize::from(stopped);
        // Parallel workers use the same cooperative service boundary as the
        // scalar scheduler. Memory remains the outermost lock here, matching
        // service dispatch; the interrupted context is restored by the
        // callback frame before the blocked service is retried.
        let mut threadpool_injected = false;
        if matches!(
            result.exit_reason,
            ExitReason::GuestBlocked | ExitReason::GuestYield
        ) && let Some(registry) = engine.import_registry.as_deref()
        {
            let _memory_guard = crate::parallel::page_locks::PARALLEL_PAGE_LOCKS.structural();
            // SAFETY: the guard above is the shared-memory exclusion boundary.
            let memory = unsafe { &mut *memory.pointer };
            // DLL notification turns remain exclusive. Defer unrelated guest
            // callbacks until TLS and DllMain have completed.
            if modules.is_none_or(|modules| !modules.notifying()) {
                match crate::services::threadpool::inject_ready(
                    &self.state,
                    registry,
                    &mut cpu,
                    memory,
                ) {
                    Ok(injected) => threadpool_injected = injected,
                    Err(reason) => {
                        return Stop::Outcome(Outcome::Fault {
                            thread: id,
                            reason,
                            rip: cpu.rip,
                        });
                    }
                }
            }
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
            // Memory is the outermost lock in parallel mode. Service dispatch
            // already uses memory -> thread-table order; taking the table first
            // here would deadlock against a concurrent service call.
            let _memory_guard = crate::parallel::page_locks::PARALLEL_PAGE_LOCKS.structural();
            // SAFETY: the structural write side above is the shared-memory
            // exclusion boundary for every participant.
            let memory = unsafe { &mut *memory.pointer };
            let mut table = self.state.threads.lock().expect("guest thread table");
            let Some(thread) = table.threads.get_mut(&id) else {
                return Stop::Ended;
            };
            if let Some(mut notification) = thread.notification.take() {
                if let Some(code) = thread.exit {
                    if let Some(modules) = modules {
                        modules.end_thread_notification();
                    }
                    shared.end_notification(id);
                    drop(table);
                    self.state.end_thread(id, code, memory);
                    return Stop::Ended;
                }
                if rip == crate::tls::TLS_CALLBACK_RETURN {
                    if thread.suspend != 0 || !notification.valid_return(&cpu) {
                        shared.end_notification(id);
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
                            shared.end_notification(id);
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
                            shared.end_notification(id);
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
                    shared.end_notification(id);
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
                    if !shared.try_begin_notification(id) {
                        if thread.exit.is_none() {
                            thread.exit = Some(code);
                        }
                        thread.cpu = Some(cpu);
                        return Stop::Preempted { front: false };
                    }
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
                        Ok(None) => {
                            shared.end_notification(id);
                        }
                        Err(reason) => {
                            shared.end_notification(id);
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
                if let Err(reason) =
                    prepare_worker_exit(engine.import_registry.as_deref(), &mut cpu, memory, code)
                {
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
            _ if threadpool_injected => Stop::Preempted { front: true },
            ExitReason::StepLimitExceeded => Stop::Preempted { front: false },
            // Do not consume the service signal here: the worker uses it to
            // wake leases already parked in native dispatch. Parallel mode has
            // no deterministic front-of-queue credit to preserve.
            ExitReason::GuestYield => Stop::Preempted { front: true },
            ExitReason::GuestBlocked => Stop::Blocked,
            ExitReason::Halt if id == main_id => Stop::Outcome(Outcome::Halted),
            reason => Stop::Outcome(Outcome::Fault {
                thread: id,
                reason,
                rip,
            }),
        }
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
        let (mut cpu, attach_cutoff, was_blocked) = {
            let mut table = self.state.threads.lock().expect("guest thread table");
            let Some(thread) = table.threads.get_mut(&id) else {
                return Stop::Ended;
            };
            let Some(cpu) = thread.cpu.take() else {
                return Stop::Ended;
            };
            (
                cpu,
                thread.attach_cutoff.take(),
                matches!(thread.run, RunState::Blocked(_)),
            )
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
        // A waiter wakes with RIP still positioned on its service trampoline.
        // If threadpool work became ready while the waiter was asleep, enter it
        // before retrying that service; otherwise a finite wait can consume its
        // whole timeout without ever giving a matured timer or newly signaled
        // wait object a chance to run.
        let mut preinjected = false;
        if was_blocked
            && modules.is_none_or(|modules| !modules.notifying())
            && let Some(registry) = engine.imports()
            && registry.is_service_trampoline(cpu.rip)
        {
            match crate::services::threadpool::inject_ready(&self.state, registry, &mut cpu, memory)
            {
                Ok(injected) => preinjected = injected,
                Err(reason) => {
                    return Stop::Outcome(Outcome::Fault {
                        thread: id,
                        reason,
                        rip: cpu.rip,
                    });
                }
            }
        }
        let _ = preinjected;
        let result = engine.run_slice(&mut cpu, memory, limit);
        // The engine does not count a call that stops it.
        let stopped = matches!(
            result.exit_reason,
            ExitReason::GuestYield
                | ExitReason::GuestBlocked
                | ExitReason::GuestThreadExited
                | ExitReason::CallbackReturned
                | ExitReason::PersistentCacheRejected
        );
        report.instructions += result.instructions_executed + usize::from(stopped);
        // A cooperative service boundary is the threadpool's opportunity to
        // run ready work on this guest thread. Injection preserves the whole
        // interrupted context, so a blocked wait is retried after the callback
        // chain rather than completed early.
        let mut threadpool_injected = false;
        if matches!(
            result.exit_reason,
            ExitReason::GuestBlocked | ExitReason::GuestYield
        ) && modules.is_none_or(|modules| !modules.notifying())
            && let Some(registry) = engine.imports()
        {
            match crate::services::threadpool::inject_ready(&self.state, registry, &mut cpu, memory)
            {
                Ok(injected) => threadpool_injected = injected,
                Err(reason) => {
                    return Stop::Outcome(Outcome::Fault {
                        thread: id,
                        reason,
                        rip: cpu.rip,
                    });
                }
            }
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
            _ if threadpool_injected => Stop::Preempted { front: true },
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
