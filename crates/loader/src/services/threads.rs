// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest thread table and the thread services.
//!
//! A guest thread is a CPU context, a guarded stack and a TEB. It is not a host
//! thread: [`crate::scheduler`] runs one guest thread at a time on one host
//! thread. Without an attached scheduler `CreateThread` reports
//! `ERROR_NOT_SUPPORTED`, no thread object exists, and waits behave as they do
//! for a single thread.

use super::events::{INFINITE, SYNCHRONIZE, TICKS_PER_MILLI, Waitable};
use super::{
    CURRENT_THREAD, ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER,
    ERROR_NOACCESS, ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED, GuestObject, KERNEL32, PAGE_SIZE,
    PROCESS_THREADS_V1, ServicesState, THREAD_QUERY_RIGHTS,
};
use crate::cpu::{CpuState, ExitReason, Register};
use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus};
use crate::memory::{ALLOCATION_GRANULARITY, GuestMemory, MemoryError, MemoryPermissions};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Most guest threads alive at once, the main thread included.
pub const MAX_THREADS: usize = 64;

/// Record a `CreateThread` refusal at the live-thread cap and log it,
/// sampled like the other `[phoenix-cix-*]`/`[event-trace]` sites: the
/// first 200 refusals, then every 1,000th. The counter is also the
/// refusal count itself. This distinguishes cap starvation (live count
/// pinned at `MAX_THREADS`) from ordinary guest allocation failure in
/// title-run logs; the success path pays nothing for it.
fn note_thread_cap_refusal(live: usize, teb: u64) -> u64 {
    static REFUSALS: AtomicU64 = AtomicU64::new(0);
    let refusals = REFUSALS.fetch_add(1, Ordering::Relaxed) + 1;
    if thread_cap_log_due(refusals) {
        eprintln!(
            "[thread-cap] create refused live={live} cap={MAX_THREADS} teb_ctx={teb:#x} refusals={refusals}"
        );
    }
    refusals
}

/// Whether refusal number `refusals` (1-based) earns a log line: the
/// first 200, then every 1,000th.
fn thread_cap_log_due(refusals: u64) -> bool {
    refusals <= 200 || refusals % 1_000 == 0
}
/// Stack of a thread created with a zero size.
pub const DEFAULT_STACK: u64 = 256 * 1024;
const MAX_STACK: u64 = 8 * 1024 * 1024;
/// Highest suspend count (MAXIMUM_SUSPEND_COUNT).
const MAX_SUSPEND: u32 = 127;
/// GetExitCodeThread result while the thread runs.
const STILL_ACTIVE: u32 = 259;
pub(super) const CREATE_SUSPENDED: u32 = 4;
pub(super) const STACK_SIZE_PARAM_IS_A_RESERVATION: u32 = 0x0001_0000;
pub(super) const THREAD_ALL_ACCESS: u32 = 0x001F_FFFF;
const THREAD_TERMINATE: u32 = 1;
const THREAD_SUSPEND_RESUME: u32 = 2;
/// Rights that exist only on worker thread objects.
pub(super) const WORKER_RIGHTS: u32 = THREAD_TERMINATE | THREAD_SUSPEND_RESUME;
const ERROR_SIGNAL_REFUSED: u32 = 156;
const THREAD_SET_INFORMATION: u32 = 0x20;
const THREAD_QUERY_INFORMATION: u32 = 0x40;
/// Size of GROUP_AFFINITY: a KAFFINITY mask, a WORD group, three reserved WORDs.
const GROUP_AFFINITY_SIZE: usize = 16;

/// Each thread slot holds a guard page, the stack, a guard page and the TEB.
const THREAD_AREA: u64 = 0x0000_0006_0000_0000;
const THREAD_STRIDE: u64 = 0x0100_0000;
const TEB_OFFSET: u64 = 0x00F0_0000;
const TEB_SIZE: u64 = 0x2000;
const TEB_STACK_BASE: u64 = 0x08;
const TEB_STACK_LIMIT: u64 = 0x10;
const TEB_SELF: u64 = 0x30;

/// Return address of a thread's start routine. It is on the reserved
/// sentinel page, so the import dispatcher stops there before any fetch: a
/// start routine's return is a host event, never a guest fault.
pub(crate) const THREAD_RETURN: u64 =
    crate::tls::TLS_CALLBACK_RETURN - crate::imports::IMPORT_TRAMPOLINE_STRIDE;
const _: () = assert!(THREAD_RETURN & !0xFFF == crate::imports::RETURN_SENTINEL_PAGE);

/// Tail-call the actual ExitThread service with the worker's original return
/// slot and home area. The worker can use FLS without importing ExitThread.
pub(crate) fn prepare_worker_exit(
    registry: Option<&ImportRegistry>,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
    code: u32,
) -> Result<(), ExitReason> {
    let (registry, index) = registry
        .and_then(|registry| {
            registry
                .service_index(KERNEL32, "ExitThread")
                .map(|index| (registry, index))
        })
        .ok_or(ExitReason::ServiceAbiViolation)?;
    let rsp = cpu
        .get(Register::Rsp)
        .checked_sub(8)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    memory
        .write_u64(rsp, THREAD_RETURN)
        .map_err(ExitReason::MemoryFault)?;
    cpu.set(Register::Rsp, rsp);
    cpu.set(Register::Rcx, u64::from(code));
    cpu.rip = registry.dynamic_trampolines().expose(index);
    Ok(())
}

/// How a service asked the scheduler to act after it completed.
const SWITCH_NONE: u8 = 0;
const SWITCH_SIGNAL: u8 = 1;
const SWITCH_YIELD: u8 = 2;

/// Shared between the services, the import dispatcher and the scheduler.
#[derive(Default)]
pub(crate) struct SchedulerHooks {
    attached: AtomicBool,
    switch: AtomicU8,
    /// Wake generation, bumped directly by condition-variable, address and
    /// critical-section wake sites. Unlike the switch flag above this
    /// counter is never consumed (`take_switch` clears only the flag), so a
    /// bump made at a wake site cannot be lost when the flag is sampled or
    /// taken elsewhere. The scheduler reads this same counter to decide
    /// whether a blocked thread's wait is worth re-dispatching.
    generation: AtomicU64,
}

impl SchedulerHooks {
    pub(crate) fn is_attached(&self) -> bool {
        self.attached.load(Ordering::SeqCst)
    }

