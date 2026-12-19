#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CallbackKind {
    Standard,
    XAsyncCompletion,
    XAsyncRunWork {
        block: u64,
    },
    /// A scheduled provider DoWork invocation, tied to the exact operation
    /// generation that scheduled it. The generation guard lets dispatch
    /// drop work whose block has since been completed and reused for a new
    /// call instead of invoking the old provider on the new operation
    /// (the block-address-only tying the larp lineage PRs #4902/#4913
    /// describe), and lets a terminated queue abort the operation instead
    /// of running DoWork.
    XAsyncScheduleWork {
        block: u64,
        generation: u64,
    },
    Waiter {
        owner: u64,
        token: u64,
    },
}

#[derive(Clone, Copy)]
struct MonitorRegistration {
    token: u64,
    handle: u64,
    context: u64,
    entry: u64,
}

struct WaiterRegistration {
    token: u64,
    owner: u64,
    port: u32,
    waitable: Arc<Mutex<Waitable>>,
    context: u64,
    entry: u64,
    in_flight: bool,
}

#[derive(Default)]
pub(super) struct QueueHandles {
    last_id: u64,
    last_token: u64,
    /// The process-wide queue XTaskQueueSetCurrentProcessTaskQueue names,
    /// zero until set: the queue an XAsyncBlock with no queue of its own
    /// schedules on, exactly as the documentation describes the fallback.
    process_queue: u64,
    process_queue_configured: bool,
    queues: BTreeMap<u64, Queue>,
    terminated: BTreeSet<u64>,
    terminations: BTreeMap<u64, QueueTermination>,
    pending: BTreeMap<u64, VecDeque<ScheduledCallback>>,
    pool_workers: Vec<PoolWorker>,
    // Retain worker notifications until the scheduler
    // pump publishes them.
    worker_notification_pending: bool,
    /// `(block, generation, exit_code)` for finished pool workers whose
    /// return completes an operation: `Some(generation)` for scheduled
    /// DoWork (generation-checked at apply time), `None` for XAsyncRun work.
    completed_run_results: Vec<(u64, Option<u64>, u32)>,
    serialized_dispatches: BTreeSet<(u64, u32)>,
    monitors: BTreeMap<u64, Vec<MonitorRegistration>>,
    waiters: BTreeMap<u64, Vec<WaiterRegistration>>,
    time_sensitive: BTreeSet<u64>,
}

#[derive(Clone, Copy)]
struct Queue {
    id: u64,
    ports: [u64; 2],
    modes: [u32; 2],
    /// Modes as the guest created them, before termination flips a Manual
    /// port to Serialized for the internal drain. `XTaskQueueCreateComposite`
    /// reads these, so a composite made over a terminated queue's port keeps
    /// the guest-visible Manual mode instead of inheriting the drain flip.
    guest_modes: [u32; 2],
}

#[derive(Default)]
struct QueueTermination {
    callback: Option<GuestCallback>,
    uncounted_pool_workers: BTreeSet<u32>,
    work_remaining: usize,
    completion_remaining: usize,
    callback_queued: bool,
    complete: bool,
    /// TEBs blocked in a synchronous `XTaskQueueTerminate(wait=true)`. The
    /// scheduler pump drains this queue's cancelled callbacks only for them:
    /// with no such waiter the guest can still dispatch the ports itself,
    /// and letting the pump race it would take the callbacks out from under
    /// the guest's deterministic dispatch sequence.
    sync_waiters: BTreeSet<u64>,
}

struct ScheduledCallback {
    owner: u64,
    termination: bool,
    kind: CallbackKind,
    ready_at: Instant,
    ready_ticks: Option<u64>,
    /// Invoke the callback with these exact arguments instead of the
    /// standard context-and-cancelled pair: the XAsync provider protocol
    /// invokes its callbacks with an operation code and a data pointer,
    /// which the standard pair cannot express.
    invoke_args: Option<[u64; 4]>,
    callback: GuestCallback,
}

#[derive(Clone, Copy)]
struct ReadyCallback {
    owner: u64,
    port: u32,
    termination: bool,
    kind: CallbackKind,
    callback: GuestCallback,
    invoke_args: Option<[u64; 4]>,
}

struct PoolWorker {
    id: u32,
    owner: u64,
    port: u32,
    kind: CallbackKind,
    object: Arc<Mutex<Waitable>>,
    finished: bool,
}

fn pool_worker_exit_code(worker: &PoolWorker) -> Option<u32> {
    match *worker.object.lock().expect("guest thread object") {
        Waitable::Thread { exit_code, .. } => exit_code,
        _ => None,
    }
}

fn pool_worker_finished(worker: &PoolWorker) -> bool {
    pool_worker_exit_code(worker).is_some()
}
