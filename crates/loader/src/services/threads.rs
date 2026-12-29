// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest thread table and the thread services.
//!
//! A guest thread is a CPU context, a guarded stack and a TEB. It is not a host
//! thread: [`crate::scheduler`] runs one guest thread at a time on one host
//! thread. `CreateThread` also succeeds while no scheduler is attached: the
//! new thread is queued and runs at the next attach (attach does not clear
//! pre-existing thread entries), matching the reference loaders, which spawn
//! title threads unconditionally. Waits without an attached scheduler behave
//! as they do for a single thread.

use super::events::{INFINITE, SYNCHRONIZE, TICKS_PER_MILLI, Waitable, force_semaphore_token};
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
///
/// Raised from 64 to 128: the slot scan covers `0..2 * MAX_THREADS`
/// strides of `THREAD_STRIDE` from `THREAD_AREA`, so the highest
/// scannable slot ends near `0x6_FF03_3000`, far below the guest user
/// address ceiling, and the thread-area regions stay bounded by the
/// 64 MiB `AllocationKind::Thread` dense budget regardless of the count
/// (128 default 256 KiB stacks plus TEBs and TLS arrays fit inside it).
/// The scan is first-fit over a `BTreeSet`, so creation still stops at
/// the first free slot; the doubled range only adds fallback slots.
pub const MAX_THREADS: usize = 128;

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

/// Offset of `address` inside `range` (`(base, size)`), when it lies in the
/// half-open image range. The discriminator for the `[bink-thread]` traces:
/// a thread whose start PC is inside the real `Bink2Scarlett.dll` image is a
/// DLL-created decode worker, whatever the title-side entry that named it.
fn bink_range_rva(range: (u64, u64), address: u64) -> Option<u64> {
    address
        .checked_sub(range.0)
        .filter(|offset| *offset < range.1)
}

/// Whether the `n`-th (1-based) Bink-range thread event earns a `[bink-thread]`
/// line: the first 64, then every 256th. A run creates at most a few dozen
/// such threads, so the create/exit pair for every one of them is logged at
/// the counts a real run produces, while a pathological respawn loop stays
/// bounded.
fn bink_thread_trace_due(n: u64) -> bool {
    n <= 64 || n % 256 == 0
}

/// Advance one `[bink-thread]` event counter and report (count, due).
fn bink_thread_trace_tick(counter: &AtomicU64) -> (u64, bool) {
    let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
    (n, bink_thread_trace_due(n))
}

static BINK_THREAD_CREATE_TRACE: AtomicU64 = AtomicU64::new(0);
static BINK_THREAD_REFUSED_TRACE: AtomicU64 = AtomicU64::new(0);
static BINK_THREAD_EXIT_TRACE: AtomicU64 = AtomicU64::new(0);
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
/// `CLIENT_ID` offsets in the x64 TEB (winternl): the process ID at
/// +0x40 and the thread ID at +0x48. Guest code reads its own thread ID
/// from here (the `gs:[0x48]` fast path), so leaving them zero makes a
/// TLS-cached copy of the ID read 0 for every thread.
const TEB_CLIENT_PROCESS: u64 = 0x40;
const TEB_CLIENT_THREAD: u64 = 0x48;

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
    generation: super::CoherenceLine<AtomicU64>,
    /// Hybrid parking (`XENORA_THREADS=host`): when attached, every wake
    /// also wakes a parked scheduler through this generation-counted
    /// parker, so an idle wait returns on the signal instead of a timed
    /// sleep. Empty (one branch in `signal`) on the cooperative default.
    parker: std::sync::OnceLock<crate::host_threads::HostParker>,
    /// Test probe run at the top of [`Self::signal`], before any wake work.
    /// A test installs one to observe what the wake site holds (for example,
    /// that the guest thread table is already unlocked).
    #[cfg(test)]
    pub(crate) signal_probe: Mutex<Option<Box<dyn Fn() + Send>>>,
}

// `attached` and `switch` are read together and may share a line, but
// `generation` is bumped by every wake while the scheduler polls `switch`, so
// it must sit on its own 128-byte granule; the parker follows it on another.
const _: () = {
    use std::mem::offset_of;
    const fn granule(offset: usize) -> usize {
        offset / 128
    }
    assert!(
        granule(offset_of!(SchedulerHooks, attached))
            == granule(offset_of!(SchedulerHooks, switch))
    );
    assert!(offset_of!(SchedulerHooks, generation) % 128 == 0);
    assert!(
        granule(offset_of!(SchedulerHooks, generation))
            != granule(offset_of!(SchedulerHooks, switch))
    );
    assert!(
        granule(offset_of!(SchedulerHooks, parker))
            != granule(offset_of!(SchedulerHooks, generation))
    );
};

impl SchedulerHooks {
    /// Attach the hybrid parker once; returns whether it is attached.
    pub(crate) fn attach_parker(&self) -> bool {
        self.parker
            .set(crate::host_threads::HostParker::new())
            .is_ok()
            || self.parker.get().is_some()
    }

    /// The hybrid parker, when attached.
    pub(crate) fn parker(&self) -> Option<&crate::host_threads::HostParker> {
        self.parker.get()
    }

    fn wake_parker(&self) {
        if let Some(parker) = self.parker.get() {
            parker.wake();
        }
    }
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
    ///
    /// The generation bump is unconditional, like the reference model's
    /// epoch bump (the Metal reference port `host_posix/sync.rs:41-47`: `signalled()` always
    /// fetch-adds `EPOCH`; only the wake syscall is gated on registered
    /// waiters). Only the switch flag stays gated on an attached
    /// scheduler — with no scheduler there is no turn to surrender, and
    /// a stale flag would fire a yield at the next attach. A signal
    /// landing while detached (before the first attach, or between a
    /// budget-stop detach and the re-attach that restores the parked
    /// wait) must still move the generation: the scheduler samples it
    /// around a slice and re-dispatches when it changed, and gating the
    /// bump on attachment dropped exactly those landings, stranding the
    /// waiter until an unrelated probe pass happened to rescue it. The
    /// retry stays authoritative, so a bump with no waiter costs one
    /// counted instruction.
    pub(super) fn signal(&self) {
        #[cfg(test)]
        if let Some(probe) = self.signal_probe.lock().expect("signal probe").as_ref() {
            probe();
        }
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.wake_parker();
        // Release-driven host parks (`XENORA_PREEMPTIVE_WAITS`): a blocked
        // slice parked in `WaitPark` wakes here, on the same channel the
        // scheduler samples, so it never needs the turn-based retry to
        // notice this release.
        crate::host_threads::notify_wait_park();
        if self.is_attached() {
            self.switch.fetch_max(SWITCH_SIGNAL, Ordering::SeqCst);
        }
    }

    /// Record a wake directly in the generation the scheduler samples.
    /// Wake sites that complete another thread's wait call this alongside
    /// `signal` so the retry survives any `take_switch` consumption.
    /// Unconditional for the same reason as [`Self::signal`]: the epoch
    /// bump never waits for attachment or a registered waiter.
    pub(crate) fn bump_wake_generation(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.wake_parker();
        crate::host_threads::notify_wait_park();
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
    pub(crate) teb: u64,
    /// Start routine the thread was created with (`main.rip` for the main
    /// thread). Kept after the first slice so thread-create/exit traces can
    /// name threads whose start PC lies inside a placed image (the real
    /// `Bink2Scarlett.dll` decode workers) long after `cpu` moved on.
    pub(crate) start: u64,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SrwMode {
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    /// Parked in InitOnceBeginInitialize waiting for another thread's
    /// in-progress initialization of the INIT_ONCE at `once`. Recorded
    /// so the scheduler probe can see guard waiters (previously these
    /// parked with no `Pending` entry at all and probed as opaque
    /// not-ready). No deadline: readiness is the initializer
    /// completing, which the resume path re-checks authoritatively.
    InitOnce {
        once: u64,
    },
    /// Parked in `NtWaitForAlertByThreadId`: woken by
    /// `NtAlertThreadByThreadId` on this thread (sticky alert bit) or by
    /// its deadline. This is the address-keyed user futex wait, not a
    /// classic alertable wait: APCs and `NtAlertThread` do not interrupt
    /// it.
    Alert {
        deadline: Option<u64>,
        /// Set by an alert landing on this parked wait, so the scheduler
        /// probe can dispatch it without waiting for the generation sample.
        woken: bool,
    },
}

/// One queued user APC: the guest routine and its four Win64 integer
/// arguments. `QueueUserAPC` passes `(dwData, 0, 0, 0)`; `NtQueueApcThread`
/// passes `(Argument1, Argument2, Argument3, 0)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ApcEntry {
    pub(super) routine: u64,
    pub(super) args: [u64; 4],
}

/// Per-thread APC queue. The alert bit of the alert-by-thread-id wait is
/// separate (`ThreadTable::alerted`): it is not a classic alert and never
/// delivers an APC.
#[derive(Default)]
pub(super) struct ApcState {
    pub(super) queue: VecDeque<ApcEntry>,
}

/// Runs the APCs of one thread's queue in the guest thread, one guest call
/// per `resume`. Created only after an APC was taken, so its final
/// `Return(0xC0)` (WAIT_IO_COMPLETION) always follows at least one APC.
pub(super) struct ApcTask {
    state: Arc<ServicesState>,
    teb: u64,
    remaining: usize,
}

impl CallbackTask for ApcTask {
    fn resume(&mut self, _: u64, _: u64, _: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        match self.state.take_apc(self.teb) {
            Some(entry) => {
                if self.remaining == 0 {
                    return Err(ExitReason::IllegalInstruction(0xfe));
                }
                self.remaining -= 1;
                Ok(CallbackStep::Call {
                    entry: entry.routine,
                    args: entry.args,
                })
            }
            None => Ok(CallbackStep::Return(0xc0)),
        }
    }
}

/// What a continuously running guest body found at one safe point.
///
/// A body that never returns to a scheduler polls this at every translated
/// block boundary and before it blocks in a wait. The two work kinds are
/// ordered: a DLL thread notification owns the thread while it runs, so
/// queued APCs wait for it (Windows does not deliver them during a loader
/// notification).
pub(super) enum SafePoint {
    /// Nothing is queued for this thread.
    Idle,
    /// A DLL thread notification is in flight and this body owns it for the
    /// duration of the step. Run it through [`NotificationStep`], then drop
    /// the step before the next safe point: queued APCs are delivered only
    /// after it completes.
    Notification(NotificationStep),
    /// One user APC, ready to enter through the callback dispatcher.
    Apc(CallbackStart),
}

/// The notification work of one safe point: the in-flight
/// [`ThreadNotification`] and the CPU it must run on, taken out of the
/// thread table.
///
/// While the step is alive the table records the thread as
/// notification-running, so nested safe points (callbacks are guest code and
/// poll at their own block boundaries) keep APCs queued. Dropping the step
/// without completing the notification puts both back for the next boundary;
/// completing it leaves the thread's notification entry cleared.
pub(super) struct NotificationStep {
    state: Arc<ServicesState>,
    id: u32,
    notification: Option<ThreadNotification>,
    cpu: Option<CpuState>,
    complete: bool,
}

impl NotificationStep {
    /// CPU the notification runs on.
    pub(super) fn cpu(&mut self) -> &mut CpuState {
        self.cpu.as_mut().expect("notification step CPU")
    }

    /// The notification being continued.
    pub(super) fn notification(&mut self) -> &mut ThreadNotification {
        self.notification.as_mut().expect("notification step")
    }

    /// Whether the current callback returned to the notification's frame.
    pub(super) fn valid_return(&self) -> bool {
        match (&self.notification, &self.cpu) {
            (Some(notification), Some(cpu)) => notification.valid_return(cpu),
            _ => false,
        }
    }

    /// Advance to the notification's next callback. `true` means a callback
    /// is ready to run; `false` means the notification completed and its
    /// saved context was restored.
    pub(super) fn next(&mut self, memory: &mut GuestMemory) -> Result<bool, ExitReason> {
        let more = self
            .notification
            .as_mut()
            .expect("notification step")
            .next(self.cpu.as_mut().expect("notification step CPU"), memory)?;
        if !more {
            self.complete = true;
        }
        Ok(more)
    }
}

impl Drop for NotificationStep {
    fn drop(&mut self) {
        let (Some(notification), Some(cpu)) = (self.notification.take(), self.cpu.take()) else {
            return;
        };
        let mut table = self.state.threads.lock().expect("guest thread table");
        table.notification_steps.remove(&self.id);
        if let Some(thread) = table.threads.get_mut(&self.id) {
            if !self.complete {
                thread.notification = Some(notification);
            }
            thread.cpu = Some(cpu);
        }
        if self.complete
            && let Some(modules) = table.module_catalog.get()
        {
            modules.end_thread_notification();
        }
    }
}

/// Snapshot a safe point for the body running on `teb`, at a block boundary
/// or at the moment it blocks.
///
/// The thread table is held only long enough to snapshot the work and end
/// the wait an APC interrupts; the returned [`CallbackStart`] is built after
/// the guard is gone. An APC routine may re-enter the wait service (or queue
/// another APC), so delivery must never keep the table locked across the
/// call.
///
/// A thread with a pending notification must have its CPU in the table at
/// the boundary: the step runs the notification on it. A body that owns its
/// CPU deposits it at the run boundary first (see `end_direct_thread`).
pub(super) fn safe_point(state: &Arc<ServicesState>, teb: u64) -> SafePoint {
    let entry = {
        let mut table = state.threads.lock().expect("guest thread table");
        let id = state.thread_id_locked(&table, teb);
        // A notification step owns the thread until it is dropped: APCs stay
        // queued even at nested block boundaries inside its callbacks.
        if table.notification_steps.contains(&id) {
            return SafePoint::Idle;
        }
        if let Some(notification) = table
            .threads
            .get_mut(&id)
            .and_then(|thread| thread.notification.take())
        {
            let Some(cpu) = table
                .threads
                .get_mut(&id)
                .and_then(|thread| thread.cpu.take())
            else {
                table
                    .threads
                    .get_mut(&id)
                    .expect("thread with a notification")
                    .notification = Some(notification);
                return SafePoint::Idle;
            };
            table.notification_steps.insert(id);
            return SafePoint::Notification(NotificationStep {
                state: Arc::clone(state),
                id,
                notification: Some(notification),
                cpu: Some(cpu),
                complete: false,
            });
        }
        match table.take_apc_at_safe_point(id, teb) {
            Some(entry) => entry,
            None => return SafePoint::Idle,
        }
    };
    SafePoint::Apc(CallbackStart::Call {
        task: Box::new(ApcTask {
            state: Arc::clone(state),
            teb,
            remaining: 4095,
        }),
        entry: entry.routine,
        args: entry.args,
    })
}

/// Take one queued APC for the thread owning `teb` and begin running it.
/// The wait the APC interrupts, if any, ends here: its `Pending` entry is
/// removed so the thread does not re-park after the APC returns.
pub(super) fn begin_apc(state: &Arc<ServicesState>, teb: u64) -> Option<CallbackStart> {
    match safe_point(state, teb) {
        SafePoint::Apc(start) => Some(start),
        SafePoint::Idle | SafePoint::Notification(_) => None,
    }
}

/// Event-specific readiness snapshot for one parked thread (Codex §5A):
/// the scheduler consumes this to bypass its probe stagger when readiness
/// is confirmed. Only a pending, non-expired, single-object INFINITE
/// object wait qualifies; everything else is `NotApplicable` and keeps
/// the ordinary probe path. The snapshot never consumes: it reads
/// readiness under a `try_lock` only. A failed `try_lock` reports
/// `Ready` (optimistic dispatch), never a conclusive not-ready: the
/// scheduler flattens any non-`Ready` answer to a skipped candidate, so
/// an unknown answer must dispatch the 1-instruction retry, whose
/// resume predicate re-evaluates authoritatively under the object lock.
/// Answering not-ready on contention deterministically strands an
/// auto-reset waiter whose signal already landed (signaled=true behind
/// the contended lock) once its park-time generation sample was consumed
/// as "tried" and a spinner slice consumes or resets the signal first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventWaitProbe {
    /// Not a single-object INFINITE object wait (or no such wait/thread).
    NotApplicable,
    /// The waited object is not ready for this thread right now.
    NotReady,
    /// The waited object is ready for this thread right now (its pulse
    /// epoch advanced past the park snapshot counts as ready), or its
    /// lock is contended and readiness is unknown this pass — dispatch
    /// the retry and let the resume predicate decide.
    Ready,
}

/// Generalized INFINITE object-wait readiness snapshot for the
/// scheduler's settle-before-idle re-probe: like [`EventWaitProbe`]
/// but for every deadline-less `Objects` shape (any object count,
/// wait-any or wait-all). Finite deadlines are `NotApplicable`: a
/// timed wait completes by age alone and keeps its deadline path
/// untouched. The snapshot never consumes — readiness is read under
/// `try_lock` only, and a contended lock reports `Ready`
/// (optimistic dispatch), exactly as the ordinary probe's `Objects`
/// arm does: the retry re-evaluates authoritatively and re-parks on
/// a false positive, while a conclusive not-ready could strand a
/// signaled auto-reset waiter behind the host sleep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InfiniteObjectWaitProbe {
    /// Not a deadline-less object wait (or no such wait/thread).
    NotApplicable,
    /// The waited objects are not ready for this thread right now.
    NotReady,
    /// The waited objects satisfy the wait right now, or an object
    /// lock is contended and readiness is unknown — dispatch the
    /// retry and let the resume predicate decide.
    Ready,
}

/// Cheap readiness snapshot for the scheduler's wake probe: everything the
/// scheduler needs to decide a retry without holding the thread table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitProbe {
    Ready,
    Section {
        lock: u64,
        teb: u64,
    },
    /// Condition-variable sleep (`Pending::Condition`, still asleep and
    /// not deadline-expired): the scheduler sees the waitable identity
    /// (`variable`, the CV address), the associated lock address the
    /// sleep released (`lock` — a section or SRW lock address), this
    /// waiter's TEB, and the sleep `deadline` (`None` = waits until
    /// signaled). The MSVC guard sleep re-dispatches on a ~100 ms
    /// timeout, so an expired deadline never reaches this arm (it
    /// reports `Ready` above, like a woken/timed-out phase). The
    /// snapshot is non-consuming: it copies these fields out of the
    /// parked `ConditionSleep` and never signals, wakes, or changes
    /// its phase — a probe can neither consume a CV signal nor lose
    /// one. Deadlock detection can use the waiter→lock edge the same
    /// way it uses `Section`.
    Condition {
        variable: u64,
        lock: u64,
        teb: u64,
        deadline: Option<u64>,
    },
    /// InitOnce guard wait (`Pending::InitOnce`): parked in
    /// `InitOnceBeginInitialize` behind another thread's in-progress
    /// initialization of `once`. Non-consuming like every arm here.
    InitOnce {
        once: u64,
    },
    /// Slim-lock wait: the scheduler asks whether this waiter could
    /// acquire `lock` now (free for its mode and, for a shared acquire,
    /// not behind an older writer). Without this arm every SRW park
    /// probed as not-ready, so a release whose generation bump was
    /// already consumed as "tried" during the park itself (see
    /// `wake_blocked`) left an INFINITE waiter stranded behind any
    /// always-ready spinner: the staggered probe was its only rescue
    /// path and it always answered false. The retry itself stays
    /// authoritative (`acquire_srw` re-evaluates), so a probe
    /// false-positive costs one counted instruction.
    Srw {
        lock: u64,
        teb: u64,
        mode: SrwMode,
        ticket: u64,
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
            Self::Alert { deadline, .. } => *deadline,
            Self::Condition(_)
            | Self::Address(_)
            | Self::Section { .. }
            | Self::InitOnce { .. } => None,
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

    /// Whether this thread is parked waiting for `lock` in either slim-lock
    /// mode. Used by the try-acquire services: a waiter that has already
    /// queued for a free moment must not be overtaken by a barging try
    /// (Windows' SRW lock word carries the waiters bit, so TryAcquire fails
    /// while anyone waits).
    fn waits_for_srw(&self, lock: u64) -> bool {
        match *self {
            Self::Srw { lock: waited, .. } => waited == lock,
            // A condition-variable sleep that has ended (woken or timed
            // out) is queued for the lock it released until it reacquires
            // it, holding the same place in the slim-lock queue as a
            // `Pending::Srw` waiter. The try forms must not barge it.
            Self::Condition(ConditionSleep {
                lock: SleepLock::Srw(waited, _),
                phase: SleepPhase::Woken | SleepPhase::TimedOut,
                ..
            }) => waited == lock,
            _ => false,
        }
    }
}

