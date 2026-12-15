// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded manual work and completion ports for synthetic runtime services.
//! The caller supplies monotonic time, allowing deterministic dispatch in tests.

use std::collections::{BTreeMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Apple `QOS_CLASS_BACKGROUND` raw value (`<sys/qos.h>`), passed to
/// `pthread_set_qos_class_self_np` as a `u32` so no libc QoS binding is needed.
pub(crate) const QOS_CLASS_BACKGROUND: u32 = 0x09;
/// Apple `QOS_CLASS_UTILITY` raw value (`<sys/qos.h>`); see [`QOS_CLASS_BACKGROUND`].
pub(crate) const QOS_CLASS_UTILITY: u32 = 0x11;
/// Apple `QOS_CLASS_DEFAULT` raw value (`<sys/qos.h>`); see [`QOS_CLASS_BACKGROUND`].
pub(crate) const QOS_CLASS_DEFAULT: u32 = 0x15;
/// Apple `QOS_CLASS_USER_INITIATED` raw value (`<sys/qos.h>`); see [`QOS_CLASS_BACKGROUND`].
pub(crate) const QOS_CLASS_USER_INITIATED: u32 = 0x19;
/// Guest `THREAD_PRIORITY_IDLE` (`winbase.h`): recorded verbatim for the
/// guest, mapped host-side by [`guest_thread_priority_host_qos`].
pub(crate) const GUEST_THREAD_PRIORITY_IDLE: i32 = -15;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    // Available since macOS 10.10; `qos_class_t` is an unsigned int.
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: libc::c_int)
    -> libc::c_int;
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
static HOST_QOS_DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn host_qos_disabled() -> bool {
    *HOST_QOS_DISABLED
        .get_or_init(|| std::env::var("XENORA_HOST_QOS").is_ok_and(|value| value == "0"))
}

/// Lower the calling host thread's QoS as the first statement of a spawned
/// thread closure. On macOS ARM64 this calls `pthread_set_qos_class_self_np`
/// so the scheduler can place the thread on efficiency cores; it never pins
/// the thread. `XENORA_HOST_QOS=0` (read once) opts out, and the call is a
/// no-op on every other platform.
///
/// Every loader worker pool (DirectStorage, PSO prewarm, task queues, COM
/// RPC, Bink) sets its QoS through here, so this is the one choke point for
/// the startup elevation floor ([`startup_qos_floor`]): while a startup
/// window is active, a requested BACKGROUND/UTILITY class is raised to
/// DEFAULT. Classes at or above DEFAULT are never changed. The floor lifts
/// on its own when the window ends (steady-world signal, fallback frame
/// count, or guard drop in `startup.rs`); threads already parked below
/// DEFAULT pick the floor up at their next `apply_host_qos` call, which for
/// the per-job pools is their next job.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) fn apply_host_qos(qos: u32) {
    if host_qos_disabled() {
        return;
    }
    let effective = startup_qos_floor(qos, startup_qos_elevation_active());
    // SAFETY: the symbol is in libSystem on macOS 10.10+ and takes the
    // calling thread's QoS class plus a relative priority of 0.
    let _ = unsafe { pthread_set_qos_class_self_np(effective, 0) };
}

/// No-op counterpart of the macOS ARM64 host-QoS helper.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) fn apply_host_qos(qos: u32) {
    let _ = qos;
}

/// Distinct advancing presents that, with at least
/// [`STARTUP_STEADY_DRAWS`] milestone draws, end the startup elevation
/// window. MacBox's startup lesson, transposed: loader threads left at
/// idle/background QoS during compile bursts stall for tens to hundreds
/// of seconds, so startup work is elevated and only released once the
/// guest is demonstrably presenting a steady world.
pub(crate) const STARTUP_STEADY_FRAMES: u64 = 30;
/// Cumulative milestone draws (the existing `milestone_counters` draw
/// total: draws finalized by the synchronous/V36-pump executors) required
/// alongside [`STARTUP_STEADY_FRAMES`].
pub(crate) const STARTUP_STEADY_DRAWS: u64 = 100;
/// Advancing presents that end the window regardless of draws, for
/// guests that present without milestone draws.
pub(crate) const STARTUP_FALLBACK_FRAMES: u64 = 3600;

/// Pure steady-world tracker fed with `(presents, draws)` samples from
/// the existing graphics milestone counters. A sample whose present
/// count regressed below the previous sample resets the advance count
/// (a fresh session's counters restart at zero); repeated samples of the
/// same count add nothing.
#[derive(Clone, Copy)]
struct StartupProgress {
    last_presents: Option<u64>,
    advancing_frames: u64,
    draws: u64,
}

impl StartupProgress {
    const EMPTY: Self = Self {
        last_presents: None,
        advancing_frames: 0,
        draws: 0,
    };