    /// An object other threads may wait for changed.
    ///
    /// Records both wake channels: the consumable switch flag (a
    /// `take_switch` elsewhere must not lose this wakeup) and the
    /// loss-free generation the scheduler samples to re-dispatch
    /// parked waiters. Centralizing the generation bump here removes
    /// the recurring bug class where a signal site set the flag but
    /// never bumped the generation (winsock events, child-process
    /// completion, DirectStorage event landings).
    pub(super) fn signal(&self) {
        if self.is_attached() {
            self.switch.fetch_max(SWITCH_SIGNAL, Ordering::SeqCst);
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record a wake directly in the generation the scheduler samples.
    /// Wake sites that complete another thread's wait call this alongside
    /// `signal` so the retry survives any `take_switch` consumption.
    pub(crate) fn bump_wake_generation(&self) {
        if self.is_attached() {
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Current wake generation.
    pub(crate) fn wake_generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    pub(crate) fn yield_turn(&self) {
        self.switch.store(SWITCH_YIELD, Ordering::SeqCst);
    }

    /// Whether the dispatcher should stop the current thread after the call.
    pub(crate) fn switch_requested(&self) -> bool {
        self.switch.load(Ordering::SeqCst) != SWITCH_NONE
    }

    /// Take the request; true if the thread gives up its turn.
    pub(crate) fn take_switch(&self) -> bool {
        self.switch.swap(SWITCH_NONE, Ordering::SeqCst) == SWITCH_YIELD
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunState {
    Ready,
    /// Waiting in a service; the sequence number orders waiters.
    Blocked(u64),
}

pub(crate) struct GuestThread {
    teb: u64,
    static_tls_array: Option<u64>,
    /// Taken by the scheduler while the thread runs.
    pub(crate) cpu: Option<CpuState>,
    pub(crate) run: RunState,
    pub(crate) suspend: u32,
    /// What is left of a turn the thread interrupted by signaling.
    pub(crate) credit: Option<usize>,
    object: Arc<Mutex<Waitable>>,
    slot: Option<u64>,
    allocations: Vec<u64>,
    /// Set by ExitThread and TerminateThread.
    pub(crate) exit: Option<u32>,
    pub(crate) clean_exit: bool,
    /// Deferred thread-attach snapshot: `Some(u64::MAX)` until the
    /// scheduler's first slice takes it, so the snapshot covers every
    /// module ready when the thread actually starts (see `create_thread`).
    /// `None` on the main thread, which received process attach at startup.
    pub(crate) attach_cutoff: Option<u64>,
    pub(crate) notification: Option<ThreadNotification>,
    fls_cleanup_started: bool,
}

/// A DLL callback sequence running in the actual guest thread.
pub(crate) struct ThreadNotification {
    pub(crate) calls: VecDeque<crate::module_runtime::InitializerCall>,
    pub(crate) saved: CpuState,
    pub(crate) exit: Option<u32>,
    stack: u64,
}

impl ThreadNotification {
    pub(crate) fn new(
        cpu: &CpuState,
        calls: VecDeque<crate::module_runtime::InitializerCall>,
        exit: Option<u32>,
    ) -> Result<Self, ExitReason> {
        // Keep the interrupted routine's frame intact. The callback gets its
        // own 32-byte home area and a return address at 8 modulo 16.
        let stack = (cpu.get(Register::Rsp) & !15)
            .checked_sub(40)
            .ok_or(ExitReason::ServiceAbiViolation)?;
        Ok(Self {
            calls,
            saved: cpu.clone(),
            exit,
            stack,
        })
    }

    pub(crate) fn next(
        &mut self,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
    ) -> Result<bool, ExitReason> {
        let Some(call) = self.calls.pop_front() else {
            *cpu = self.saved.clone();
            return Ok(false);
        };
        memory
            .check_write(self.stack, 40)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(self.stack, crate::tls::TLS_CALLBACK_RETURN)
            .map_err(ExitReason::MemoryFault)?;
        *cpu = self.saved.clone();
        cpu.set(Register::Rsp, self.stack);
        cpu.set(Register::Rcx, call.args[0]);
        cpu.set(Register::Rdx, call.args[1]);
        cpu.set(Register::R8, call.args[2]);
        cpu.set(Register::R9, call.args[3]);
        cpu.rip = call.entry;
        Ok(true)
    }

    pub(crate) fn valid_return(&self, cpu: &CpuState) -> bool {
        use Register::{R12, R13, R14, R15, Rbp, Rbx, Rdi, Rsi, Rsp};
        cpu.get(Rsp) == self.stack + 8
            && cpu.gs_base == self.saved.gs_base
            && [R12, R13, R14, R15, Rbp, Rbx, Rdi, Rsi]
                .into_iter()
                .all(|reg| cpu.get(reg) == self.saved.get(reg))
            && cpu.xmm[6..] == self.saved.xmm[6..]
    }
}

struct FlsThreadExit {
    state: Arc<ServicesState>,
    id: u32,
    code: u32,
    callbacks: std::vec::IntoIter<(u64, u64)>,
}

impl CallbackTask for FlsThreadExit {
    fn resume(&mut self, _: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        match self.callbacks.next() {
            Some((entry, value)) => Ok(CallbackStep::Call {
                entry,
                args: [value, 0, 0, 0],
            }),
            None => Err(self.state.finish_thread_exit(self.id, self.code)),
        }
    }
}

/// Objects a blocked thread waits for, captured when it first blocked.
pub(super) struct PendingWait {
    pub(super) objects: Vec<Arc<Mutex<Waitable>>>,
    /// `PulseEvent` epochs of the waited objects taken at park time,
    /// aligned with `objects` (0 for objects that cannot be pulsed). A
    /// pulse that advances an event's epoch past this snapshot readies
    /// that member for this waiter only; waiters parked later snapshot
    /// the newer epoch and are not readied by the earlier pulse.
    pub(super) pulse_epochs: Vec<u64>,
    pub(super) all: bool,
    pub(super) deadline: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SrwMode {
    Exclusive,
    Shared,
}

/// Lock a condition-variable sleep released and takes back.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SleepLock {
    Section(u64),
    Srw(u64, SrwMode),
}

/// How far a condition-variable sleep has come.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SleepPhase {
    Asleep,
    Woken,
    TimedOut,
}

/// Condition-variable sleep of a thread.
#[derive(Clone, Copy)]
pub(super) struct ConditionSleep {
    pub(super) variable: u64,
    pub(super) lock: SleepLock,
    /// Critical-section recursion entries the sleep released and resume
    /// must reacquire (always 1 for an SRW lock).
    pub(super) recursion: u32,
    pub(super) deadline: Option<u64>,
    pub(super) phase: SleepPhase,
    /// Place among the sleepers, and among the lock waiters once awake.
    pub(super) ticket: u64,
}

/// A same-process address wait. Once signaled, it stays ready until resumed.
#[derive(Clone, Copy)]
pub(super) struct AddressWait {
    pub(super) address: u64,
    pub(super) deadline: Option<u64>,
    pub(super) ticket: u64,
    pub(super) woken: bool,
    /// Comparator snapshot (bytes at the compare address when the wait
    /// parked) and width, re-read against guest memory on resume: a
    /// host-published word change completes the wait even when no guest
    /// WakeByAddress call ever arrives.
    pub(super) compare: [u8; 8],
    pub(super) size: u8,
}

/// What the call a thread is blocked in has to remember between retries.
pub(super) enum Pending {
    Objects(PendingWait),
    Srw {
        lock: u64,
        mode: SrwMode,
        ticket: u64,
        /// Timed mutex waits end at the deadline even without a release.
        deadline: Option<u64>,
    },
    Condition(ConditionSleep),
    Address(AddressWait),
    /// No deadline sleeps until the thread is terminated.
    Sleep(Option<u64>),
    /// A task-queue dispatch waits for work, queue termination or its timeout.
    TaskQueue {
        timeout_deadline: Option<u64>,
        deadline: Option<u64>,
    },
    /// A threadpool timer/wait callback wait. The scheduler retries when the
    /// deadline passes or another thread signals progress.
    Threadpool {
        deadline: Option<u64>,
    },
    /// Parked in EnterCriticalSection on another thread's section. Recorded
    /// so the scheduler can probe ownership instead of relying solely on
    /// generation bumps from LeaveCriticalSection.
    Section {
        lock: u64,
    },
}

/// Event-specific readiness snapshot for one parked thread (Codex §5A):
/// the scheduler consumes this to bypass its probe stagger when readiness
/// is confirmed. Only a pending, non-expired, single-object INFINITE
/// object wait qualifies; everything else is `NotApplicable` and keeps
/// the ordinary probe path. The snapshot never consumes: it reads
/// readiness under a `try_lock` only, and a failed `try_lock` reports
/// `TemporarilyUnavailable` — never a conclusive not-ready, since the
/// holder may be about to signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventWaitProbe {
    /// Not a single-object INFINITE object wait (or no such wait/thread).
    NotApplicable,
    /// The waited object is not ready for this thread right now.
    NotReady,
    /// The waited object is ready for this thread right now (its pulse
    /// epoch advanced past the park snapshot counts as ready).
    Ready,
    /// The object lock could not be taken without blocking; readiness
    /// is unknown this pass.
    TemporarilyUnavailable,
}

/// Cheap readiness snapshot for the scheduler's wake probe: everything the
/// scheduler needs to decide a retry without holding the thread table.
pub(crate) enum WaitProbe {
    Ready,
    Section {
        lock: u64,
        teb: u64,
    },
    Address {
        address: u64,
        compare: [u8; 8],
        size: u8,
    },
    NotReady,
}

impl Pending {
    /// Time at which the thread runs again unless something else wakes it.
    fn deadline(&self) -> Option<u64> {
        match self {
            Self::Objects(wait) => wait.deadline,
            Self::Condition(sleep) if sleep.phase == SleepPhase::Asleep => sleep.deadline,
            Self::Address(wait) if !wait.woken => wait.deadline,
            Self::Sleep(deadline) => *deadline,
            Self::TaskQueue { deadline, .. } => *deadline,
            Self::Threadpool { deadline } => *deadline,
            Self::Srw { deadline, .. } => *deadline,
            Self::Condition(_) | Self::Address(_) | Self::Section { .. } => None,
        }
    }

    /// Slim lock this thread waits to own exclusively, and its place.
    fn exclusive_wait(&self) -> Option<(u64, u64)> {
        match *self {
            Self::Srw {
                lock,
                mode: SrwMode::Exclusive,
                ticket,
                ..
            } => Some((lock, ticket)),
            Self::Condition(ConditionSleep {
                lock: SleepLock::Srw(lock, SrwMode::Exclusive),
                phase: SleepPhase::Woken | SleepPhase::TimedOut,
                ticket,
                ..
            }) => Some((lock, ticket)),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct ThreadTable {
    pub(crate) threads: BTreeMap<u32, GuestThread>,
    /// Ready threads in the order they run.
    pub(crate) queue: VecDeque<u32>,
    pub(super) waits: BTreeMap<u64, Pending>,
    /// Main thread wait of a run that stopped on its budget, and the context
    /// that continues it.
    continued: Option<(CpuState, Pending)>,
    continued_notification: Option<(CpuState, ThreadNotification)>,
    slots: BTreeSet<u64>,
    last_id: u32,
    sequence: u64,
    module_catalog: super::modules::ModuleCatalog,
}

// PHOENIX_CIX_SCHEDULER: a finite Sleep cannot complete early.
fn cix_sleep_not_due(wait: Option<&Pending>, now: u64) -> bool {
    matches!(wait, Some(Pending::Sleep(Some(deadline))) if now < *deadline)
}

impl ThreadTable {
    pub(crate) fn cix_defer_sleep(&self, id: u32, now: u64) -> bool {
        self.threads.get(&id).is_some_and(|thread| {
            thread.exit.is_none() && cix_sleep_not_due(self.waits.get(&thread.teb), now)
        })
    }

    /// Cheap readiness snapshot for the scheduler's wake pass: everything
    /// needed to decide a retry without holding the thread table.
    /// Contended waitables report not-ready (retried next pass); the full
    /// resume predicates still run on the retry slice.
    /// TEB addresses of all live threads (TLS mirror clearing).
    pub(super) fn thread_tebs(&self) -> Vec<u64> {
        self.threads.values().map(|thread| thread.teb).collect()
    }

    /// Event-specific snapshot (Codex §5A) for a pending single-object
    /// INFINITE object wait: see [`EventWaitProbe`]. `now` only gates the
    /// non-expired rule — an INFINITE wait (no deadline) never expires,
    /// and any finite deadline is out of scope for this snapshot. The
    /// probe consumes nothing: readiness is read, never taken.
    pub(crate) fn event_wait_probe_snapshot(&self, id: u32, now: u64) -> EventWaitProbe {
        let _ = now;
        let Some(thread) = self.threads.get(&id) else {
            return EventWaitProbe::NotApplicable;
        };
        let teb = thread.teb;
        let Some(Pending::Objects(wait)) = self.waits.get(&teb) else {
            return EventWaitProbe::NotApplicable;
        };
        // Single-object, wait-any, INFINITE (deadline-less) only. A finite
        // deadline — expired or not — keeps the ordinary probe path, as
        // does any multi-object or wait-all shape.
        if wait.all || wait.objects.len() != 1 || wait.deadline.is_some() {
            return EventWaitProbe::NotApplicable;
        }
        let object = &wait.objects[0];
        let snapshot = wait.pulse_epochs.first().copied();
        match object.try_lock() {
            Ok(guard) => {
                if guard.is_ready_with_pulse(teb, snapshot) {
                    EventWaitProbe::Ready
                } else {
                    EventWaitProbe::NotReady
                }
            }
            // Contended lock: readiness is unknown, never conclusive.
            Err(_) => EventWaitProbe::TemporarilyUnavailable,
        }
    }

    pub(crate) fn wait_probe_snapshot(&self, id: u32, now: u64) -> WaitProbe {
        let Some(thread) = self.threads.get(&id) else {
            return WaitProbe::NotReady;
        };
        let teb = thread.teb;
        match self.waits.get(&teb) {
            Some(Pending::Objects(wait)) => {
                let ready = |index: usize, object: &Arc<Mutex<Waitable>>| {
                    let snapshot = wait.pulse_epochs.get(index).copied();
                    object
                        .try_lock()
                        .is_ok_and(|guard| guard.is_ready_with_pulse(teb, snapshot))
                };
                let satisfied = if wait.all {
                    !wait.objects.is_empty()
                        && wait
                            .objects
                            .iter()
                            .enumerate()
                            .all(|(index, object)| ready(index, object))
                } else {
                    wait.objects
                        .iter()
                        .enumerate()
                        .any(|(index, object)| ready(index, object))
                };
                if satisfied {
                    WaitProbe::Ready
                } else {
                    WaitProbe::NotReady
                }
            }
            Some(Pending::Section { lock }) => WaitProbe::Section { lock: *lock, teb },
            Some(Pending::Condition(sleep)) => {
                if sleep.phase != SleepPhase::Asleep
                    || sleep.deadline.is_some_and(|deadline| now >= deadline)
                {
                    WaitProbe::Ready
                } else {
                    WaitProbe::NotReady
                }
            }
            Some(Pending::Address(wait)) => WaitProbe::Address {
                address: wait.address,
                compare: wait.compare,
                size: wait.size,
            },
            _ => WaitProbe::NotReady,
        }
    }

    pub(crate) fn cix_trace(&self, now: u64, steps: &BTreeMap<u32, usize>) {
        // Sampled CIX dump: full per-thread dump for the first 200
        // snapshots, then every 10,000th. The scheduler's own snapshot
        // lines and stall tracking run regardless; only this per-thread
        // multiplier (one line per live thread per snapshot) is sampled.
        static DUMP_CALLS: AtomicU64 = AtomicU64::new(0);
        let call = DUMP_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
        if call > 200 && call % 10_000 != 0 {
            return;
        }
        for (&id, thread) in &self.threads {
            let rip = thread.cpu.as_ref().map_or(0, |cpu| cpu.rip);
            let wait = self.waits.get(&thread.teb);
            let kind = match wait {
                None => "none",
                Some(Pending::Sleep(_)) => "sleep",
                Some(Pending::Objects(_)) => "objects",
                Some(Pending::Srw { .. }) => "srw",
                Some(Pending::Condition(_)) => "condition",
                Some(Pending::Address(_)) => "address",
                Some(Pending::TaskQueue { .. }) => "taskqueue",
                Some(Pending::Threadpool { .. }) => "threadpool",
                Some(Pending::Section { .. }) => "section",
            };
            let deadline = wait.and_then(Pending::deadline);
            let remaining_ms = deadline.map(|d| d.saturating_sub(now) / TICKS_PER_MILLI);
            let target = match wait {
                Some(Pending::Section { lock }) => format!("section@{lock:#x}"),
                Some(Pending::Srw { lock, .. }) => format!("{lock:#x}"),
                Some(Pending::Condition(sleep)) => format!("{:#x}", sleep.variable),
                Some(Pending::Address(wait)) => format!("{:#x}", wait.address),
                Some(Pending::Objects(pending_wait)) => {
                    // Name the waited objects by kind/state: a bare 0 here
                    // hid which semaphore/event a parked worker needs.
                    let summaries: Vec<String> = pending_wait
                        .objects
                        .iter()
                        .take(4)
                        .map(|object| match object.try_lock() {
                            Ok(guard) => match &*guard {
                                super::events::Waitable::Event { signaled, .. } => {
                                    format!("event@{:p}(sig={signaled})", Arc::as_ptr(object))
                                }
                                super::events::Waitable::Semaphore { count, maximum, .. } => {
                                    format!("sem@{:p}({count}/{maximum})", Arc::as_ptr(object))
                                }
                                super::events::Waitable::Mutex { owner, .. } => {
                                    format!("mutex@{:p}(owner={owner:?})", Arc::as_ptr(object))
                                }
                                super::events::Waitable::Thread { id, exit_code } => {
                                    format!(
                                        "thread@{:p}({id},exit={exit_code:?})",
                                        Arc::as_ptr(object)
                                    )
                                }
                            },
                            Err(_) => format!("locked@{:p}", Arc::as_ptr(object)),
                        })
                        .collect();
                    format!(
                        "{}#{}all={}",
                        summaries.join(","),
                        pending_wait.objects.len(),
                        pending_wait.all
                    )
                }
                _ => "0".to_owned(),
            };
            eprintln!(
                "[phoenix-cix-thread] id={id} teb={:#x} rip={rip:#x} state={:?} suspend={} steps={} wait={kind} target={target} deadline={deadline:?} remaining_ms={remaining_ms:?}",
                thread.teb,
                thread.run,
                thread.suspend,
                steps.get(&id).copied().unwrap_or(0)
            );
        }
    }

    pub(crate) fn ticket(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    /// End a condition-variable sleep. The thread now queues for its lock, behind
    /// the threads already waiting for it.
    pub(super) fn end_sleep(&mut self, teb: u64, phase: SleepPhase) {
        let place = self.ticket();
        if let Some(Pending::Condition(sleep)) = self.waits.get_mut(&teb) {
            (sleep.phase, sleep.ticket) = (phase, place);
        }
        if let Some(thread) = self.threads.values_mut().find(|t| t.teb == teb)
            && thread.run != RunState::Ready
        {
            thread.run = RunState::Blocked(place);
        }
    }

    /// Whether another thread that can run waits, since before `ticket`, to own
    /// the slim lock exclusively.
    pub(super) fn writer_waits(&self, lock: u64, teb: u64, ticket: u64) -> bool {
        self.threads.values().any(|thread| {
            thread.teb != teb
                && thread.suspend == 0
                && self
                    .waits
                    .get(&thread.teb)
                    .and_then(Pending::exclusive_wait)
                    .is_some_and(|(wanted, place)| wanted == lock && place < ticket)
        })
    }

    pub(super) fn id_of(&self, teb: u64) -> Option<u32> {
        self.threads
            .iter()
            .find(|(_, thread)| thread.teb == teb)
            .map(|(&id, _)| id)
    }

    fn by_object(&mut self, object: &Arc<Mutex<Waitable>>) -> Option<&mut GuestThread> {
        self.threads
            .values_mut()
            .find(|thread| Arc::ptr_eq(&thread.object, object))
    }

    /// Earliest deadline of any wait that is not suspended away.
    pub(crate) fn next_deadline(&self) -> Option<u64> {
        self.threads
            .values()
            .filter(|thread| thread.suspend == 0 && thread.run != RunState::Ready)
            .filter_map(|thread| self.waits.get(&thread.teb)?.deadline())
            .min()
    }
}

/// Arguments of CreateThread, shared with the CRT `_beginthreadex` form.
pub(super) struct ThreadRequest {
    pub(super) stack: u64,
    pub(super) start: u64,
    pub(super) parameter: u64,
    pub(super) suspended: bool,
    /// `stack` is the reservation rather than the initial commitment.
    pub(super) reservation: bool,
    pub(super) id_output: u64,
}

fn map_thread(
    memory: &mut GuestMemory,
    base: u64,
    stack: u64,
    allocations: &mut Vec<u64>,
) -> Result<(), MemoryError> {
    let low = base + PAGE_SIZE;
    let top = low + stack;
    let teb = base + TEB_OFFSET;
    for (address, size, permissions) in [
        (base, PAGE_SIZE, MemoryPermissions::NO_ACCESS),
        (low, stack, MemoryPermissions::READ_WRITE),
        (top, PAGE_SIZE, MemoryPermissions::NO_ACCESS),
        (teb, TEB_SIZE, MemoryPermissions::READ_WRITE),
    ] {
        allocations.push(memory.map_thread_region(address, size as usize, permissions)?);
    }
    // A recycled TEB address must not inherit the previous thread's errno.
    let errno = memory.crt_errno_address(teb)?;
    memory.write_u32_bypass(errno, 0)?;
    memory.write_u64_bypass(teb + TEB_STACK_BASE, top)?;
    memory.write_u64_bypass(teb + TEB_STACK_LIMIT, low)?;
    memory.write_u64_bypass(teb + TEB_SELF, teb)
}

/// Populate a created worker's static TLS: the array lives in the free tail
/// of the thread slot right after the TEB, the TEB thread-local-storage
/// pointer answers it as `gs:0x58` requires, and every initial package image's
/// template becomes independent initialized storage whose slot the array
/// carries before the worker enters. Even without initial templates the array
/// is reserved so that a later runtime DLL can allocate static TLS on the
/// calling worker. The compiler-emitted access sequence —
/// index variable, `gs:0x58` array pointer, indexed slot — then reads the
/// worker's own copy exactly as it does on the initial thread.
fn prepare_worker_static_tls(
    memory: &mut GuestMemory,
    base: u64,
    templates: &[crate::module_tls::StaticTlsTemplate],
    allocations: &mut Vec<u64>,
) -> Result<(), MemoryError> {
    let teb = base + TEB_OFFSET;
    let array = teb + TEB_SIZE;
    allocations.push(memory.map_thread_region(
        array,
        crate::tls::TLS_ARRAY_SIZE,
        MemoryPermissions::READ_WRITE,
    )?);
    memory.write_u64_bypass(teb + crate::startup::TEB_TLS_POINTER, array)?;
    crate::module_tls::initialize_worker_static_tls(memory, array, templates, allocations)
}

impl ServicesState {
    /// Snapshot the TLS arrays of all other live guest threads while the
    /// scheduler is inside a single loader service. Suspended and blocked
    /// workers still own their arrays and must get the same module index.
    pub(super) fn other_static_tls_arrays(
        &self,
        caller_teb: u64,
        caller_array: u64,
        memory: &GuestMemory,
    ) -> Result<Vec<u64>, MemoryError> {
        let table = self.threads.lock().expect("guest thread table");
        let mut arrays = BTreeSet::from([caller_array]);
        for thread in table.threads.values() {
            let address = thread
                .teb
                .checked_add(crate::startup::TEB_TLS_POINTER)
                .ok_or(MemoryError::Overflow)?;
            let array = memory.read_u64(address)?;
            if thread.static_tls_array != Some(array) || array == 0 {
                return Err(MemoryError::UnmappedAddress(array));
            }
            if thread.teb == caller_teb {
                continue;
            }
            if !arrays.insert(array) {
                return Err(MemoryError::OverlappingRegion {
                    base: array,
                    size: crate::tls::TLS_ARRAY_SIZE as u64,
                });
            }
        }
        let mut previous_end = None;
        for &base in &arrays {
            if previous_end.is_some_and(|end| end > base) {
                return Err(MemoryError::OverlappingRegion {
                    base,
                    size: crate::tls::TLS_ARRAY_SIZE as u64,
                });
            }
            previous_end = Some(
                base.checked_add(crate::tls::TLS_ARRAY_SIZE as u64)
                    .ok_or(MemoryError::Overflow)?,
            );
        }
        arrays.remove(&caller_array);
        Ok(arrays.into_iter().collect())
    }

    pub(super) fn set_thread_module_catalog(&self, catalog: super::modules::ModuleCatalog) {
        self.threads
            .lock()
            .expect("guest thread table")
            .module_catalog = catalog;
    }

    /// Adopt the calling context as the main guest thread.
    pub(crate) fn attach_scheduler(
        &self,
        main: &CpuState,
        memory: &GuestMemory,
    ) -> Result<u32, ExitReason> {
        let mut table = self.threads.lock().expect("guest thread table");
        if self.hooks.attached.swap(true, Ordering::SeqCst) {
            return Err(ExitReason::ServiceAbiViolation);
        }
        let notification = match table.continued_notification.take() {
            Some((context, notification)) if context == *main => Some(notification),
            Some(_) => {
                // The caller replaced a budget-stopped continuation. Its
                // callback cannot resume without the published CPU context.
                if let Some(modules) = table.module_catalog.get() {
                    modules.end_thread_notification();
                }
                None
            }
            None => None,
        };
        // IDs are never reused, even by a later run.
        table.last_id = table.last_id.max(self.thread_id);
        table.threads.insert(
            self.thread_id,
            GuestThread {
                teb: main.gs_base,
                static_tls_array: main
                    .gs_base
                    .checked_add(crate::startup::TEB_TLS_POINTER)
                    .and_then(|address| memory.read_u64(address).ok())
                    .filter(|array| *array != 0),
                cpu: Some(main.clone()),
                run: RunState::Ready,
                suspend: 0,
                credit: None,
                object: Arc::new(Mutex::new(Waitable::Thread {
                    id: self.thread_id,
                    exit_code: None,
                })),
                slot: None,
                allocations: Vec::new(),
                exit: None,
                clean_exit: false,
                attach_cutoff: None,
                notification,
                fls_cleanup_started: false,
            },
        );
        table.queue.push_back(self.thread_id);
        if let Some((context, wait)) = table.continued.take()
            && context == *main
        {
            table.waits.insert(main.gs_base, wait);
        }
        Ok(self.thread_id)
    }

    /// Reclaim every created thread. The main thread keeps its per-thread state.
    /// `continues` is its context if the run stopped on its budget; its pending
    /// wait is then kept for that context.
    pub(crate) fn detach_scheduler(&self, memory: &mut GuestMemory, continues: Option<&CpuState>) {
        let workers: Vec<u32> = {
            let table = self.threads.lock().expect("guest thread table");
            let worker = |(&id, thread): (&u32, &GuestThread)| thread.slot.map(|_| id);
            table.threads.iter().filter_map(worker).collect()
        };
        for id in workers {
            self.end_thread(id, 0, memory);
        }
        let mut table = self.threads.lock().expect("guest thread table");
        if let Some(context) = continues {
            let wait = table.waits.remove(&context.gs_base);
            table.continued = wait.map(|wait| (context.clone(), wait));
        }
        table.continued_notification = continues.and_then(|context| {
            table
                .threads
                .get_mut(&self.thread_id)
                .and_then(|thread| thread.notification.take())
                .map(|notification| (context.clone(), notification))
        });
        if table.continued_notification.is_none()
            && let Some(modules) = table.module_catalog.get()
        {
            modules.end_thread_notification();
        }
        table.threads.clear();
        table.queue.clear();
        table.waits.clear();
        drop(table);
        self.hooks.switch.store(SWITCH_NONE, Ordering::SeqCst);
        self.hooks.attached.store(false, Ordering::SeqCst);
    }

    pub(crate) fn has_thread_fls_callbacks(&self, teb: u64) -> bool {
        self.synch
            .lock()
            .expect("guest synchronization state")
            .has_thread_fls_callbacks(teb)
    }

    fn start_thread_exit(
        self: &Arc<Self>,
        teb: u64,
        code: u32,
    ) -> Result<CallbackStart, ExitReason> {
        let id = {
            let mut table = self.threads.lock().expect("guest thread table");
            let id = table
                .id_of(teb)
                .ok_or(ExitReason::IllegalInstruction(0xFE))?;
            let thread = table.threads.get_mut(&id).expect("thread found above");
            // Cleanup belongs to workers and runs at most once per worker.
            if thread.notification.is_some() {
                return Err(ExitReason::ServiceAbiViolation);
            }
            if thread.slot.is_none() || thread.fls_cleanup_started {
                thread.exit = Some(code);
                thread.clean_exit = true;
                return Err(ExitReason::GuestThreadExited);
            }
            thread.fls_cleanup_started = true;
            id
        };
        let mut callbacks = self
            .synch
            .lock()
            .expect("guest synchronization state")
            .take_thread_fls_callbacks(teb)
            .into_iter();
        let Some((entry, value)) = callbacks.next() else {
            return Err(self.finish_thread_exit(id, code));
        };
        Ok(CallbackStart::Call {
            task: Box::new(FlsThreadExit {
                state: Arc::clone(self),
                id,
                code,
                callbacks,
            }),
            entry,
            args: [value, 0, 0, 0],
        })
    }

    fn finish_thread_exit(&self, id: u32, code: u32) -> ExitReason {
        let mut table = self.threads.lock().expect("guest thread table");
        let Some(thread) = table.threads.get_mut(&id) else {
            return ExitReason::IllegalInstruction(0xFE);
        };
        thread.exit = Some(code);
        thread.clean_exit = true;
        ExitReason::GuestThreadExited
    }

    /// All threads except the one performing process shutdown stop before DLL
    /// process-detach notifications. No thread-exit callbacks are scheduled.
    pub(crate) fn stop_other_process_threads(&self, teb: u64, code: u32, memory: &mut GuestMemory) {
        let others: Vec<_> = self
            .threads
            .lock()
            .expect("guest thread table")
            .threads
            .iter()
            .filter_map(|(&id, thread)| (thread.teb != teb).then_some(id))
            .collect();
        for id in others {
            self.end_thread(id, code, memory);
        }
    }

    /// Signal the shutdown caller after the final DLL detach. Its stack must
    /// stay mapped until the non-returning process service has left the
    /// dispatcher. The scheduler will reclaim the remaining thread state.
    pub(crate) fn signal_process_shutdown_caller(&self, teb: u64, code: u32) {
        let caller = {
            let table = self.threads.lock().expect("guest thread table");
            table
                .id_of(teb)
                .and_then(|id| table.threads.get(&id))
                .map(|thread| Arc::clone(&thread.object))
        };
        let Some(caller) = caller else {
            return;
        };
        if let Waitable::Thread { exit_code, .. } =
            &mut *caller.lock().expect("guest waitable state")
        {
            *exit_code = Some(code);
        }
    }

    /// Record a thread's exit code, signal its object and reclaim its state.
    pub(crate) fn end_thread(&self, id: u32, code: u32, memory: &mut GuestMemory) {
        let thread = {
            let mut table = self.threads.lock().expect("guest thread table");
            let Some(thread) = table.threads.remove(&id) else {
                return;
            };
            table.queue.retain(|&queued| queued != id);
            table.waits.remove(&thread.teb);
            if let Some(slot) = thread.slot {
                table.slots.remove(&slot);
            }
            thread
        };
        // Process shutdown may have signaled this object already, before
        // the caller left the dispatcher and the scheduler reclaimed it.
        if let Waitable::Thread { exit_code, .. } =
            &mut *thread.object.lock().expect("guest waitable state")
            && exit_code.is_none()
        {
            *exit_code = Some(code);
        }
        super::msvc_xnotify::drain_thread_exit(self, memory, id, thread.teb);
        self.abandon_mutexes(thread.teb);
        self.retire_thread_last_error(thread.teb);
        self.com().retire_thread(thread.teb);
        self.tokens208
            .lock()
            .expect("guest tokens")
            .retire(thread.teb);
        self.wasapi
            .lock()
            .expect("WASAPI state")
            .retire_thread(memory, thread.teb);
        self.synch
            .lock()
            .expect("guest synchronization state")
            .retire_thread(thread.teb);
        memory
            .callback_frames
            .retain(|&(teb, _), _| teb != thread.teb);
        // The initial thread's array is a fixed startup mapping, so its
        // runtime TLS must be released separately when that thread exits.
        // Merely detaching the scheduler on a budget stop does not end it.
        if thread.slot.is_none()
            && let Some(array) = thread.static_tls_array
        {
            memory.release_runtime_tls_array(array);
        }
        for base in thread.allocations {
            memory.release_thread_region(base);
        }
        self.hooks.signal();
    }

    /// A lock or one-time initialization other threads may wait for changed.
    pub(super) fn wake_blocked(&self) {
        let table = self.threads.lock().expect("guest thread table");
        // A registered wait counts, not only a Blocked run state: between a
        // service parking a thread (Pending::Section insert) and the
        // scheduler marking it Blocked, and for a wait restored by
        // attach_scheduler under a Ready run state, the waiter is already
        // in `waits` while still Ready. Checking run state alone would
        // skip the generation bump for a racing release and strand that
        // waiter on the scheduler's probe stagger instead of the next
        // generation-triggered retry.
        if !table.waits.is_empty() || table.threads.values().any(|t| t.run != RunState::Ready) {
            self.hooks.signal();
            self.hooks.bump_wake_generation();
        }
    }

    /// Clock value a timeout ends at, or `None` for an infinite one.
    pub(super) fn deadline(&self, milliseconds: u32) -> Option<u64> {
        (milliseconds != INFINITE).then(|| {
            self.clock
                .performance_count()
                .saturating_add(u64::from(milliseconds) * TICKS_PER_MILLI)
        })
    }

    /// Sleep only the calling guest thread. Zero gives up the rest of its turn.
    pub(super) fn sleep_thread(&self, teb: u64, milliseconds: u32) -> Result<u64, ExitReason> {
        let mut table = self.threads.lock().expect("guest thread table");
        if let Some(Pending::Sleep(deadline)) = table.waits.get(&teb) {
            if deadline.is_none_or(|deadline| self.clock.performance_count() < deadline) {
                return Err(ExitReason::GuestBlocked);
            }
            table.waits.remove(&teb);
            return Ok(0);
        }
        if milliseconds == 0 {
            self.hooks.yield_turn();
            return Ok(0);
        }
        table
            .waits
            .insert(teb, Pending::Sleep(self.deadline(milliseconds)));
        Err(ExitReason::GuestBlocked)
    }

    /// Wake the oldest thread asleep on a condition variable, or all of them. A
    /// sleep whose timeout has passed is over and takes no wake-up.
    pub(super) fn wake_condition(&self, variable: u64, all: bool) {
        let now = self.clock.performance_count();
        let mut table = self.threads.lock().expect("guest thread table");
        let mut asleep: Vec<(u64, u64)> = table
            .waits
            .iter()
            .filter_map(|(&teb, pending)| match pending {
                Pending::Condition(sleep)
                    if sleep.variable == variable
                        && sleep.phase == SleepPhase::Asleep
                        && sleep.deadline.is_none_or(|deadline| now < deadline) =>
                {
                    Some((sleep.ticket, teb))
                }
                _ => None,
            })
            .collect();
        asleep.sort_unstable();
        asleep.truncate(if all { asleep.len() } else { 1 });
        for (_, teb) in asleep {
            table.end_sleep(teb, SleepPhase::Woken);
            self.hooks.signal();
            self.hooks.bump_wake_generation();
        }
    }

    /// Mark the oldest eligible address waiter, or all eligible waiters.
    /// An expired or suspended waiter does not consume a wake.
    pub(crate) fn wake_address(&self, address: u64, all: bool) {
        let now = self.clock.performance_count();
        let mut table = self.threads.lock().expect("guest thread table");
        let table = &mut *table;
        let threads = &table.threads;
        let eligible = table.waits.iter_mut().filter_map(|(&teb, pending)| {
            let Pending::Address(wait) = pending else {
                return None;
            };
            (wait.address == address
                && !wait.woken
                && wait.deadline.is_none_or(|deadline| now < deadline)
                && threads
                    .values()
                    .any(|thread| thread.teb == teb && thread.suspend == 0))
            .then_some(wait)
        });
        if all {
            for wait in eligible {
                wait.woken = true;
                self.hooks.signal();
                self.hooks.bump_wake_generation();
            }
        } else if let Some(wait) = eligible.min_by_key(|wait| wait.ticket) {
            wait.woken = true;
            self.hooks.signal();
            self.hooks.bump_wake_generation();
        }
    }

    /// Poll completed D3D12 fence-event registrations and signal the Win32
    /// events that are ready. The scheduler calls this from its graphics
    /// pump so a thread waiting on a fence event wakes at pump time instead
    /// of only at its next service boundary.
    pub(crate) fn poll_ready_fence_events(&self) {
        super::events::poll_graphics_fence_events(self);
    }

    /// ID of the guest thread whose TEB is `teb`.
    pub(super) fn thread_id_of(&self, teb: u64) -> u32 {
        self.threads
            .lock()
            .expect("guest thread table")
            .id_of(teb)
            .unwrap_or(self.thread_id)
    }

    /// Whether the main thread can still be named by its ID.
    pub(super) fn main_thread_alive(&self) -> bool {
        let table = self.threads.lock().expect("guest thread table");
        !self.hooks.is_attached() || table.threads.contains_key(&self.thread_id)
    }

    /// Thread object for an ID, if that thread is alive and not the main thread.
    pub(super) fn worker_object(&self, id: u32) -> Option<Arc<Mutex<Waitable>>> {
        let table = self.threads.lock().expect("guest thread table");
        table
            .threads
            .get(&id)
            .filter(|thread| thread.slot.is_some())
            .map(|thread| Arc::clone(&thread.object))
    }

    /// Thread object of the calling worker, or `None` in the main thread.
    pub(super) fn current_worker(&self, teb: u64) -> Option<Arc<Mutex<Waitable>>> {
        let table = self.threads.lock().expect("guest thread table");
        let thread = table.threads.get(&table.id_of(teb)?)?;
        thread.slot.map(|_| Arc::clone(&thread.object))
    }

    pub(super) fn create_thread(
        &self,
        teb: u64,
        memory: &mut GuestMemory,
        request: &ThreadRequest,
    ) -> Result<u64, ExitReason> {
        if self.process_shutdown_started() {
            return self.fail(teb, ERROR_ACCESS_DENIED, 0);
        }
        if request.id_output != 0 && memory.check_write(request.id_output, 4).is_err() {
            return self.fail(teb, ERROR_NOACCESS, 0);
        }
        // Without the reservation flag the size is an initial commitment, and
        // the reservation is at least the default.
        let stack = if request.stack == 0 || !request.reservation {
            request.stack.max(DEFAULT_STACK)
        } else {
            request.stack
        };
        let Some(stack) = stack
            .checked_next_multiple_of(ALLOCATION_GRANULARITY)
            .filter(|&size| size <= MAX_STACK)
        else {
            return self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        let mut objects = self.objects.lock().expect("guest object state");
        let mut table = self.threads.lock().expect("guest thread table");
        let handle = objects.next_handle();
        let id = table.last_id.checked_add(4);
        // The cap refusal is logged (sampled) so cap starvation is
        // distinguishable from the handle/ID exhaustion below.
        if table.threads.len() >= MAX_THREADS {
            note_thread_cap_refusal(table.threads.len(), teb);
            return self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        let (Some(handle), Some(id)) = (handle, id) else {
            return self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        // A slot the guest has mapped something into is skipped.
        let tls_templates = self.static_tls_templates();
        let mut prepared = None;
        for slot in (0..2 * MAX_THREADS as u64).filter(|slot| !table.slots.contains(slot)) {
            let base = THREAD_AREA + slot * THREAD_STRIDE;
            let mut allocations = Vec::new();
            // The start routine is entered as if called: RSP is 8 modulo 16,
            // and above it are the return address and a 32-byte home area.
            let rsp = base + PAGE_SIZE + stack - 40;
            let mapped = map_thread(memory, base, stack, &mut allocations)
                .and_then(|()| memory.write_u64(rsp, THREAD_RETURN))
                .and_then(|()| {
                    prepare_worker_static_tls(memory, base, &tls_templates, &mut allocations)
                });
            if mapped.is_ok() {
                prepared = Some((slot, base, rsp, allocations));
                break;
            }
            for base in allocations {
                memory.release_thread_region(base);
            }
            if !matches!(mapped, Err(MemoryError::OverlappingRegion { .. })) {
                break;
            }
        }
        let Some((slot, base, rsp, allocations)) = prepared else {
            return self.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        };
        if request.id_output != 0 {
            memory
                .write_u32(request.id_output, id)
                .map_err(ExitReason::MemoryFault)?;
        }
        let mut cpu = CpuState::new(request.start, rsp);
        cpu.gs_base = base + TEB_OFFSET;
        cpu.set(Register::Rcx, request.parameter);
        let object = Arc::new(Mutex::new(Waitable::Thread {
            id,
            exit_code: None,
        }));
        objects.insert_handle(
            handle,
            GuestObject::Waitable {
                state: Arc::clone(&object),
                access: THREAD_ALL_ACCESS,
            },
        );
        table.slots.insert(slot);
        table.last_id = id;
        // Do not freeze the thread-attach snapshot at creation. The
        // scheduler consumes this cutoff at the worker's first slice, and
        // a suspended or simply unscheduled worker may start only after a
        // runtime `LoadLibrary` (for example a beside-executable DLL)
        // completed meanwhile. Windows takes the snapshot when the thread
        // initializes (`RtlUserThreadStart`), and the reference loader
        // likewise notifies after its suspend gate; both include modules
        // loaded in between. Their static TLS is already replicated into
        // this worker's array by the load preparation
        // (`other_static_tls_arrays`), so delivering their attach
        // callbacks is safe. `u64::MAX` is the all-ready-modules cutoff.
        let attach_cutoff = Some(u64::MAX);
        table.threads.insert(
            id,
            GuestThread {
                teb: base + TEB_OFFSET,
                static_tls_array: Some(base + TEB_OFFSET + TEB_SIZE),
                cpu: Some(cpu),
                run: RunState::Ready,
                suspend: u32::from(request.suspended),
                credit: None,
                object,
                slot: Some(slot),
                allocations,
                exit: None,
                clean_exit: false,
                attach_cutoff,
                notification: None,
                fls_cleanup_started: false,
            },
        );
        table.queue.push_back(id);
        Ok(handle)
    }

    /// Thread object and granted rights behind a handle.
    /// Close a thread object handle the way CloseHandle does, refusing any
    /// other object kind so file locks and pipe state are never corrupted
    /// through this narrower path.
    pub(crate) fn close_thread_waitable(&self, handle: u64) -> bool {
        let mut objects = self.objects.lock().expect("guest object state");
        let is_thread = matches!(
            objects.handles.get(&handle),
            Some(GuestObject::Waitable { state, .. })
                if matches!(
                    *state.lock().expect("guest waitable state"),
                    Waitable::Thread { .. }
                )
        );
        if is_thread {
            objects.handles.remove(&handle);
        }
        is_thread
    }

    pub(super) fn thread_handle(
        &self,
        teb: u64,
        handle: u64,
    ) -> Result<(Arc<Mutex<Waitable>>, u32), u32> {
        if handle == CURRENT_THREAD {
            let mut table = self.threads.lock().expect("guest thread table");
            let id = table.id_of(teb).ok_or(ERROR_INVALID_HANDLE)?;
            let thread = table.threads.get_mut(&id).ok_or(ERROR_INVALID_HANDLE)?;
            return Ok((Arc::clone(&thread.object), THREAD_ALL_ACCESS));
        }
        let objects = self.objects.lock().expect("guest object state");
        match objects.handles.get(&handle) {
            Some(GuestObject::Waitable { state, access })
                if matches!(
                    *state.lock().expect("guest waitable state"),
                    Waitable::Thread { .. }
                ) =>
            {
                Ok((Arc::clone(state), *access))
            }
            // Handles to the main thread from OpenThread name no object.
            Some(GuestObject::Thread(_)) => Err(ERROR_NOT_SUPPORTED),
            _ => Err(ERROR_INVALID_HANDLE),
        }
    }

    /// Rights granted by any handle that names a thread, the main thread too.
    fn thread_rights(&self, handle: u64) -> Result<u32, u32> {
        if handle == CURRENT_THREAD {
            return Ok(THREAD_ALL_ACCESS);
        }
        let objects = self.objects.lock().expect("guest object state");
        match objects.handles.get(&handle) {
            Some(GuestObject::Waitable { state, access })
                if matches!(
                    *state.lock().expect("guest waitable state"),
                    Waitable::Thread { .. }
                ) =>
            {
                Ok(*access)
            }
            Some(GuestObject::Thread(access)) => Ok(*access),
            _ => Err(ERROR_INVALID_HANDLE),
        }
    }

    /// Processors of group 0 the guest is shown. Every thread may run on all of
    /// them, and no other affinity is modelled.
    fn processor_mask(&self) -> u64 {
        let processors = self.guest_profile.processors.clamp(1, 64);
        u64::MAX >> (64 - processors)
    }

    fn group_affinity(&self) -> [u8; GROUP_AFFINITY_SIZE] {
        let mut affinity = [0; GROUP_AFFINITY_SIZE];
        affinity[..8].copy_from_slice(&self.processor_mask().to_le_bytes());
        affinity
    }

    fn get_group_affinity(
        &self,
        teb: u64,
        handle: u64,
        output: u64,
        memory: &mut GuestMemory,
    ) -> Result<u64, ExitReason> {
        let access = match self.thread_rights(handle) {
            Ok(access) => access,
            Err(error) => return self.fail(teb, error, 0),
        };
        if access & THREAD_QUERY_RIGHTS == 0 {
            return self.fail(teb, ERROR_ACCESS_DENIED, 0);
        }
        if memory.write_bytes(output, &self.group_affinity()).is_err() {
            return self.fail(teb, ERROR_NOACCESS, 0);
        }
        Ok(1)
    }

    fn set_group_affinity(
        &self,
        teb: u64,
        handle: u64,
        requested: u64,
        previous: u64,
        memory: &mut GuestMemory,
    ) -> Result<u64, ExitReason> {
        let access = match self.thread_rights(handle) {
            Ok(access) => access,
            Err(error) => return self.fail(teb, error, 0),
        };
        let needed = THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION;
        if access & needed != needed {
            return self.fail(teb, ERROR_ACCESS_DENIED, 0);
        }
        let mut affinity = [0; GROUP_AFFINITY_SIZE];
        if memory.read_bytes(requested, &mut affinity).is_err() {
            return self.fail(teb, ERROR_NOACCESS, 0);
        }
        let mask = u64::from_le_bytes(affinity[..8].try_into().expect("eight bytes"));
        // One group exists. The mask must name processors of it, and the
        // reserved words must be zero.
        let group_valid = affinity[8..].iter().all(|&byte| byte == 0);
        if !group_valid || mask == 0 || mask & !self.processor_mask() != 0 {
            return self.fail(teb, ERROR_INVALID_PARAMETER, 0);
        }
        // Restricting a thread to fewer processors has no meaning when guest
        // threads take turns on one host thread, so it is refused, not ignored.
        if mask != self.processor_mask() {
            return self.fail(teb, ERROR_NOT_SUPPORTED, 0);
        }
        if previous != 0
            && memory
                .write_bytes(previous, &self.group_affinity())
                .is_err()
        {
            return self.fail(teb, ERROR_NOACCESS, 0);
        }
        Ok(1)
    }

    /// Change another thread's suspend count and return the previous one.
    fn change_suspend(&self, teb: u64, handle: u64, resume: bool) -> Result<u64, ExitReason> {
        const FAILED: u64 = u32::MAX as u64;
        let (object, access) = match self.thread_handle(teb, handle) {
            Ok(found) => found,
            Err(error) => return self.fail(teb, error, FAILED),
        };
        if access & THREAD_SUSPEND_RESUME == 0 {
            return self.fail(teb, ERROR_ACCESS_DENIED, FAILED);
        }
        let mut table = self.threads.lock().expect("guest thread table");
        let Some(thread) = table.by_object(&object) else {
            return self.fail(teb, ERROR_ACCESS_DENIED, FAILED); // terminated
        };
        let previous = thread.suspend;
        if resume {
            thread.suspend = previous.saturating_sub(1);
        } else if previous >= MAX_SUSPEND {
            return self.fail(teb, ERROR_SIGNAL_REFUSED, FAILED);
        } else {
            thread.suspend = previous + 1;
        }
        drop(table);
        self.hooks.signal();
        Ok(u64::from(previous))
    }

    fn terminate(
        &self,
        teb: u64,
        handle: u64,
        code: u32,
        memory: &mut GuestMemory,
    ) -> Result<u64, ExitReason> {
        let (object, access) = match self.thread_handle(teb, handle) {
            Ok(found) => found,
            Err(error) => return self.fail(teb, error, 0),
        };
        if access & THREAD_TERMINATE == 0 {
            return self.fail(teb, ERROR_ACCESS_DENIED, 0);
        }
        let mut table = self.threads.lock().expect("guest thread table");
        let Some(id) = table
            .threads
            .iter()
            .find(|(_, thread)| Arc::ptr_eq(&thread.object, &object))
            .map(|(&id, _)| id)
        else {
            return self.fail(teb, ERROR_ACCESS_DENIED, 0); // already terminated
        };
        let thread = table.threads.get_mut(&id).expect("thread found above");
        if thread.teb == teb {
            thread.exit = Some(code);
            return Err(ExitReason::GuestThreadExited);
        }
        drop(table);
        self.end_thread(id, code, memory);
        Ok(1)
    }
}

// ---- typed thread-query services, one per catalog handler ----

/// GetProcessIdOfThread answers the owning process exactly as documented:
/// the one process of the machine, behind the query rights of the handle.
pub(super) fn get_process_id_of_thread_typed(
    state: &ServicesState,
    teb: u64,
    handle: u64,
) -> Result<u64, ExitReason> {
    match state.thread_rights(handle) {
        Ok(access) if access & THREAD_QUERY_RIGHTS != 0 => Ok(u64::from(state.process_id)),
        Ok(_) => state.fail(teb, ERROR_ACCESS_DENIED, 0),
        Err(error) => state.fail(teb, error, 0),
    }
}

/// GetCurrentThreadStackLimits answers the bounds of the calling thread's
/// stack from its TEB exactly as documented: the high limit is StackBase
/// and the low limit is the bottom of the mapped stack, which is also the
/// reservation because stacks are committed whole.
pub(super) fn get_current_thread_stack_limits_typed(
    memory: &mut GuestMemory,
    teb: u64,
    low_out: u64,
    high_out: u64,
) -> Result<u64, ExitReason> {
    let high = memory
        .read_u64_bypass(teb + TEB_STACK_BASE)
        .map_err(ExitReason::MemoryFault)?;
    let low = memory
        .read_u64_bypass(teb + TEB_STACK_LIMIT)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(low_out, low)
        .and_then(|()| memory.write_u64(high_out, high))
        .map_err(ExitReason::MemoryFault)?;
    Ok(0)
}

/// GetThreadGroupAffinity answers the one group's mask exactly as
/// documented: every thread may run on all the processors the guest is
/// shown, and no other affinity is modelled.
pub(super) fn get_thread_group_affinity_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    state.get_group_affinity(teb, handle, output, memory)
}

/// SetThreadGroupAffinity validates the one group exactly as documented:
/// restricting a thread to fewer processors has no meaning when guest
/// threads take turns on one host thread, so it is refused, not ignored.
pub(super) fn set_thread_group_affinity_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    teb: u64,
    handle: u64,
    requested: u64,
    previous: u64,
) -> Result<u64, ExitReason> {
    state.set_group_affinity(teb, handle, requested, previous, memory)
}

/// SwitchToThread yields the turn when another thread is ready and not
/// suspended, and answers whether such a thread exists.
pub(super) fn switch_to_thread_typed(state: &ServicesState, teb: u64) -> Result<u64, ExitReason> {
    let table = state.threads.lock().expect("guest thread table");
    let current = table.id_of(teb);
    let other = table.threads.iter().any(|(&id, thread)| {
        Some(id) != current && thread.run == RunState::Ready && thread.suspend == 0
    });
    drop(table);
    if other {
        state.hooks.yield_turn();
    }
    Ok(u64::from(other))
}

pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let s = Arc::clone(state);
    registry.register(KERNEL32, "CreateThread", move |args, cpu, memory| {
        let arg = |index| args.get(index, memory).map_err(ExitReason::MemoryFault);
        let attributes = arg(0)?;
        let flags = arg(4)? as u32;
        let request = ThreadRequest {
            stack: arg(1)?,
            start: arg(2)?,
            parameter: arg(3)?,
            suspended: flags & CREATE_SUSPENDED != 0,
            reservation: flags & STACK_SIZE_PARAM_IS_A_RESERVATION != 0,
            id_output: arg(5)?,
        };
        if !s.hooks.is_attached() || attributes != 0 {
            return s.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
        }
        if flags & !(CREATE_SUSPENDED | STACK_SIZE_PARAM_IS_A_RESERVATION) != 0 {
            return s.fail(cpu.gs_base, ERROR_INVALID_PARAMETER, 0);
        }
        s.create_thread(cpu.gs_base, memory, &request)
    });

    let s = Arc::clone(state);
    registry.register_callback_task(
        KERNEL32,
        "ExitThread",
        ServiceStatus::Partial,
        move |args, teb, _, _| s.start_thread_exit(teb, args.rcx as u32),
    );

    let s = Arc::clone(state);
    registry.register(KERNEL32, "TerminateThread", move |args, cpu, memory| {
        s.terminate(cpu.gs_base, args.rcx, args.rdx as u32, memory)
    });

    let s = Arc::clone(state);
    registry.register(KERNEL32, "GetExitCodeThread", move |args, cpu, memory| {
        let (object, access) = match s.thread_handle(cpu.gs_base, args.rcx) {
            Ok(found) => found,
            Err(error) => return s.fail(cpu.gs_base, error, 0),
        };
        if access & THREAD_QUERY_RIGHTS == 0 {
            return s.fail(cpu.gs_base, ERROR_ACCESS_DENIED, 0);
        }
        let code = match &*object.lock().expect("guest waitable state") {
            Waitable::Thread { exit_code, .. } => exit_code.unwrap_or(STILL_ACTIVE),
            _ => return s.fail(cpu.gs_base, ERROR_INVALID_HANDLE, 0),
        };
        if memory.write_u32(args.rdx, code).is_err() {
            return s.fail(cpu.gs_base, ERROR_NOACCESS, 0);
        }
        Ok(1)
    });

    for (symbol, resume) in [("SuspendThread", false), ("ResumeThread", true)] {
        let s = Arc::clone(state);
        registry.register(KERNEL32, symbol, move |args, cpu, _| {
            s.change_suspend(cpu.gs_base, args.rcx, resume)
        });
    }

    for symbol in [
        "CreateThread",
        "ExitThread",
        "TerminateThread",
        "GetExitCodeThread",
        "SuspendThread",
        "ResumeThread",
    ] {
        registry.alias(PROCESS_THREADS_V1, KERNEL32, symbol);
        registry.set_status(KERNEL32, symbol, ServiceStatus::Partial);
    }
    const _: () = assert!(THREAD_ALL_ACCESS & SYNCHRONIZE != 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_caller_stays_mapped_until_scheduler_reclaims_it() {
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        let handle = state
            .create_thread(
                main.gs_base,
                &mut memory,
                &ThreadRequest {
                    stack: 0,
                    start: 0x1000,
                    parameter: 0,
                    suspended: false,
                    reservation: false,
                    id_output: 0,
                },
            )
            .unwrap();
        assert_ne!(handle, 0);
        let (teb, rsp, caller) = {
            let table = state.threads.lock().unwrap();
            let (_, worker) = table
                .threads
                .iter()
                .find(|(id, _)| **id != main_id)
                .unwrap();
            (
                worker.teb,
                worker.cpu.as_ref().unwrap().get(Register::Rsp),
                Arc::clone(&worker.object),
            )
        };
        assert!(matches!(
            *caller.lock().unwrap(),
            Waitable::Thread {
                exit_code: None,
                ..
            }
        ));
        state.stop_other_process_threads(teb, 37, &mut memory);
        state.signal_process_shutdown_caller(teb, 37);
        assert!(matches!(
            *caller.lock().unwrap(),
            Waitable::Thread {
                exit_code: Some(37),
                ..
            }
        ));
        assert_eq!(memory.read_u64(rsp), Ok(THREAD_RETURN));
        state.detach_scheduler(&mut memory, None);
        assert!(memory.read_u64(rsp).is_err());
        assert!(matches!(
            *caller.lock().unwrap(),
            Waitable::Thread {
                exit_code: Some(37),
                ..
            }
        ));
    }

    #[test]
    fn thread_cap_refusal_is_counted_and_sampled() {
        // Sampling predicate: first 200 refusals log, then every 1,000th.
        assert!(thread_cap_log_due(1));
        assert!(thread_cap_log_due(200));
        assert!(!thread_cap_log_due(201));
        assert!(!thread_cap_log_due(999));
        assert!(thread_cap_log_due(1_000));
        assert!(!thread_cap_log_due(1_001));
        assert!(thread_cap_log_due(2_000));

        // At the cap, CreateThread refuses with ERROR_NOT_ENOUGH_MEMORY
        // (and records the refusal) instead of silently failing.
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        state.attach_scheduler(&main, &memory).unwrap();
        {
            // Pad the table to the cap with inert entries (no slots or
            // allocations: the refusal happens before any mapping).
            let mut table = state.threads.lock().unwrap();
            for index in 0..(MAX_THREADS - 1) {
                let id = 1_000 + index as u32;
                table.threads.insert(
                    id,
                    GuestThread {
                        teb: 0xF000 + index as u64 * 0x1000,
                        static_tls_array: None,
                        cpu: None,
                        run: RunState::Ready,
                        suspend: 0,
                        credit: None,
                        object: Arc::new(Mutex::new(Waitable::Thread {
                            id,
                            exit_code: None,
                        })),
                        slot: None,
                        allocations: Vec::new(),
                        exit: None,
                        clean_exit: false,
                        attach_cutoff: None,
                        notification: None,
                        fls_cleanup_started: false,
                    },
                );
            }
            assert_eq!(table.threads.len(), MAX_THREADS);
        }
        let request = ThreadRequest {
            stack: 0,
            start: 0x1000,
            parameter: 0,
            suspended: false,
            reservation: false,
            id_output: 0,
        };
        assert_eq!(
            state
                .create_thread(main.gs_base, &mut memory, &request)
                .unwrap(),
            0
        );
        assert_eq!(state.last_error(main.gs_base), ERROR_NOT_ENOUGH_MEMORY);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn suspended_worker_receives_attach_for_dll_loaded_after_creation() {
        use crate::services::modules::{DetachInit, DynamicModuleRegistration};
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        crate::register_standard_services(&mut registry, Arc::clone(&state));
        let catalog = registry.module_catalog.clone();
        let registration = |name: &str, base: u64| DynamicModuleRegistration {
            name: name.into(),
            base,
            size: 0x1000,
            exports: None,
            detach: Some(DetachInit {
                tls_callbacks: vec![base + 0x10],
                dll_main: base + 0x100,
            }),
            batch_members: Vec::new(),
        };
        const EARLY: u64 = 0x1_8000_0000;
        const LATE: u64 = 0x1_8001_0000;
        catalog
            .register_dynamic_module(registration("early.dll", EARLY))
            .unwrap();
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        state.attach_scheduler(&main, &memory).unwrap();
        let handle = state
            .create_thread(
                main.gs_base,
                &mut memory,
                &ThreadRequest {
                    stack: 0,
                    start: 0x1000,
                    parameter: 0,
                    suspended: true,
                    reservation: false,
                    id_output: 0,
                },
            )
            .unwrap();
        // A runtime load completes after creation but before the suspended
        // worker's first slice (the scheduler takes the cutoff only then).
        catalog
            .register_dynamic_module(registration("late.dll", LATE))
            .unwrap();
        let (cutoff, suspend) = {
            let table = state.threads.lock().unwrap();
            let thread = table
                .threads
                .values()
                .find(|thread| thread.slot.is_some())
                .expect("worker created");
            (thread.attach_cutoff, thread.suspend)
        };
        assert_eq!(suspend, 1);
        assert_eq!(cutoff, Some(u64::MAX));
        let modules = catalog.get().expect("catalog installed");
        let calls = modules.begin_thread_notification(cutoff).unwrap();
        let entries: Vec<u64> = calls.iter().map(|call| call.entry).collect();
        assert!(
            entries.contains(&(EARLY + 0x100))
                && entries.contains(&(LATE + 0x10))
                && entries.contains(&(LATE + 0x100)),
            "thread-attach fan-out missing a ready module: {entries:x?}"
        );
        assert!(calls.iter().all(|call| call.args[1] == 2));
        modules.end_thread_notification();
        // `CREATE_SUSPENDED` counting: one resume reports the previous
        // count 1 and brings the worker to 0; the next reports 0.
        assert_eq!(state.change_suspend(main.gs_base, handle, true).unwrap(), 1);
        assert_eq!(state.change_suspend(main.gs_base, handle, true).unwrap(), 0);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn event_wait_probe_snapshot_distinguishes_shapes() {
        // Codex §5A: single-object INFINITE waits get a conclusive
        // Ready/NotReady; contended locks are TemporarilyUnavailable;
        // every other shape is NotApplicable. Nothing is consumed.
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let id = state.attach_scheduler(&main, &memory).unwrap();
        let teb = main.gs_base;
        let event = Arc::new(Mutex::new(Waitable::Event {
            manual_reset: false,
            signaled: false,
            pulse_epoch: 0,
        }));
        let park =
            |state: &ServicesState, objects: Vec<Arc<Mutex<Waitable>>>, deadline: Option<u64>| {
                let epochs = vec![0; objects.len()];
                state.threads.lock().unwrap().waits.insert(
                    teb,
                    Pending::Objects(PendingWait {
                        objects,
                        pulse_epochs: epochs,
                        all: false,
                        deadline,
                    }),
                );
            };
        let probe = |state: &ServicesState| {
            state
                .threads
                .lock()
                .unwrap()
                .event_wait_probe_snapshot(id, 0)
        };
        // No wait registered yet.
        assert_eq!(probe(&state), EventWaitProbe::NotApplicable);
        // INFINITE single-object park, not signaled.
        park(&state, vec![Arc::clone(&event)], None);
        assert_eq!(probe(&state), EventWaitProbe::NotReady);
        // Signaled: Ready, and the probe consumed nothing.
        if let Waitable::Event { signaled, .. } = &mut *event.lock().unwrap() {
            *signaled = true;
        }
        assert_eq!(probe(&state), EventWaitProbe::Ready);
        assert!(event.lock().unwrap().is_ready(teb));
        // A pulse past the park snapshot also reads Ready.
        if let Waitable::Event {
            signaled,
            pulse_epoch,
            ..
        } = &mut *event.lock().unwrap()
        {
            *signaled = false;
            *pulse_epoch = 1;
        }
        assert_eq!(probe(&state), EventWaitProbe::Ready);
        // Contended object lock: unknown, never conclusive not-ready.
        let _guard = event.lock().unwrap();
        assert_eq!(probe(&state), EventWaitProbe::TemporarilyUnavailable);
        drop(_guard);
        // Finite deadlines (live or expired) are out of scope.
        park(&state, vec![Arc::clone(&event)], Some(1_000));
        assert_eq!(probe(&state), EventWaitProbe::NotApplicable);
        park(&state, vec![Arc::clone(&event)], Some(1));
        assert_eq!(
            state
                .threads
                .lock()
                .unwrap()
                .event_wait_probe_snapshot(id, 2),
            EventWaitProbe::NotApplicable
        );
        // Multi-object waits are out of scope.
        park(&state, vec![Arc::clone(&event), Arc::clone(&event)], None);
        assert_eq!(probe(&state), EventWaitProbe::NotApplicable);
        // Unknown thread.
        assert_eq!(
            state
                .threads
                .lock()
                .unwrap()
                .event_wait_probe_snapshot(999_999, 0),
            EventWaitProbe::NotApplicable
        );
        state.detach_scheduler(&mut memory, None);
    }
}

#[cfg(test)]
mod phoenix_cix_tests {
    use super::*;

    #[test]
    fn cix_only_defers_unexpired_finite_sleeps() {
        let wait = Pending::Sleep(Some(10_000));
        assert!(cix_sleep_not_due(Some(&wait), 0));
        assert!(cix_sleep_not_due(Some(&wait), 9_999));
        assert!(!cix_sleep_not_due(Some(&wait), 10_000));
        assert!(!cix_sleep_not_due(Some(&wait), 10_001));
        assert!(!cix_sleep_not_due(None, 0));
        assert!(!cix_sleep_not_due(Some(&Pending::Sleep(None)), 0));
        assert!(!cix_sleep_not_due(
            Some(&Pending::Address(AddressWait {
                address: 0x1000,
                deadline: Some(10_000),
                ticket: 1,
                woken: false,
                compare: [0; 8],
                size: 8,
            })),
            0
        ));
    }

    #[test]
    fn cix_sleep_resumes_at_unchanged_clock_deadline() {
        let clock = Arc::new(super::super::MockClock::new(0));
        let state = ServicesState::new(clock.clone());
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let id = state.attach_scheduler(&main, &memory).unwrap();
        assert_eq!(
            state.sleep_thread(main.gs_base, 1000),
            Err(ExitReason::GuestBlocked)
        );
        {
            let mut table = state.threads.lock().unwrap();
            table.threads.get_mut(&id).unwrap().run = RunState::Blocked(1);
            assert!(table.cix_defer_sleep(id, 0));
            assert_eq!(table.next_deadline(), Some(1000 * TICKS_PER_MILLI));
            assert!(!table.cix_defer_sleep(id, 1000 * TICKS_PER_MILLI));
        }
        clock.advance(999 * TICKS_PER_MILLI);
        assert_eq!(
            state.sleep_thread(main.gs_base, 1000),
            Err(ExitReason::GuestBlocked)
        );
        clock.advance(TICKS_PER_MILLI);
        assert_eq!(state.sleep_thread(main.gs_base, 1000), Ok(0));
        assert!(
            !state
                .threads
                .lock()
                .unwrap()
                .cix_defer_sleep(id, 1000 * TICKS_PER_MILLI)
        );
        state.detach_scheduler(&mut memory, None);
    }
}