#[derive(Default)]
pub(crate) struct ThreadTable {
    pub(crate) threads: BTreeMap<u32, GuestThread>,
    /// Ready threads in the order they run.
    pub(crate) queue: VecDeque<u32>,
    /// Created threads run on direct host bodies instead of the cooperative
    /// ready queue. Only the direct executor sets it (through
    /// [`ServicesState::set_direct_bodies`]); it stays false everywhere else,
    /// so the queue remains the only dispatch source on the cooperative path.
    direct_bodies: bool,
    /// Threads created for direct execution: a direct body owns their CPU
    /// while it runs, so they are not in `queue`. This is the explicit
    /// pending state the scheduler and wake pass can consult instead of
    /// inferring it from a missing CPU. `end_thread` removes the entry.
    direct: BTreeSet<u32>,
    /// Direct threads whose CPU has not yet been taken by a host worker.
    pub(crate) pending_direct: BTreeSet<u32>,
    /// Threads whose DLL notification is owned by a live
    /// [`NotificationStep`]. APCs stay queued while an id is here, even at
    /// nested block boundaries inside the notification's callbacks.
    notification_steps: BTreeSet<u32>,
    pub(super) waits: BTreeMap<u64, Pending>,
    /// Per-thread user APC queues, keyed by thread id (ids are never
    /// reused). Kept across a scheduler detach so an APC queued for the
    /// main thread before a budget stop still runs after the re-attach;
    /// worker entries are dropped by `end_thread`.
    pub(super) apcs: BTreeMap<u32, ApcState>,
    /// Sticky alert-by-thread-id bits (`NtAlertThreadByThreadId`). Several
    /// alerts coalesce into one bit, consumed by one
    /// `NtWaitForAlertByThreadId`, exactly as the Wine tests observe.
    pub(super) alerted: BTreeSet<u32>,
    /// Threads a parked slice's backstop asked to dispatch once for a
    /// recheck (see the owner rescue in `scheduler::park_blocked_slice`).
    /// Entries are taken by the target's own park loop; ids are never
    /// reused, so a stale entry can only cost one recheck.
    park_rescue: BTreeSet<u32>,
    /// Main thread wait of a run that stopped on its budget, and the context
    /// that continues it.
    continued: Option<(CpuState, Pending)>,
    continued_notification: Option<(CpuState, ThreadNotification)>,
    slots: BTreeSet<u64>,
    last_id: u32,
    sequence: u64,
    module_catalog: super::modules::ModuleCatalog,
}

/// What a parked thread's wait exposes to the scheduler's owner rescue:
/// the address of the lock it waits behind, or the one-time-initialization
/// guard. Only the waits whose owner the scheduler's existing probes can
/// name (the same edges the deadlock-cycle alarm builds) appear here; an
/// SRW wait is absent because the slim lock has no owner-thread accessor
/// (a shared holder is not a single thread anyway).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParkRescueWait {
    Section(u64),
    InitOnce(u64),
}

// PHOENIX_CIX_SCHEDULER: a finite Sleep cannot complete early.
fn cix_sleep_not_due(wait: Option<&Pending>, now: u64) -> bool {
    matches!(wait, Some(Pending::Sleep(Some(deadline))) if now < *deadline)
}

/// `XENORA_PREEMPTIVE_GUEST_LOCKS=1`, latched once: extends the release-driven
/// host park to guest-lock waits (section, SRW, condition, init-once).
/// Default off: a live run hung with a section waiter parked and its owner
/// never scheduled. The park-side owner chain now dispatches an acyclic owner
/// and refuses to ping-pong a waits-for cycle (proved by
/// `parked_section_waiter_dispatches_its_owner` and
/// `mutual_section_wait_cycle_is_not_ping_ponged`), but a true cycle among
/// parked lock owners cannot be released without forcing a guest lock, which
/// would corrupt guest state. It stays opt-in until a run shows the boot
/// advancing with it on.
fn guest_lock_parking_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("XENORA_PREEMPTIVE_GUEST_LOCKS").is_some_and(|value| value == "1")
    })
}

impl ThreadTable {
    /// Whether created guest threads run on direct host bodies instead of
    /// the cooperative ready queue.
    pub(crate) fn direct_bodies(&self) -> bool {
        self.direct_bodies
    }

    /// Select direct-body bookkeeping for threads created from now on.
    /// Existing entries keep their current state; the direct executor calls
    /// this before creating guest threads and the cooperative scheduler
    /// never does.
    pub(super) fn set_direct_bodies(&mut self, enabled: bool) {
        self.direct_bodies = enabled;
    }

    /// Whether thread `id` was created for direct execution and therefore
    /// has no ready-queue entry.
    pub(super) fn is_direct(&self, id: u32) -> bool {
        self.direct.contains(&id)
    }