    fn reset(&mut self) {
        *self = Self::EMPTY;
    }

    /// Record one sample; true exactly when the steady-world signal (or
    /// the fallback) is reached.
    fn note(&mut self, presents: u64, draws: u64) -> bool {
        match self.last_presents {
            Some(previous) if presents < previous => {
                self.advancing_frames = 0;
            }
            Some(previous) => {
                self.advancing_frames = self.advancing_frames.saturating_add(presents - previous);
            }
            None => {}
        }
        self.last_presents = Some(presents);
        self.draws = draws;
        (self.advancing_frames >= STARTUP_STEADY_FRAMES && draws >= STARTUP_STEADY_DRAWS)
            || self.advancing_frames >= STARTUP_FALLBACK_FRAMES
    }
}

static STARTUP_ELEVATION_COUNT: AtomicU32 = AtomicU32::new(0);
static STARTUP_GENERATION: AtomicU64 = AtomicU64::new(0);
static STARTUP_PROGRESS: Mutex<StartupProgress> = Mutex::new(StartupProgress::EMPTY);
/// Host-side effective QoS per guest thread id, derived from the recorded
/// guest priority by [`guest_thread_priority_host_qos`]. The guest-visible
/// priority itself is unchanged and the cooperative scheduler does not
/// read this map; it exists so the IDLE clamp is a real host-side mapping
/// (and a future scheduler seam), not a discarded computation. Cleared
/// when a new startup window begins, because thread ids restart with
/// each session's `ServicesState`.
static GUEST_THREAD_HOST_QOS: Mutex<BTreeMap<u32, (i32, u32)>> = Mutex::new(BTreeMap::new());

fn lock_startup_progress() -> std::sync::MutexGuard<'static, StartupProgress> {
    match STARTUP_PROGRESS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn lock_guest_thread_host_qos() -> std::sync::MutexGuard<'static, BTreeMap<u32, (i32, u32)>> {
    match GUEST_THREAD_HOST_QOS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Whether a startup elevation window is currently active (refcounted:
/// concurrent startups in one host process share the window).
pub(crate) fn startup_qos_elevation_active() -> bool {
    STARTUP_ELEVATION_COUNT.load(Ordering::SeqCst) > 0
}

/// Begin a startup elevation window and return its generation. Nested
/// begins share the running window (same generation, no progress reset);
/// the first begin of a session resets the progress tracker and the
/// guest-thread QoS registry. The matching [`end_startup_qos_elevation`]
/// is idempotent, including after a steady-world release already zeroed
/// the count.
pub(crate) fn begin_startup_qos_elevation() -> u64 {
    let mut progress = lock_startup_progress();
    let current = STARTUP_GENERATION.load(Ordering::Relaxed);
    let generation = if STARTUP_ELEVATION_COUNT.load(Ordering::Relaxed) == 0 {
        progress.reset();
        let next = current.wrapping_add(1).max(1);
        STARTUP_GENERATION.store(next, Ordering::Relaxed);
        lock_guest_thread_host_qos().clear();
        next
    } else {
        current
    };
    STARTUP_ELEVATION_COUNT.fetch_add(1, Ordering::SeqCst);
    generation
}

/// End one startup window begun by [`begin_startup_qos_elevation`]. When
/// the last holder ends, guest threads recorded at IDLE are swept back
/// to their true idle host class ([`QOS_CLASS_BACKGROUND`]).
pub(crate) fn end_startup_qos_elevation(_generation: u64) {
    loop {
        let current = STARTUP_ELEVATION_COUNT.load(Ordering::Relaxed);
        if current == 0 {
            return;
        }
        if STARTUP_ELEVATION_COUNT
            .compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            if current == 1 {
                restore_idle_guest_thread_qos();
            }
            return;
        }
    }
}

/// Feed one `(presents, draws)` milestone sample for `generation`.
/// Returns true when this sample released the window (steady-world or
/// fallback); stale generations and inactive windows are ignored.
pub(crate) fn note_startup_frame(generation: u64, presents: u64, draws: u64) -> bool {
    if generation != STARTUP_GENERATION.load(Ordering::Relaxed) || !startup_qos_elevation_active() {
        return false;
    }
    let released = lock_startup_progress().note(presents, draws);
    if released {
        STARTUP_ELEVATION_COUNT.store(0, Ordering::SeqCst);
        restore_idle_guest_thread_qos();
    }
    released
}

/// The QoS floor applied while a startup window is active: requests
/// below DEFAULT (BACKGROUND, UTILITY) rise to DEFAULT; everything else
/// passes through. Pure so the table is testable without a real thread.
fn startup_qos_floor(requested: u32, elevation_active: bool) -> u32 {
    if elevation_active && matches!(requested, QOS_CLASS_BACKGROUND | QOS_CLASS_UTILITY) {
        QOS_CLASS_DEFAULT
    } else {
        requested
    }
}

/// Host QoS for a recorded guest thread priority. `THREAD_PRIORITY_IDLE`
/// is clamped to DEFAULT during the startup window and restored to the
/// true idle class (BACKGROUND, the lowest QoS class) afterwards; the
/// remaining admitted guest priorities map monotonically. Host-side
/// only: the guest-visible priority and cooperative scheduling are
/// unchanged.
pub(crate) fn guest_thread_priority_host_qos(priority: i32, elevation_active: bool) -> u32 {
    match priority {
        GUEST_THREAD_PRIORITY_IDLE => {
            if elevation_active {
                QOS_CLASS_DEFAULT
            } else {
                QOS_CLASS_BACKGROUND
            }
        }
        -2..=-1 => QOS_CLASS_UTILITY,
        0 => QOS_CLASS_DEFAULT,
        _ => QOS_CLASS_USER_INITIATED,
    }
}

/// Record the host-side effective QoS for a guest thread id whose
/// priority was just set. Called by `SetThreadPriority` after the
/// guest-visible value is stored.
pub(crate) fn record_guest_thread_priority_host_qos(thread_id: u32, priority: i32) {
    let qos = guest_thread_priority_host_qos(priority, startup_qos_elevation_active());
    lock_guest_thread_host_qos().insert(thread_id, (priority, qos));
}

/// The host-side effective QoS recorded for a guest thread id, if any.
/// Query seam for tests and a future scheduler consumer; the
/// cooperative scheduler deliberately does not read it yet.
#[allow(dead_code)]
pub(crate) fn guest_thread_host_qos(thread_id: u32) -> Option<u32> {
    lock_guest_thread_host_qos()
        .get(&thread_id)
        .map(|&(_, qos)| qos)
}

/// Sweep guest IDLE threads back to their true idle host class. Runs
/// when the last startup holder ends or the steady-world signal fires.
fn restore_idle_guest_thread_qos() {
    let mut registry = lock_guest_thread_host_qos();
    for (priority, qos) in registry.values_mut() {
        if *priority == GUEST_THREAD_PRIORITY_IDLE {
            *qos = QOS_CLASS_BACKGROUND;
        }
    }
}

/// Identifier issued by a task queue and never reused within that queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskId(u64);

impl TaskId {
    pub(crate) fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    pub(crate) fn raw(self) -> u64 {
        self.0
    }
}

/// Why the queue could not accept a task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitError {
    Full,
    IdExhausted,
}

/// Result delivered once through the completion port.
#[derive(Debug, PartialEq, Eq)]
pub enum TaskResult<T, E> {
    Finished(Result<T, E>),
    Cancelled,
    TimedOut,
    WorkerPanicked,
}

type Work<T, E> = Box<dyn FnOnce() -> Result<T, E> + Send>;
type Callback<T, E> = Box<dyn FnOnce(TaskId, TaskResult<T, E>) + Send>;

/// A cancellation request that a running operation can observe at safe points.
#[derive(Clone, Default)]
pub struct CancellationToken(Arc<AtomicBool>);

impl CancellationToken {
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    fn request(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }
}

struct Pending<T, E> {
    id: TaskId,
    deadline: Option<Duration>,
    work: Work<T, E>,
    callback: Callback<T, E>,
    cancellation: Option<CancellationToken>,
}

impl<T, E> Pending<T, E> {
    fn is_expired(&self, now: Duration) -> bool {
        self.deadline.is_some_and(|deadline| now >= deadline)
    }
}

struct Completion<T, E> {
    id: TaskId,
    result: TaskResult<T, E>,
    callback: Callback<T, E>,
}

struct Worker<T, E> {
    id: TaskId,
    callback: Callback<T, E>,
    thread: JoinHandle<Result<T, E>>,
    cancellation: Option<CancellationToken>,
    deadline: Option<Duration>,
    timed_out: bool,
}

/// A manual task queue whose capacity covers pending work and undelivered completions.
pub struct TaskQueue<T, E> {
    capacity: usize,
    last_id: u64,
    pending: VecDeque<Pending<T, E>>,
    completions: VecDeque<Completion<T, E>>,
    worker: Option<Worker<T, E>>,
}