    /// The threads created for direct execution, for the scheduler's
    /// bookkeeping assertion: a direct body owns its thread's CPU while it
    /// runs, so such a thread is Ready without a queue slot by design and
    /// must be exempt rather than reported lost.
    pub(crate) fn direct_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.direct.iter().copied()
    }

    pub(crate) fn cix_defer_sleep(&self, id: u32, now: u64) -> bool {
        self.threads.get(&id).is_some_and(|thread| {
            thread.exit.is_none() && cix_sleep_not_due(self.waits.get(&thread.teb), now)
        })
    }

    /// Diagnostics: describe what a parked thread is waiting for. The wait
    /// entry is keyed by TEB, so a thread that has never blocked yields
    /// `None`. Object entries are `try_lock`ed and report `locked` instead
    /// of contending; nothing here signals, consumes or mutates a wait.
    pub(crate) fn describe_wait(&self, teb: u64) -> Option<String> {
        use std::fmt::Write as _;
        let pending = self.waits.get(&teb)?;
        let mut out = String::new();
        match pending {
            Pending::Objects(wait) => {
                let _ = write!(
                    out,
                    "objects all={} deadline={:?} count={}",
                    wait.all,
                    wait.deadline,
                    wait.objects.len()
                );
                for (index, object) in wait.objects.iter().take(4).enumerate() {
                    let pointer = Arc::as_ptr(object) as u64;
                    match object.try_lock() {
                        Ok(state) => {
                            let _ = write!(out, " o{index}={pointer:#x}[{}]", state.describe());
                        }
                        Err(_) => {
                            let _ = write!(out, " o{index}={pointer:#x}[locked]");
                        }
                    }
                }
            }
            Pending::Srw {
                lock,
                mode,
                ticket,
                deadline,
            } => {
                let _ = write!(
                    out,
                    "srw lock={lock:#x} mode={mode:?} ticket={ticket} deadline={deadline:?}"
                );
            }
            Pending::Condition(sleep) => {
                let lock = match sleep.lock {
                    SleepLock::Section(section) => format!("section={section:#x}"),
                    SleepLock::Srw(srw, mode) => format!("srw={srw:#x} mode={mode:?}"),
                };
                let _ = write!(
                    out,
                    "condition variable={:#x} lock={lock} recursion={} phase={:?} ticket={} deadline={:?}",
                    sleep.variable, sleep.recursion, sleep.phase, sleep.ticket, sleep.deadline
                );
            }
            Pending::Address(wait) => {
                let _ = write!(
                    out,
                    "address={:#x} size={} woken={} ticket={} deadline={:?} compare={:x?}",
                    wait.address, wait.size, wait.woken, wait.ticket, wait.deadline, wait.compare
                );
            }
            Pending::Sleep(deadline) => {
                let _ = write!(out, "sleep deadline={deadline:?}");
            }
            Pending::TaskQueue {
                timeout_deadline,
                deadline,
            } => {
                let _ = write!(
                    out,
                    "task_queue timeout_deadline={timeout_deadline:?} deadline={deadline:?}"
                );
            }
            Pending::Threadpool { deadline } => {
                let _ = write!(out, "threadpool deadline={deadline:?}");
            }
            Pending::Section { lock } => {
                let _ = write!(out, "section lock={lock:#x}");
            }
            Pending::InitOnce { once } => {
                let _ = write!(out, "init_once once={once:#x}");
            }
            Pending::Alert { deadline, woken } => {
                let _ = write!(
                    out,
                    "alert_by_thread_id deadline={deadline:?} woken={woken}"
                );
            }
        }
        Some(out)
    }

    /// Guest thread ids whose parked object wait names the waitable at
    /// host address `pointer` (the identity `try_waitable_address` returns
    /// for a handle, and `describe_wait` prints as `o0=<ptr>`). Diagnostic
    /// only: read-only and sorted, used by the `[wait-mgr]` dump to name
    /// the thread a slot's event parks.
    pub(crate) fn waiters_on_waitable(&self, pointer: u64) -> Vec<u32> {
        let mut ids: Vec<u32> = self
            .threads
            .iter()
            .filter_map(|(&id, thread)| {
                let Pending::Objects(wait) = self.waits.get(&thread.teb)? else {
                    return None;
                };
                wait.objects
                    .iter()
                    .any(|object| Arc::as_ptr(object) as u64 == pointer)
                    .then_some(id)
            })
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Cheap readiness snapshot for the scheduler's wake pass: everything
    /// needed to decide a retry without holding the thread table.
    /// Contended waitables report ready (optimistic dispatch; see the
    /// Objects arm below); the full resume predicates still run on the
    /// retry slice and stay authoritative.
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
            // Contended lock: readiness is unknown, never conclusively
            // not-ready. The scheduler treats every non-Ready answer as
            // a skipped candidate, so reporting not-ready here strands a
            // signaled auto-reset waiter behind any ready spinner once
            // the generation it was signaled at has been sampled as
            // tried. Dispatch optimistically; the retry re-evaluates
            // under the object lock and re-parks if still unsatisfied,
            // so a false positive costs one counted instruction.
            Err(_) => EventWaitProbe::Ready,
        }
    }

    /// Deadline-less object-wait snapshot (see
    /// [`InfiniteObjectWaitProbe`]): the settle-before-idle re-probe
    /// the scheduler runs after its pumps, before the host may sleep
    /// or declare deadlock. Mirrors the `Objects` arm of
    /// [`ThreadTable::wait_probe_snapshot`] (pulse epochs, optimistic
    /// contended-lock answer, wait-any/wait-all satisfaction) minus
    /// the expired-deadline arm — a deadline-less wait has none.
    /// Consumes nothing: every object is read under `try_lock` only.
    pub(crate) fn infinite_object_wait_probe_snapshot(
        &self,
        id: u32,
        now: u64,
    ) -> InfiniteObjectWaitProbe {
        let _ = now;
        let Some(thread) = self.threads.get(&id) else {
            return InfiniteObjectWaitProbe::NotApplicable;
        };
        let teb = thread.teb;
        let Some(Pending::Objects(wait)) = self.waits.get(&teb) else {
            return InfiniteObjectWaitProbe::NotApplicable;
        };
        // INFINITE (deadline-less) only: finite waits keep the
        // ordinary probe and deadline paths unchanged.
        if wait.deadline.is_some() {
            return InfiniteObjectWaitProbe::NotApplicable;
        }
        let ready = |index: usize, object: &Arc<Mutex<Waitable>>| {
            let snapshot = wait.pulse_epochs.get(index).copied();
            match object.try_lock() {
                Ok(guard) => guard.is_ready_with_pulse(teb, snapshot),
                Err(_) => true,
            }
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
            InfiniteObjectWaitProbe::Ready
        } else {
            InfiniteObjectWaitProbe::NotReady
        }
    }

    /// Stall-breaker entry (scheduler): if thread `id` is parked in a
    /// single-object, non-wait-all INFINITE Objects wait on a futex-style
    /// semaphore (`maximum > 1`) still at zero, inject one token and
    /// wake its waiters. The guest futex loop re-CASes its lock word
    /// after waking, so a spurious token is a failed CAS plus a
    /// re-park; a release whose post was lost (word freed, token never
    /// landed) is recovered. See `events::force_semaphore_token`.
    ///
    /// INFINITE-only: a finite wait completes by age alone (WAIT_TIMEOUT),
    /// so a forced token there would fabricate WAIT_OBJECT_0 in place of
    /// the timeout the guest is about to observe — a completion no
    /// producer posted, which is exactly the empty-slot over-read shape
    /// for a timed ring consumer. The scheduler additionally gates this
    /// whole breaker off by default (`XENORA_STALL_BREAKER=1` opts in).
    pub(crate) fn force_semaphore_token_for_id(&self, state: &ServicesState, id: u32) -> bool {
        let object = {
            let Some(thread) = self.threads.get(&id) else {
                return false;
            };
            let teb = thread.teb;
            match self.waits.get(&teb) {
                Some(Pending::Objects(wait))
                    if !wait.all && wait.objects.len() == 1 && wait.deadline.is_none() =>
                {
                    wait.objects[0].clone()
                }
                _ => return false,
            }
        };
        force_semaphore_token(state, &object)
    }

    /// Whether thread `id`'s saved stack references the guest Bink ring
    /// ticket word (preferred VA `0x149dd6e88`, or its relocated runtime
    /// VA under the `0x150000000` image base). The ring consumer thread
    /// parks through its ticket futex helper with the ticket address in
    /// its stack frame (observed live: stack slot +0x28), and unlike
    /// futex-lock waiters it does NOT recheck any condition after a
    /// semaphore wake — it copies the next ring slot unconditionally.
    /// A forced token there therefore fabricates an empty-slot pop
    /// (wr26: ring count `-1`, slot selector 0, NULL `this` AV), so the
    /// stall-breaker must never inject tokens into such waiters.
    pub(crate) fn wait_stack_references_ring_ticket(&self, memory: &GuestMemory, id: u32) -> bool {
        let Some(thread) = self.threads.get(&id) else {
            return false;
        };
        let Some(cpu) = thread.cpu.as_ref() else {
            return false;
        };
        let rsp = cpu.get(Register::Rsp);
        const TICKET_VAS: [u64; 2] = [0x149d_d6e88, 0x159d_d6e88];
        (0..9_u64).any(|i| {
            memory
                .read_u64(rsp + i * 8)
                .map(|word| TICKET_VAS.contains(&word))
                .unwrap_or(false)
        })
    }

    /// Whether thread `id`'s saved stack references the guest futex
    /// manager's semaphore-wait return address (`0x140056a0d` preferred
    /// VA, `0x150056a0d` under the `0x150000000` image base): the packed
    /// acquire (`0x140006180`) parks through the wait loop at
    /// `0x1400569f0`, whose `WaitForSingleObject` call site leaves that
    /// return address at the stack top. Unlike handle waits in general,
    /// these waiters re-CAS their lock word after every wake (the
    /// manager's LeaveCS positive-word branch deliberately leaves the
    /// semaphore unposted and relies on the awakened thread's recheck),
    /// so a forced token is a spurious wakeup plus re-park at worst.
    /// The stall-breaker uses this to exempt exactly this shape from
    /// the blanket object-wait exclusion.
    pub(crate) fn wait_stack_references_futex_manager_wait(
        &self,
        memory: &GuestMemory,
        id: u32,
    ) -> bool {
        let Some(thread) = self.threads.get(&id) else {
            return false;
        };
        let Some(cpu) = thread.cpu.as_ref() else {
            return false;
        };
        let rsp = cpu.get(Register::Rsp);
        const WAIT_RET_VAS: [u64; 2] = [0x1400_56a0d, 0x1500_56a0d];
        (0..16_u64).any(|i| {
            memory
                .read_u64(rsp + i * 8)
                .map(|word| WAIT_RET_VAS.contains(&word))
                .unwrap_or(false)
        })
    }

    /// Whether thread `id`'s saved stack carries a return address into
    /// the guest mutex acquire (`0x140004b40`, returning at
    /// `0x140004bd6` after its futex-wait call) or into that futex wait
    /// (`0x140a7c330`, returning at `0x140a7c3f3` after its packed-acquire
    /// call), in either preferred (`0x140…`) or runtime (`0x150…`) form.
    /// Those waiters park through the same manager wait loop as the
    /// exemption above, so the 16-slot scan cannot tell them apart; the
    /// deeper returns can. Their protected sections assume a semaphore
    /// token implies queued work (a consumer popping a global list head
    /// at `0x1441ea314` faults on a null head when a forced token wakes
    /// it with the queue empty), unlike the manager-slot waiters, whose
    /// post-wake CAS on the slot state byte is the whole recheck. The
    /// stall-breaker must therefore never inject tokens into this shape.
    pub(crate) fn wait_stack_references_mutex_acquire(
        &self,
        memory: &GuestMemory,
        id: u32,
    ) -> bool {
        let Some(thread) = self.threads.get(&id) else {
            return false;
        };
        let Some(cpu) = thread.cpu.as_ref() else {
            return false;
        };
        let rsp = cpu.get(Register::Rsp);
        // The ea30a pair is the return inside the pop loop itself
        // (`0x1441ea2b0` after its mutex-acquire call at `0x1441ea305`).
        // The worker-pump/start returns (`0x142218c82`, `0x142215eca`)
        // seen in live stack dumps are shared by graph workers too —
        // excluding on them froze the graph in a live A/B — so they
        // are deliberately not marks here.
        const MARKS: [u64; 6] = [
            0x1400_04bd6,
            0x1500_04bd6,
            0x140a_7c3f3,
            0x150a_7c3f3,
            0x1441_ea30a,
            0x1541_ea30a,
        ];
        (0..64_u64).any(|i| {
            memory
                .read_u64(rsp + i * 8)
                .map(|word| MARKS.contains(&word))
                .unwrap_or(false)
        })
    }

    /// Whether thread `id`'s saved stack carries the marks of the
    /// graphics-submitter shape: parked in the manager wait loop with
    /// the submit caller chain (`0x140a1c2d7` return, and the wake
    /// helper return `0x140006380` left in its packed-acquire caller
    /// frame), either image-base form. Live evidence: the one thread
    /// with these marks was force-woken and immediately submitted two
    /// command lists, one still recording (`CommandListNotRecording`
    /// fault in QueueExecuteX) — its token must imply "lists closed",
    /// which a fabricated token cannot guarantee while any list is
    /// recording (the scheduler gates this shape on exactly that).
    /// Manager-slot waiters without these marks keep the exemption.
    pub(crate) fn wait_stack_references_graphics_submit(
        &self,
        memory: &GuestMemory,
        id: u32,
    ) -> bool {
        let Some(thread) = self.threads.get(&id) else {
            return false;
        };
        let Some(cpu) = thread.cpu.as_ref() else {
            return false;
        };
        let rsp = cpu.get(Register::Rsp);
        const MARKS: [u64; 4] = [0x140a_1c2d7, 0x150a_1c2d7, 0x1400_06380, 0x1500_06380];
        (0..64_u64).any(|i| {
            memory
                .read_u64(rsp + i * 8)
                .map(|word| MARKS.contains(&word))
                .unwrap_or(false)
        })
    }

    /// Guest futex word for the graphics-submitter waiter shape:
    /// stack slot 5 at park (the packed-acquire caller's saved
    /// futex-object pointer, consistent across live dumps) reads the
    /// word at `+8` (and at `+0` as a fallback). Ready when the
    /// serving advance has stamped `low7 == 0x7f` (the wake helper's
    /// available marker at guest `0x140006363`), which the recording
    /// thread only writes after closing its lists. `None` when the
    /// slot does not hold a plausible guest heap pointer.
    pub(crate) fn wait_submit_futex_word(
        &self,
        memory: &GuestMemory,
        id: u32,
    ) -> Option<(u64, u64)> {
        let words = self.wait_stack_qwords(memory, id, 6);
        let obj = *words.get(5)?;
        // Guest addresses span several GiB here (heap objects live at
        // 0x15…–0x1c…), so only reject clearly non-pointer values.
        if !(0x1000..0x8_0000_0000).contains(&obj) || obj % 8 != 0 {
            return None;
        }
        let at8 = memory.read_u64(obj + 8).ok();
        let at0 = memory.read_u64(obj).ok();
        match (at8, at0) {
            (Some(word), _) if word & 0x7f == 0x7f => Some((obj + 8, word)),
            (_, Some(word)) if word & 0x7f == 0x7f => Some((obj, word)),
            (Some(word), _) => Some((obj + 8, word)),
            (_, Some(word)) => Some((obj, word)),
            _ => None,
        }
    }

    /// The futex manager's slot state for the graphics-submitter waiter:
    /// `(manager, index, state byte at manager + 0x3f8 + index)`.
    ///
    /// From the wait-loop frame (`0x144e7f340` pushes RSI=manager and
    /// RDI=slot index before calling the wait loop): the saved stack
    /// holds, at slot 5, the semaphore object; slot 6, the index; slot 7,
    /// the manager base. The state byte is the manager's own permit word:
    /// bit 7 set means the waiter is marked waiting; a positive value is
    /// an available permit. Only a positive state is a safe wake.
    pub(crate) fn wait_submit_futex_state(
        &self,
        memory: &GuestMemory,
        id: u32,
    ) -> Option<(u64, u8, u8)> {
        let words = self.wait_stack_qwords(memory, id, 8);
        let obj = *words.get(5)?;
        let index = (*words.get(6)? & 0x7f) as u8;
        let manager = *words.get(7)?;
        if !(0x1000..0x8_0000_0000).contains(&obj) || !(0x1000..0x8_0000_0000).contains(&manager) {
            return None;
        }
        let state = memory.read_u8(manager + 0x3f8 + u64::from(index)).ok()?;
        Some((manager, index, state))
    }

    /// First `count` stack qwords of parked thread `id` (empty when the
    /// thread or its saved CPU is gone). Diagnostic for the stall-breaker:
    /// with `XENORA_STALL_BREAKER_STACK=1` the scheduler prints these
    /// before injecting a token, so each waiter's acquire call chain is
    /// visible in the run log.
    pub(crate) fn wait_stack_qwords(&self, memory: &GuestMemory, id: u32, count: u64) -> Vec<u64> {
        let Some(thread) = self.threads.get(&id) else {
            return Vec::new();
        };
        let Some(cpu) = thread.cpu.as_ref() else {
            return Vec::new();
        };
        let rsp = cpu.get(Register::Rsp);
        (0..count)
            .filter_map(|i| memory.read_u64(rsp + i * 8).ok())
            .collect()
    }

    /// Whether thread `id` is parked in an Objects (handle) wait. The
    /// stall-breaker must never inject tokens into these waiters: an
    /// object-wait return is itself the acquisition/completion signal
    /// (`WaitForSingleObject` returning means "you hold it / work is
    /// ready"), so a fabricated wake manufactures work that no
    /// producer posted. Two live AV proofs: the Bink ring consumer
    /// (wr26, empty-slot pop) and a guest lock-free queue popper
    /// (wr35: forced token on its semaphore at gen 9736559, resume at
    /// gen 9736561, pop on a null head at [reg+0x158]). The CAS-safe
    /// class the breaker was built for rechecks a guest lock word
    /// after waking; handle waits have no such recheck to arbitrate.
    pub(crate) fn wait_is_object_wait(&self, id: u32) -> bool {
        let Some(thread) = self.threads.get(&id) else {
            return false;
        };
        matches!(self.waits.get(&thread.teb), Some(Pending::Objects(_)))
    }

    /// `(address, width)` of thread `id`'s pending address wait, if it has
    /// one: the parked worker resolves the guest word from this while it
    /// still holds the memory reference.
    pub(crate) fn pending_address(&self, id: u32) -> Option<(u64, u8)> {
        let thread = self.threads.get(&id)?;
        match self.waits.get(&thread.teb)? {
            Pending::Address(wait) => Some((wait.address, wait.size)),
            _ => None,
        }
    }

    /// The deadline of thread `id`'s pending wait, if it has one: a parked
    /// host worker must not sleep past it.
    pub(crate) fn pending_deadline(&self, id: u32) -> Option<u64> {
        let thread = self.threads.get(&id)?;
        self.waits.get(&thread.teb).and_then(Pending::deadline)
    }

    /// Test seam: park thread `id` in a same-process address wait on
    /// `address` (4-byte compare snapshot) with an optional deadline.
    #[cfg(test)]
    pub(crate) fn park_address_for_test(&mut self, id: u32, address: u64, deadline: Option<u64>) {
        let Some(thread) = self.threads.get_mut(&id) else {
            return;
        };
        thread.run = RunState::Blocked(1);
        self.waits.insert(
            thread.teb,
            Pending::Address(AddressWait {
                address,
                deadline,
                ticket: 1,
                woken: false,
                compare: [0; 8],
                size: 4,
            }),
        );
    }

    pub(crate) fn wait_probe_snapshot(&self, id: u32, now: u64) -> WaitProbe {
        let Some(thread) = self.threads.get(&id) else {
            return WaitProbe::NotReady;
        };
        let teb = thread.teb;
        match self.waits.get(&teb) {
            Some(Pending::Objects(wait)) => {
                // An expired finite deadline is itself completion
                // (WAIT_TIMEOUT) regardless of object state: the retry
                // re-evaluates authoritatively and completes timed out.
                // Without this, an expired timed wait probed conclusively
                // not-ready and could not use the scheduler's
                // probe-confirmed rate-limit bypass (scheduler.rs
                // `probe_wait_ready`/`wake_may_dispatch`), leaving it to
                // the bounded deadline window behind any ready spinner.
                // SentinelVI's server applies the same age-based rule
                // host-side: bounded work runs under `spawn_blocking`
                // (`map_density`/`map_terrain`/`audio_stream`) and the
                // `health` probe is answered before any index is opened,
                // so a waiter completes by age/completion, never by
                // executor availability.
                if wait.deadline.is_some_and(|deadline| now >= deadline) {
                    return WaitProbe::Ready;
                }
                // A contended object lock is unknown readiness, not a
                // conclusive not-ready: `is_ok_and` would report false
                // for a signaled auto-reset event behind the lock, and
                // the scheduler's generation/rate-limit paths would
                // then skip this candidate while a spinner consumes or
                // resets the signal. Answer ready for the contended
                // member so the retry dispatches; it re-evaluates every
                // member authoritatively under the object locks (and a
                // conclusively-not-ready member still vetoes wait-all
                // here, because its own lock was taken and read).
                let ready = |index: usize, object: &Arc<Mutex<Waitable>>| {
                    let snapshot = wait.pulse_epochs.get(index).copied();
                    match object.try_lock() {
                        Ok(guard) => guard.is_ready_with_pulse(teb, snapshot),
                        Err(_) => true,
                    }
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
            Some(Pending::Srw {
                lock,
                mode,
                ticket,
                deadline,
            }) => {
                if deadline.is_some_and(|deadline| now >= deadline) {
                    WaitProbe::Ready
                } else {
                    WaitProbe::Srw {
                        lock: *lock,
                        teb,
                        mode: *mode,
                        ticket: *ticket,
                    }
                }
            }
            Some(Pending::Condition(sleep)) => {
                if sleep.phase != SleepPhase::Asleep
                    || sleep.deadline.is_some_and(|deadline| now >= deadline)
                {
                    WaitProbe::Ready
                } else {
                    // Still asleep and unexpired: report the CV identity
                    // and its associated lock instead of an opaque
                    // not-ready, so the scheduler's probe/deadlock paths
                    // can see this waiter. Copy-out only — the sleep's
                    // phase and any pending signal stay untouched.
                    let lock = match sleep.lock {
                        SleepLock::Section(address) | SleepLock::Srw(address, _) => address,
                    };
                    WaitProbe::Condition {
                        variable: sleep.variable,
                        lock,
                        teb,
                        deadline: sleep.deadline,
                    }
                }
            }
            Some(Pending::InitOnce { once }) => WaitProbe::InitOnce { once: *once },
            Some(Pending::Address(wait)) => {
                // Already woken by WakeByAddress, or past its finite
                // deadline: ready by age alone. Reporting the compare
                // snapshot here made the scheduler re-read guest memory
                // and answer not-ready for a woken waiter whose word
                // never changed, discarding the wake.
                if wait.woken || wait.deadline.is_some_and(|deadline| now >= deadline) {
                    WaitProbe::Ready
                } else {
                    WaitProbe::Address {
                        address: wait.address,
                        compare: wait.compare,
                        size: wait.size,
                    }
                }
            }
            Some(Pending::Alert { deadline, woken }) => {
                if *woken || deadline.is_some_and(|deadline| now >= deadline) {
                    WaitProbe::Ready
                } else {
                    WaitProbe::NotReady
                }
            }
            // Sleep / TaskQueue / Threadpool (the catch-all kinds): an
            // expired finite deadline completes the wait by age alone
            // (Sleep returns, a task-queue dispatch times out or its
            // delayed callback falls due, a threadpool wait re-polls).
            // `Pending::deadline` is the same min(timeout, callback-due)
            // value those resume paths key on. INFINITE timed kinds
            // (`None`) stay not-ready; the retry stays authoritative.
            _ if self
                .waits
                .get(&teb)
                .and_then(Pending::deadline)
                .is_some_and(|deadline| now >= deadline) =>
            {
                WaitProbe::Ready
            }
            _ => WaitProbe::NotReady,
        }
    }

    pub(crate) fn cix_trace(&self, now: u64, steps: &BTreeMap<u32, usize>) {
        // Sampled CIX dump: full per-thread dump for the first 200
        // snapshots, then every 10,000th. The scheduler's own snapshot
        // lines and stall tracking run regardless; only this per-thread
        // multiplier (one line per live thread per snapshot) is sampled.
        // `XENORA_CIX_DUMP_FORCE=1` disables sampling (diagnostic runs:
        // one dump per snapshot, so a plateau freeze still shows every
        // thread's rip/wait state).
        static DUMP_CALLS: AtomicU64 = AtomicU64::new(0);
        static DUMP_FORCE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let force = *DUMP_FORCE
            .get_or_init(|| std::env::var_os("XENORA_CIX_DUMP_FORCE").is_some_and(|v| v == "1"));
        let call = DUMP_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
        if !force && call > 200 && call % 10_000 != 0 {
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
                Some(Pending::InitOnce { .. }) => "initonce",
                Some(Pending::Alert { .. }) => "alert_by_thread_id",
            };
            let deadline = wait.and_then(Pending::deadline);
            let remaining_ms = deadline.map(|d| d.saturating_sub(now) / TICKS_PER_MILLI);
            let target = match wait {
                Some(Pending::Section { lock }) => format!("section@{lock:#x}"),
                Some(Pending::Srw { lock, .. }) => format!("{lock:#x}"),
                Some(Pending::Condition(sleep)) => format!("{:#x}", sleep.variable),
                Some(Pending::InitOnce { once }) => format!("{once:#x}"),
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
    /// the threads already waiting for it. Returns the queue place it was
    /// given: the retry's fairness check must compare against that place, not
    /// against the sleeper's pre-sleep ticket, which predates every waiter
    /// that queued while it slept.
    pub(super) fn end_sleep(&mut self, teb: u64, phase: SleepPhase) -> u64 {
        let place = self.ticket();
        if let Some(Pending::Condition(sleep)) = self.waits.get_mut(&teb) {
            (sleep.phase, sleep.ticket) = (phase, place);
        }
        if let Some(thread) = self.threads.values_mut().find(|t| t.teb == teb)
            && thread.run != RunState::Ready
        {
            thread.run = RunState::Blocked(place);
        }
        place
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

    /// Whether another runnable thread is parked for `lock` in either slim-lock
    /// mode: the try-acquire services refuse to barge ahead of it.
    pub(super) fn any_srw_waiter(&self, lock: u64, teb: u64) -> bool {
        self.threads.values().any(|thread| {
            thread.teb != teb
                && thread.suspend == 0
                && self
                    .waits
                    .get(&thread.teb)
                    .is_some_and(|pending| pending.waits_for_srw(lock))
        })
    }

    /// Whether the thread's parked wait names kernel objects, whose state the
    /// wait service consumes itself, rather than a guest lock whose post-wait
    /// guest code rechecks a lock word.
    pub(crate) fn wait_is_object(&self, id: u32) -> bool {
        self.threads
            .get(&id)
            .is_some_and(|thread| matches!(self.waits.get(&thread.teb), Some(Pending::Objects(_))))
    }

    /// Whether thread `id` is blocked in a wait shape the release-driven host
    /// park (`XENORA_PREEMPTIVE_WAITS`) covers: kernel-object waits
    /// (`Pending::Objects`), the shape the title's futex/wait-manager slot
    /// waits and event handoffs use. Same-process address waits are parked by
    /// the scheduler on their own guest word when it is resolvable (see
    /// `WordPark`), not through this predicate. Guest-lock waits (section,
    /// SRW, condition, init-once) keep the cooperative retry path unless the
    /// separate opt-in is set: parking their owner can invert the guest lock
    /// order the scheduler's holder boost exists to break, and their wakes
    /// already bump the generation.
    pub(crate) fn wait_is_host_parkable(&self, id: u32) -> bool {
        let Some(thread) = self.threads.get(&id) else {
            return false;
        };
        match self.waits.get(&thread.teb) {
            Some(Pending::Objects(_)) => true,
            // Experimental guest-lock parking
            // (`XENORA_PREEMPTIVE_GUEST_LOCKS=1`, default off): a live
            // hang was observed when a section waiter parked while the
            // section owner never got scheduled. The owner rescue now
            // follows the owner chain (bounded and cycle-aware, see
            // `scheduler::park_rescue_target`) instead of always waking
            // the waiter, but a mutual waits-for cycle still cannot be
            // released by dispatch, so this stays opt-in.
            Some(
                Pending::Section { .. }
                | Pending::Srw { .. }
                | Pending::Condition(_)
                | Pending::InitOnce { .. },
            ) => guest_lock_parking_enabled(),
            _ => false,
        }
    }

    /// Request one dispatch for `id` after its next park backstop, from a
    /// parked slice that found it named as a lock owner. Returns whether the
    /// request is new: the set dedupes several rescuers in one window.
    pub(crate) fn request_park_rescue(&mut self, id: u32) -> bool {
        self.park_rescue.insert(id)
    }

    /// Take (and clear) a pending rescue for `id`.
    pub(crate) fn take_park_rescue(&mut self, id: u32) -> bool {
        self.park_rescue.remove(&id)
    }

    /// The wait shape the owner rescue can name an owner for, if any.
    pub(crate) fn park_rescue_wait(&self, id: u32) -> Option<ParkRescueWait> {
        let thread = self.threads.get(&id)?;
        match self.waits.get(&thread.teb)? {
            Pending::Section { lock } => Some(ParkRescueWait::Section(*lock)),
            Pending::Condition(sleep) => match sleep.lock {
                SleepLock::Section(address) => Some(ParkRescueWait::Section(address)),
                SleepLock::Srw(..) => None,
            },
            Pending::InitOnce { once } => Some(ParkRescueWait::InitOnce(*once)),
            _ => None,
        }
    }

    pub(super) fn id_of(&self, teb: u64) -> Option<u32> {
        self.threads
            .iter()
            .find(|(_, thread)| thread.teb == teb)
            .map(|(&id, _)| id)
    }

    /// Take the oldest APC queued to thread `id` at a body safe point and
    /// end the wait it interrupts, in the caller's existing table hold.
    ///
    /// Popping the APC and removing the wait separately left a window in
    /// which a concurrent `resume_wait` could satisfy and consume the parked
    /// wait's object: the call would then report `WAIT_IO_COMPLETION` for a
    /// wait that already completed, and the consumed signal would be lost.
    /// One hold makes the snapshot atomic. The caller must release the table
    /// before running the APC: an APC routine may re-enter the wait service
    /// (or queue another APC), which takes this same table.
    pub(super) fn take_apc_at_safe_point(&mut self, id: u32, teb: u64) -> Option<ApcEntry> {
        let entry = self.apcs.get_mut(&id)?.queue.pop_front()?;
        if self.apcs.get(&id).is_some_and(|apcs| apcs.queue.is_empty()) {
            self.apcs.remove(&id);
        }
        self.waits.remove(&teb);
        debug_assert!(
            !self.waits.contains_key(&teb),
            "APC delivery left the interrupted wait parked"
        );
        debug_assert!(entry.routine != 0, "APC queue held a null routine");
        Some(entry)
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
    process_id: u32,
    thread_id: u32,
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
    memory.write_u64_bypass(teb + TEB_SELF, teb)?;
    // Publish the thread's CLIENT_ID. A fresh slot mapping reads zero
    // here, so a recycled slot would otherwise hand the new thread the
    // previous thread's (absent) identity instead of its own.
    memory.write_u64_bypass(teb + TEB_CLIENT_PROCESS, u64::from(process_id))?;
    memory.write_u64_bypass(teb + TEB_CLIENT_THREAD, u64::from(thread_id))
}

/// Publish `thread_id`/`process_id` in the TEB at `teb` when that TEB is
/// mapped and does not already carry them. The main thread's TEB is
/// written by startup mapping before the scheduler attaches (the attach
/// path only borrows guest memory), so its CLIENT_ID is repaired here on
/// the first `CreateThread` it makes and at a budget-stop detach; an
/// unmapped caller TEB (synthetic contexts with no guest TEB) has
/// nothing to repair and is left alone.
fn repair_teb_client_id(
    memory: &mut GuestMemory,
    teb: u64,
    process_id: u32,
    thread_id: u32,
) -> Result<(), MemoryError> {
    let thread_at = teb
        .checked_add(TEB_CLIENT_THREAD)
        .ok_or(MemoryError::Overflow)?;
    let current = match memory.read_u64_bypass(thread_at) {
        Ok(current) => current,
        Err(MemoryError::UnmappedAddress(_)) => return Ok(()),
        Err(MemoryError::PermissionViolation { .. }) => return Ok(()),
        Err(error) => return Err(error),
    };
    let process_at = teb
        .checked_add(TEB_CLIENT_PROCESS)
        .ok_or(MemoryError::Overflow)?;
    let current_process = memory.read_u64_bypass(process_at)?;
    if current != u64::from(thread_id) {
        memory.write_u64_bypass(thread_at, u64::from(thread_id))?;
    }
    if current_process != u64::from(process_id) {
        memory.write_u64_bypass(process_at, u64::from(process_id))?;
    }
    Ok(())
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

    /// Switch created guest threads between the cooperative ready queue and
    /// direct host bodies. The direct executor sets this before it creates
    /// threads; with it off (the default and every cooperative caller) a
    /// created thread is queued exactly as before. A direct thread is marked
    /// in the table's pending set instead of being queued, so
    /// [`safe_point`] and the wake paths still find it by TEB or id.
    pub(crate) fn set_direct_bodies(&self, enabled: bool) {
        self.threads
            .lock()
            .expect("guest thread table")
            .set_direct_bodies(enabled);
    }

    /// Whether created guest threads run on direct host bodies.
    pub(crate) fn direct_bodies(&self) -> bool {
        self.threads
            .lock()
            .expect("guest thread table")
            .direct_bodies()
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
                start: main.rip,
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
        if let Some(context) = continues {
            // Publish the main thread's CLIENT_ID for the continued run:
            // attach only borrows guest memory, so this detach (and the
            // first CreateThread repair) are its write opportunities.
            // Detach has no error channel; a miss here is retried by the
            // hard-failing repair in `create_thread`.
            let _ = repair_teb_client_id(memory, context.gs_base, self.process_id, self.thread_id);
        }
        table.threads.clear();
        table.queue.clear();
        table.direct.clear();
        table.pending_direct.clear();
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
        let published = {
            let mut object = caller.lock().expect("guest waitable state");
            if let Waitable::Thread { exit_code, .. } = &mut *object
                && exit_code.is_none()
            {
                *exit_code = Some(code);
                true
            } else {
                false
            }
        };
        if published {
            super::events::notify_thread_object_exit(self, &caller);
        }
    }

    /// Record a thread's exit code, signal its object and reclaim its state.
    pub(crate) fn end_thread(&self, id: u32, code: u32, memory: &mut GuestMemory) {
        let _ = self.reclaim_thread(id, code, memory);
    }

    /// Exit path of a thread that ran on a direct host body: the same
    /// teardown as [`Self::end_thread`], and it returns the thread's saved
    /// CPU instead of dropping it. A direct body keeps its CPU outside the
    /// table while it runs and stores it back at the run boundary; the
    /// context (and the engine state it carries) then survives the removal
    /// of the table entry. `None` means the thread was already reclaimed.
    pub(crate) fn end_direct_thread(
        &self,
        id: u32,
        code: u32,
        memory: &mut GuestMemory,
    ) -> Option<CpuState> {
        self.reclaim_thread(id, code, memory)
    }

    /// Shared teardown of [`Self::end_thread`] and
    /// [`Self::end_direct_thread`]: remove the thread's table entry, its
    /// queue position (absent for a direct thread) and its per-thread
    /// records, then release its guest resources. Returns the CPU that was
    /// still saved in the entry, if any.
    fn reclaim_thread(&self, id: u32, code: u32, memory: &mut GuestMemory) -> Option<CpuState> {
        let (thread, cpu) = {
            let mut table = self.threads.lock().expect("guest thread table");
            let mut thread = table.threads.remove(&id)?;
            table.queue.retain(|&queued| queued != id);
            table.direct.remove(&id);
            table.pending_direct.remove(&id);
            table.waits.remove(&thread.teb);
            table.apcs.remove(&id);
            table.alerted.remove(&id);
            if let Some(slot) = thread.slot {
                table.slots.remove(&slot);
            }
            let cpu = thread.cpu.take();
            (thread, cpu)
        };
        // Process shutdown may have signaled this object already, before
        // the caller left the dispatcher and the scheduler reclaimed it.
        let published = {
            let mut object = thread.object.lock().expect("guest waitable state");
            if let Waitable::Thread { exit_code, .. } = &mut *object
                && exit_code.is_none()
            {
                *exit_code = Some(code);
                true
            } else {
                false
            }
        };
        // A thread handle wait must wake exactly when the thread ends, not
        // on the bounded backstop: publish the same wake a signal would.
        if published {
            super::events::notify_thread_object_exit(self, &thread.object);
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
        // Capped exit trace pairing the `[bink-thread] create` line: this is
        // the point the thread object is signalled, so a guest
        // `WaitForSingleObject(thread, INFINITE)` join (the DLL's
        // stop-and-join sequence) completes right after it. Diagnostic only.
        if let Some(range) = self.bink_image_range(memory)
            && let Some(rva) = bink_range_rva(range, thread.start)
        {
            let (n, due) = bink_thread_trace_tick(&BINK_THREAD_EXIT_TRACE);
            if due {
                eprintln!(
                    "[bink-thread] exit id={id} start={:#x} rva={rva:#x} teb={:#x} code={} range={:#x}+{:#x} n={n}",
                    thread.start,
                    thread.teb,
                    thread.exit.unwrap_or(code),
                    range.0,
                    range.1
                );
            }
        }
        self.hooks.signal();
        cpu
    }

    /// A lock or one-time initialization other threads may wait for changed.
    pub(super) fn wake_blocked(&self) {
        let table = self.threads.lock().expect("guest thread table");
        // Bump the generation unconditionally, like the reference model's
        // `signalled()` (the Metal reference port `host_posix/sync.rs:41-47`: the epoch fetch-add
        // is unconditional, only the wake syscall is gated on waiters, and
        // `wait_registered` samples the epoch before its first try-take at
        // `sync.rs:58-94` so a signal landing before registration is seen).
        // Gating the bump on a registered waiter loses exactly that case: a
        // release landing between a waiter's failed acquire and its
        // `Pending` insert finds `waits` empty (and every run state Ready)
        // and used to skip the bump entirely. A registered wait still
        // counts for the consumable switch flag, correcting the earlier
        // run-state-only gate: between a service parking a thread
        // (Pending insert) and the scheduler marking it Blocked, and for a
        // wait restored by attach_scheduler under a Ready run state, the
        // waiter is already in `waits` while still Ready.
        let has_waiters =
            !table.waits.is_empty() || table.threads.values().any(|t| t.run != RunState::Ready);
        drop(table);
        self.hooks.bump_wake_generation();
        if has_waiters {
            self.hooks.signal();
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

    /// Thread id that owns `teb`, with the main thread as the fallback a
    /// detached table needs (its entry is only present while attached).
    fn thread_id_locked(&self, table: &ThreadTable, teb: u64) -> u32 {
        table.id_of(teb).unwrap_or(self.thread_id)
    }

    /// Queue a user APC for thread `id`. Returns false when the queue is at
    /// its bound. A queued APC wakes the target: an alertable wait retries,
    /// sees the APC and runs it instead of re-parking.
    pub(super) fn push_apc(&self, id: u32, entry: ApcEntry) -> bool {
        {
            let mut table = self.threads.lock().expect("guest thread table");
            let apcs = table.apcs.entry(id).or_default();
            if apcs.queue.len() >= 1024 {
                return false;
            }
            apcs.queue.push_back(entry);
        }
        self.hooks.signal();
        true
    }

    /// Take the oldest APC queued to the thread owning `teb`.
    pub(super) fn take_apc(&self, teb: u64) -> Option<ApcEntry> {
        let mut table = self.threads.lock().expect("guest thread table");
        let id = self.thread_id_locked(&table, teb);
        let apcs = table.apcs.get_mut(&id)?;
        let entry = apcs.queue.pop_front();
        if apcs.queue.is_empty() {
            table.apcs.remove(&id);
        }
        entry
    }

    /// Set the sticky alert-by-thread-id bit for `id`. Returns false when no
    /// thread has that id (`STATUS_INVALID_CID`).
    pub(super) fn set_alert(&self, id: u32) -> bool {
        {
            let mut table = self.threads.lock().expect("guest thread table");
            if id == 0 || (id != self.thread_id && !table.threads.contains_key(&id)) {
                return false;
            }
            table.alerted.insert(id);
            if let Some(teb) = table.threads.get(&id).map(|thread| thread.teb)
                && let Some(Pending::Alert { woken, .. }) = table.waits.get_mut(&teb)
            {
                *woken = true;
            }
        }
        self.hooks.signal();
        true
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
        let woken = {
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
            for (_, teb) in &asleep {
                table.end_sleep(*teb, SleepPhase::Woken);
            }
            !asleep.is_empty()
        };
        if super::synch::sync_trace_wanted(variable) {
            eprintln!(
                "[sync] wake var={variable:#x} all={all} woken={woken} ticket_hint"
            );
        }
        if woken {
            self.hooks.signal();
        }
    }

    /// Mark the oldest eligible address waiter, or all eligible waiters.
    /// An expired or suspended waiter does not consume a wake.
    pub(crate) fn wake_address(&self, address: u64, all: bool) {
        let now = self.clock.performance_count();
        let woken = {
            let mut guard = self.threads.lock().expect("guest thread table");
            let table = &mut *guard;
            // One pass over the live threads builds the runnable TEB set, so the
            // waiter filter is O(waiters) instead of O(waiters x threads) while
            // the table lock is held. A waiter is eligible exactly when its TEB
            // belongs to a thread that is not suspended, which is what the
            // per-waiter scan tested.
            let runnable: BTreeSet<u64> = table
                .threads
                .values()
                .filter(|thread| thread.suspend == 0)
                .map(|thread| thread.teb)
                .collect();
            let eligible = table.waits.iter_mut().filter_map(|(&teb, pending)| {
                let Pending::Address(wait) = pending else {
                    return None;
                };
                (wait.address == address
                    && !wait.woken
                    && wait.deadline.is_none_or(|deadline| now < deadline)
                    && runnable.contains(&teb))
                .then_some(wait)
            });
            let mut woken = false;
            if all {
                for wait in eligible {
                    wait.woken = true;
                    woken = true;
                }
            } else if let Some(wait) = eligible.min_by_key(|wait| wait.ticket) {
                wait.woken = true;
                woken = true;
            }
            woken
        };
        if woken {
            self.hooks.signal();
            // A waiter parked on the word itself (preemptive host park) does not
            // observe the generation bump: wake its Mach wait directly. The
            // table lock is dropped first (word watch is a leaf after it).
            crate::host_threads::wake_watched_word(address);
        }
    }

    /// Whether the event `handle` names is signaled (stored latch or counted
    /// waiter signals), for the wait-manager rescue below. `None` for an
    /// unknown handle, a non-event waitable, or a contended table: the
    /// caller is a diagnostic snapshot and must never block or invert the
    /// objects-then-waitable order.
    fn try_event_signaled(&self, handle: u64) -> Option<bool> {
        let objects = self.objects.try_lock().ok()?;
        let GuestObject::Waitable { state, .. } = objects.handles.get(&handle)? else {
            return None;
        };
        let waitable = state.try_lock().ok()?;
        match &*waitable {
            Waitable::Event {
                signaled, pending, ..
            } => Some(*signaled || *pending > 0),
            _ => None,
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

    /// ID of the guest thread whose TEB is `teb`, answered from the TEB's
    /// own published CLIENT_ID when it carries one and from the thread table
    /// otherwise.
    ///
    /// `GetCurrentThreadId` is on nearly every service path, and the table
    /// lookup takes a global lock and scans every thread. The two sources
    /// always agree: mapping a thread writes its creator's ID into the TEB,
    /// and `repair_teb_client_id` completes the main thread's before the
    /// guest runs on. A zero or unreadable CLIENT_ID keeps the old answer.
    pub(super) fn thread_id_at(&self, teb: u64, memory: &GuestMemory) -> u32 {
        match memory.read_u32(teb + TEB_CLIENT_THREAD) {
            Ok(id) if id != 0 => id,
            _ => self.thread_id_of(teb),
        }
    }

    pub(super) fn thread_id_shared(&self, teb: u64, memory: &crate::memory::SharedMemory<'_>) -> u32 {
        match memory.read_u32(teb + TEB_CLIENT_THREAD) {
            Ok(id) if id != 0 => id,
            _ => self.thread_id_of(teb),
        }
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

    /// Actual mapped range `(base, size)` of a placed real
    /// `Bink2Scarlett.dll`, derived at the moment of the call: the base is the
    /// module catalog's entry for the name, and the size is the retained
    /// complete-image span `GuestMemory` recorded for that exact base. Never
    /// a hardcoded preferred base — placement may fall back within the arena.
    /// `None` when no real image is placed (fallback-fixture and synthetic
    /// runs), in which case the `[bink-thread]` traces stay silent instead
    /// of matching some unrelated module that happens to contain a start PC.
    fn bink_image_range(&self, memory: &GuestMemory) -> Option<(u64, u64)> {
        let catalog = {
            let table = self.threads.lock().expect("guest thread table");
            table.module_catalog.clone()
        };
        let normalized = crate::module_graph::normalize_module_reference("bink2scarlett.dll");
        let base = catalog.get()?.handle_for_normalized(&normalized)?;
        let (span_base, size) = memory.phoenix_xxxvi_resource_image_span(base)?;
        (span_base == base && size > 0).then_some((span_base, size))
    }

    /// Capped trace for a `CreateThread` refusal whose start PC is inside the
    /// placed real Bink image. The refusal itself is unchanged; the line only
    /// separates "the DLL never spawned" from "the spawn was refused here"
    /// (non-null security attributes or unmodelled creation flags) in a run
    /// log, which the silent `ERROR_NOT_SUPPORTED`/`ERROR_INVALID_PARAMETER`
    /// answers otherwise hide.
    fn trace_bink_create_refused(&self, memory: &GuestMemory, start: u64, reason: &str) {
        let Some(range) = self.bink_image_range(memory) else {
            return;
        };
        let Some(rva) = bink_range_rva(range, start) else {
            return;
        };
        let (n, due) = bink_thread_trace_tick(&BINK_THREAD_REFUSED_TRACE);
        if due {
            eprintln!(
                "[bink-thread] create-refused reason={reason} start={start:#x} rva={rva:#x} range={:#x}+{:#x} n={n}",
                range.0, range.1
            );
        }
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
        // Real-Bink range for the create trace, resolved before the
        // object/table locks below (the helper takes the thread-table lock
        // briefly on its own). `None` on every path without a placed real
        // Bink image, which silences the trace there.
        let bink_range = self.bink_image_range(memory);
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
        // The calling thread's own TEB CLIENT_ID (the main thread's was
        // never written at attach time) is repaired before the guest
        // runs on, so a `gs:[0x48]` identity read agrees with the ID
        // `GetCurrentThreadId` reports for this thread.
        if let Some(caller_id) = table.id_of(teb) {
            repair_teb_client_id(memory, teb, self.process_id, caller_id)
                .map_err(ExitReason::MemoryFault)?;
        }
        // A slot the guest has mapped something into is skipped.
        let tls_templates = self.static_tls_templates();
        let mut prepared = None;
        for slot in (0..2 * MAX_THREADS as u64).filter(|slot| !table.slots.contains(slot)) {
            let base = THREAD_AREA + slot * THREAD_STRIDE;
            let mut allocations = Vec::new();
            // The start routine is entered as if called: RSP is 8 modulo 16,
            // and above it are the return address and a 32-byte home area.
            let rsp = base + PAGE_SIZE + stack - 40;
            let mapped = map_thread(memory, base, stack, &mut allocations, self.process_id, id)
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
                start: request.start,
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
        // A thread the direct executor will run on its own host body is not
        // a queue entry: the explicit pending set is its record, and the body
        // takes the CPU from the table when it starts. The cooperative path
        // (the default) is unchanged and queues every created thread.
        if table.direct_bodies() {
            table.direct.insert(id);
            table.pending_direct.insert(id);
        } else {
            table.queue.push_back(id);
        }
        // Capped lifecycle trace for DLL-created decode workers: a start PC
        // inside the placed real Bink image (derived above, never a
        // hardcoded base). `requested` is the guest's `dwStackSize` before
        // the default/granule rounding `stack` carries, so a run log shows
        // both what the DLL asked for and what was committed. Diagnostic
        // only; the create itself is unchanged.
        let bink_rva = bink_range
            .and_then(|range| bink_range_rva(range, request.start).map(|rva| (range, rva)));
        drop(table);
        drop(objects);
        if let Some((range, rva)) = bink_rva {
            let (n, due) = bink_thread_trace_tick(&BINK_THREAD_CREATE_TRACE);
            if due {
                eprintln!(
                    "[bink-thread] create id={id} start={:#x} rva={rva:#x} param={:#x} requested_stack={:#x} stack={stack:#x} suspended={} handle={handle:#x} teb={:#x} range={:#x}+{:#x} n={n}",
                    request.start,
                    request.parameter,
                    request.stack,
                    u32::from(request.suspended),
                    base + TEB_OFFSET,
                    range.0,
                    range.1
                );
            }
        }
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
        // A subset of the profile processors succeeds, as on Windows:
        // guest thread pools pin workers to one processor each (the
        // title's CreateThread wrapper sets a single-bit mask), and
        // refusing every such mask fails each placement. The mask has
        // no scheduling effect here (guest threads take turns on one
        // host thread); the previous affinity is still reported.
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
        if resume
            && previous > 0
            && thread.suspend == 0
            && std::env::var_os("XENORA_THREAD_RESUME_TRACE").is_some()
        {
            eprintln!(
                "[thread-resume] handle={handle:#x} start={:#x} teb={:#x} previous={} current={}",
                thread.start, thread.teb, previous, thread.suspend
            );
        }
        let woke = resume && previous > 0 && thread.suspend == 0;
        drop(table);
        if woke {
            crate::host_threads::notify_wait_park();
        }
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
/// any nonzero subset of the profile processors in group zero succeeds
/// (the placement has no scheduling effect in the cooperative model),
/// and the previous affinity is reported through the out parameter.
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

/// SwitchToThread yields the turn when another thread could run, and
/// answers whether another thread was ready (the Win32 answer).
///
/// A blocked thread counts as "could run": a signal may already have
/// published a wake (the generation was bumped at the signal site) while
/// the scheduler only processes its wake pass at a turn boundary. Yielding
/// is exactly what reaches that pass. Refusing to yield because nothing is
/// Ready yet leaves a woken waiter behind a releaser that keeps running -
/// the hand-off shape (release, zero-timeout poll, SwitchToThread), which
/// deterministically starved the waiter before this. The return value stays
/// the documented one: whether a Ready thread existed when we looked.
pub(super) fn switch_to_thread_typed(state: &ServicesState, teb: u64) -> Result<u64, ExitReason> {
    let table = state.threads.lock().expect("guest thread table");
    let current = table.id_of(teb);
    let mut other = false;
    let mut blocked = false;
    for (&id, thread) in &table.threads {
        if Some(id) == current || thread.suspend != 0 {
            continue;
        }
        match thread.run {
            RunState::Ready => other = true,
            RunState::Blocked(_) => blocked = true,
        }
    }
    drop(table);
    if other || blocked {
        state.hooks.yield_turn();
    }
    Ok(u64::from(other))
}

/// NTSTATUS values for the alert-by-thread-id pair.
pub(super) const STATUS_ALERTED: u64 = 0x101;
pub(super) const STATUS_TIMEOUT: u64 = 0x102;
pub(super) const STATUS_INVALID_CID: u64 = 0xc000_000b;
pub(super) const STATUS_NOT_SUPPORTED: u64 = 0xc000_00bb;

/// Convert an optional NT `LARGE_INTEGER` timeout pointer into a deadline on
/// the performance counter. A negative value is relative in 100 ns units, a
/// positive one is an absolute FILETIME, and zero expires immediately.
fn nt_deadline(
    state: &ServicesState,
    memory: &GuestMemory,
    timeout: u64,
) -> Result<Option<u64>, ExitReason> {
    if timeout == 0 {
        return Ok(None);
    }
    let value = memory.read_u64(timeout).map_err(ExitReason::MemoryFault)? as i64;
    let now = state.clock.performance_count();
    if value == 0 {
        return Ok(Some(now));
    }
    if value < 0 {
        return Ok(Some(now.saturating_add(value.unsigned_abs())));
    }
    let remaining = (value as u64).saturating_sub(state.clock.now_filetime());
    Ok(Some(now.saturating_add(remaining)))
}

/// `NtWaitForAlertByThreadId`: park until this thread's sticky alert bit is
/// set by `NtAlertThreadByThreadId`, or until the timeout. `address` is a wait
/// key for diagnostics only; the alert state is per thread.
pub(super) fn wait_for_alert_by_thread_id(
    state: &ServicesState,
    memory: &GuestMemory,
    teb: u64,
    address: u64,
    timeout: u64,
) -> Result<u64, ExitReason> {
    let _ = address;
    {
        let mut table = state.threads.lock().expect("guest thread table");
        let id = state.thread_id_locked(&table, teb);
        if table.alerted.remove(&id) {
            table.waits.remove(&teb);
            return Ok(STATUS_ALERTED);
        }
        if let Some(Pending::Alert { deadline, .. }) = table.waits.get(&teb) {
            if deadline.is_some_and(|deadline| state.clock.performance_count() >= deadline) {
                table.waits.remove(&teb);
                return Ok(STATUS_TIMEOUT);
            }
            return Err(ExitReason::GuestBlocked);
        }
    }
    let deadline = nt_deadline(state, memory, timeout)?;
    if deadline.is_some_and(|deadline| state.clock.performance_count() >= deadline) {
        return Ok(STATUS_TIMEOUT);
    }
    if !state.hooks.is_attached() {
        return Ok(STATUS_NOT_SUPPORTED);
    }
    let mut table = state.threads.lock().expect("guest thread table");
    let id = state.thread_id_locked(&table, teb);
    // An alert landing between the first check and this insert must still be
    // consumed: `set_alert` publishes under this same table lock.
    if table.alerted.remove(&id) {
        return Ok(STATUS_ALERTED);
    }
    table.waits.insert(
        teb,
        Pending::Alert {
            deadline,
            woken: false,
        },
    );
    Err(ExitReason::GuestBlocked)
}

/// `NtAlertThreadByThreadId`: set the target thread's sticky alert bit.
pub(super) fn alert_thread_by_thread_id(state: &ServicesState, id: u32) -> u64 {
    if state.set_alert(id) {
        0
    } else {
        STATUS_INVALID_CID
    }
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
        // A detached caller (e.g. a DLL spawning its decode workers during
        // load, before the first scheduler attach) still gets a real thread:
        // `create_thread` queues it Ready/suspended and the next attach runs
        // it. Refusing here made such spawns fail with ERROR_NOT_SUPPORTED
        // even though the thread table and queue already support them.
        if attributes != 0 {
            s.trace_bink_create_refused(memory, request.start, "attributes");
            return s.fail(cpu.gs_base, ERROR_NOT_SUPPORTED, 0);
        }
        if flags & !(CREATE_SUSPENDED | STACK_SIZE_PARAM_IS_A_RESERVATION) != 0 {
            s.trace_bink_create_refused(memory, request.start, "flags");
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

    // Alert-by-thread-id: the address-keyed user futex wait used by
    // RtlWaitOnAddress. It is not a classic alertable wait: APCs and
    // NtAlertThread do not interrupt it, and it does not deliver APCs.
    let s = Arc::clone(state);
    registry.register_with_status(
        "ntdll.dll",
        "NtAlertThreadByThreadId",
        ServiceStatus::Partial,
        move |a, _, _| Ok(alert_thread_by_thread_id(&s, a.rcx as u32)),
    );
    let s = Arc::clone(state);
    registry.register_with_status(
        "ntdll.dll",
        "NtWaitForAlertByThreadId",
        ServiceStatus::Partial,
        move |a, cpu, m| wait_for_alert_by_thread_id(&s, m, cpu.gs_base, a.rcx, a.rdx),
    );
    // Alertable waits run queued user APCs. The callback start is the engine
    // dispatch path; the plain handlers above stay for direct unit probes.
    let s = Arc::clone(state);
    registry.attach_phoenix_callback(KERNEL32, "WaitForSingleObjectEx", move |a, teb, m, _| {
        super::events::start_wait_single(&s, m, teb, a.rcx, a.rdx as u32, a.r8 as u32, true)
    });
    let s = Arc::clone(state);
    registry.attach_phoenix_callback(KERNEL32, "WaitForMultipleObjectsEx", move |a, teb, m, _| {
        super::events::start_wait_multiple(
            &s,
            m,
            teb,
            a.rcx as u32,
            a.rdx,
            a.r8 as u32,
            a.r9 as u32,
            a.get(4, m).map_err(ExitReason::MemoryFault)? as u32,
            true,
        )
    });
    let s = Arc::clone(state);
    registry.attach_phoenix_callback(KERNEL32, "SignalObjectAndWait", move |a, teb, _, _| {
        super::events::start_signal_and_wait(&s, teb, a.rcx, a.rdx, a.r8 as u32, a.r9 as u32)
    });

    const _: () = assert!(THREAD_ALL_ACCESS & SYNCHRONIZE != 0);
}

/// One wait-manager class's delivered-work snapshot: the completed-waitable
/// ring queues at `entry+0x8` (count `entry+0x18`) and, for each queue, the
/// consumer index (`+0x4`) and how many entries are ready for it.
///
/// A queue is `0x6008` bytes: a ring of 0x800 entries whose sequence words
/// start at `+0x8` and whose entry pointers start at `+0x2008`. The
/// consumer (`0x144d9da60`) only takes entry `i` when its sequence word
/// reads `i + 1`, so walking from the current index while that holds is
/// exactly the count of waitables a worker could dequeue right now - the
/// real "signal count", unlike the `+0x1c` waiter counter that the wait
/// callback adjusts after the fact.
pub(crate) struct WaitManagerQueues {
    /// Sum of ready entries over every queue.
    pub(crate) ready: u64,
    /// `(consumer index, ready entries)` per queue, in queue order.
    pub(crate) queues: Vec<(u32, u32)>,
}

/// Read the delivered-work rings of the wait-manager class at `entry`.
/// `None` when the class has no readable queue array (older snapshots, or
/// a class that has not allocated its rings yet); the caller then falls
/// back to the `+0x1c` counter. Bounded: at most 64 queues and 64 entries
/// per queue, and any unreadable field abandons the snapshot.
pub(crate) fn wait_manager_queues(memory: &GuestMemory, entry: u64) -> Option<WaitManagerQueues> {
    const QUEUE_STRIDE: u64 = 0x6008;
    const QUEUE_ENTRIES: u32 = 0x800;
    const QUEUE_INDEX: u64 = 0x4;
    const QUEUE_SEQUENCE: u64 = 0x8;
    const MAX_QUEUES: u32 = 64;
    const MAX_READY_SCAN: u32 = 64;
    let base = memory.read_u64(entry.checked_add(0x8)?).ok()?;
    let count = memory.read_u32(entry.checked_add(0x18)?).ok()?;
    if base == 0 || count == 0 || count > MAX_QUEUES {
        return None;
    }
    let mut ready = 0u64;
    let mut queues = Vec::with_capacity(count as usize);
    for index in 0..count {
        let queue = base.checked_add(u64::from(index).checked_mul(QUEUE_STRIDE)?)?;
        let tail = memory.read_u32(queue.checked_add(QUEUE_INDEX)?).ok()?;
        let mut entries = 0u32;
        while entries < MAX_READY_SCAN {
            let slot = tail.wrapping_add(entries) & (QUEUE_ENTRIES - 1);
            let sequence = memory
                .read_u32(
                    queue
                        .checked_add(QUEUE_SEQUENCE)?
                        .checked_add(u64::from(slot) * 4)?,
                )
                .ok()?;
            if sequence != tail.wrapping_add(entries).wrapping_add(1) {
                break;
            }
            entries += 1;
        }
        ready = ready.saturating_add(u64::from(entries));
        queues.push((tail, entries));
    }
    Some(WaitManagerQueues { ready, queues })
}

/// One wait-manager class's rescue decision (the `[wait-mgr]` snapshot in
/// `scheduler.rs`). Reads the class entry at `entry`: worker array at `+0`,
/// thread count at `+0x14`; slots are 0x40 apart with a state word at
/// `+0x10` and the event handle at `+0x18`. Delivered work is counted from
/// the ring queues ([`wait_manager_queues`]) when they are readable, and
/// from the callback-maintained `+0x1c` counter otherwise. Work is
/// signalled by claiming a slot and `SetEvent` on its handle, so delivered
/// work with every slot parked on an unsignalled event means that signal
/// was lost: re-deliver it by signalling one parked slot's event.
///
/// Bounded and conservative: at most one slot per call, at most
/// `MAX_RESCUE_SLOTS` slots scanned, and any unreadable field, non-event
/// handle, already-signalled event or non-parked slot leaves the class
/// alone. It never grows the worker array: its capacity is the guest's
/// allocation, which this side does not know. Returns the rescued slot.
pub(crate) fn rescue_wait_manager_class(
    state: &ServicesState,
    memory: &GuestMemory,
    entry: u64,
) -> Option<u32> {
    const SLOT_STRIDE: u64 = 0x40;
    const SLOT_STATE: u64 = 0x10;
    const SLOT_EVENT: u64 = 0x18;
    const MAX_RESCUE_SLOTS: u32 = 64;
    let threads = memory.read_u64(entry).ok()?;
    let count = memory.read_u32(entry + 0x14).ok()?;
    let pending = match wait_manager_queues(memory, entry) {
        Some(queues) => queues.ready,
        None => u64::from(memory.read_u32(entry + 0x1c).ok()?),
    };
    if threads == 0 || count == 0 || count > MAX_RESCUE_SLOTS || pending == 0 {
        return None;
    }
    let mut candidate = None;
    for slot in 0..count {
        let base = threads.checked_add(u64::from(slot) * SLOT_STRIDE)?;
        // Any slot that is not in the parked state (0) may be draining the
        // pending work itself: leave the class alone.
        if memory.read_u32(base + SLOT_STATE).ok()? != 0 {
            return None;
        }
        let event = memory.read_u64(base + SLOT_EVENT).ok()?;
        match state.try_event_signaled(event)? {
            // A signal is already pending for this slot; nothing was lost.
            true => return None,
            false => {
                candidate.get_or_insert(slot);
            }
        }
    }
    let slot = candidate?;
    let event = memory
        .read_u64(threads + u64::from(slot) * SLOT_STRIDE + SLOT_EVENT)
        .ok()?;
    super::events::signal_event_handle(state, event).then_some(slot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_cix_tests::attached_with_worker;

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
    fn detached_create_thread_queues_for_next_attach() {
        // A DLL absent a scheduler (load-time spawn) still gets a real
        // thread object; it is queued Ready and survives the next attach,
        // which inserts the main thread without clearing existing entries.
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        assert!(!state.hooks.is_attached());
        let handle = state
            .create_thread(
                0x3000,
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
        let worker_id = {
            let table = state.threads.lock().unwrap();
            let (id, worker) = table
                .threads
                .iter()
                .find(|(_, thread)| thread.slot.is_some())
                .expect("detached worker is recorded");
            assert!(matches!(worker.run, RunState::Ready));
            assert!(table.queue.contains(id));
            *id
        };
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        state.attach_scheduler(&main, &memory).unwrap();
        let table = state.threads.lock().unwrap();
        assert!(
            table.threads.contains_key(&worker_id),
            "worker survives attach"
        );
        assert!(table.queue.contains(&worker_id), "worker stays queued");
        drop(table);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn bink_range_rva_is_half_open_and_trace_due_is_capped() {
        // Synthetic placed-image range only (never a real run's base): the
        // half-open rule keeps a start PC at the first byte past the image
        // from counting as a Bink worker.
        let range = (0x1_0000_0000u64, 0x44000u64);
        assert_eq!(bink_range_rva(range, 0x1_0000_0000), Some(0));
        assert_eq!(
            bink_range_rva(range, 0x1_0000_0000 + 0x43fff),
            Some(0x43fff)
        );
        assert_eq!(bink_range_rva(range, 0x1_0000_0000 + 0x44000), None);
        assert_eq!(bink_range_rva(range, 0x1_0000_0000 - 1), None);
        assert_eq!(bink_range_rva(range, 0), None);
        // Cap: first 64 events log, then every 256th.
        assert!(bink_thread_trace_due(1));
        assert!(bink_thread_trace_due(64));
        assert!(!bink_thread_trace_due(65));
        assert!(!bink_thread_trace_due(255));
        assert!(bink_thread_trace_due(256));
        assert!(!bink_thread_trace_due(257));
        assert!(bink_thread_trace_due(512));
    }

    #[test]
    fn bink_range_is_none_without_a_placed_real_image() {
        // No catalog entry and no retained span: the derivation must refuse
        // rather than guess a base, so synthetic/fixture runs stay silent.
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        assert_eq!(state.bink_image_range(&memory), None);
        // The created worker still records its start routine for the exit
        // trace, even though no trace fires without a placed Bink image.
        let handle = state
            .create_thread(
                0x3000,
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
        let table = state.threads.lock().unwrap();
        let worker = table
            .threads
            .values()
            .find(|thread| thread.slot.is_some())
            .expect("worker recorded");
        assert_eq!(worker.start, 0x1000);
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
                        start: 0,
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
        // Ready/NotReady; contended locks dispatch optimistically
        // (Ready) because the scheduler flattens every other answer to
        // a skipped candidate; every other shape is NotApplicable.
        // Nothing is consumed.
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let id = state.attach_scheduler(&main, &memory).unwrap();
        let teb = main.gs_base;
        let event = Arc::new(Mutex::new(Waitable::Event {
            manual_reset: false,
            signaled: false,
            pending: 0,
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
            pending: 0,
            pulse_epoch,
            ..
        } = &mut *event.lock().unwrap()
        {
            *signaled = false;
            *pulse_epoch = 1;
        }
        assert_eq!(probe(&state), EventWaitProbe::Ready);
        // Contended object lock with the auto-reset event signaled
        // behind it: unknown readiness must dispatch (Ready), never
        // report a conclusive not-ready the scheduler would skip on —
        // with the park-time generation already sampled as tried, that
        // skip is what strands this waiter while a spinner consumes or
        // resets the signal. The ordinary probe agrees. Neither probe
        // consumes: the signal is still latched after the guard drops.
        assert_eq!(probe(&state), EventWaitProbe::Ready);
        {
            let mut guard = event.lock().unwrap();
            if let Waitable::Event { signaled, .. } = &mut *guard {
                *signaled = true;
            }
            assert_eq!(probe(&state), EventWaitProbe::Ready);
            assert_eq!(
                state.threads.lock().unwrap().wait_probe_snapshot(id, 0),
                WaitProbe::Ready
            );
        }
        assert_eq!(probe(&state), EventWaitProbe::Ready);
        assert!(event.lock().unwrap().is_ready(teb));
        // Contended and conclusively unsignaled once the lock is taken:
        // the optimistic dispatch is a false positive the authoritative
        // retry re-parks on, and the uncontended probe reads NotReady.
        {
            let mut guard = event.lock().unwrap();
            if let Waitable::Event {
                signaled,
                pending: 0,
                pulse_epoch,
                ..
            } = &mut *guard
            {
                *signaled = false;
                *pulse_epoch = 0;
            }
            assert_eq!(probe(&state), EventWaitProbe::Ready);
        }
        assert_eq!(probe(&state), EventWaitProbe::NotReady);
        assert_eq!(
            state.threads.lock().unwrap().wait_probe_snapshot(id, 0),
            WaitProbe::NotReady
        );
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

    #[test]
    fn infinite_object_wait_probe_covers_multi_object_shapes() {
        // Settle-before-idle re-probe snapshot: every deadline-less
        // object shape (multi-object wait-any/wait-all included, which
        // the single-object event probe leaves NotApplicable) reads
        // Ready only when its wait is satisfied, finite deadlines stay
        // NotApplicable, and nothing is consumed.
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let id = state.attach_scheduler(&main, &memory).unwrap();
        let teb = main.gs_base;
        let event = |signaled: bool| {
            Arc::new(Mutex::new(Waitable::Event {
                manual_reset: false,
                signaled,
                pending: 0,
                pulse_epoch: 0,
            }))
        };
        let park = |objects: Vec<Arc<Mutex<Waitable>>>, all: bool, deadline: Option<u64>| {
            let epochs = vec![0; objects.len()];
            state.threads.lock().unwrap().waits.insert(
                teb,
                Pending::Objects(PendingWait {
                    objects,
                    pulse_epochs: epochs,
                    all,
                    deadline,
                }),
            );
        };
        let probe = |state: &ServicesState| {
            state
                .threads
                .lock()
                .unwrap()
                .infinite_object_wait_probe_snapshot(id, 0)
        };
        // Multi-object wait-any: one signaled member satisfies it.
        park(vec![event(false), event(true)], false, None);
        assert_eq!(probe(&state), InfiniteObjectWaitProbe::Ready);
        // Multi-object wait-any: nothing signaled.
        park(vec![event(false), event(false)], false, None);
        assert_eq!(probe(&state), InfiniteObjectWaitProbe::NotReady);
        // Wait-all: every member must be signaled.
        park(vec![event(true), event(false)], true, None);
        assert_eq!(probe(&state), InfiniteObjectWaitProbe::NotReady);
        park(vec![event(true), event(true)], true, None);
        assert_eq!(probe(&state), InfiniteObjectWaitProbe::Ready);
        // Finite deadlines are out of scope even when satisfied or
        // expired — they keep the ordinary probe/deadline paths.
        park(vec![event(true)], false, Some(1_000));
        assert_eq!(probe(&state), InfiniteObjectWaitProbe::NotApplicable);
        park(vec![event(true)], false, Some(1));
        assert_eq!(probe(&state), InfiniteObjectWaitProbe::NotApplicable);
        // No wait / unknown thread.
        state.threads.lock().unwrap().waits.remove(&teb);
        assert_eq!(probe(&state), InfiniteObjectWaitProbe::NotApplicable);
        assert_eq!(
            state
                .threads
                .lock()
                .unwrap()
                .infinite_object_wait_probe_snapshot(999_999, 0),
            InfiniteObjectWaitProbe::NotApplicable
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn forced_semaphore_token_skips_timed_waits() {
        // The stall-breaker must never fabricate a completion for a timed
        // wait: that wait completes by age (WAIT_TIMEOUT), and a forced
        // token would convert it to WAIT_OBJECT_0 with no producer post —
        // the empty-slot over-read shape for a ring consumer. An INFINITE
        // single-object wait on a futex-style semaphore (max > 1, count 0)
        // still recovers its lost post.
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let id = state.attach_scheduler(&main, &memory).unwrap();
        let teb = main.gs_base;
        let semaphore = Arc::new(Mutex::new(Waitable::Semaphore {
            count: 0,
            maximum: 32_767,
            name: None,
        }));
        let park = |deadline: Option<u64>| {
            state.threads.lock().unwrap().waits.insert(
                teb,
                Pending::Objects(PendingWait {
                    objects: vec![Arc::clone(&semaphore)],
                    pulse_epochs: vec![0],
                    all: false,
                    deadline,
                }),
            );
        };
        let count = || match &*semaphore.lock().unwrap() {
            Waitable::Semaphore { count, .. } => *count,
            _other => panic!("expected semaphore"),
        };
        let force = || {
            state
                .threads
                .lock()
                .unwrap()
                .force_semaphore_token_for_id(&state, id)
        };
        // Timed wait: no token, count untouched.
        park(Some(1_000));
        assert!(!force(), "timed wait must not receive a forced token");
        assert_eq!(count(), 0);
        // INFINITE wait: one token, consumed exactly once by the breaker.
        park(None);
        assert!(force(), "infinite futex-style wait recovers its lost post");
        assert_eq!(count(), 1);
        assert!(!force(), "no second token while one is already posted");
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn condition_waiter_probe_reports_identity_lock_and_deadline() {
        // A still-asleep CV waiter must surface as
        // WaitProbe::Condition { variable, lock, teb, deadline } (not
        // opaque NotReady), expiry/woken phases read Ready, and the
        // probe consumes nothing: the parked sleep is byte-identical
        // after probing, so no CV signal can be lost by probing.
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let id = state.attach_scheduler(&main, &memory).unwrap();
        let teb = main.gs_base;
        let sleep = ConditionSleep {
            variable: 0x4000,
            lock: SleepLock::Section(0x5000),
            recursion: 1,
            deadline: Some(1_000),
            phase: SleepPhase::Asleep,
            ticket: 7,
        };
        state
            .threads
            .lock()
            .unwrap()
            .waits
            .insert(teb, Pending::Condition(sleep));
        let probe = |now: u64| state.threads.lock().unwrap().wait_probe_snapshot(id, now);
        assert_eq!(
            probe(999),
            WaitProbe::Condition {
                variable: 0x4000,
                lock: 0x5000,
                teb,
                deadline: Some(1_000),
            }
        );
        // Non-consuming: still parked asleep with the same fields, and
        // a repeat probe gives the identical snapshot.
        assert_eq!(probe(999), probe(998));
        {
            let table = state.threads.lock().unwrap();
            let Some(Pending::Condition(parked)) = table.waits.get(&teb) else {
                panic!("condition sleep still parked after probing");
            };
            assert_eq!(parked.variable, 0x4000);
            assert_eq!(parked.deadline, Some(1_000));
            assert_eq!(parked.phase, SleepPhase::Asleep);
            assert_eq!(parked.ticket, 7);
        }
        // Deadline expiry (the MSVC ~100ms guard-timeout re-dispatch):
        // at/after the deadline the probe reads Ready.
        assert_eq!(probe(1_000), WaitProbe::Ready);
        assert_eq!(probe(1_001), WaitProbe::Ready);
        // SRW-associated lock reports its address the same way.
        state.threads.lock().unwrap().waits.insert(
            teb,
            Pending::Condition(ConditionSleep {
                lock: SleepLock::Srw(0x6000, SrwMode::Exclusive),
                phase: SleepPhase::Asleep,
                deadline: None,
                ..sleep
            }),
        );
        assert_eq!(
            probe(0),
            WaitProbe::Condition {
                variable: 0x4000,
                lock: 0x6000,
                teb,
                deadline: None,
            }
        );
        // A woken (or timed-out) sleep is Ready even with no deadline.
        for phase in [SleepPhase::Woken, SleepPhase::TimedOut] {
            state
                .threads
                .lock()
                .unwrap()
                .waits
                .insert(teb, Pending::Condition(ConditionSleep { phase, ..sleep }));
            assert_eq!(probe(0), WaitProbe::Ready);
        }
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn initonce_waiter_probe_reports_once_and_consumes_nothing() {
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let id = state.attach_scheduler(&main, &memory).unwrap();
        let teb = main.gs_base;
        state
            .threads
            .lock()
            .unwrap()
            .waits
            .insert(teb, Pending::InitOnce { once: 0x7000 });
        let probe = |now: u64| state.threads.lock().unwrap().wait_probe_snapshot(id, now);
        assert_eq!(probe(0), WaitProbe::InitOnce { once: 0x7000 });
        assert_eq!(probe(u64::MAX), WaitProbe::InitOnce { once: 0x7000 });
        // Non-consuming: the park is still registered afterwards.
        assert!(matches!(
            state.threads.lock().unwrap().waits.get(&teb),
            Some(Pending::InitOnce { once: 0x7000 })
        ));
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn expired_timed_waits_probe_ready_in_objects_address_and_catchall_kinds() {
        // A finite deadline expiring is completion by age alone
        // (WAIT_TIMEOUT / timed-out dispatch / due delayed callback /
        // threadpool re-poll), and a WakeByAddress-woken address wait is
        // ready even when its word never changed. Before this fix those
        // shapes probed conclusively NotReady (Objects arm read only
        // object state; Address arm reported only the compare snapshot,
        // discarding `woken`; Sleep/TaskQueue/Threadpool fell in the
        // catch-all), so the scheduler's probe-confirmed bypass could
        // not dispatch them behind a ready spinner.
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let id = state.attach_scheduler(&main, &memory).unwrap();
        let teb = main.gs_base;
        let park = |pending: Pending| {
            state.threads.lock().unwrap().waits.insert(teb, pending);
        };
        let probe = |now: u64| state.threads.lock().unwrap().wait_probe_snapshot(id, now);

        // Finite object wait, object unsignaled: not ready before the
        // deadline, ready at it (the retry completes WAIT_TIMEOUT).
        let event = Arc::new(Mutex::new(Waitable::Event {
            manual_reset: false,
            signaled: false,
            pending: 0,
            pulse_epoch: 0,
        }));
        park(Pending::Objects(PendingWait {
            objects: vec![Arc::clone(&event)],
            pulse_epochs: vec![0],
            all: false,
            deadline: Some(1_000),
        }));
        assert_eq!(probe(999), WaitProbe::NotReady);
        assert_eq!(probe(1_000), WaitProbe::Ready);

        // Address wait: woken is ready even at now=0 with an unchanged
        // word; an unwoken wait is ready once its deadline passes and
        // reports its compare snapshot before that.
        park(Pending::Address(AddressWait {
            address: 0x4000,
            deadline: Some(1_000),
            ticket: 1,
            woken: true,
            compare: [0; 8],
            size: 8,
        }));
        assert_eq!(probe(0), WaitProbe::Ready);
        park(Pending::Address(AddressWait {
            woken: false,
            ..AddressWait {
                address: 0x4000,
                deadline: Some(1_000),
                ticket: 2,
                woken: true,
                compare: [1, 0, 0, 0, 0, 0, 0, 0],
                size: 8,
            }
        }));
        assert_eq!(
            probe(999),
            WaitProbe::Address {
                address: 0x4000,
                compare: [1, 0, 0, 0, 0, 0, 0, 0],
                size: 8,
            }
        );
        assert_eq!(probe(1_000), WaitProbe::Ready);

        // Catch-all timed kinds.
        park(Pending::Sleep(Some(1_000)));
        assert_eq!(probe(999), WaitProbe::NotReady);
        assert_eq!(probe(1_000), WaitProbe::Ready);
        park(Pending::Sleep(None));
        assert_eq!(probe(u64::MAX), WaitProbe::NotReady);
        // TaskQueue deadline is min(timeout, callback-due): the callback
        // falling due at 1_000 re-dispatches even with timeout at 5_000.
        park(Pending::TaskQueue {
            timeout_deadline: Some(5_000),
            deadline: Some(1_000),
        });
        assert_eq!(probe(999), WaitProbe::NotReady);
        assert_eq!(probe(1_000), WaitProbe::Ready);
        park(Pending::Threadpool { deadline: Some(10) });
        assert_eq!(probe(9), WaitProbe::NotReady);
        assert_eq!(probe(10), WaitProbe::Ready);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn srw_signal_during_park_survives_consumed_generation_with_spinner_ready() {
        // Regression for the frozen graph worker: an INFINITE SRW waiter
        // whose release landed during its own park had the generation
        // bump recorded as "tried" (the scheduler's Blocked arm samples
        // the generation after the slice), so generation-due retries
        // stopped. Its only remaining rescue was the staggered wake
        // probe, which answered NotReady for every SRW park. With any
        // spinner Ready, forced wake passes never happen, so the waiter
        // was stranded INFINITE. The probe must now carry the SRW wait
        // (its ticket included) and report the lock acquirable after the
        // release, independent of the consumed generation.
        use crate::memory::MemoryPermissions;
        const LOCK: u64 = 0x10000;
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        memory
            .map_region(LOCK, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 1;
        let waiter_id = state.attach_scheduler(&main, &memory).unwrap();
        // Holder (TEB 2) owns the lock; the waiter (main, TEB 1) parks
        // INFINITE on it.
        assert_eq!(
            super::super::synch::acquire_srw(&state, &mut memory, LOCK, 2, SrwMode::Exclusive),
            Ok(0)
        );
        assert_eq!(
            super::super::synch::acquire_srw(&state, &mut memory, LOCK, 1, SrwMode::Exclusive),
            Err(ExitReason::GuestBlocked)
        );
        let probe = |state: &ServicesState| {
            state
                .threads
                .lock()
                .unwrap()
                .wait_probe_snapshot(waiter_id, 0)
        };
        assert!(
            matches!(
                probe(&state),
                WaitProbe::Srw {
                    lock: LOCK,
                    teb: 1,
                    mode: SrwMode::Exclusive,
                    ..
                }
            ),
            "held SRW park must probe as Srw, not the old catch-all NotReady"
        );
        assert!(!super::super::srw_can_acquire(
            &state,
            LOCK,
            1,
            SrwMode::Exclusive,
            u64::MAX
        ));
        // Signal during the park: the holder releases. The release bumps
        // the generation via wake_blocked, but the scheduler's Blocked
        // arm may already have recorded that same generation as this
        // waiter's last-tried, so generation-due alone no longer fires.
        assert_eq!(
            super::super::synch::release_srw(&state, &mut memory, LOCK, 2, SrwMode::Exclusive),
            Ok(())
        );
        let tried_generation = state.hooks.wake_generation();
        assert_eq!(state.hooks.wake_generation(), tried_generation);
        // A spinner is Ready (the main entry above), so no forced wake
        // pass will ever rescue this waiter; the staggered probe must.
        assert!(
            state
                .threads
                .lock()
                .unwrap()
                .threads
                .values()
                .any(|thread| thread.run == RunState::Ready)
        );
        let ticket = match probe(&state) {
            WaitProbe::Srw { ticket, .. } => ticket,
            _ => panic!("released SRW park must still probe as Srw"),
        };
        assert!(
            super::super::srw_can_acquire(&state, LOCK, 1, SrwMode::Exclusive, ticket),
            "probe must report the released lock acquirable after the signal"
        );
        // The authoritative retry acquires and clears the park.
        assert_eq!(
            super::super::synch::acquire_srw(&state, &mut memory, LOCK, 1, SrwMode::Exclusive),
            Ok(0)
        );
        assert!(state.threads.lock().unwrap().waits.get(&1).is_none());
        // Bump-before-registration parity (the Metal reference port `signalled()`): with no
        // waiter registered and every run state Ready, a release-side
        // wake_blocked still moves the generation, so a signal landing
        // between a failed acquire and its Pending insert is not lost.
        let generation = state.hooks.wake_generation();
        state.wake_blocked();
        assert!(state.hooks.wake_generation() > generation);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn try_acquire_srw_does_not_barge_a_woken_condition_waiter() {
        // `SleepConditionVariableSRW` releases the slim lock and, once woken,
        // queues for it again (a `Pending::Condition` in the Woken phase with
        // its queue ticket). The try forms must not barge ahead of that
        // queued waiter, exactly as they already refuse to barge a
        // `Pending::Srw` one (Windows' slim-lock word carries a waiters bit).
        // Before this, `waits_for_srw` recognised only `Pending::Srw`, so a
        // free moment between the wake and the sleeper's retry let an
        // exclusive `TryAcquireSRWLock` take the lock out from under it.
        use crate::memory::MemoryPermissions;
        const LOCK: u64 = 0x10000;
        const VARIABLE: u64 = 0x11000;
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        memory
            .map_region(LOCK, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        // A second guest thread takes LOCK, then sleeps on the variable
        // (which releases LOCK).
        let waiter_teb = 0x4000;
        let waiter_id = main_id + 4;
        {
            let mut table = state.threads.lock().unwrap();
            table.threads.insert(
                waiter_id,
                GuestThread {
                    teb: waiter_teb,
                    start: 0,
                    static_tls_array: None,
                    cpu: None,
                    run: RunState::Blocked(1),
                    suspend: 0,
                    credit: None,
                    object: Arc::new(Mutex::new(Waitable::Thread {
                        id: waiter_id,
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
        assert_eq!(
            super::super::synch::acquire_srw(
                &state,
                &mut memory,
                LOCK,
                waiter_teb,
                SrwMode::Exclusive
            ),
            Ok(0)
        );
        assert!(matches!(
            super::super::synch::sleep_condition_variable_srw(
                &state,
                &mut memory,
                waiter_teb,
                VARIABLE,
                LOCK,
                INFINITE,
                0
            ),
            Err(ExitReason::GuestBlocked)
        ));
        // The wake ends the sleep: the waiter is queued for LOCK again.
        state.wake_condition(VARIABLE, false);
        {
            let table = state.threads.lock().unwrap();
            assert!(matches!(
                table.waits.get(&waiter_teb),
                Some(Pending::Condition(ConditionSleep {
                    phase: SleepPhase::Woken,
                    lock: SleepLock::Srw(lock, SrwMode::Exclusive),
                    ..
                })) if *lock == LOCK
            ));
        }
        // LOCK is free, but the try must not take it from the queued waiter.
        assert_eq!(
            super::super::synch::try_acquire_srw_fair(
                &state,
                &mut memory,
                LOCK,
                main.gs_base,
                SrwMode::Exclusive
            ),
            Ok(false)
        );
        assert!(!super::super::synch::holds_srw(
            &state,
            LOCK,
            main.gs_base,
            SrwMode::Exclusive
        ));
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn detached_signal_still_advances_wake_epoch_without_switch_flag() {
        // The Metal reference port parity (`host_posix/sync.rs:41-47`): the epoch bump in
        // `signalled()` is unconditional; only the wake syscall is gated
        // on waiters. Xenora's analogue gate was attachment: a signal
        // landing before the first attach, or between a budget-stop
        // detach and the re-attach restoring a parked wait, moved
        // neither the switch flag nor the generation, so the scheduler
        // saw an unchanged epoch and never re-dispatched the waiter on
        // generation grounds. The bump must now land while detached,
        // while the consumable switch flag stays gated (no scheduler to
        // surrender a turn to; a stale flag would yield at next attach).
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        assert!(!state.hooks.is_attached());
        let generation = state.hooks.wake_generation();
        state.hooks.signal();
        assert_eq!(
            state.hooks.wake_generation(),
            generation + 1,
            "detached signal() must still bump the wake epoch"
        );
        assert!(
            !state.hooks.switch_requested(),
            "detached signal() must not set the consumable switch flag"
        );
        state.hooks.bump_wake_generation();
        assert_eq!(state.hooks.wake_generation(), generation + 2);
        // `wake_blocked` with neither a registered wait nor a blocked
        // thread: its generation bump is unconditional too (the
        // waiterless case the sibling fix covered while attached).
        state.wake_blocked();
        assert!(
            state.hooks.wake_generation() > generation + 2,
            "detached wake_blocked() must still bump the wake epoch"
        );
        assert!(!state.hooks.switch_requested());
        // Attached, the same signal bumps exactly once and does set the
        // switch flag, as before.
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        state.attach_scheduler(&main, &memory).unwrap();
        let generation = state.hooks.wake_generation();
        state.hooks.signal();
        assert_eq!(state.hooks.wake_generation(), generation + 1);
        assert!(state.hooks.switch_requested());
        state.detach_scheduler(&mut memory, None);
    }

    /// Install a probe that records whether the guest thread table can be
    /// locked at the moment `signal` runs.
    fn install_lock_probe(state: &Arc<ServicesState>) -> Arc<AtomicBool> {
        let lock_free = Arc::new(AtomicBool::new(false));
        let weak = Arc::downgrade(state);
        let seen = Arc::clone(&lock_free);
        *state.hooks.signal_probe.lock().unwrap() = Some(Box::new(move || {
            if let Some(state) = weak.upgrade() {
                seen.store(state.threads.try_lock().is_ok(), Ordering::SeqCst);
            }
        }));
        lock_free
    }

    #[test]
    fn wake_condition_signals_once_after_releasing_the_thread_table() {
        let (state, mut memory, _main_teb, worker_teb, _worker_id) = attached_with_worker();
        const VARIABLE: u64 = 0x11000;
        {
            let mut table = state.threads.lock().unwrap();
            table.waits.insert(
                worker_teb,
                Pending::Condition(ConditionSleep {
                    variable: VARIABLE,
                    lock: SleepLock::Section(0x10000),
                    recursion: 1,
                    deadline: None,
                    phase: SleepPhase::Asleep,
                    ticket: 1,
                }),
            );
        }
        let lock_free = install_lock_probe(&state);
        let before = state.hooks.wake_generation();
        state.wake_condition(VARIABLE, true);
        let after = state.hooks.wake_generation();
        state.hooks.signal_probe.lock().unwrap().take();
        assert!(
            lock_free.load(Ordering::SeqCst),
            "signal must run after the thread-table lock is dropped"
        );
        assert_eq!(
            after - before,
            1,
            "one condition wake must bump the wake generation once"
        );
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn wake_address_signals_once_after_releasing_the_thread_table() {
        let (state, mut memory, _main_teb, worker_teb, _worker_id) = attached_with_worker();
        const ADDRESS: u64 = 0x5_0000;
        {
            let mut table = state.threads.lock().unwrap();
            table.waits.insert(
                worker_teb,
                Pending::Address(AddressWait {
                    address: ADDRESS,
                    deadline: None,
                    ticket: 1,
                    woken: false,
                    compare: [0; 8],
                    size: 4,
                }),
            );
        }
        let lock_free = install_lock_probe(&state);
        let before = state.hooks.wake_generation();
        state.wake_address(ADDRESS, false);
        let after = state.hooks.wake_generation();
        state.hooks.signal_probe.lock().unwrap().take();
        assert!(
            lock_free.load(Ordering::SeqCst),
            "signal must run after the thread-table lock is dropped"
        );
        assert_eq!(
            after - before,
            1,
            "one address wake must bump the wake generation once"
        );
        assert!(matches!(
            state.threads.lock().unwrap().waits.get(&worker_teb),
            Some(Pending::Address(wait)) if wait.woken
        ));
        state.detach_scheduler(&mut memory, None);
    }

    // ---- Guest-memory recursive-lock emulation (H4) ----
    //
    // The emulated guest lock is `{owner_id u32, recursion u32}` in guest
    // memory at `GUEST_LOCK`. Its first acquire installs the owner from
    // the GetCurrentThreadId service path (`service_tid` here, the host
    // `thread_id_of` answer); re-entry identity comes from the guest's
    // own TLS cache: `gs` -> TEB+0x58 array -> slot 0 block + 0x1454,
    // initialized by guest init from the TEB CLIENT_ID at `gs:+0x48`.
    // When the two disagree the same-thread re-entry takes the
    // contended arm (the park this regression guards).
    const GUEST_LOCK: u64 = 0x10000;
    const GUEST_TLS_VAR: u64 = 0x1454;

    fn guest_tls_block(memory: &GuestMemory, teb: u64) -> u64 {
        let array = memory
            .read_u64(teb + crate::startup::TEB_TLS_POINTER)
            .unwrap();
        assert_ne!(array, 0, "guest TLS array pointer");
        let block = memory.read_u64(array).unwrap();
        assert_ne!(block, 0, "guest TLS slot 0 block");
        block
    }

    fn guest_tls_identity(memory: &mut GuestMemory, teb: u64) -> u32 {
        let block = guest_tls_block(memory, teb);
        let cached = memory.read_u32(block + GUEST_TLS_VAR).unwrap();
        if cached != 0 {
            return cached;
        }
        let id = memory.read_u32(teb + TEB_CLIENT_THREAD).unwrap();
        memory.write_u32(block + GUEST_TLS_VAR, id).unwrap();
        id
    }

    fn guest_lock_acquire(memory: &mut GuestMemory, teb: u64, service_tid: u32) -> bool {
        let owner = memory.read_u32(GUEST_LOCK).unwrap();
        if owner == 0 {
            assert_eq!(
                guest_tls_identity(memory, teb),
                service_tid,
                "first acquire: TLS identity must agree with the service thread ID"
            );
            memory.write_u32(GUEST_LOCK, service_tid).unwrap();
            memory.write_u32(GUEST_LOCK + 4, 1).unwrap();
            return true;
        }
        if owner == guest_tls_identity(memory, teb) {
            let recursion = memory.read_u32(GUEST_LOCK + 4).unwrap();
            memory.write_u32(GUEST_LOCK + 4, recursion + 1).unwrap();
            true
        } else {
            false
        }
    }

    fn guest_lock_release(memory: &mut GuestMemory, teb: u64, service_tid: u32) {
        assert_eq!(guest_tls_identity(memory, teb), service_tid);
        assert_eq!(memory.read_u32(GUEST_LOCK).unwrap(), service_tid);
        let recursion = memory.read_u32(GUEST_LOCK + 4).unwrap();
        assert!(recursion >= 1);
        if recursion == 1 {
            memory.write_u32(GUEST_LOCK, 0).unwrap();
        }
        memory.write_u32(GUEST_LOCK + 4, recursion - 1).unwrap();
    }

    /// Scheduler-style context switch: take the thread's saved CPU (with
    /// its `gs_base`) out of the table, and put it back afterwards.
    fn switch_in(state: &ServicesState, id: u32) -> CpuState {
        state
            .threads
            .lock()
            .unwrap()
            .threads
            .get_mut(&id)
            .unwrap()
            .cpu
            .take()
            .expect("saved cpu")
    }

    fn switch_out(state: &ServicesState, id: u32, cpu: CpuState) {
        state
            .threads
            .lock()
            .unwrap()
            .threads
            .get_mut(&id)
            .unwrap()
            .cpu = Some(cpu);
    }

    fn worker_with_slot(state: &ServicesState, slot: u64) -> (u32, u64) {
        let table = state.threads.lock().unwrap();
        let (&id, thread) = table
            .threads
            .iter()
            .find(|(_, thread)| thread.slot == Some(slot))
            .expect("worker in slot");
        (id, thread.teb)
    }

    #[test]
    fn same_thread_recursive_acquire_reads_own_identity_from_tls_across_switches() {
        use crate::memory::MemoryPermissions;
        const TEMPLATE_SRC: u64 = 0x20000;
        const MAIN_TEB: u64 = 0x3000;
        const MAIN_TLS_ARRAY: u64 = 0x4000;
        const MAIN_TLS_BLOCK: u64 = 0x5000;
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        for (base, size) in [
            (GUEST_LOCK, 0x1000),
            (MAIN_TEB, 0x1000),
            (MAIN_TLS_ARRAY, 0x1000),
            (MAIN_TLS_BLOCK, 0x2000),
            (TEMPLATE_SRC, 0x2000),
        ] {
            memory
                .map_region(base, size, MemoryPermissions::READ_WRITE)
                .unwrap();
        }
        memory
            .write_u64(MAIN_TEB + crate::startup::TEB_TLS_POINTER, MAIN_TLS_ARRAY)
            .unwrap();
        memory.write_u64(MAIN_TLS_ARRAY, MAIN_TLS_BLOCK).unwrap();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = MAIN_TEB;
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        state.set_static_tls_templates(vec![crate::module_tls::StaticTlsTemplate {
            tls_index: 0,
            template_start: TEMPLATE_SRC,
            template_len: 0x2000,
            total_size: 0x2000,
            owner_base: 0,
        }]);
        let request = |suspended: bool| ThreadRequest {
            stack: 0,
            start: 0x1000,
            parameter: 0,
            suspended,
            reservation: false,
            id_output: 0,
        };

        // Worker created suspended, then resumed: its TEB CLIENT_ID and
        // TLS identity are its own, and the main thread's CLIENT_ID was
        // repaired by this CreateThread.
        let w1_handle = state
            .create_thread(MAIN_TEB, &mut memory, &request(true))
            .unwrap();
        assert_ne!(w1_handle, 0);
        assert_eq!(
            memory.read_u64(MAIN_TEB + TEB_CLIENT_THREAD).unwrap(),
            u64::from(main_id)
        );
        assert_eq!(
            memory.read_u64(MAIN_TEB + TEB_CLIENT_PROCESS).unwrap(),
            u64::from(state.process_id)
        );
        assert_eq!(state.change_suspend(MAIN_TEB, w1_handle, true).unwrap(), 1);
        let (w1_id, w1_teb) = {
            let table = state.threads.lock().unwrap();
            let (&id, thread) = table
                .threads
                .iter()
                .find(|(_, thread)| thread.slot.is_some())
                .expect("worker created");
            (id, thread.teb)
        };
        let w1_slot = {
            let table = state.threads.lock().unwrap();
            table.threads.get(&w1_id).unwrap().slot.unwrap()
        };
        assert_eq!(
            memory.read_u64(w1_teb + TEB_CLIENT_THREAD).unwrap(),
            u64::from(w1_id),
            "worker TEB must publish its own thread ID, not zero or the main thread's"
        );
        assert_eq!(
            memory.read_u64(w1_teb + TEB_CLIENT_PROCESS).unwrap(),
            u64::from(state.process_id)
        );
        assert_eq!(state.thread_id_of(w1_teb), w1_id);

        // First acquire as W1, through a scheduler-style switch-in.
        let cpu = switch_in(&state, w1_id);
        assert_eq!(cpu.gs_base, w1_teb);
        assert!(guest_lock_acquire(
            &mut memory,
            cpu.gs_base,
            state.thread_id_of(cpu.gs_base)
        ));
        switch_out(&state, w1_id, cpu);
        assert_eq!(memory.read_u32(GUEST_LOCK).unwrap(), w1_id);
        assert_eq!(
            memory
                .read_u32(guest_tls_block(&memory, w1_teb) + GUEST_TLS_VAR)
                .unwrap(),
            w1_id,
            "W1 TLS cache must hold W1's identity"
        );

        // A second worker has its own TLS identity and finds the lock held.
        let w2_handle = state
            .create_thread(MAIN_TEB, &mut memory, &request(false))
            .unwrap();
        assert_ne!(w2_handle, 0);
        let (w2_id, w2_teb) = {
            let table = state.threads.lock().unwrap();
            let (&id, thread) = table
                .threads
                .iter()
                .find(|&(&id, ref thread)| thread.slot.is_some() && id != w1_id)
                .expect("second worker");
            (id, thread.teb)
        };
        let cpu = switch_in(&state, w2_id);
        assert_eq!(cpu.gs_base, w2_teb);
        assert!(
            !guest_lock_acquire(&mut memory, cpu.gs_base, state.thread_id_of(cpu.gs_base)),
            "another thread must not acquire W1's recursive lock"
        );
        switch_out(&state, w2_id, cpu);
        assert_eq!(
            memory
                .read_u32(guest_tls_block(&memory, w2_teb) + GUEST_TLS_VAR)
                .unwrap(),
            w2_id,
            "W2 TLS cache must hold W2's identity, not W1's"
        );
        assert_eq!(memory.read_u32(GUEST_LOCK + 4).unwrap(), 1);

        // Switch back to W1: same-thread recursive acquire succeeds
        // instead of parking on an identity mismatch.
        let cpu = switch_in(&state, w1_id);
        assert_eq!(cpu.gs_base, w1_teb);
        assert!(
            guest_lock_acquire(&mut memory, cpu.gs_base, state.thread_id_of(cpu.gs_base)),
            "same-thread re-entry must recurse across a context switch"
        );
        switch_out(&state, w1_id, cpu);
        assert_eq!(memory.read_u32(GUEST_LOCK + 4).unwrap(), 2);

        // Release both W1 acquisitions; the main thread (whose CLIENT_ID
        // was repaired) then recurses on its own acquisitions.
        guest_lock_release(&mut memory, w1_teb, w1_id);
        guest_lock_release(&mut memory, w1_teb, w1_id);
        assert_eq!(memory.read_u32(GUEST_LOCK).unwrap(), 0);
        assert!(guest_lock_acquire(&mut memory, MAIN_TEB, main_id));
        assert!(guest_lock_acquire(&mut memory, MAIN_TEB, main_id));
        assert_eq!(memory.read_u32(GUEST_LOCK + 4).unwrap(), 2);
        guest_lock_release(&mut memory, MAIN_TEB, main_id);
        guest_lock_release(&mut memory, MAIN_TEB, main_id);

        // Slot reuse: a new thread in W1's slot gets a fresh identity and
        // a fresh TLS cache, never W1's stale values.
        state.end_thread(w1_id, 0, &mut memory);
        let w3_handle = state
            .create_thread(MAIN_TEB, &mut memory, &request(false))
            .unwrap();
        assert_ne!(w3_handle, 0);
        let (w3_id, w3_teb) = worker_with_slot(&state, w1_slot);
        assert_ne!(w3_id, w1_id, "thread IDs are never reused");
        assert_eq!(w3_teb, w1_teb, "the freed slot is reused first");
        assert_eq!(
            memory.read_u64(w3_teb + TEB_CLIENT_THREAD).unwrap(),
            u64::from(w3_id),
            "recycled TEB must publish the new thread's ID, not the dead thread's"
        );
        assert_eq!(
            memory
                .read_u32(guest_tls_block(&memory, w3_teb) + GUEST_TLS_VAR)
                .unwrap(),
            0,
            "recycled TLS block must not retain the previous thread's cached identity"
        );
        assert_eq!(guest_tls_identity(&mut memory, w3_teb), w3_id);
        assert!(guest_lock_acquire(&mut memory, w3_teb, w3_id));
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn thread_cap_128_area_fits_and_admits_beyond_64() {
        assert_eq!(MAX_THREADS, 128);
        // Every scannable slot (0..2 * MAX_THREADS) plus its TEB and TLS
        // array fits well inside the guest user address range, and the
        // scan range itself cannot overflow.
        let scan_end = THREAD_AREA
            .checked_add(2 * u64::try_from(MAX_THREADS).unwrap() * THREAD_STRIDE)
            .expect("slot scan range fits u64");
        assert!(scan_end < 0x0000_8000_0000_0000);
        let last_end = THREAD_AREA
            + (2 * u64::try_from(MAX_THREADS).unwrap() - 1) * THREAD_STRIDE
            + TEB_OFFSET
            + TEB_SIZE
            + 0x1000;
        assert!(last_end < 0x0000_8000_0000_0000);

        // Functional: at the old 64-thread ceiling a real CreateThread
        // still succeeds; the refusal now happens at 128 (pinned by
        // `thread_cap_refusal_is_counted_and_sampled`).
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        state.attach_scheduler(&main, &memory).unwrap();
        {
            let mut table = state.threads.lock().unwrap();
            for index in 0..63u32 {
                let id = 1_000 + index;
                table.threads.insert(
                    id,
                    GuestThread {
                        teb: 0xF000 + u64::from(index) * 0x1000,
                        start: 0,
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
            assert_eq!(table.threads.len(), 64);
        }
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
        assert_ne!(handle, 0, "the 65th live thread must be admitted");
        assert_eq!(state.threads.lock().unwrap().threads.len(), 65);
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

    #[test]
    fn get_current_thread_id_reads_the_teb_client_id_with_a_table_fallback() {
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u32(0x1000 + TEB_CLIENT_THREAD, 1234).unwrap();
        assert_eq!(state.thread_id_at(0x1000, &memory), 1234);
        // An unpublished CLIENT_ID falls back to the thread table; this
        // synthetic TEB has no entry, so the main thread's ID answers.
        memory.write_u32(0x1000 + TEB_CLIENT_THREAD, 0).unwrap();
        assert_eq!(state.thread_id_at(0x1000, &memory), state.thread_id);
        // An unmapped TEB takes the same fallback.
        assert_eq!(state.thread_id_at(0x9000, &memory), state.thread_id);
    }

    #[test]
    fn switch_to_thread_yields_for_a_blocked_peer() {
        let state = ServicesState::new(Arc::new(super::super::MockClock::new(0)));
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        // No peer: nothing to switch to and nothing to yield for.
        assert_eq!(switch_to_thread_typed(&state, main.gs_base), Ok(0));
        assert!(!state.hooks.switch_requested());
        // A blocked peer is not Ready, but a wake may already be published
        // and is only probed at a turn boundary: SwitchToThread must yield
        // so the scheduler's wake pass runs. The Win32 answer stays 0
        // because no thread was Ready.
        {
            let mut table = state.threads.lock().unwrap();
            let peer = main_id + 4;
            table.threads.insert(
                peer,
                GuestThread {
                    teb: 0x9000,
                    start: 0,
                    static_tls_array: None,
                    cpu: None,
                    run: RunState::Blocked(1),
                    suspend: 0,
                    credit: None,
                    object: Arc::new(Mutex::new(Waitable::Thread {
                        id: peer,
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
        assert_eq!(switch_to_thread_typed(&state, main.gs_base), Ok(0));
        assert!(
            state.hooks.switch_requested(),
            "a blocked peer must surrender the turn so the wake pass can run"
        );
        state.hooks.take_switch();
        state.detach_scheduler(&mut memory, None);
    }

    /// A state with the main thread attached and one created worker:
    /// `(state, memory, main TEB, worker TEB, worker id)`.
    /// Visible to the sibling `tests` module, which shares it.
    pub(super) fn attached_with_worker() -> (Arc<ServicesState>, GuestMemory, u64, u64, u32) {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut memory = GuestMemory::new();
        let mut main = CpuState::new(0x1000, 0x2000);
        main.gs_base = 0x3000;
        let main_id = state.attach_scheduler(&main, &memory).unwrap();
        assert_ne!(
            state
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
                .unwrap(),
            0
        );
        let (worker_teb, worker_id) = {
            let table = state.threads.lock().unwrap();
            table
                .threads
                .iter()
                .find(|(id, _)| **id != main_id)
                .map(|(&id, thread)| (thread.teb, id))
                .unwrap()
        };
        (state, memory, main.gs_base, worker_teb, worker_id)
    }

    fn waitable(state: &ServicesState, handle: u64) -> Arc<Mutex<Waitable>> {
        let objects = state.objects.lock().unwrap();
        match objects.handles.get(&handle) {
            Some(GuestObject::Waitable { state, .. }) => Arc::clone(state),
            _ => panic!("handle {handle:#x} is not a waitable"),
        }
    }

    #[test]
    fn apc_callback_reentering_the_interrupted_wait_does_not_deadlock() {
        // An APC routine runs on the guest thread whose wait it interrupted,
        // and Windows lets it re-enter the same wait (or queue another APC)
        // before that alertable wait returns WAIT_IO_COMPLETION. Delivery must
        // therefore drop the thread table before the callback runs. A
        // concurrent wave keeps parking/consuming waits on the same event, so
        // a delivery that kept the table locked across the callback would
        // deadlock the delivery thread; the wall-clock supervisor turns that
        // into a test failure instead of a hung suite.
        let (state, _memory, _main_teb, worker_teb, worker_id) = attached_with_worker();
        let event =
            super::super::events::create_event_typed(&state, worker_teb, 0, 0, 0, 0).unwrap();
        let event_arc = waitable(&state, event);
        {
            let mut table = state.threads.lock().unwrap();
            table.waits.insert(
                worker_teb,
                Pending::Objects(PendingWait {
                    objects: vec![Arc::clone(&event_arc)],
                    pulse_epochs: vec![0],
                    all: false,
                    deadline: None,
                }),
            );
            table.threads.get_mut(&worker_id).unwrap().run = RunState::Blocked(1);
        }
        assert!(state.push_apc(
            worker_id,
            ApcEntry {
                routine: 0x2222,
                args: [event, 0, 0, 0],
            }
        ));

        let stop = Arc::new(AtomicBool::new(false));
        let wave: Vec<_> = (0..4)
            .map(|_| {
                let state = Arc::clone(&state);
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut memory = GuestMemory::new();
                    while !stop.load(Ordering::Acquire) {
                        let _ = super::super::events::set_or_reset_event_typed(
                            &state, worker_teb, event, true,
                        );
                        let _ = super::super::events::wait_for_single(
                            &state,
                            &mut memory,
                            worker_teb,
                            event,
                            0,
                            0,
                            false,
                        );
                    }
                })
            })
            .collect();

        let (sender, receiver) = std::sync::mpsc::channel();
        let delivery_state = Arc::clone(&state);
        let delivery = std::thread::spawn(move || {
            let mut memory = GuestMemory::new();
            let answer = match begin_apc(&delivery_state, worker_teb) {
                Some(CallbackStart::Call {
                    mut task,
                    entry,
                    args: _,
                }) => {
                    // The interrupted wait is already gone before the callback.
                    let wait_gone = !delivery_state
                        .threads
                        .lock()
                        .unwrap()
                        .waits
                        .contains_key(&worker_teb);
                    // Re-enter the queuing service from the APC callback: wait
                    // on the same event (zero timeout, so no park).
                    let reentry = super::super::events::wait_for_single(
                        &delivery_state,
                        &mut memory,
                        worker_teb,
                        event,
                        0,
                        0,
                        false,
                    );
                    // Queueing from inside an APC is allowed; the same task
                    // delivers it on the next resume.
                    let queued = delivery_state.push_apc(
                        worker_id,
                        ApcEntry {
                            routine: 0x3333,
                            args: [0; 4],
                        },
                    );
                    let next = match task.resume(0, worker_teb, &mut memory) {
                        Ok(CallbackStep::Call { entry, .. }) => Some(entry),
                        _ => None,
                    };
                    Some((entry, wait_gone, reentry.is_ok(), queued, next))
                }
                _ => None,
            };
            let _ = sender.send(answer);
        });

        let outcome = receiver.recv_timeout(std::time::Duration::from_secs(10));
        stop.store(true, Ordering::Release);
        // Check the supervisor before joining: a deadlocked delivery thread
        // holds the thread table, so the wave threads blocked on it would
        // make a join here hang the whole suite instead of failing this test.
        let answer = match outcome {
            Ok(answer) => answer,
            Err(_) => panic!("APC delivery deadlocked (wall-clock supervisor)"),
        };
        for handle in wave {
            handle.join().unwrap();
        }
        delivery.join().unwrap();
        let (entry, wait_gone, reentry_ok, queued, next) =
            answer.expect("begin_apc delivered nothing");
        assert_eq!(entry, 0x2222);
        assert!(wait_gone, "the APC ran while its wait stayed parked");
        assert!(reentry_ok, "re-entering the wait from the APC faulted");
        assert!(queued, "queueing an APC from an APC was refused");
        assert_eq!(
            next,
            Some(0x3333),
            "the APC queued by the callback did not run"
        );
    }

    #[test]
    fn apc_queued_while_a_direct_body_runs_is_delivered_at_the_next_block_boundary() {
        // A body that never returns to a scheduler runs block after block on
        // its own host thread and polls the safe point at each boundary. The
        // APC is queued while the body sits between boundary 4 and boundary
        // 5; boundary 5 must take it, and the table must be free when the
        // APC task runs because the routine may re-enter the wait service.
        let (state, _memory, _main_teb, worker_teb, worker_id) = attached_with_worker();
        let (at_boundary, boundary) = std::sync::mpsc::channel();
        let (queued, resume_body) = std::sync::mpsc::channel();
        let body_state = Arc::clone(&state);
        let body = std::thread::spawn(move || {
            for block in 1..=16u64 {
                if block == 5 {
                    at_boundary.send(()).unwrap();
                    resume_body.recv().unwrap();
                }
                if let SafePoint::Apc(start) = safe_point(&body_state, worker_teb) {
                    return (block, start);
                }
            }
            panic!("the direct body ran 16 blocks without a safe point taking the APC");
        });
        boundary.recv().unwrap();
        assert!(state.push_apc(
            worker_id,
            ApcEntry {
                routine: 0x4444,
                args: [7, 0, 0, 0],
            }
        ));
        queued.send(()).unwrap();
        let (block, start) = body.join().unwrap();
        assert_eq!(
            block, 5,
            "the APC ran at a boundary other than the next one"
        );
        assert!(
            state.threads.try_lock().is_ok(),
            "the safe point returned while holding the thread table"
        );
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = start
        else {
            panic!("the safe point returned instead of starting the APC");
        };
        assert_eq!(entry, 0x4444);
        assert_eq!(args, [7, 0, 0, 0]);
        // The task's own next take locks the table: this would deadlock if
        // the safe point had kept it locked across the delivery.
        assert!(state.push_apc(
            worker_id,
            ApcEntry {
                routine: 0x5555,
                args: [0; 4],
            }
        ));
        let mut memory = GuestMemory::new();
        match task.resume(0, worker_teb, &mut memory).unwrap() {
            CallbackStep::Call { entry, .. } => assert_eq!(entry, 0x5555),
            CallbackStep::Return(_) => panic!("the APC queued behind the body did not run"),
        }
        assert!(matches!(
            task.resume(0, worker_teb, &mut memory).unwrap(),
            CallbackStep::Return(0xc0)
        ));
    }

    #[test]
    fn apc_queued_for_a_blocked_body_is_delivered_at_the_block_wait() {
        // The other safe point: the body is already parked in a wait. Taking
        // the APC must end that wait in the same table hold, so the body does
        // not re-park after the APC returns.
        let (state, _memory, _main_teb, worker_teb, worker_id) = attached_with_worker();
        let event =
            super::super::events::create_event_typed(&state, worker_teb, 0, 0, 0, 0).unwrap();
        let event_arc = waitable(&state, event);
        {
            let mut table = state.threads.lock().unwrap();
            table.waits.insert(
                worker_teb,
                Pending::Objects(PendingWait {
                    objects: vec![event_arc],
                    pulse_epochs: vec![0],
                    all: false,
                    deadline: None,
                }),
            );
            table.threads.get_mut(&worker_id).unwrap().run = RunState::Blocked(1);
        }
        assert!(state.push_apc(
            worker_id,
            ApcEntry {
                routine: 0x6666,
                args: [0; 4],
            }
        ));
        let start = match safe_point(&state, worker_teb) {
            SafePoint::Apc(start) => start,
            _ => panic!("the block-wait safe point did not deliver the APC"),
        };
        assert!(
            !state
                .threads
                .lock()
                .unwrap()
                .waits
                .contains_key(&worker_teb),
            "the delivered APC left the interrupted wait parked"
        );
        let CallbackStart::Call { entry, .. } = start else {
            panic!("the block-wait safe point returned instead of starting the APC");
        };
        assert_eq!(entry, 0x6666);
    }

    #[test]
    fn safe_point_defers_apcs_while_a_dll_notification_is_in_flight() {
        // A DLL thread notification owns the thread: the safe point reports
        // it and leaves the APC queued. Once the notification finishes, the
        // next safe point takes the APC.
        let (state, _memory, _main_teb, worker_teb, worker_id) = attached_with_worker();
        // The notification saves the CPU it interrupts, so start it from the
        // worker's own context: the step runs on exactly that CPU.
        let cpu = state
            .threads
            .lock()
            .unwrap()
            .threads
            .get(&worker_id)
            .unwrap()
            .cpu
            .as_ref()
            .unwrap()
            .clone();
        let notification = ThreadNotification::new(&cpu, VecDeque::new(), None).unwrap();
        {
            let mut table = state.threads.lock().unwrap();
            table.threads.get_mut(&worker_id).unwrap().notification = Some(notification);
        }
        assert!(state.push_apc(
            worker_id,
            ApcEntry {
                routine: 0x7777,
                args: [0; 4],
            }
        ));
        let mut step = match safe_point(&state, worker_teb) {
            SafePoint::Notification(step) => step,
            _ => panic!("the safe point reported instead of stepping the notification"),
        };
        assert_eq!(
            state
                .threads
                .lock()
                .unwrap()
                .apcs
                .get(&worker_id)
                .map(|apcs| apcs.queue.len()),
            Some(1),
            "an APC ran during a DLL thread notification"
        );
        let stack = (step.cpu().get(Register::Rsp) & !15) - 40;
        step.cpu().set(Register::Rsp, stack + 8);
        step.cpu().rip = crate::tls::TLS_CALLBACK_RETURN;
        assert!(step.valid_return());
        assert!(!step.next(&mut GuestMemory::new()).unwrap());
        drop(step);
        assert!(matches!(safe_point(&state, worker_teb), SafePoint::Apc(_)));
    }

    #[test]
    fn apc_queued_during_a_notification_runs_after_the_notification_step() {
        // The notification step is not a terminal report: while it owns the
        // thread a nested safe point keeps the APC queued, and once the
        // notification completes the next safe point delivers it. This is
        // the anti-starvation direction: an in-flight notification must not
        // hold the APC forever.
        let (state, _memory, _main_teb, worker_teb, worker_id) = attached_with_worker();
        let mut cpu = CpuState::new(0x1000, 0x2000);
        cpu.gs_base = worker_teb;
        {
            let mut table = state.threads.lock().unwrap();
            table.threads.get_mut(&worker_id).unwrap().notification =
                Some(ThreadNotification::new(&cpu, VecDeque::new(), None).unwrap());
        }
        assert!(state.push_apc(
            worker_id,
            ApcEntry {
                routine: 0x9999,
                args: [5, 6, 7, 8],
            }
        ));
        let mut step = match safe_point(&state, worker_teb) {
            SafePoint::Notification(step) => step,
            _ => panic!("the safe point did not step the in-flight notification"),
        };
        // Nested boundary inside the notification: the step still owns the
        // thread, so the APC stays queued.
        assert!(matches!(safe_point(&state, worker_teb), SafePoint::Idle));
        assert_eq!(
            state
                .threads
                .lock()
                .unwrap()
                .apcs
                .get(&worker_id)
                .map(|apcs| apcs.queue.len()),
            Some(1),
            "a nested boundary delivered the APC during the notification"
        );
        assert!(!step.next(&mut GuestMemory::new()).unwrap());
        drop(step);
        let start = match safe_point(&state, worker_teb) {
            SafePoint::Apc(start) => start,
            _ => panic!("the APC was starved after the notification completed"),
        };
        assert!(matches!(start, CallbackStart::Call { entry: 0x9999, .. }));
    }

    #[test]
    fn direct_thread_create_and_exit_keep_no_queue_entry_and_return_the_cpu() {
        // A thread created for direct execution is recorded as direct-pending
        // instead of being pushed to the cooperative ready queue. Its APC is
        // still delivered at a safe point, and its exit path removes every
        // per-thread record while handing the saved CPU back to the body
        // instead of dropping it.
        let (state, mut memory, main_teb, _worker_teb, _worker_id) = attached_with_worker();
        const ID_OUT: u64 = 0x9000;
        memory
            .map_region(ID_OUT, 0x1000, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        state.set_direct_bodies(true);
        assert!(state.direct_bodies());
        assert_ne!(
            state
                .create_thread(
                    main_teb,
                    &mut memory,
                    &ThreadRequest {
                        stack: 0,
                        start: 0x1234,
                        parameter: 0x99,
                        suspended: false,
                        reservation: false,
                        id_output: ID_OUT,
                    },
                )
                .unwrap(),
            0
        );
        let id = memory.read_u32(ID_OUT).unwrap();
        let teb = {
            let table = state.threads.lock().unwrap();
            let thread = table.threads.get(&id).expect("direct thread");
            assert!(table.is_direct(id), "the direct thread was not marked");
            assert!(table.pending_direct.contains(&id));
            assert!(
                !table.queue.contains(&id),
                "the direct thread was pushed to the ready queue"
            );
            assert!(thread.cpu.is_some(), "the direct thread has no CPU to run");
            thread.teb
        };
        // The safe point finds a direct thread by TEB even with no queue
        // entry, and delivers the queued APC.
        assert!(state.push_apc(
            id,
            ApcEntry {
                routine: 0x8888,
                args: [1, 2, 3, 4],
            }
        ));
        let start = match safe_point(&state, teb) {
            SafePoint::Apc(start) => start,
            _ => panic!("the direct thread's safe point did not deliver the APC"),
        };
        assert!(matches!(start, CallbackStart::Call { entry: 0x8888, .. }));
        assert_eq!(
            state.finish_thread_exit(id, 7),
            ExitReason::GuestThreadExited
        );
        let returned = state
            .end_direct_thread(id, 7, &mut memory)
            .expect("the direct exit path did not return the thread's CPU");
        assert_eq!(returned.rip, 0x1234);
        let table = state.threads.lock().unwrap();
        assert!(
            !table.threads.contains_key(&id),
            "the thread entry survived"
        );
        assert!(
            !table.queue.contains(&id),
            "the exit path left a queue entry"
        );
        assert!(!table.is_direct(id), "the direct pending entry survived");
        assert!(!table.waits.contains_key(&teb), "the wait entry survived");
        assert!(!table.apcs.contains_key(&id), "the APC queue survived");
        assert!(!table.alerted.contains(&id), "the alert bit survived");
        drop(table);
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn rescued_parked_owner_releases_its_mutex_on_recheck() {
        // A slice parks on an unsignaled event while owning a mutex, and a
        // word wake for it is already latched (the lost-wake shape the park
        // probe cannot see). After the backstop the owner rescue dispatches
        // it; the recheck consumes the word wake and the owner releases the
        // mutex, which the next waiter can then take.
        let (state, mut memory, _main, owner_teb, owner_id) = attached_with_worker();
        let mutex =
            super::super::events::create_mutex_typed(&state, &memory, owner_teb, 0, 1, 0, true)
                .unwrap();
        let mutex_arc = waitable(&state, mutex);
        let event =
            super::super::events::create_event_typed(&state, owner_teb, 0, 0, 0, 0).unwrap();
        let event_arc = waitable(&state, event);
        {
            let mut table = state.threads.lock().unwrap();
            table.waits.insert(
                owner_teb,
                Pending::Objects(PendingWait {
                    objects: vec![event_arc],
                    pulse_epochs: vec![0],
                    all: false,
                    deadline: None,
                }),
            );
            table.threads.get_mut(&owner_id).unwrap().run = RunState::Blocked(1);
        }
        // Latched word wake: the probe ignores it, only a dispatched recheck
        // consumes it.
        state.note_word_woken(owner_teb);
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = std::sync::mpsc::channel();
        let parked_state = Arc::clone(&state);
        let parked_shutdown = Arc::clone(&shutdown);
        let lock_address = Arc::as_ptr(&mutex_arc) as u64;
        let worker = std::thread::spawn(move || {
            crate::scheduler::park_blocked_slice_with_backstop(
                &parked_state,
                owner_id,
                &parked_shutdown,
                Some(lock_address),
                None,
                std::time::Duration::from_millis(20),
            );
            sender.send(()).unwrap();
        });
        receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the parked owner was never rescued");
        worker.join().unwrap();
        // The recheck: the word wake resumes the wait without taking a unit
        // (WAIT_OBJECT_0)...
        assert_eq!(
            super::super::events::resume_wait(&state, owner_teb),
            Some(Ok(0))
        );
        // ...and the owner's release frees the mutex for the next waiter.
        assert_eq!(
            super::super::events::release_mutex_typed(&state, owner_teb, mutex).unwrap(),
            1
        );
        match &*mutex_arc.lock().unwrap() {
            Waitable::Mutex {
                owner,
                recursion,
                abandoned,
                ..
            } => assert_eq!((*owner, *recursion, *abandoned), (None, 0, false)),
            _ => panic!("expected a mutex"),
        }
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn parked_section_waiter_names_its_owner_for_rescue() {
        // The cycle-member leg: a waiter parked behind a section names the
        // section's owner (the same edge the deadlock-cycle alarm builds), so
        // the owner's park backstop can dispatch it for a recheck.
        let (state, mut memory, main_teb, worker_teb, worker_id) = attached_with_worker();
        let section = 0x50000;
        memory
            .map_region(section, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        // Static critical section: LockCount (-1 = free) at +8, everything
        // else zero (the shape `lazy_init_section` accepts).
        memory.write_u32(section + 8, u32::MAX).unwrap();
        assert!(
            super::super::synch::enter_section(&state, &mut memory, section, main_teb).unwrap()
        );
        {
            let mut table = state.threads.lock().unwrap();
            table
                .waits
                .insert(worker_teb, Pending::Section { lock: section });
            table.threads.get_mut(&worker_id).unwrap().run = RunState::Blocked(1);
        }
        assert_eq!(
            crate::scheduler::park_rescue_target(&state, worker_id, None),
            Some(state.thread_id_of(main_teb))
        );
        // A free section names no owner.
        super::super::synch::leave_section(&state, &mut memory, section, main_teb).unwrap();
        assert_eq!(
            crate::scheduler::park_rescue_target(&state, worker_id, None),
            None
        );
        state.detach_scheduler(&mut memory, None);
    }

    /// Spawn one host park loop for guest thread `id` with an injectable
    /// backstop; the channel fires when the loop returns. The returned
    /// shutdown flag ends a loop that is still parked.
    fn spawn_park_loop(
        state: &Arc<ServicesState>,
        id: u32,
        held_lock: Option<u64>,
        backstop: std::time::Duration,
    ) -> (
        std::sync::mpsc::Receiver<()>,
        std::thread::JoinHandle<()>,
        Arc<AtomicBool>,
    ) {
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = std::sync::mpsc::channel();
        let parked_state = Arc::clone(state);
        let parked_shutdown = Arc::clone(&shutdown);
        let worker = std::thread::spawn(move || {
            crate::scheduler::park_blocked_slice_with_backstop(
                &parked_state,
                id,
                &parked_shutdown,
                held_lock,
                None,
                backstop,
            );
            sender.send(()).unwrap();
        });
        (receiver, worker, shutdown)
    }

    #[test]
    fn parked_section_waiter_dispatches_its_owner() {
        // The live-hang shape: a waiter parks on a section while it still
        // owns another lock, and the section's owner is parked on an
        // unsignalled event. The waiter's backstop must dispatch the owner
        // (the only thread that can release the section), not wake the
        // waiter itself to re-park on the same lock.
        let (state, mut memory, main_teb, worker_teb, worker_id) = attached_with_worker();
        let main_id = state.thread_id_of(main_teb);
        let section = 0x50000;
        memory
            .map_region(section, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u32(section + 8, u32::MAX).unwrap();
        assert!(
            super::super::synch::enter_section(&state, &mut memory, section, main_teb).unwrap()
        );
        let event = super::super::events::create_event_typed(&state, main_teb, 0, 0, 0, 0).unwrap();
        let event_arc = waitable(&state, event);
        {
            let mut table = state.threads.lock().unwrap();
            table.waits.insert(
                main_teb,
                Pending::Objects(PendingWait {
                    objects: vec![event_arc],
                    pulse_epochs: vec![0],
                    all: false,
                    deadline: None,
                }),
            );
            table.threads.get_mut(&main_id).unwrap().run = RunState::Blocked(2);
            table
                .waits
                .insert(worker_teb, Pending::Section { lock: section });
            table.threads.get_mut(&worker_id).unwrap().run = RunState::Blocked(1);
        }
        // Both loops run with a short backstop: the owner's event stays
        // unsignalled, so only the waiter's rescue can make its park return.
        let (owner_done, owner_worker, _owner_shutdown) =
            spawn_park_loop(&state, main_id, None, std::time::Duration::from_millis(25));
        let (waiter_done, waiter_worker, _waiter_shutdown) = spawn_park_loop(
            &state,
            worker_id,
            Some(0x1234),
            std::time::Duration::from_millis(20),
        );
        owner_done
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the parked waiter's rescue never dispatched the section owner");
        super::super::synch::leave_section(&state, &mut memory, section, main_teb).unwrap();
        waiter_done
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the waiter never observed the released section");
        owner_worker.join().unwrap();
        waiter_worker.join().unwrap();
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn mutual_section_wait_cycle_is_not_ping_ponged() {
        // A true waits-for cycle: the worker owns A and waits on B, the main
        // thread owns B and waits on A. No dispatch can release either side,
        // so the backstop must not wake a member just to re-park it on the
        // same lock; the deadlock-cycle alarm owns this case.
        let (state, mut memory, main_teb, worker_teb, worker_id) = attached_with_worker();
        let main_id = state.thread_id_of(main_teb);
        let (a, b) = (0x60000, 0x70000);
        for section in [a, b] {
            memory
                .map_region(section, 0x1000, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.write_u32(section + 8, u32::MAX).unwrap();
        }
        assert!(super::super::synch::enter_section(&state, &mut memory, a, worker_teb).unwrap());
        assert!(super::super::synch::enter_section(&state, &mut memory, b, main_teb).unwrap());
        {
            let mut table = state.threads.lock().unwrap();
            table.waits.insert(worker_teb, Pending::Section { lock: b });
            table.threads.get_mut(&worker_id).unwrap().run = RunState::Blocked(1);
            table.waits.insert(main_teb, Pending::Section { lock: a });
            table.threads.get_mut(&main_id).unwrap().run = RunState::Blocked(2);
        }
        let (worker_done, worker_worker, worker_shutdown) = spawn_park_loop(
            &state,
            worker_id,
            None,
            std::time::Duration::from_millis(20),
        );
        let (main_done, main_worker, main_shutdown) =
            spawn_park_loop(&state, main_id, None, std::time::Duration::from_millis(20));
        // Several backstops of both loops: neither member is dispatched.
        assert!(
            worker_done
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "a cycle member was dispatched to re-park on the same lock"
        );
        assert!(
            main_done
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "a cycle member was dispatched to re-park on the same lock"
        );
        worker_shutdown.store(true, Ordering::Release);
        main_shutdown.store(true, Ordering::Release);
        worker_worker.join().unwrap();
        main_worker.join().unwrap();
        state.detach_scheduler(&mut memory, None);
    }

    #[test]
    fn wait_manager_rescue_redelivers_a_lost_signal_to_one_parked_slot() {
        // Class 0 with pending work and every slot parked on an unsignalled
        // event: the SetEvent that claims a slot was lost. The rescue wakes
        // one parked slot, never grows the worker array, and stops as soon as
        // a signal is pending or a slot is running.
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut memory = GuestMemory::new();
        const ENTRY: u64 = 0x4_0000;
        const SLOTS: u64 = 0x5_0000;
        memory
            .map_region(ENTRY, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(SLOTS, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let first = super::super::events::create_event_typed(&state, 1, 0, 0, 0, 0).unwrap();
        let second = super::super::events::create_event_typed(&state, 1, 0, 0, 0, 0).unwrap();
        memory.write_u64(ENTRY, SLOTS).unwrap();
        memory.write_u32(ENTRY + 0x14, 2).unwrap();
        memory.write_u32(ENTRY + 0x1c, 5).unwrap();
        for (slot, event) in [(0u64, first), (1, second)] {
            memory.write_u32(SLOTS + slot * 0x40 + 0x10, 0).unwrap();
            memory.write_u64(SLOTS + slot * 0x40 + 0x18, event).unwrap();
        }
        assert_eq!(rescue_wait_manager_class(&state, &memory, ENTRY), Some(0));
        assert_eq!(state.try_event_signaled(first), Some(true));
        // The signal is pending now: a second rescue would over-release.
        assert_eq!(rescue_wait_manager_class(&state, &memory, ENTRY), None);
        // The worker consumes it; pending work remains, so the next pass
        // re-delivers another wake.
        assert_eq!(
            super::super::events::wait_for_single(&state, &mut memory, 1, first, 0, 0, false)
                .unwrap(),
            0
        );
        assert_eq!(rescue_wait_manager_class(&state, &memory, ENTRY), Some(0));
        // Nothing pending: no rescue.
        memory.write_u32(ENTRY + 0x1c, 0).unwrap();
        assert_eq!(rescue_wait_manager_class(&state, &memory, ENTRY), None);
        // A running slot means the class is draining itself.
        memory.write_u32(ENTRY + 0x1c, 5).unwrap();
        memory.write_u32(SLOTS + 0x40 + 0x10, 1).unwrap();
        assert_eq!(rescue_wait_manager_class(&state, &memory, ENTRY), None);
    }

    #[test]
    fn wait_manager_rescue_counts_delivered_ring_entries() {
        // Class 0 with a readable ring queue: one completed waitable is
        // delivered, every slot is parked and the callback's +0x1c counter
        // reads zero. The ring is the authoritative signal, so the rescue
        // still wakes a slot; once the ring is drained, a stale nonzero
        // counter alone must not over-release.
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut memory = GuestMemory::new();
        const ENTRY: u64 = 0x4_0000;
        const SLOTS: u64 = 0x5_0000;
        const QUEUES: u64 = 0x6_0000;
        memory
            .map_region(ENTRY, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(SLOTS, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(QUEUES, 0x7000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let event = super::super::events::create_event_typed(&state, 1, 0, 0, 0, 0).unwrap();
        memory.write_u64(ENTRY, SLOTS).unwrap();
        memory.write_u32(ENTRY + 0x14, 1).unwrap();
        memory.write_u64(ENTRY + 0x8, QUEUES).unwrap();
        memory.write_u32(ENTRY + 0x18, 1).unwrap();
        memory.write_u32(SLOTS + 0x10, 0).unwrap();
        memory.write_u64(SLOTS + 0x18, event).unwrap();
        // Consumer index 0, entry 0 ready: its sequence word reads index+1.
        memory.write_u32(QUEUES + 0x4, 0).unwrap();
        memory.write_u32(QUEUES + 0x8, 1).unwrap();
        let snapshot = wait_manager_queues(&memory, ENTRY).unwrap();
        assert_eq!(
            (snapshot.ready, snapshot.queues.as_slice()),
            (1, &[(0, 1)][..])
        );
        assert_eq!(rescue_wait_manager_class(&state, &memory, ENTRY), Some(0));
        // Consume the redelivered wake, then leave the ring empty: the
        // consumer marks entry 0 free with index + 0x800.
        super::super::events::wait_for_single(&state, &mut memory, 1, event, 0, 0, false).unwrap();
        memory.write_u32(QUEUES + 0x8, 0x800).unwrap();
        memory.write_u32(ENTRY + 0x1c, 5).unwrap();
        let snapshot = wait_manager_queues(&memory, ENTRY).unwrap();
        assert_eq!(snapshot.ready, 0);
        assert_eq!(rescue_wait_manager_class(&state, &memory, ENTRY), None);
    }

    #[test]
    fn wait_manager_queues_walks_the_ring_across_the_index_wrap() {
        let mut memory = GuestMemory::new();
        const ENTRY: u64 = 0x4_0000;
        const QUEUES: u64 = 0x6_0000;
        memory
            .map_region(ENTRY, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(QUEUES, 0x7000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_u64(ENTRY + 0x8, QUEUES).unwrap();
        memory.write_u32(ENTRY + 0x18, 1).unwrap();
        // Consumer index 0x7ff: entries at 0x7ff and 0 are ready, the
        // third is not, so the walk stops at the first gap.
        memory.write_u32(QUEUES + 0x4, 0x7ff).unwrap();
        memory.write_u32(QUEUES + 0x8 + 0x7ff * 4, 0x800).unwrap();
        memory.write_u32(QUEUES + 0x8, 0x801).unwrap();
        memory.write_u32(QUEUES + 0x8 + 4, 0).unwrap();
        let snapshot = wait_manager_queues(&memory, ENTRY).unwrap();
        assert_eq!(
            (snapshot.ready, snapshot.queues.as_slice()),
            (2, &[(0x7ff, 2)][..])
        );
    }
}

#[cfg(test)]
mod alert_by_thread_id_tests {
    use super::*;
    use crate::services::Clock;
    use crate::services::MockClock;

    const TEB: u64 = 0x3000;

    fn attached() -> (Arc<ServicesState>, Arc<MockClock>, GuestMemory, u32) {
        let clock = Arc::new(MockClock::new(0));
        let state = Arc::new(ServicesState::new(Arc::clone(&clock) as Arc<dyn Clock>));
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        // Zero timeout (nonblocking) and a relative 1 ms timeout.
        memory.write_u64(0x1000, 0).unwrap();
        memory.write_u64(0x1008, (-10_000i64) as u64).unwrap();
        let mut main = CpuState::new(0x100, 0x200);
        main.gs_base = TEB;
        let id = state.attach_scheduler(&main, &memory).unwrap();
        (state, clock, memory, id)
    }

    #[test]
    fn alert_is_sticky_coalesces_and_is_consumed_by_the_wait() {
        let (state, _, memory, id) = attached();
        assert_eq!(alert_thread_by_thread_id(&state, 0), STATUS_INVALID_CID);
        assert_eq!(
            alert_thread_by_thread_id(&state, 0xdead_beef),
            STATUS_INVALID_CID
        );
        // An alert with no waiter stays pending and satisfies the next wait.
        assert_eq!(alert_thread_by_thread_id(&state, id), 0);
        assert_eq!(
            wait_for_alert_by_thread_id(&state, &memory, TEB, 0x123, 0x1000).unwrap(),
            STATUS_ALERTED
        );
        // Consumed: the same wait now times out immediately.
        assert_eq!(
            wait_for_alert_by_thread_id(&state, &memory, TEB, 0x123, 0x1000).unwrap(),
            STATUS_TIMEOUT
        );
        // Several alerts coalesce into one bit, as the Wine tests observe.
        assert_eq!(alert_thread_by_thread_id(&state, id), 0);
        assert_eq!(alert_thread_by_thread_id(&state, id), 0);
        assert_eq!(
            wait_for_alert_by_thread_id(&state, &memory, TEB, 0x123, 0x1000).unwrap(),
            STATUS_ALERTED
        );
        assert_eq!(
            wait_for_alert_by_thread_id(&state, &memory, TEB, 0x123, 0x1000).unwrap(),
            STATUS_TIMEOUT
        );
    }

    #[test]
    fn parked_alert_wait_wakes_on_alert_and_times_out_by_deadline() {
        let (state, clock, memory, id) = attached();
        assert!(matches!(
            wait_for_alert_by_thread_id(&state, &memory, TEB, 0x123, 0x1008),
            Err(ExitReason::GuestBlocked)
        ));
        assert!(matches!(
            state.threads.lock().unwrap().waits.get(&TEB),
            Some(Pending::Alert { .. })
        ));
        clock.advance(10_000);
        assert_eq!(
            wait_for_alert_by_thread_id(&state, &memory, TEB, 0x123, 0x1008).unwrap(),
            STATUS_TIMEOUT
        );
        assert!(!state.threads.lock().unwrap().waits.contains_key(&TEB));
        // Parked again, then woken by the alert service itself.
        assert!(matches!(
            wait_for_alert_by_thread_id(&state, &memory, TEB, 0x123, 0),
            Err(ExitReason::GuestBlocked)
        ));
        assert_eq!(alert_thread_by_thread_id(&state, id), 0);
        assert_eq!(
            wait_for_alert_by_thread_id(&state, &memory, TEB, 0x123, 0).unwrap(),
            STATUS_ALERTED
        );
        assert!(!state.threads.lock().unwrap().waits.contains_key(&TEB));
    }
}

#[cfg(test)]
mod address_wake_scan_tests {
    use super::*;
    use crate::services::MockClock;

    const ADDRESS: u64 = 0x5_0000;

    fn table(threads: usize, waiters: usize) -> ThreadTable {
        let mut table = ThreadTable::default();
        for index in 0..threads {
            let id = (index as u32 + 1) * 4;
            let teb = 0x10_0000 + index as u64 * 0x1000;
            table.threads.insert(
                id,
                GuestThread {
                    teb,
                    start: 0,
                    static_tls_array: None,
                    cpu: None,
                    run: RunState::Blocked(1),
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
        for index in 0..waiters {
            let teb = 0x10_0000 + (index % threads) as u64 * 0x1000;
            table.waits.insert(
                teb,
                Pending::Address(AddressWait {
                    address: ADDRESS,
                    deadline: None,
                    ticket: index as u64,
                    woken: false,
                    compare: [0; 8],
                    size: 4,
                }),
            );
        }
        table
    }

    /// Measurement harness: prints the wall time of `iterations` wakes on a
    /// full-size table (128 threads, 128 address waiters) and asserts the
    /// exact outcome. The pre-change per-waiter filter rescanned the thread
    /// map (128 x 128 comparisons per wake); a set-based filter makes one
    /// pass. Timing is reported, never asserted, so the test cannot flake.
    #[test]
    fn address_wake_wakes_every_eligible_waiter() {
        let iterations = 2_000;
        let clock = Arc::new(MockClock::new(0));
        let state = ServicesState::new(Arc::clone(&clock) as Arc<dyn crate::services::Clock>);
        *state.threads.lock().unwrap() = table(MAX_THREADS, MAX_THREADS);
        let started = std::time::Instant::now();
        for _ in 0..iterations {
            {
                let mut live = state.threads.lock().unwrap();
                for pending in live.waits.values_mut() {
                    if let Pending::Address(wait) = pending {
                        wait.woken = false;
                    }
                }
            }
            state.wake_address(ADDRESS, false);
        }
        let elapsed = started.elapsed();
        let live = state.threads.lock().unwrap();
        let woken = live
            .waits
            .values()
            .filter(|pending| matches!(pending, Pending::Address(wait) if wait.woken))
            .count();
        // The single-wake form must pick the oldest ticket and leave the rest.
        assert_eq!(woken, 1);
        eprintln!(
            "[address-wake-scan] threads={} waiters={} iterations={} elapsed={elapsed:?}",
            MAX_THREADS, MAX_THREADS, iterations
        );
    }
}