impl<T, E> TaskQueue<T, E> {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            last_id: 0,
            pending: VecDeque::new(),
            completions: VecDeque::new(),
            worker: None,
        }
    }

    /// Enqueue work and a completion callback. The deadline uses the same clock as dispatch.
    pub fn submit(
        &mut self,
        deadline: Option<Duration>,
        work: impl FnOnce() -> Result<T, E> + Send + 'static,
        callback: impl FnOnce(TaskId, TaskResult<T, E>) + Send + 'static,
    ) -> Result<TaskId, SubmitError> {
        self.enqueue(deadline, Box::new(work), Box::new(callback), None)
    }

    /// Enqueue work that can observe a request received while it is running.
    pub fn submit_cancellable(
        &mut self,
        deadline: Option<Duration>,
        work: impl FnOnce(CancellationToken) -> Result<T, E> + Send + 'static,
        callback: impl FnOnce(TaskId, TaskResult<T, E>) + Send + 'static,
    ) -> Result<TaskId, SubmitError> {
        let token = CancellationToken::default();
        self.enqueue(
            deadline,
            Box::new({
                let token = token.clone();
                move || work(token)
            }),
            Box::new(callback),
            Some(token),
        )
    }

    fn enqueue(
        &mut self,
        deadline: Option<Duration>,
        work: Work<T, E>,
        callback: Callback<T, E>,
        cancellation: Option<CancellationToken>,
    ) -> Result<TaskId, SubmitError> {
        if self.pending.len() + self.completions.len() + usize::from(self.worker.is_some())
            >= self.capacity
        {
            return Err(SubmitError::Full);
        }
        self.last_id = self
            .last_id
            .checked_add(1)
            .ok_or(SubmitError::IdExhausted)?;
        let id = TaskId(self.last_id);
        self.pending.push_back(Pending {
            id,
            deadline,
            work,
            callback,
            cancellation,
        });
        Ok(id)
    }

    /// Cancel queued work or request cooperative cancellation of an active worker.
    pub fn cancel(&mut self, id: TaskId) -> bool {
        self.collect_worker();
        if let Some(worker) = &self.worker
            && worker.id == id
        {
            return worker
                .cancellation
                .as_ref()
                .is_some_and(CancellationToken::request);
        }
        let Some(index) = self.pending.iter().position(|task| task.id == id) else {
            return false;
        };
        let task = self
            .pending
            .remove(index)
            .expect("position in pending queue");
        self.completions.push_back(Completion {
            id,
            result: TaskResult::Cancelled,
            callback: task.callback,
        });
        true
    }

    /// Run one queued operation. An expired operation completes without running.
    /// Unwinding work completes as `WorkerPanicked`, like background work.
    pub fn dispatch_work(&mut self, now: Duration) -> bool {
        self.observe_worker_deadline(now);
        if self.worker.is_some() {
            return false;
        }
        let Some(task) = self.pending.pop_front() else {
            return false;
        };
        let result = if task.is_expired(now) {
            TaskResult::TimedOut
        } else {
            // The operation is consumed and won't be retried after a panic.
            match catch_unwind(AssertUnwindSafe(task.work)) {
                Ok(result) => TaskResult::Finished(result),
                Err(_) => TaskResult::WorkerPanicked,
            }
        };
        self.completions.push_back(Completion {
            id: task.id,
            result,
            callback: task.callback,
        });
        true
    }

    /// Invoke one callback on the caller's thread.
    pub fn dispatch_completion(&mut self) -> bool {
        self.collect_worker();
        let Some(completion) = self.completions.pop_front() else {
            return false;
        };
        (completion.callback)(completion.id, completion.result);
        true
    }

    /// Record deadlines at `now` without dispatching work or invoking callbacks.
    /// Expired queued operations enter the completion port in submission order.
    /// Results already available when the clock is sampled are preserved.
    /// Active work keeps its slot until exit, with a cooperative exit request when supported.
    pub fn advance_time(&mut self, now: Duration) {
        self.observe_worker_deadline(now);
        for _ in 0..self.pending.len() {
            let task = self.pending.pop_front().expect("unexamined pending task");
            if task.is_expired(now) {
                self.completions.push_back(Completion {
                    id: task.id,
                    result: TaskResult::TimedOut,
                    callback: task.callback,
                });
            } else {
                self.pending.push_back(task);
            }
        }
    }

    fn observe_worker_deadline(&mut self, now: Duration) {
        // Work already finished when sampled keeps the outcome collected here.
        self.collect_worker();
        if let Some(worker) = &mut self.worker
            && worker.deadline.is_some_and(|deadline| now >= deadline)
            && worker
                .cancellation
                .as_ref()
                .is_none_or(CancellationToken::request)
        {
            worker.timed_out = true;
        }
    }

    fn collect_worker(&mut self) {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.thread.is_finished())
        {
            let worker = self.worker.take().expect("finished worker");
            let result = match worker.thread.join() {
                Err(_) => TaskResult::WorkerPanicked,
                Ok(_) if worker.timed_out => TaskResult::TimedOut,
                Ok(_)
                    if worker
                        .cancellation
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled) =>
                {
                    TaskResult::Cancelled
                }
                Ok(result) => TaskResult::Finished(result),
            };
            self.completions.push_back(Completion {
                id: worker.id,
                result,
                callback: worker.callback,
            });
        }
    }
}

impl<T: Send + 'static, E: Send + 'static> TaskQueue<T, E> {
    /// Start one background operation. At most one worker runs per queue.
    pub fn dispatch_background(&mut self, now: Duration) -> std::io::Result<bool> {
        self.observe_worker_deadline(now);
        if self.worker.is_some() {
            return Ok(false);
        }
        let Some(task) = self.pending.front() else {
            return Ok(false);
        };
        if task.is_expired(now) {
            return Ok(self.dispatch_work(now));
        }
        let (send, receive) = std::sync::mpsc::channel::<Work<T, E>>();
        // Start the thread before removing the task so spawn failure leaves it queued.
        let thread = std::thread::Builder::new()
            .name("xenora-task".into())
            .spawn(move || {
                // Baseline UTILITY; the startup elevation floor in
                // `apply_host_qos` raises it to DEFAULT while a startup
                // window is active.
                apply_host_qos(QOS_CLASS_UTILITY);
                receive.recv().expect("worker receives one operation")()
            })?;
        let task = self.pending.pop_front().expect("pending task");
        assert!(send.send(task.work).is_ok());
        self.worker = Some(Worker {
            id: task.id,
            callback: task.callback,
            thread,
            cancellation: task.cancellation,
            deadline: task.deadline,
            timed_out: false,
        });
        Ok(true)
    }
}

impl<T, E> Drop for TaskQueue<T, E> {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            if let Some(token) = worker.cancellation {
                token.request();
            }
            let _ = worker.thread.join();
        }
    }
}

// Sleep-semantics audit: no production `yield_now` exists in this file.
// The guest paths live in `services/threads.rs::sleep_thread` — a timed
// guest Sleep parks as `Pending::Sleep` with no yield on entry (a
// yield-before-sleep once depressed the reference mixer's pacing), and
// only `Sleep(0)` yields the guest turn via the scheduler switch flag;
// neither calls host `sched_yield`. The test harnesses below poll
// `dispatch_completion` (there is no blocking API) with a short sleep
// instead of `yield_now`, keeping this file yield-free.
#[cfg(test)]
#[test]
fn running_task_observes_cancellation_and_deadlines_before_completion() {
    use std::sync::mpsc::channel;
    use std::time::Instant;

    let timeout = Duration::from_millis(5);
    for expire in [false, true] {
        let mut queue = TaskQueue::<u32, u32>::new(1);
        let (running, started) = channel();
        let (completed, results) = channel();
        let id = queue
            .submit_cancellable(
                Some(timeout),
                move |token| {
                    running.send(()).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !token.is_cancelled() {
                        assert!(
                            Instant::now() < deadline,
                            "work did not observe cancellation"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Ok(17)
                },
                move |id, result| completed.send((id, result)).unwrap(),
            )
            .unwrap();
        assert!(queue.dispatch_background(Duration::ZERO).unwrap());
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        if expire {
            queue.advance_time(timeout - Duration::from_millis(1));
            assert!(!queue.dispatch_completion());
            queue.advance_time(timeout);
        } else {
            assert!(queue.cancel(id));
        }
        assert!(!queue.cancel(id));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !queue.dispatch_completion() {
            assert!(Instant::now() < deadline, "worker did not complete");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            results.try_recv().unwrap(),
            (
                id,
                if expire {
                    TaskResult::TimedOut
                } else {
                    TaskResult::Cancelled
                }
            )
        );
        assert!(!queue.dispatch_completion());
    }
}

#[cfg(test)]
#[test]
fn background_worker_preserves_capacity_and_manual_completion() {
    use std::sync::mpsc::channel;
    use std::time::Instant;

    let mut queue = TaskQueue::<u32, u32>::new(1);
    let (release, gate) = channel();
    let (completed, results) = channel();
    let id = queue
        .submit(
            None,
            move || {
                gate.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(17)
            },
            move |id, result| completed.send((id, result)).unwrap(),
        )
        .unwrap();
    assert!(queue.dispatch_background(Duration::ZERO).unwrap());
    assert!(!queue.dispatch_background(Duration::ZERO).unwrap());
    assert!(!queue.cancel(id));
    assert!(!queue.dispatch_completion());
    assert_eq!(
        queue.submit(None, || Ok(0), |_, _| {}),
        Err(SubmitError::Full)
    );
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !queue.dispatch_completion() {
        assert!(Instant::now() < deadline, "worker did not complete");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        results.try_recv().unwrap(),
        (id, TaskResult::Finished(Ok(17)))
    );
    assert!(!queue.dispatch_completion());
}

#[cfg(test)]
#[test]
fn sampled_deadline_applies_to_a_plain_worker_until_it_exits() {
    use std::sync::mpsc::channel;
    use std::time::Instant;

    let mut queue = TaskQueue::<u32, u32>::new(1);
    let (release, gate) = channel();
    let (completed, results) = channel();
    let deadline = Duration::from_millis(5);
    let id = queue
        .submit(
            Some(deadline),
            move || {
                gate.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(17)
            },
            move |id, result| completed.send((id, result)).unwrap(),
        )
        .unwrap();
    assert!(queue.dispatch_background(Duration::ZERO).unwrap());
    queue.advance_time(deadline);
    assert!(!queue.dispatch_completion());
    assert_eq!(
        queue.submit(None, || Ok(0), |_, _| {}),
        Err(SubmitError::Full)
    );

    release.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while !queue.dispatch_completion() {
        assert!(Instant::now() < until, "worker did not complete");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(results.try_recv().unwrap(), (id, TaskResult::TimedOut));
    assert!(!queue.dispatch_completion());
    assert!(queue.submit(None, || Ok(0), |_, _| {}).is_ok());
}

#[cfg(test)]
#[test]
fn clock_sample_completes_expired_pending_work_while_the_worker_is_busy() {
    use std::sync::mpsc::channel;
    use std::time::Instant;

    let mut queue = TaskQueue::<u32, u32>::new(5);
    let (release, gate) = channel();
    let (completed, results) = channel();
    let callback = || {
        let completed = completed.clone();
        move |id, result| completed.send((id, result)).unwrap()
    };
    let worker = queue
        .submit(
            None,
            move || {
                gate.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(11)
            },
            callback(),
        )
        .unwrap();
    assert!(queue.dispatch_background(Duration::ZERO).unwrap());
    let deadline = Duration::from_millis(10);
    let first = queue.submit(None, || Ok(22), callback()).unwrap();
    let expired_first = queue
        .submit(Some(deadline), || panic!("expired work ran"), callback())
        .unwrap();
    let second = queue
        .submit(
            Some(deadline + Duration::from_millis(1)),
            || Ok(33),
            callback(),
        )
        .unwrap();
    let expired_second = queue
        .submit(
            Some(deadline - Duration::from_millis(1)),
            || panic!("expired work ran"),
            callback(),
        )
        .unwrap();

    queue.advance_time(deadline - Duration::from_millis(2));
    assert!(!queue.dispatch_completion());
    queue.advance_time(deadline);
    queue.advance_time(deadline);
    assert_eq!(
        queue.submit(None, || Ok(44), callback()),
        Err(SubmitError::Full)
    );
    assert!(!queue.cancel(expired_first));
    for expired in [expired_first, expired_second] {
        assert!(queue.dispatch_completion());
        assert_eq!(results.try_recv().unwrap(), (expired, TaskResult::TimedOut));
    }
    assert!(!queue.dispatch_completion());
    assert!(!queue.dispatch_work(deadline));

    release.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while !queue.dispatch_completion() {
        assert!(Instant::now() < until, "worker did not complete");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        results.try_recv().unwrap(),
        (worker, TaskResult::Finished(Ok(11)))
    );
    for (id, value) in [(first, 22), (second, 33)] {
        assert!(queue.dispatch_work(deadline));
        assert!(queue.dispatch_completion());
        assert_eq!(
            results.try_recv().unwrap(),
            (id, TaskResult::Finished(Ok(value)))
        );
    }
    assert!(!queue.dispatch_work(deadline));
    assert!(!queue.dispatch_completion());
}

#[cfg(test)]
#[test]
fn either_work_port_retires_only_one_expired_task_per_dispatch() {
    use std::sync::mpsc::channel;

    let deadline = Duration::from_millis(5);
    for background in [false, true] {
        let mut queue = TaskQueue::<u32, u32>::new(2);
        let (completed, results) = channel();
        let ids: [_; 2] = std::array::from_fn(|_| {
            let completed = completed.clone();
            queue
                .submit(
                    Some(deadline),
                    || panic!("expired work ran"),
                    move |id, result| completed.send((id, result)).unwrap(),
                )
                .unwrap()
        });
        for id in ids {
            let dispatched = if background {
                queue.dispatch_background(deadline).unwrap()
            } else {
                queue.dispatch_work(deadline)
            };
            assert!(dispatched);
            assert!(queue.dispatch_completion());
            assert_eq!(results.try_recv().unwrap(), (id, TaskResult::TimedOut));
            assert!(!queue.dispatch_completion());
        }
    }
}

#[cfg(test)]
#[test]
fn synchronous_work_panic_keeps_its_completion_slot_and_order() {
    use std::sync::mpsc::channel;

    let mut queue = TaskQueue::<u32, u32>::new(2);
    let (sender, receiver) = channel();
    let callback = || {
        let sender = sender.clone();
        move |id, result| sender.send((id, result)).unwrap()
    };
    let panicked = queue
        .submit(None, || panic!("work failed"), callback())
        .unwrap();
    let succeeded = queue.submit(None, || Ok(7), callback()).unwrap();
    assert!(queue.dispatch_work(Duration::ZERO));
    assert!(queue.dispatch_work(Duration::ZERO));
    assert!(receiver.try_recv().is_err());
    assert_eq!(
        queue.submit(None, || Ok(0), callback()),
        Err(SubmitError::Full)
    );

    assert!(queue.dispatch_completion());
    assert_eq!(
        receiver.try_recv().unwrap(),
        (panicked, TaskResult::WorkerPanicked)
    );
    let next = queue.submit(None, || Ok(8), callback()).unwrap();
    assert!(queue.dispatch_work(Duration::ZERO));
    for (id, value) in [(succeeded, 7), (next, 8)] {
        assert!(queue.dispatch_completion());
        assert_eq!(
            receiver.try_recv().unwrap(),
            (id, TaskResult::Finished(Ok(value)))
        );
    }
    assert!(!queue.dispatch_completion());
}

#[cfg(test)]
#[test]
fn completion_callback_panics_still_unwind_on_the_callers_thread() {
    let mut queue = TaskQueue::<u32, u32>::new(1);
    queue
        .submit(None, || Ok(7), |_, _| panic!("callback failed"))
        .unwrap();
    assert!(queue.dispatch_work(Duration::ZERO));
    assert!(catch_unwind(AssertUnwindSafe(|| queue.dispatch_completion())).is_err());
    assert!(!queue.dispatch_completion());
}

#[cfg(test)]
#[test]
fn manual_ports_deliver_errors_cancellation_and_deadlines_once() {
    use std::sync::mpsc::channel;

    let mut queue = TaskQueue::<u32, u32>::new(3);
    let (sender, receiver) = channel();
    let callback = || {
        let sender = sender.clone();
        move |id, result| sender.send((id, result)).unwrap()
    };
    let first = queue.submit(None, || Err(7), callback()).unwrap();
    let cancelled = queue
        .submit(None, || panic!("cancelled"), callback())
        .unwrap();
    let deadline = Duration::from_millis(10);
    let expired = queue
        .submit(Some(deadline), || panic!("expired"), callback())
        .unwrap();
    assert_eq!(
        queue.submit(None, || Ok(1), callback()),
        Err(SubmitError::Full)
    );
    assert!(queue.cancel(cancelled));
    assert!(!queue.cancel(cancelled));
    assert!(queue.dispatch_work(Duration::ZERO));
    assert!(queue.dispatch_work(deadline));
    assert!(!queue.dispatch_work(deadline));
    assert_eq!(
        queue.submit(None, || Ok(1), callback()),
        Err(SubmitError::Full)
    );
    assert!(receiver.try_recv().is_err());
    for expected in [
        (cancelled, TaskResult::Cancelled),
        (first, TaskResult::Finished(Err(7))),
        (expired, TaskResult::TimedOut),
    ] {
        assert!(queue.dispatch_completion());
        assert_eq!(receiver.try_recv().unwrap(), expected);
    }
    assert!(!queue.dispatch_completion());
    let next = queue.submit(None, || Ok(1), callback()).unwrap();
    assert_ne!(next, first);
    assert!(queue.dispatch_work(deadline));
    assert!(queue.dispatch_completion());
    assert_eq!(
        receiver.try_recv().unwrap(),
        (next, TaskResult::Finished(Ok(1)))
    );
}

#[cfg(test)]
#[test]
fn host_qos_class_constants_match_apple_sys_qos_h() {
    assert_eq!(QOS_CLASS_BACKGROUND, 0x09);
    assert_eq!(QOS_CLASS_UTILITY, 0x11);
    assert_eq!(QOS_CLASS_DEFAULT, 0x15);
    assert_eq!(QOS_CLASS_USER_INITIATED, 0x19);
    assert_eq!(GUEST_THREAD_PRIORITY_IDLE, -15);
}

#[cfg(test)]
#[test]
fn startup_qos_floor_raises_only_below_default_during_the_window() {
    for below in [QOS_CLASS_BACKGROUND, QOS_CLASS_UTILITY] {
        assert_eq!(startup_qos_floor(below, true), QOS_CLASS_DEFAULT);
        assert_eq!(startup_qos_floor(below, false), below);
    }
    for at_or_above in [QOS_CLASS_DEFAULT, QOS_CLASS_USER_INITIATED, 0x21] {
        assert_eq!(startup_qos_floor(at_or_above, true), at_or_above);
        assert_eq!(startup_qos_floor(at_or_above, false), at_or_above);
    }
}

#[cfg(test)]
#[test]
fn guest_thread_priority_host_qos_clamps_idle_only_during_startup() {
    // THREAD_PRIORITY_IDLE: clamped to DEFAULT in the window, true idle
    // (lowest class) restored afterwards.
    assert_eq!(
        guest_thread_priority_host_qos(GUEST_THREAD_PRIORITY_IDLE, true),
        QOS_CLASS_DEFAULT
    );
    assert_eq!(
        guest_thread_priority_host_qos(GUEST_THREAD_PRIORITY_IDLE, false),
        QOS_CLASS_BACKGROUND
    );
    assert_eq!(guest_thread_priority_host_qos(-2, true), QOS_CLASS_UTILITY);
    assert_eq!(guest_thread_priority_host_qos(-1, false), QOS_CLASS_UTILITY);
    assert_eq!(guest_thread_priority_host_qos(0, true), QOS_CLASS_DEFAULT);
    assert_eq!(guest_thread_priority_host_qos(0, false), QOS_CLASS_DEFAULT);
    assert_eq!(
        guest_thread_priority_host_qos(2, false),
        QOS_CLASS_USER_INITIATED
    );
    assert_eq!(
        guest_thread_priority_host_qos(15, true),
        QOS_CLASS_USER_INITIATED
    );
}

#[cfg(test)]
#[test]
fn startup_progress_releases_at_thirty_advancing_frames_with_draws() {
    let mut progress = StartupProgress::EMPTY;
    assert!(!progress.note(0, 0));
    // Repeated samples of the same present count advance nothing.
    assert!(!progress.note(0, 0));
    for presents in 1..STARTUP_STEADY_FRAMES {
        assert!(
            !progress.note(presents, STARTUP_STEADY_DRAWS),
            "frame {presents} must not release early"
        );
    }
    assert!(progress.note(STARTUP_STEADY_FRAMES, STARTUP_STEADY_DRAWS));
}

#[cfg(test)]
#[test]
fn startup_progress_waits_for_draws_then_falls_back_at_frame_cap() {
    let mut progress = StartupProgress::EMPTY;
    assert!(!progress.note(0, 0));
    // Thirty advancing frames without the draw total: not steady yet.
    assert!(!progress.note(STARTUP_STEADY_FRAMES, STARTUP_STEADY_DRAWS - 1));
    assert!(progress.note(STARTUP_STEADY_FRAMES + 1, STARTUP_STEADY_DRAWS));

    let mut fallback = StartupProgress::EMPTY;
    assert!(!fallback.note(0, 0));
    assert!(!fallback.note(STARTUP_FALLBACK_FRAMES - 1, 0));
    assert!(fallback.note(STARTUP_FALLBACK_FRAMES, 0));
}

#[cfg(test)]
#[test]
fn startup_progress_regression_resets_the_advance_count() {
    // Presenting again from a restarted (lower) counter must re-earn
    // the advancing frames instead of carrying the old count over.
    let mut progress = StartupProgress::EMPTY;
    assert!(!progress.note(0, 0));
    assert!(!progress.note(20, STARTUP_STEADY_DRAWS));
    assert!(!progress.note(3, STARTUP_STEADY_DRAWS));
    assert!(!progress.note(3 + STARTUP_STEADY_FRAMES - 1, STARTUP_STEADY_DRAWS));
    assert!(progress.note(3 + STARTUP_STEADY_FRAMES, STARTUP_STEADY_DRAWS));
}

#[cfg(test)]
#[test]
fn startup_elevation_window_releases_and_restores_guest_idle() {
    let generation = begin_startup_qos_elevation();
    assert!(startup_qos_elevation_active());
    record_guest_thread_priority_host_qos(4242, GUEST_THREAD_PRIORITY_IDLE);
    assert_eq!(guest_thread_host_qos(4242), Some(QOS_CLASS_DEFAULT));
    assert!(!note_startup_frame(generation, 0, STARTUP_STEADY_DRAWS));
    let mut released = false;
    for presents in 1..=STARTUP_STEADY_FRAMES {
        released = note_startup_frame(generation, presents, STARTUP_STEADY_DRAWS);
    }
    assert!(released, "30 advancing presents with draws must release");
    assert!(!startup_qos_elevation_active());
    // The release swept the recorded IDLE thread to its true idle class.
    assert_eq!(guest_thread_host_qos(4242), Some(QOS_CLASS_BACKGROUND));
    // A stale end after release is a no-op, and re-recording while
    // inactive maps to the true idle class directly.
    end_startup_qos_elevation(generation);
    assert!(!startup_qos_elevation_active());
    record_guest_thread_priority_host_qos(4242, GUEST_THREAD_PRIORITY_IDLE);
    assert_eq!(guest_thread_host_qos(4242), Some(QOS_CLASS_BACKGROUND));
    // A stale generation cannot note into a later window.
    let next = begin_startup_qos_elevation();
    assert_ne!(next, generation);
    assert!(!note_startup_frame(generation, STARTUP_FALLBACK_FRAMES, 0));
    assert!(startup_qos_elevation_active());
    end_startup_qos_elevation(next);
    assert!(!startup_qos_elevation_active());
}
