// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded cross-queue GPU timelines built from Metal shared events.
//!
//! The scheduler is deliberately small: it orders trusted command encoding
//! already validated by callers; it does not interpret guest commands and it
//! is not a benchmark or display-timing claim.

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{MTLCommandBuffer, MTLCommandQueue, MTLDevice, MTLSharedEvent};

use crate::compute::{MetalError, NativeCompute, check_command_status, is_terminal};

/// Maximum number of event dependencies accepted for one command buffer.
pub const MAX_TIMELINE_DEPENDENCIES: usize = 8;
/// Maximum number of committed timeline command buffers not yet complete.
pub const MAX_TIMELINE_IN_FLIGHT: usize = 16;
const TIMELINE_WAIT_LIMIT: Duration = Duration::from_secs(1);
/// Slice for one CPU dependency wait. The wait repeats until the producer
/// signals, so its length bounds failure-detection latency, not total wait.
const DEPENDENCY_POLL_MS: u64 = 10;

static SCHEDULER_IDS: AtomicU64 = AtomicU64::new(1);

/// Apple `QOS_CLASS_USER_INTERACTIVE` raw value (`<sys/qos.h>`).
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
/// Apple `QOS_CLASS_USER_INITIATED` raw value (`<sys/qos.h>`).
const QOS_CLASS_USER_INITIATED: u32 = 0x19;
/// Apple `QOS_CLASS_DEFAULT` raw value (`<sys/qos.h>`).
const QOS_CLASS_DEFAULT: u32 = 0x15;
/// Apple `QOS_CLASS_UTILITY` raw value (`<sys/qos.h>`).
const QOS_CLASS_UTILITY: u32 = 0x11;
/// Apple `QOS_CLASS_BACKGROUND` raw value (`<sys/qos.h>`).
const QOS_CLASS_BACKGROUND: u32 = 0x09;
/// Apple `QOS_CLASS_UNSPECIFIED` raw value (`<sys/qos.h>`).
const QOS_CLASS_UNSPECIFIED: u32 = 0x00;

/// Environment opt-out shared with the loader host-QoS helper
/// (`crates/loader/src/tasks.rs`) and the guest-window worker
/// (`crates/cli/src/present_window.rs`): `XENORA_HOST_QOS=0` disables
/// the timeline submit-thread QoS floor below.
const TIMELINE_QOS_ENV_VAR: &str = "XENORA_HOST_QOS";

/// The QoS floor target for a timeline submit thread that currently
/// sits below user-initiated, or `None` when the thread must be left
/// untouched: opt-out requested, thread already user-initiated or
/// user-interactive (never downgrade the presenter thread that
/// `crates/metal/src/metalfx.rs` promoted to interactive), or the
/// reported class is not one of the SDK values above. Pure so the
/// table is testable without touching any real thread.
fn timeline_submit_qos_promotion(current: u32, disabled: bool) -> Option<u32> {
    if disabled {
        return None;
    }
    match current {
        QOS_CLASS_UNSPECIFIED | QOS_CLASS_BACKGROUND | QOS_CLASS_UTILITY | QOS_CLASS_DEFAULT => {
            Some(QOS_CLASS_USER_INITIATED)
        }
        _ => None,
    }
}

unsafe extern "C" {
    /// `pthread_set_qos_class_self_np(qos_class_t, relative_priority)`
    /// from libSystem (`<pthread/qos.h>`, macOS 10.10+).
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    /// `pthread_get_qos_class_np(pthread_t, qos_class_t*, int*)` from
    /// libSystem (`<pthread/qos.h>`, macOS 10.10+).
    fn pthread_get_qos_class_np(
        thread: *mut std::ffi::c_void,
        qos_class: *mut u32,
        relative_priority: *mut i32,
    ) -> i32;
    /// `pthread_self()` from libSystem.
    fn pthread_self() -> *mut std::ffi::c_void;
}

thread_local! {
    /// Whether this thread already took its one timeline-QoS-floor
    /// attempt. Promotion is at most once per thread, mirroring
    /// `apply_metalfx_present_thread_qos` in `metalfx.rs`, so repeat
    /// submissions pay only a thread-local check.
    static TIMELINE_QOS_ATTEMPTED: Cell<bool> = const { Cell::new(false) };
}

fn timeline_qos_disabled() -> bool {
    static DISABLED: OnceLock<bool> = OnceLock::new();
    *DISABLED.get_or_init(|| std::env::var(TIMELINE_QOS_ENV_VAR).is_ok_and(|value| value == "0"))
}

/// BMV #1085-shape probe (diagnostics only, default off): when
/// `XENORA_WAIT_TRACE=1` (shared with the loader graphics layer), CPU
/// holds and submission collects lasting at least
/// `WAIT_TRACE_MIN_MS` are logged with queue/value, so a live run
/// shows whether a CPU-held value wait stalls here the way
/// the native reference port #1085 stalls per command buffer (~0.7 s/CB). The
/// loader layer reads the same variable in `graphics/waits.rs`.
const WAIT_TRACE_ENV_VAR: &str = "XENORA_WAIT_TRACE";
const WAIT_TRACE_MIN_MS: u64 = 50;

fn wait_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var(WAIT_TRACE_ENV_VAR).is_ok_and(|value| value == "1"))
}

fn wait_trace_log<F: FnOnce() -> String>(site: &str, detail: F, started: Instant, outcome: &str) {
    if !wait_trace_enabled() {
        return;
    }
    let elapsed_ms = started.elapsed().as_millis();
    if elapsed_ms >= u128::from(WAIT_TRACE_MIN_MS) {
        eprintln!(
            "[wait-trace] timeline {site} {} elapsed_ms={elapsed_ms} outcome={outcome}",
            detail()
        );
    }
}

/// Raise the calling submit thread to at most user-initiated QoS,
/// once per thread, before `submit` may block it in the unbounded
/// CPU dependency hold.
///
/// Transferable lesson from MetalX's disclosed thread-QoS work
/// (saltignefer/MetalX issues #18/#19 as reported to this audit; the
/// issues are not publicly readable, and the 83.6 ms -> 74.1 ms
/// cutscene figure is MetalX's self-report, not a Xenora
/// measurement): Metal work submitted or waited on by a low-QoS
/// thread competes poorly with foreground work. MetalX promoted its
/// Metal and title threads to user-interactive. Xenora's presenter
/// is already covered (user-initiated guest-window worker in
/// `crates/cli/src/present_window.rs`, user-interactive MetalFX
/// encode thread in `metalfx.rs`), but a timeline submitter may run
/// on default or utility threads (for example background prewarm or
/// generic trusted callers), and the CPU hold in `submit` blocks
/// exactly that thread on producer events. This floor promotes only
/// threads below user-initiated and never lowers a higher class;
/// `XENORA_HOST_QOS=0` opts out. It sets no affinity and pins no
/// core. Whether Metal GPU scheduling observes submitter QoS on
/// this host is unmeasured here; no frame-time claim is made.
fn ensure_timeline_submit_thread_qos() {
    if timeline_qos_disabled() {
        return;
    }
    if TIMELINE_QOS_ATTEMPTED.with(|attempted| attempted.replace(true)) {
        return;
    }
    let mut current = QOS_CLASS_UNSPECIFIED;
    // SAFETY: `pthread_self` returns the calling thread handle; the
    // output pointers refer to live stack variables for the call.
    let error =
        unsafe { pthread_get_qos_class_np(pthread_self(), &mut current, std::ptr::null_mut()) };
    if error != 0 {
        eprintln!(
            "[timeline] reading submit-thread QoS failed (errno {error}); leaving it unchanged"
        );
        return;
    }
    let Some(target) = timeline_submit_qos_promotion(current, false) else {
        return;
    };
    // SAFETY: `target` is a valid `qos_class_t` from the closed SDK
    // set above; relative priority 0 is in range; the `_self_np`
    // form applies to the calling thread only.
    let error = unsafe { pthread_set_qos_class_self_np(target, 0) };
    if error != 0 {
        eprintln!("[timeline] setting submit-thread QoS failed (errno {error})");
    }
}

/// A named timeline queue. The labels describe the caller's intended work;
/// dependencies, values and accounting are enforced identically for each.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum MetalTimelineQueue {
    Compute,
    Render,
    Copy,
}

impl MetalTimelineQueue {
    /// Stable Metal label for this queue, set at creation so
    /// Instruments/Metal traces can attribute GPU time per timeline
    /// lane instead of three anonymous queues. Labels carry no
    /// scheduling semantics: the installed SDK's
    /// `MTLCommandQueueDescriptor` has no quality-of-service
    /// property, so queue priority is not a descriptor knob here.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Compute => "xenora.timeline.compute",
            Self::Render => "xenora.timeline.render",
            Self::Copy => "xenora.timeline.copy",
        }
    }
}

/// A dependency on a value already submitted to this scheduler. Values are
/// per-queue, monotonically increasing and start at one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MetalTimelineDependency {
    scheduler: u64,
    queue: MetalTimelineQueue,
    value: u64,
}

impl MetalTimelineDependency {
    /// Queue whose event must reach the value.
    pub fn queue(&self) -> MetalTimelineQueue {
        self.queue
    }

    /// Monotonic value on that queue.
    pub fn value(&self) -> u64 {
        self.value
    }
}

/// Correctness-gated timing for one completed command buffer. The GPU span is
/// absent when Metal does not publish usable timestamps; it is a hook for
/// controlled benchmarks, not itself a benchmark result.
#[derive(Clone, Copy, Debug)]
pub struct MetalTimelineCompletion {
    pub queue: MetalTimelineQueue,
    pub value: u64,
    pub gpu_seconds: Option<f64>,
    pub host_seconds: f64,
    pub wait_seconds: f64,
}

struct TimelineEntry {
    command: Option<Retained<ProtocolObject<dyn MTLCommandBuffer>>>,
    result: Option<Result<MetalTimelineCompletion, MetalError>>,
    queue: MetalTimelineQueue,
    value: u64,
    submitted_at: Instant,
    pending: bool,
    abandoned: bool,
}

// SAFETY: Metal command buffers may be queried and released on a thread other
// than the committing thread when access is synchronized. Every access to an
// entry is under the scheduler mutex or after ownership was consumed by wait.
unsafe impl Send for TimelineEntry {}

type TimelineEvent = Retained<ProtocolObject<dyn MTLSharedEvent>>;

struct TimelineState {
    next_submission: u64,
    next_values: [u64; 3],
    entries: BTreeMap<u64, TimelineEntry>,
    chains: [FenceEpochChain<TimelineEvent>; 3],
}

impl TimelineState {
    fn in_flight(&self) -> usize {
        self.entries.values().filter(|entry| entry.pending).count()
    }

    fn chain_mut(&mut self, queue: MetalTimelineQueue) -> &mut FenceEpochChain<TimelineEvent> {
        &mut self.chains[queue_slot(queue)]
    }
}

/// A shared event usable as one epoch of a [`FenceEpochChain`].
///
/// The production implementation is a retained `MTLSharedEvent`; unit tests
/// substitute a fake whose signaled value is a plain counter so epoch
/// transitions can be checked without a Metal device. The fake proves the
/// planning logic only, not GPU execution.
pub trait TimelineSharedEvent: Clone {
    fn signaled_value(&self) -> u64;
    fn set_signaled_value(&self, value: u64);
}

impl TimelineSharedEvent for Retained<ProtocolObject<dyn MTLSharedEvent>> {
    fn signaled_value(&self) -> u64 {
        self.signaledValue()
    }

    fn set_signaled_value(&self, value: u64) {
        self.setSignaledValue(value);
    }
}

struct FenceEpoch<E> {
    event: E,
    /// `0` for CPU-initialised epochs (`raw == value`); `1` for GPU-rewound
    /// or GPU-repeated epochs (`raw == 0` until the buffer signals
    /// `first_target + 1`).
    offset: u64,
    first_target: u64,
    last_target: u64,
    waiters: Vec<u64>,
}

impl<E: TimelineSharedEvent> FenceEpoch<E> {
    fn landed_value(&self) -> Option<u64> {
        let raw = self.event.signaled_value();
        if raw < self.offset {
            return None;
        }
        if raw >= (1 << 62) {
            return Some(self.last_target);
        }
        Some(raw - self.offset)
    }
}

struct CarryWaiter<E> {
    event: E,
    raw: u64,
    want: u64,
}

/// Epoch chain for one fence value space whose signaled value can rewind or
/// repeat across cycles, which a single `MTLSharedEvent` cannot represent
/// (`signaledValue` only increases).
///
/// A rewind or repeat starts a fresh shared event: offset `1` for a GPU
/// signal (so signaling the rewind value itself does not land the new
/// epoch), offset `0` for a CPU-initialised epoch (whose event is set to the
/// signaled value at creation). Waiters registered on a superseded epoch
/// are carried onto the old event and paid by the next signal at or above
/// their value, both on the GPU (as an extra encoded signal) and on the CPU
/// (as a direct `setSignaledValue`). Allocation for a new epoch happens
/// before any epoch, waiter or carry state is mutated, so a failed
/// allocation leaves the chain untouched and the signal retryable.
pub struct FenceEpochChain<E> {
    epochs: VecDeque<FenceEpoch<E>>,
    carry_waiters: Vec<CarryWaiter<E>>,
}

impl<E: TimelineSharedEvent> FenceEpochChain<E> {
    /// Start a chain in a CPU-initialised epoch at `initial`.
    pub fn new(event: E, initial: u64) -> Self {
        event.set_signaled_value(initial);
        let mut epochs = VecDeque::with_capacity(2);
        epochs.push_back(FenceEpoch {
            event,
            offset: 0,
            first_target: initial,
            last_target: initial,
            waiters: Vec::new(),
        });
        Self {
            epochs,
            carry_waiters: Vec::new(),
        }
    }

    /// Landed completed value: the last epoch that has landed, after
    /// garbage-collecting landed prefix epochs and satisfied carry waiters.
    pub fn completed(&mut self) -> u64 {
        self.gc_and_completed()
    }

    fn gc_and_completed(&mut self) -> u64 {
        let mut landed_idx = 0;
        let mut current = 0;
        for (index, epoch) in self.epochs.iter().enumerate() {
            if let Some(value) = epoch.landed_value() {
                landed_idx = index;
                current = value;
            }
        }
        if landed_idx > 0 {
            self.epochs.drain(..landed_idx);
        }
        self.carry_waiters
            .retain(|waiter| waiter.event.signaled_value() < waiter.raw);
        current
    }

    fn retire_back_waiters(&mut self) {
        let retired = self.epochs.back_mut().map(|epoch| {
            (
                epoch.event.clone(),
                epoch.offset,
                std::mem::take(&mut epoch.waiters),
            )
        });
        if let Some((event, offset, waiters)) = retired {
            for want in waiters {
                let raw = want.saturating_add(offset);
                if event.signaled_value() < raw {
                    self.carry_waiters.push(CarryWaiter {
                        event: event.clone(),
                        raw,
                        want,
                    });
                }
            }
        }
    }

    /// Plan the `(event, raw)` pairs a GPU signal of `value` must signal,
    /// starting a fresh epoch at offset `1` whenever `value` rewinds or
    /// repeats the active epoch's last target. The new event is allocated
    /// before any state changes; on allocation failure the chain is
    /// unchanged and the error is returned.
    pub fn encode_signal(
        &mut self,
        value: u64,
        allocate: impl FnOnce() -> Option<E>,
    ) -> Result<Vec<(E, u64)>, MetalError> {
        self.gc_and_completed();
        let needs_new_epoch = self
            .epochs
            .back()
            .is_none_or(|epoch| value <= epoch.last_target);
        let mut out = Vec::with_capacity(2);
        if needs_new_epoch {
            let event = allocate().ok_or_else(|| {
                MetalError::new(
                    "timeline fence signal",
                    "newSharedEvent failed; fence state unchanged",
                )
            })?;
            self.retire_back_waiters();
            let raw = value.saturating_add(1);
            out.push((event.clone(), raw));
            self.epochs.push_back(FenceEpoch {
                event,
                offset: 1,
                first_target: value,
                last_target: value,
                waiters: Vec::new(),
            });
        } else {
            let epoch = self.epochs.back_mut().expect("back epoch checked above");
            epoch.last_target = value;
            epoch.waiters.retain(|&want| want > value);
            out.push((epoch.event.clone(), value.saturating_add(epoch.offset)));
        }
        self.carry_waiters.retain(|waiter| {
            if value >= waiter.want {
                if waiter.event.signaled_value() < waiter.raw {
                    out.push((waiter.event.clone(), waiter.raw));
                }
                false
            } else {
                waiter.event.signaled_value() < waiter.raw
            }
        });
        Ok(out)
    }

    /// Plan the `(event, raw)` a wait for `want` must wait on, or `None`
    /// when `want` is already satisfied with no pending rewind or repeat
    /// epoch at or below `want`. A pending epoch blocks the satisfied fast
    /// path even when a previous cycle reached `want`, so a wait never
    /// passes on a stale cycle's value. Unsatisfied waits register on the
    /// active epoch so a later rewind carries them instead of losing them.
    pub fn encode_wait(&mut self, want: u64) -> Option<(E, u64)> {
        if want == 0 {
            return None;
        }
        let current = self.gc_and_completed();
        if current >= want
            && self
                .epochs
                .iter()
                .skip(1)
                .all(|epoch| epoch.first_target > want)
        {
            return None;
        }
        let epoch = self.epochs.back_mut()?;
        let raw = want.saturating_add(epoch.offset);
        if epoch.event.signaled_value() >= raw {
            return None;
        }
        if !epoch.waiters.contains(&want) {
            epoch.waiters.push(want);
        }
        Some((epoch.event.clone(), raw))
    }

    /// Whether `want` is satisfied now, with the pending-epoch guard of
    /// [`Self::encode_wait`]. Unsatisfied checks register a waiter on the
    /// active epoch, exactly as encoding the wait would.
    pub fn wait_satisfied(&mut self, want: u64) -> bool {
        self.encode_wait(want).is_none()
    }

    /// Signal `value` on the CPU, starting a fresh CPU-initialised epoch
    /// at offset `0` when the value cannot advance the single active
    /// epoch in place. The new event is allocated before any epoch or
    /// waiter state is dropped; on allocation failure the chain is
    /// unchanged and the error is returned, so the signal can be retried.
    pub fn cpu_signal(
        &mut self,
        value: u64,
        allocate: impl FnOnce() -> Option<E>,
    ) -> Result<(), MetalError> {
        self.gc_and_completed();
        let can_advance_in_place = self.epochs.len() == 1
            && self.epochs.back().is_some_and(|epoch| {
                epoch.event.signaled_value() <= value.saturating_add(epoch.offset)
            });
        if can_advance_in_place {
            let epoch = self.epochs.back_mut().expect("one epoch checked above");
            let raw = value.saturating_add(epoch.offset);
            if epoch.event.signaled_value() < raw {
                epoch.event.set_signaled_value(raw);
            }
            epoch.last_target = epoch.last_target.max(value);
            epoch.waiters.retain(|&want| want > value);
        } else {
            let event = allocate().ok_or_else(|| {
                MetalError::new(
                    "timeline fence signal",
                    "newSharedEvent failed; fence state unchanged",
                )
            })?;
            while let Some(mut epoch) = self.epochs.pop_back() {
                let offset = epoch.offset;
                for want in epoch.waiters.drain(..) {
                    let raw = want.saturating_add(offset);
                    if epoch.event.signaled_value() < raw {
                        self.carry_waiters.push(CarryWaiter {
                            event: epoch.event.clone(),
                            raw,
                            want,
                        });
                    }
                }
            }
            event.set_signaled_value(value);
            self.epochs.push_back(FenceEpoch {
                event,
                offset: 0,
                first_target: value,
                last_target: value,
                waiters: Vec::new(),
            });
        }
        self.carry_waiters.retain(|waiter| {
            if value >= waiter.want {
                if waiter.event.signaled_value() < waiter.raw {
                    waiter.event.set_signaled_value(waiter.raw);
                }
                false
            } else {
                waiter.event.signaled_value() < waiter.raw
            }
        });
        Ok(())
    }
}

/// A bounded scheduler with one shared-event timeline per named queue.
///
/// Every successful submission first waits for the previous value on its own
/// queue and for the caller's waits, then runs trusted commands and signals a
/// monotonic value on the selected queue timeline.
/// At most [`MAX_TIMELINE_IN_FLIGHT`] committed buffers may be incomplete.
pub struct MetalTimeline {
    scheduler: u64,
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    compute_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    render_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    copy_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    compute_order: Mutex<()>,
    render_order: Mutex<()>,
    copy_order: Mutex<()>,
    state: Mutex<TimelineState>,
}

// SAFETY: MTLDevice-created queues and shared events are documented as objects
// usable across threads; mutable scheduler bookkeeping is inside a mutex. User
// command encoding happens only inside the submission call that owns the local
// command buffer. This implementation exposes no unsynchronized mutable state.
unsafe impl Send for MetalTimeline {}
// SAFETY: See the Send implementation. Immutable Metal objects are shared only
// through synchronized scheduler methods.
unsafe impl Sync for MetalTimeline {}

impl NativeCompute {
    /// Create independent compute, render and copy timelines on this device.
    ///
    /// The queues are separate from the compute context's submission queue, so
    /// tests and later graphics backends can encode true cross-queue producer
    /// and consumer dependencies rather than ordering everything on one queue.
    pub fn new_timeline_scheduler(&self) -> Result<MetalTimeline, MetalError> {
        autoreleasepool(|_| {
            let scheduler = SCHEDULER_IDS.fetch_add(1, Ordering::Relaxed);
            if scheduler == u64::MAX {
                return Err(MetalError::new("timeline", "scheduler ids exhausted"));
            }
            let mut events = Vec::new();
            for operation in ["compute", "render", "copy"] {
                let event = self.device().newSharedEvent().ok_or_else(|| {
                    MetalError::new(
                        "newSharedEvent",
                        format!("{operation} timeline unavailable"),
                    )
                })?;
                events.push(event);
            }
            let mut queues = Vec::new();
            for queue in [
                MetalTimelineQueue::Compute,
                MetalTimelineQueue::Render,
                MetalTimelineQueue::Copy,
            ] {
                let created = self.device().newCommandQueue().ok_or_else(|| {
                    MetalError::new("newCommandQueue", format!("{:?} queue unavailable", queue))
                })?;
                created.setLabel(Some(&NSString::from_str(queue.label())));
                queues.push(created);
            }
            let mut events = events.into_iter();
            let chains = [
                FenceEpochChain::new(events.next().expect("three events"), 0),
                FenceEpochChain::new(events.next().expect("three events"), 0),
                FenceEpochChain::new(events.next().expect("three events"), 0),
            ];
            let mut queues = queues.into_iter();
            Ok(MetalTimeline {
                scheduler,
                device: Retained::from(self.device()),
                compute_queue: queues.next().expect("three queues"),
                render_queue: queues.next().expect("three queues"),
                copy_queue: queues.next().expect("three queues"),
                compute_order: Mutex::default(),
                render_order: Mutex::default(),
                copy_order: Mutex::default(),
                state: Mutex::new(TimelineState {
                    next_submission: 0,
                    next_values: [0; 3],
                    entries: BTreeMap::new(),
                    chains,
                }),
            })
        })
    }
}

impl MetalTimeline {
    /// Submit one trusted command buffer on `queue` after all `waits` complete.
    ///
    /// `encode` is called exactly once before commit. It must create and end
    /// any command encoders it needs and must not commit the command buffer.
    /// The scheduler uses a normal retained-reference Metal command buffer.
    /// Dependencies copied from another scheduler, reserved values, too many
    /// dependencies and a full in-flight table are explicit errors.
    ///
    /// Cross-queue dependencies are observed on the CPU before anything is
    /// encoded: while a producer value is unsignaled this call waits in short
    /// slices instead of encoding a GPU event wait, so a producer delayed
    /// past Metal's event-wait timeout window cannot fail this command
    /// buffer (and, through its signal, every buffer chained behind it).
    /// Already-signaled dependencies take the previous path unchanged. The
    /// wait ends early only when the producer has terminally failed or is no
    /// longer tracked without signaling, which is an explicit error rather
    /// than a hang. The same-queue predecessor wait stays GPU-encoded: the
    /// predecessor is committed ahead on the same FIFO queue, and CPU-holding
    /// it would serialize every pipelined submission.
    ///
    /// Before any hold, the calling thread takes a once-per-thread
    /// user-initiated QoS floor (never lowering user-initiated or
    /// user-interactive threads; `XENORA_HOST_QOS=0` opts out) so the
    /// potentially unbounded CPU hold does not sit at background
    /// priority on a default/utility submitter. See
    /// `ensure_timeline_submit_thread_qos` for provenance and limits.
    pub fn submit<F>(
        &self,
        queue: MetalTimelineQueue,
        waits: &[MetalTimelineDependency],
        encode: F,
    ) -> Result<MetalTimelineSubmission<'_>, MetalError>
    where
        F: FnOnce(&ProtocolObject<dyn MTLCommandBuffer>) -> Result<(), MetalError>,
    {
        validate_timeline_dependencies(self.scheduler, waits)?;
        // The CPU hold below can block this thread on producer events
        // without a total deadline; apply the once-per-thread QoS
        // floor first so a default/utility submitter does not sit in
        // that hold at background priority. See
        // `ensure_timeline_submit_thread_qos`.
        ensure_timeline_submit_thread_qos();
        // Hold unsatisfied cross-queue dependencies on the CPU before taking
        // the ordering mutex or reserving a value. Producer completion needs
        // no scheduler lock (the producer buffer is already committed), and a
        // dependency can only name an already-returned submission, so this
        // wait cannot form a cycle. Signaled values are monotonic, so a
        // dependency observed satisfied here stays satisfied at encode time.
        self.wait_for_dependencies_on_cpu(waits)?;

        // Hold the selected queue's ordering mutex until commit. Values are
        // scalar and monotonic, so same-queue reservation order must also be
        // commit order; otherwise a later signal could incorrectly satisfy a
        // wait for an earlier, still-incomplete command buffer. Encoding for
        // different queues remains concurrent. Do not reenter submit for the
        // same queue from inside an encode closure.
        let _order = self
            .order_lock(queue)
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        autoreleasepool(|_| {
            let (id, value) = {
                let mut state = self.state();
                self.retire_locked(&mut state);
                if state.in_flight() >= MAX_TIMELINE_IN_FLIGHT {
                    return Err(MetalError::new(
                        "timeline in-flight limit",
                        format!("at most {MAX_TIMELINE_IN_FLIGHT} commands may be in flight"),
                    ));
                }
                let id = state.next_submission;
                state.next_submission = id
                    .checked_add(1)
                    .ok_or_else(|| MetalError::new("timeline", "submission ids exhausted"))?;
                let slot = queue_slot(queue);
                let value = state.next_values[slot]
                    .checked_add(1)
                    .ok_or_else(|| MetalError::new("timeline", "timeline values exhausted"))?;
                if value == u64::MAX {
                    return Err(MetalError::new("timeline", "reserved timeline value"));
                }
                state.next_values[slot] = value;
                state.entries.insert(
                    id,
                    TimelineEntry {
                        command: None,
                        result: None,
                        queue,
                        value,
                        submitted_at: Instant::now(),
                        pending: true,
                        abandoned: false,
                    },
                );
                (id, value)
            };

            let result = catch_unwind(AssertUnwindSafe(|| {
                self.encode_submission(queue, waits, value, encode)
            }));
            let result = match result {
                Ok(result) => result,
                Err(payload) => {
                    self.signal_failed_reservation(queue, value);
                    self.state().entries.remove(&id);
                    resume_unwind(payload);
                }
            };
            let mut state = self.state();
            let entry = state.entries.get_mut(&id).expect("reserved submission");
            match result {
                Ok(command) => {
                    entry.command = Some(command);
                    entry
                        .command
                        .as_ref()
                        .expect("command just installed")
                        .commit();
                    drop(state);
                    Ok(MetalTimelineSubmission {
                        scheduler: self,
                        id,
                        queue,
                        value,
                        collected: Cell::new(false),
                    })
                }
                Err(error) => {
                    state.entries.remove(&id);
                    drop(state);
                    self.signal_failed_reservation(queue, value);
                    Err(error)
                }
            }
        })
    }

    /// Bump a reserved value whose command buffer was never committed.
    ///
    /// `encode_submission` plans the GPU signal for `value` before the
    /// caller's encode callback runs, so a failed (or panicking) encode
    /// leaves the chain's last target at `value` with no signal ever
    /// encoded on the dropped buffer. Every later submission on this
    /// queue GPU-waits on its predecessor, so without this bump it
    /// waits on a value that can never signal — the submit-stall wedge
    /// behind the GDK reference #254/#94, where one faulted or refused buffer
    /// held up the queue until an external watchdog fired. No
    /// submission token was returned for `value`, so no explicit
    /// dependency can name it; the bump only releases the implicit
    /// predecessor wait and never masks the original error.
    fn signal_failed_reservation(&self, queue: MetalTimelineQueue, value: u64) {
        let mut state = self.state();
        let _ = state
            .chain_mut(queue)
            .cpu_signal(value, || self.device.newSharedEvent());
    }

    /// Completed value currently visible on a queue's timeline. Reads the
    /// landed epoch value, so a rewound or repeated epoch reports its new
    /// cycle's progress instead of a previous cycle's raw signaled value.
    pub fn completed_value(&self, queue: MetalTimelineQueue) -> u64 {
        let mut state = self.state();
        self.retire_locked(&mut state);
        state.chain_mut(queue).completed()
    }

    /// Number of committed or reserved command buffers not known complete.
    pub fn in_flight(&self) -> usize {
        self.state().in_flight()
    }

    /// Number of entries still owned by the scheduler, including completed
    /// results waiting for collection.
    pub fn tracked(&self) -> usize {
        self.state().entries.len()
    }

    /// Wait up to one second for the submission and return its timing hook.
    /// This consuming form is the common terminal case; use
    /// [`Self::wait_timeout`] when a caller needs retryable deadline control.
    pub fn wait(
        &self,
        submission: MetalTimelineSubmission<'_>,
    ) -> Result<MetalTimelineCompletion, MetalError> {
        self.wait_timeout(&submission, TIMELINE_WAIT_LIMIT)
    }

    /// Wait with an explicit retryable budget, capped at one second so callers
    /// cannot hide a dead dependency graph behind an unbounded host sleep. A
    /// timeout leaves the token valid and retryable. A completed result is
    /// collected exactly once.
    pub fn wait_timeout(
        &self,
        submission: &MetalTimelineSubmission<'_>,
        timeout: Duration,
    ) -> Result<MetalTimelineCompletion, MetalError> {
        if !std::ptr::eq(self, submission.scheduler) {
            return Err(MetalError::new(
                "timeline submission",
                "token belongs to another scheduler",
            ));
        }
        if submission.collected.get() {
            return Err(MetalError::new(
                "timeline submission",
                "result has already been collected",
            ));
        }
        let trace_started = Instant::now();
        let collected = self.collect(submission.id, submission.queue, submission.value, timeout);
        wait_trace_log(
            "collect",
            || {
                format!(
                    "queue={:?} value={} budget_ms={}",
                    submission.queue,
                    submission.value,
                    timeout.min(TIMELINE_WAIT_LIMIT).as_millis()
                )
            },
            trace_started,
            match &collected {
                Ok(Some(_)) => "ok",
                Ok(None) => "timeout",
                Err(_) => "err",
            },
        );
        match collected? {
            Some(result) => {
                submission.collected.set(true);
                Ok(result)
            }
            None => Err(MetalError::new(
                "timeline wait",
                format!(
                    "submission did not complete within {:?}",
                    timeout.min(TIMELINE_WAIT_LIMIT)
                ),
            )),
        }
    }

    /// Wait for the detached submission `ticket` for at most `timeout`,
    /// capped at one second. `Ok(None)` leaves it pending; a completed result
    /// is returned exactly once.
    pub fn wait_ticket(
        &self,
        ticket: &MetalTimelineTicket,
        timeout: Duration,
    ) -> Result<Option<MetalTimelineCompletion>, MetalError> {
        if ticket.scheduler != self.scheduler {
            return Err(MetalError::new(
                "timeline submission",
                "ticket belongs to another scheduler",
            ));
        }
        let trace_started = Instant::now();
        let collected = self.collect(ticket.id, ticket.queue, ticket.value, timeout);
        wait_trace_log(
            "collect_ticket",
            || {
                format!(
                    "queue={:?} value={} budget_ms={}",
                    ticket.queue,
                    ticket.value,
                    timeout.min(TIMELINE_WAIT_LIMIT).as_millis()
                )
            },
            trace_started,
            match &collected {
                Ok(Some(_)) => "ok",
                Ok(None) => "timeout",
                Err(_) => "err",
            },
        );
        collected
    }

    /// Give up a detached submission: its entry is released once complete.
    pub fn abandon(&self, ticket: MetalTimelineTicket) {
        if ticket.scheduler == self.scheduler {
            self.release(ticket.id);
        }
    }

    fn release(&self, id: u64) {
        let mut state = self.state();
        if let Some(entry) = state.entries.get_mut(&id) {
            if entry.result.is_some() {
                state.entries.remove(&id);
            } else {
                entry.abandoned = true;
            }
        }
    }

    /// Collect the result of entry `id`, waiting up to `timeout`.
    fn collect(
        &self,
        id: u64,
        queue: MetalTimelineQueue,
        value: u64,
        timeout: Duration,
    ) -> Result<Option<MetalTimelineCompletion>, MetalError> {
        let budget = timeout.min(TIMELINE_WAIT_LIMIT);
        let started = Instant::now();
        loop {
            let planned_wait = {
                let mut state = self.state();
                self.retire_locked(&mut state);
                let Some(entry) = state.entries.get(&id) else {
                    return Err(MetalError::new(
                        "timeline submission",
                        "result has already been collected",
                    ));
                };
                if entry.result.is_some() {
                    let mut entry = state.entries.remove(&id).expect("entry checked above");
                    let mut result = entry.result.take().expect("result checked above")?;
                    result.wait_seconds = started.elapsed().as_secs_f64();
                    return Ok(Some(result));
                }
                state.chain_mut(queue).encode_wait(value)
            };
            if started.elapsed() >= budget {
                return Ok(None);
            }
            let remaining = budget.saturating_sub(started.elapsed());
            let millis = u64::try_from(remaining.max(Duration::from_millis(1)).as_millis())
                .unwrap_or(1)
                .min(10);
            match planned_wait {
                Some((event, raw)) => {
                    event.waitUntilSignaledValue_timeoutMS(raw, millis);
                }
                // Satisfied per the pending-epoch guard but the command
                // status is not terminal yet; re-check retirement shortly
                // instead of spinning on an already-signaled event.
                None => std::thread::sleep(Duration::from_millis(1).min(remaining)),
            }
        }
    }

    /// Wait on the CPU until every dependency's shared event has signaled.
    /// No command buffer exists yet, so no GPU event wait ages during a long
    /// producer delay. Already-signaled dependencies return immediately.
    fn wait_for_dependencies_on_cpu(
        &self,
        waits: &[MetalTimelineDependency],
    ) -> Result<(), MetalError> {
        hold_dependencies_on_cpu(
            waits,
            |wait| self.dependency_satisfied(wait),
            |wait| {
                let planned = {
                    let mut state = self.state();
                    state.chain_mut(wait.queue).encode_wait(wait.value)
                };
                if let Some((event, raw)) = planned {
                    event.waitUntilSignaledValue_timeoutMS(raw, DEPENDENCY_POLL_MS);
                }
            },
            |wait| self.check_dependency_blocker(wait),
        )
    }

    /// Whether a dependency is satisfied on its queue's epoch chain,
    /// with the pending-epoch guard: a previous cycle's landed value
    /// never satisfies a wait while a rewind or repeat epoch at or below
    /// the waited value is still pending.
    fn dependency_satisfied(&self, wait: &MetalTimelineDependency) -> bool {
        let mut state = self.state();
        state.chain_mut(wait.queue).wait_satisfied(wait.value)
    }

    /// Fail a CPU-held wait whose producer can never signal: it completed
    /// with an error, or was retired after collection without its value ever
    /// being signaled. A still-pending producer (its command retained in its
    /// entry until terminal) is not a blocker, and neither is a completed
    /// producer whose signal has not been observed yet. The signaled value
    /// is re-checked first because a producer may complete and be collected
    /// between the caller's check and this one.
    fn check_dependency_blocker(&self, wait: &MetalTimelineDependency) -> Result<(), MetalError> {
        if self.dependency_satisfied(wait) {
            return Ok(());
        }
        let mut state = self.state();
        self.retire_locked(&mut state);
        let blocked = |detail: String| {
            Err(MetalError::new(
                "timeline dependency",
                format!(
                    "producer on {:?} at value {}: {detail}",
                    wait.queue, wait.value
                ),
            ))
        };
        match state
            .entries
            .values()
            .find(|entry| entry.queue == wait.queue && entry.value == wait.value)
        {
            Some(entry) => match &entry.result {
                Some(Ok(_)) => Ok(()),
                Some(Err(error)) => blocked(format!(
                    "failed with {}: {}",
                    error.operation, error.detail
                )),
                None => Ok(()),
            },
            None => blocked(
                "is no longer tracked and its value was never signaled; the wait can never be satisfied"
                    .into(),
            ),
        }
    }

    fn encode_submission<F>(
        &self,
        queue: MetalTimelineQueue,
        waits: &[MetalTimelineDependency],
        value: u64,
        encode: F,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>, MetalError>
    where
        F: FnOnce(&ProtocolObject<dyn MTLCommandBuffer>) -> Result<(), MetalError>,
    {
        let command = self.queue(queue).commandBuffer().ok_or_else(|| {
            MetalError::new("commandBuffer", "timeline command buffer creation failed")
        })?;
        // Metal does not expose a D3D-style queue timestamp command outside a
        // command buffer, and independent command buffers may overlap after
        // their start order is established. A scalar timeline must nevertheless
        // mean that every lower value on the same queue is complete. Chain each
        // command to the previous value on its own event before applying the
        // caller's cross-queue dependencies. Value zero is the shared event's
        // initial state, so the first submission proceeds immediately.
        // Cross-queue waits passed the CPU hold in `submit` before this
        // buffer existed, so their epoch plans below are already satisfied
        // and encode no GPU wait that could age into Metal's event-wait
        // timeout; an unsatisfied plan (for example the same-queue
        // predecessor) encodes its wait on the active epoch event at the
        // epoch's raw value, and carried waiters from a superseded epoch
        // are paid by extra signals after the encode callback.
        let (wait_targets, signal_targets) = {
            let mut state = self.state();
            let mut wait_targets = Vec::new();
            if let Some(target) = state.chain_mut(queue).encode_wait(value - 1) {
                wait_targets.push(target);
            }
            for wait in waits {
                if let Some(target) = state.chain_mut(wait.queue).encode_wait(wait.value) {
                    wait_targets.push(target);
                }
            }
            let signal_targets = state
                .chain_mut(queue)
                .encode_signal(value, || self.device.newSharedEvent())?;
            (wait_targets, signal_targets)
        };
        for (event, raw) in &wait_targets {
            command.encodeWaitForEvent_value((*event).as_ref(), *raw);
        }
        encode(&command)?;
        for (event, raw) in &signal_targets {
            command.encodeSignalEvent_value((*event).as_ref(), *raw);
        }
        Ok(command)
    }

    fn retire_locked(&self, state: &mut TimelineState) {
        let mut remove = Vec::new();
        for (&id, entry) in &mut state.entries {
            if !entry.pending {
                if entry.abandoned && entry.result.is_some() {
                    remove.push(id);
                }
                continue;
            }
            let Some(command) = entry.command.as_ref() else {
                continue;
            };
            let status = command.status();
            if !is_terminal(status) {
                continue;
            }
            let host_seconds = entry.submitted_at.elapsed().as_secs_f64();
            let result = check_command_status(command, status).map(|()| {
                let gpu_start = command.GPUStartTime();
                let gpu_seconds = command.GPUEndTime() - gpu_start;
                MetalTimelineCompletion {
                    queue: entry.queue,
                    value: entry.value,
                    gpu_seconds: (gpu_start > 0.0 && gpu_seconds.is_finite() && gpu_seconds > 0.0)
                        .then_some(gpu_seconds),
                    host_seconds,
                    wait_seconds: 0.0,
                }
            });
            entry.pending = false;
            entry.command = None;
            entry.result = Some(result);
            if entry.abandoned {
                remove.push(id);
            }
        }
        for id in remove {
            state.entries.remove(&id);
        }
    }

    fn queue(&self, queue: MetalTimelineQueue) -> &ProtocolObject<dyn MTLCommandQueue> {
        match queue {
            MetalTimelineQueue::Compute => &self.compute_queue,
            MetalTimelineQueue::Render => &self.render_queue,
            MetalTimelineQueue::Copy => &self.copy_queue,
        }
    }

    fn order_lock(&self, queue: MetalTimelineQueue) -> &Mutex<()> {
        match queue {
            MetalTimelineQueue::Compute => &self.compute_order,
            MetalTimelineQueue::Render => &self.render_order,
            MetalTimelineQueue::Copy => &self.copy_order,
        }
    }

    fn state(&self) -> MutexGuard<'_, TimelineState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// First dependency in list order that `satisfied_of` does not yet report
/// satisfied. `None` is the satisfied fast path. The predicate is the
/// epoch chain's guarded check, not a raw signaled-value comparison, so
/// a previous cycle's value cannot release the hold across a pending
/// rewind or repeat epoch.
fn first_not_satisfied<'a>(
    waits: &'a [MetalTimelineDependency],
    satisfied_of: &dyn Fn(&MetalTimelineDependency) -> bool,
) -> Option<&'a MetalTimelineDependency> {
    waits.iter().find(|wait| !satisfied_of(wait))
}

/// Hold dependencies on the CPU until all are signaled. Each round checks
/// the blocker for the first unsatisfied dependency, then waits one slice
/// on that dependency's event (which returns early when it signals). There
/// is deliberately no total deadline: a producer that legitimately takes
/// longer than Metal's GPU event-wait window must still release the hold,
/// while a producer that can never signal fails via `check_blocker`.
fn hold_dependencies_on_cpu<F, W, B>(
    waits: &[MetalTimelineDependency],
    satisfied_of: F,
    wait_slice: W,
    check_blocker: B,
) -> Result<(), MetalError>
where
    F: Fn(&MetalTimelineDependency) -> bool,
    W: Fn(&MetalTimelineDependency),
    B: Fn(&MetalTimelineDependency) -> Result<(), MetalError>,
{
    let trace_started = Instant::now();
    let mut slices: u64 = 0;
    let mut last_wait: Option<MetalTimelineDependency> = None;
    while let Some(wait) = first_not_satisfied(waits, &satisfied_of) {
        last_wait = Some(*wait);
        if let Err(error) = check_blocker(wait) {
            wait_trace_log(
                "hold_dependencies_on_cpu",
                || format!("dep={last_wait:?} deps={} slices={slices}", waits.len()),
                trace_started,
                "err",
            );
            return Err(error);
        }
        slices += 1;
        wait_slice(wait);
    }
    wait_trace_log(
        "hold_dependencies_on_cpu",
        || format!("dep={last_wait:?} deps={} slices={slices}", waits.len()),
        trace_started,
        "ok",
    );
    Ok(())
}

fn validate_timeline_dependencies(
    scheduler: u64,
    waits: &[MetalTimelineDependency],
) -> Result<(), MetalError> {
    if waits.len() > MAX_TIMELINE_DEPENDENCIES {
        return Err(MetalError::new(
            "timeline dependencies",
            format!("at most {MAX_TIMELINE_DEPENDENCIES} dependencies are allowed"),
        ));
    }
    for wait in waits {
        if wait.scheduler != scheduler || wait.value == 0 || wait.value == u64::MAX {
            return Err(MetalError::new(
                "timeline dependencies",
                "foreign, reserved or unsubmitted dependency value",
            ));
        }
    }
    Ok(())
}

fn queue_slot(queue: MetalTimelineQueue) -> usize {
    match queue {
        MetalTimelineQueue::Compute => 0,
        MetalTimelineQueue::Render => 1,
        MetalTimelineQueue::Copy => 2,
    }
}

/// Ownership token for one submitted timeline command buffer.
#[must_use]
pub struct MetalTimelineSubmission<'a> {
    scheduler: &'a MetalTimeline,
    id: u64,
    queue: MetalTimelineQueue,
    value: u64,
    collected: Cell<bool>,
}

impl MetalTimelineSubmission<'_> {
    /// Dependency usable by a later command buffer in this scheduler.
    pub fn dependency(&self) -> MetalTimelineDependency {
        MetalTimelineDependency {
            scheduler: self.scheduler.scheduler,
            queue: self.queue,
            value: self.value,
        }
    }

    /// Queue selected at submission.
    pub fn queue(&self) -> MetalTimelineQueue {
        self.queue
    }

    /// Monotonic value this submission signals on its queue.
    pub fn value(&self) -> u64 {
        self.value
    }

    /// Release the borrow of the scheduler for an owner that keeps both. The
    /// ticket must be waited on with [`MetalTimeline::wait_ticket`] or given
    /// to [`MetalTimeline::abandon`].
    pub fn detach(self) -> MetalTimelineTicket {
        let ticket = MetalTimelineTicket {
            scheduler: self.scheduler.scheduler,
            id: self.id,
            queue: self.queue,
            value: self.value,
        };
        // The entry now belongs to the ticket, so dropping must not abandon.
        std::mem::forget(self);
        ticket
    }
}

/// A submission detached from its borrow of the scheduler.
#[derive(Debug)]
#[must_use]
pub struct MetalTimelineTicket {
    scheduler: u64,
    id: u64,
    queue: MetalTimelineQueue,
    value: u64,
}

impl Drop for MetalTimelineSubmission<'_> {
    fn drop(&mut self) {
        self.scheduler.release(self.id);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::{Arc, Mutex};

    use super::{
        DEPENDENCY_POLL_MS, FenceEpochChain, MAX_TIMELINE_DEPENDENCIES, MetalError,
        MetalTimelineDependency, MetalTimelineQueue, QOS_CLASS_BACKGROUND, QOS_CLASS_DEFAULT,
        QOS_CLASS_UNSPECIFIED, QOS_CLASS_USER_INITIATED, QOS_CLASS_USER_INTERACTIVE,
        QOS_CLASS_UTILITY, TimelineSharedEvent, first_not_satisfied, hold_dependencies_on_cpu,
        timeline_submit_qos_promotion, validate_timeline_dependencies,
    };

    fn dependency(scheduler: u64, value: u64) -> MetalTimelineDependency {
        MetalTimelineDependency {
            scheduler,
            queue: MetalTimelineQueue::Compute,
            value,
        }
    }

    fn dependency_on(
        queue: MetalTimelineQueue,
        scheduler: u64,
        value: u64,
    ) -> MetalTimelineDependency {
        MetalTimelineDependency {
            scheduler,
            queue,
            value,
        }
    }

    #[test]
    fn dependency_validation_accepts_same_scheduler_nonzero_values() {
        validate_timeline_dependencies(7, &[dependency(7, 1), dependency(7, u64::MAX - 1)])
            .expect("valid same-scheduler dependencies");
    }

    #[test]
    fn timeline_submit_qos_floor_promotes_only_below_user_initiated() {
        // SDK raw values (`<sys/qos.h>`), pinned so a transcription
        // slip fails here instead of silently setting a wrong class.
        assert_eq!(QOS_CLASS_USER_INTERACTIVE, 0x21);
        assert_eq!(QOS_CLASS_USER_INITIATED, 0x19);
        assert_eq!(QOS_CLASS_DEFAULT, 0x15);
        assert_eq!(QOS_CLASS_UTILITY, 0x11);
        assert_eq!(QOS_CLASS_BACKGROUND, 0x09);
        assert_eq!(QOS_CLASS_UNSPECIFIED, 0x00);
        for below in [
            QOS_CLASS_UNSPECIFIED,
            QOS_CLASS_BACKGROUND,
            QOS_CLASS_UTILITY,
            QOS_CLASS_DEFAULT,
        ] {
            assert_eq!(
                timeline_submit_qos_promotion(below, false),
                Some(QOS_CLASS_USER_INITIATED),
                "class {below:#x} must be floored to user-initiated"
            );
            assert_eq!(
                timeline_submit_qos_promotion(below, true),
                None,
                "XENORA_HOST_QOS=0 opt-out must promote nothing"
            );
        }
        // Already at or above the floor: untouched, so a presenter
        // thread promoted to user-interactive by the MetalFX path is
        // never downgraded by a later timeline submission.
        for at_or_above in [QOS_CLASS_USER_INITIATED, QOS_CLASS_USER_INTERACTIVE] {
            assert_eq!(timeline_submit_qos_promotion(at_or_above, false), None);
        }
        // Unknown/non-SDK values are left alone rather than guessed.
        assert_eq!(timeline_submit_qos_promotion(0x99, false), None);
    }

    #[test]
    fn timeline_queue_labels_are_stable_and_distinct() {
        assert_eq!(
            MetalTimelineQueue::Compute.label(),
            "xenora.timeline.compute"
        );
        assert_eq!(MetalTimelineQueue::Render.label(), "xenora.timeline.render");
        assert_eq!(MetalTimelineQueue::Copy.label(), "xenora.timeline.copy");
    }

    #[test]
    fn dependency_validation_rejects_foreign_and_reserved_values() {
        for dependency in [dependency(6, 1), dependency(7, 0), dependency(7, u64::MAX)] {
            let error = validate_timeline_dependencies(7, &[dependency])
                .expect_err("invalid dependency accepted");
            assert_eq!(error.operation, "timeline dependencies");
        }
    }

    #[test]
    fn cpu_hold_fast_path_when_every_value_is_signaled() {
        let waits = [
            dependency_on(MetalTimelineQueue::Compute, 7, 3),
            dependency_on(MetalTimelineQueue::Render, 7, 1),
            dependency_on(MetalTimelineQueue::Copy, 7, 9),
        ];
        // Boundary included: signaled == waited is satisfied.
        let signaled_of = |queue: MetalTimelineQueue| match queue {
            MetalTimelineQueue::Compute => 3,
            MetalTimelineQueue::Render => 12,
            MetalTimelineQueue::Copy => 9,
        };
        let satisfied_of = |wait: &MetalTimelineDependency| signaled_of(wait.queue) >= wait.value;
        assert!(first_not_satisfied(&waits, &satisfied_of).is_none());
        let waits_taken = Cell::new(0_u64);
        hold_dependencies_on_cpu(
            &waits,
            satisfied_of,
            |_| waits_taken.set(waits_taken.get() + 1),
            |_| Ok(()),
        )
        .expect("signaled dependencies hold for zero slices");
        assert_eq!(waits_taken.get(), 0, "fast path must not wait at all");
        assert!(first_not_satisfied(&[], &satisfied_of).is_none());
    }

    #[test]
    fn cpu_hold_reports_first_unsatisfied_in_list_order() {
        let waits = [
            dependency_on(MetalTimelineQueue::Compute, 7, 3),
            dependency_on(MetalTimelineQueue::Render, 7, 2),
            dependency_on(MetalTimelineQueue::Copy, 7, 9),
        ];
        let signaled_of = |queue: MetalTimelineQueue| match queue {
            MetalTimelineQueue::Compute => 3,
            MetalTimelineQueue::Render => 1,
            MetalTimelineQueue::Copy => 0,
        };
        let satisfied_of = |wait: &MetalTimelineDependency| signaled_of(wait.queue) >= wait.value;
        let blocked = first_not_satisfied(&waits, &satisfied_of).expect("render dep unsatisfied");
        assert_eq!(blocked.queue, MetalTimelineQueue::Render);
        assert_eq!(blocked.value, 2);
    }

    #[test]
    fn cpu_hold_releases_after_producer_delay_beyond_gpu_event_window() {
        // Simulation only: each slice stands for one real 10 ms poll, and
        // the producer signals after 501 slices (~5.01 s of polling) -- past
        // the window in which an encoded GPU event wait would have timed
        // out the dependent buffer. The CPU hold has no total deadline, so
        // encoding is reached with the dependency already signaled.
        let signaled = Cell::new(0_u64);
        let slices = Cell::new(0_u64);
        let waits = [dependency_on(MetalTimelineQueue::Render, 7, 4)];
        hold_dependencies_on_cpu(
            &waits,
            |wait| signaled.get() >= wait.value,
            |_| {
                let elapsed = slices.get() + 1;
                slices.set(elapsed);
                if elapsed * u64::from(DEPENDENCY_POLL_MS) > 5_000 {
                    signaled.set(4);
                }
            },
            |_| Ok(()),
        )
        .expect("long-delayed producer releases the CPU hold");
        assert!(
            slices.get() * u64::from(DEPENDENCY_POLL_MS) > 5_000,
            "hold released before the simulated long delay elapsed"
        );
        assert!(first_not_satisfied(&waits, &|wait| signaled.get() >= wait.value).is_none());
    }

    #[test]
    fn cpu_hold_stops_when_producer_can_never_signal() {
        let slices = Cell::new(0_u64);
        let checks = Cell::new(0_u64);
        let waits = [dependency_on(MetalTimelineQueue::Compute, 7, 2)];
        let error = hold_dependencies_on_cpu(
            &waits,
            |_| false,
            |_| slices.set(slices.get() + 1),
            |_| {
                let check = checks.get() + 1;
                checks.set(check);
                if check == 1 {
                    Ok(())
                } else {
                    Err(MetalError::new("timeline dependency", "producer failed"))
                }
            },
        )
        .expect_err("failed producer must stop the CPU hold");
        assert_eq!(error.operation, "timeline dependency");
        assert_eq!(slices.get(), 1, "hold must not wait again after failure");
    }

    #[test]
    fn dependency_validation_rejects_excess_waits() {
        let waits = vec![dependency(7, 1); MAX_TIMELINE_DEPENDENCIES + 1];
        let error =
            validate_timeline_dependencies(7, &waits).expect_err("excess dependency list accepted");
        assert_eq!(error.operation, "timeline dependencies");
    }

    /// Fake shared event for epoch planning tests. `signaled` plays the raw
    /// `MTLSharedEvent.signaledValue`; tests land GPU signals by setting it
    /// to the planned raw value. Simulation only: no Metal device is used.
    #[derive(Clone, Debug, Default)]
    struct FakeEvent(Arc<Mutex<u64>>);

    impl FakeEvent {
        fn new(value: u64) -> Self {
            Self(Arc::new(Mutex::new(value)))
        }

        fn is(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.0, &other.0)
        }
    }

    impl TimelineSharedEvent for FakeEvent {
        fn signaled_value(&self) -> u64 {
            *self.0.lock().expect("fake event lock")
        }

        fn set_signaled_value(&self, value: u64) {
            *self.0.lock().expect("fake event lock") = value;
        }
    }

    /// Simulate the GPU executing planned signal commands in order.
    fn gpu_land(targets: &[(FakeEvent, u64)]) {
        for (event, raw) in targets {
            event.set_signaled_value(*raw);
        }
    }

    fn fake_chain(initial: u64) -> FenceEpochChain<FakeEvent> {
        FenceEpochChain::new(FakeEvent::new(initial), initial)
    }

    #[test]
    fn cpu_rewind_then_wait_waits_for_the_new_cycle() {
        // Simulation only, mirroring the BMV CPU-rewind rounds: a fence
        // signaled to 5, rewound to 0 on the CPU and signaled to 1 again
        // must keep waiting for each new cycle's buffer even though a
        // single shared event's raw value only ever reached 5 before.
        let mut chain = fake_chain(5);
        assert_eq!(chain.completed(), 5);
        for _round in 1..=2 {
            chain
                .cpu_signal(0, || Some(FakeEvent::new(0)))
                .expect("CPU rewind allocates a fresh epoch");
            assert_eq!(chain.completed(), 0, "rewound fence reads the new cycle");
            let wait = chain
                .encode_wait(1)
                .expect("new-cycle wait must park on the new epoch, not the old 5");
            assert_eq!(wait.1, 1, "CPU-initialised epoch has offset 0");
            assert!(!chain.wait_satisfied(1));
            let signals = chain
                .encode_signal(1, || panic!("in-place signal must not allocate"))
                .expect("producer signals 1 in the rewound epoch");
            assert!(!chain.wait_satisfied(1), "wait passes only once landed");
            gpu_land(&signals);
            assert_eq!(chain.completed(), 1);
            assert!(chain.wait_satisfied(1));
            assert!(chain.encode_wait(1).is_none());
        }
    }

    #[test]
    fn gpu_rewind_and_repeat_cycles_wait_for_each_new_epoch() {
        // Simulation only, mirroring the BMV pipelined GPU-rewind shape:
        // Signal(0) starts an offset-1 epoch (its raw signal is 1, landed
        // value 0), then a gated Signal(1) lands at raw 2. Repeating
        // Signal(1) at the same value likewise starts a new epoch, and
        // the pending-epoch guard keeps a wait for 1 from passing on the
        // previous cycle's landed 1 until the repeat actually lands.
        let mut chain = fake_chain(0);
        let first = chain
            .encode_signal(1, || panic!("first signal advances in place"))
            .expect("signal 1");
        gpu_land(&first);
        assert_eq!(chain.completed(), 1);

        let rewind = chain
            .encode_signal(0, || Some(FakeEvent::new(0)))
            .expect("GPU rewind allocates a fresh epoch");
        assert_eq!(rewind[0].1, 1, "rewind epoch raw is value + offset 1");
        gpu_land(&rewind);
        assert_eq!(chain.completed(), 0, "landed rewind reports the new cycle");
        let wait = chain
            .encode_wait(1)
            .expect("wait for the new cycle's 1 must park on the new epoch");
        assert_eq!(wait.1, 2, "offset-1 epoch waits at raw want + 1");
        assert!(!chain.wait_satisfied(1));

        let signal = chain
            .encode_signal(1, || panic!("rewound epoch advances in place"))
            .expect("signal 1 in the rewound epoch");
        assert_eq!(signal[0].1, 2, "offset-1 epoch signals at raw value + 1");
        assert!(!chain.wait_satisfied(1), "wait passes only once landed");
        gpu_land(&signal);
        assert_eq!(chain.completed(), 1);
        assert!(chain.wait_satisfied(1));

        // Repeat: Signal(1) again is `value <= last_target`, so it starts
        // another offset-1 epoch and the old landed 1 must not satisfy
        // waits while that epoch is pending.
        let repeat = chain
            .encode_signal(1, || Some(FakeEvent::new(0)))
            .expect("repeated signal allocates a fresh epoch");
        assert_eq!(repeat[0].1, 2);
        assert!(
            !chain.wait_satisfied(1),
            "pending repeat epoch blocks the stale satisfied fast path"
        );
        let wait = chain
            .encode_wait(1)
            .expect("wait must park on the repeat epoch");
        assert!(wait.0.is(&repeat[0].0));
        gpu_land(&repeat);
        assert_eq!(chain.completed(), 1);
        assert!(chain.wait_satisfied(1));
    }

    #[test]
    fn waiter_registered_before_rewind_is_carried_and_paid_by_next_signal() {
        // Simulation only, mirroring the BMV carry shape: the consumer
        // encodes Wait(1) before the producer queues Signal(0) then a
        // gated Signal(1). Signal(0) must not wake the wait, and
        // Signal(1) must wake it across epochs by paying the carried
        // waiter on the superseded event.
        let mut chain = fake_chain(0);
        let consumer_wait = chain
            .encode_wait(1)
            .expect("consumer wait parks on epoch 0");
        let old_event = consumer_wait.0.clone();
        assert_eq!(consumer_wait.1, 1);

        let rewind = chain
            .encode_signal(0, || Some(FakeEvent::new(0)))
            .expect("GPU rewind allocates a fresh epoch");
        gpu_land(&rewind);
        assert_eq!(
            old_event.signaled_value(),
            0,
            "Signal(0) must not wake the pre-queued Wait(1)"
        );
        assert_eq!(chain.completed(), 0);

        let signals = chain
            .encode_signal(1, || panic!("rewound epoch advances in place"))
            .expect("gated Signal(1)");
        assert!(
            signals
                .iter()
                .any(|(event, raw)| event.is(&old_event) && *raw == consumer_wait.1),
            "Signal(1) must pay the carried waiter on the old event"
        );
        gpu_land(&signals);
        assert!(old_event.signaled_value() >= consumer_wait.1);
        assert!(chain.wait_satisfied(1));

        // CPU variant: cpu_signal pays carried waiters directly on the
        // old event instead of returning signal targets.
        let mut chain = fake_chain(0);
        let consumer_wait = chain.encode_wait(1).expect("wait parks on epoch 0");
        let old_event = consumer_wait.0.clone();
        chain
            .cpu_signal(0, || Some(FakeEvent::new(0)))
            .expect("CPU rewind");
        assert_eq!(
            old_event.signaled_value(),
            0,
            "CPU rewind must not release the wait"
        );
        chain
            .cpu_signal(1, || panic!("in-place CPU signal must not allocate"))
            .expect("CPU Signal(1)");
        assert_eq!(
            old_event.signaled_value(),
            consumer_wait.1,
            "CPU Signal(1) pays the carried waiter in place"
        );
        assert!(chain.wait_satisfied(1));
    }

    #[test]
    fn cpu_signal_allocation_failure_preserves_chain_and_waiters() {
        // Simulation only: allocating the replacement epoch happens
        // before any epoch or waiter state is dropped, so a failed CPU
        // rewind leaves the fence at its previous completed value with
        // its registered waiter intact and the signal retryable.
        let mut chain = fake_chain(5);
        assert!(
            chain.encode_wait(7).is_some(),
            "waiter registers on the active epoch"
        );
        let error = chain
            .cpu_signal(0, || None)
            .expect_err("allocation failure must fail the CPU rewind");
        assert_eq!(error.operation, "timeline fence signal");
        assert_eq!(chain.completed(), 5, "completed value is unchanged");
        assert_eq!(chain.epochs.len(), 1, "active epoch is not dropped");
        assert_eq!(
            chain.epochs.back().expect("active epoch").waiters,
            vec![7],
            "registered waiter is not lost or prematurely carried"
        );
        assert!(chain.carry_waiters.is_empty());

        // Retrying with allocation available succeeds and carries the
        // still-unsatisfied waiter instead of dropping it.
        chain
            .cpu_signal(0, || Some(FakeEvent::new(0)))
            .expect("retried CPU rewind");
        assert_eq!(chain.completed(), 0);
        assert_eq!(
            chain.carry_waiters.len(),
            1,
            "waiter 7 is carried, not lost"
        );
        assert_eq!(chain.carry_waiters[0].want, 7);
    }

    #[test]
    fn gpu_encode_signal_allocation_failure_preserves_chain_and_waiters() {
        // Simulation only: the GPU encode path likewise allocates its
        // fresh epoch before retiring waiters, so a failed allocation
        // neither drops the active epoch nor strands its waiters in the
        // carry list, and a later in-place signal still works.
        let mut chain = fake_chain(5);
        assert!(
            chain.encode_wait(7).is_some(),
            "waiter registers on the active epoch"
        );
        let error = chain
            .encode_signal(0, || None)
            .expect_err("allocation failure must fail the GPU rewind");
        assert_eq!(error.operation, "timeline fence signal");
        assert_eq!(chain.completed(), 5, "completed value is unchanged");
        assert_eq!(chain.epochs.len(), 1, "active epoch is not dropped");
        assert_eq!(
            chain.epochs.back().expect("active epoch").waiters,
            vec![7],
            "waiter stays on the active epoch"
        );
        assert!(
            chain.carry_waiters.is_empty(),
            "no waiter is carried by a signal that never allocated"
        );

        let signals = chain
            .encode_signal(7, || panic!("in-place signal must not allocate"))
            .expect("in-place signal after the failed rewind");
        gpu_land(&signals);
        assert_eq!(chain.completed(), 7);
        assert!(chain.wait_satisfied(7));
    }

    #[test]
    fn failed_reservation_bump_releases_predecessor_wait() {
        // Simulation only: mirrors a failed encode in
        // `MetalTimeline::submit`. `encode_signal(1)` plans the signal,
        // the encode callback then fails and the buffer is dropped
        // uncommitted, so the planned signal never lands
        // (`gpu_land` is deliberately not called on it). The CPU bump
        // for the failed reservation must release the predecessor wait
        // of the next submission, which then signals normally.
        let mut chain = fake_chain(0);
        let planned = chain
            .encode_signal(1, || panic!("first signal advances in place"))
            .expect("signal 1 planned before the encode callback fails");
        assert_eq!(
            planned[0].0.signaled_value(),
            0,
            "planned signal never landed"
        );
        assert!(!chain.wait_satisfied(1), "predecessor wait is parked");

        chain
            .cpu_signal(1, || panic!("in-place bump must not allocate"))
            .expect("failed reservation is bumped on the CPU");
        assert_eq!(chain.completed(), 1);
        assert!(
            chain.wait_satisfied(1),
            "bump releases the predecessor wait"
        );

        let signals = chain
            .encode_signal(2, || panic!("next signal advances in place"))
            .expect("next submission signals after the failed reservation");
        gpu_land(&signals);
        assert_eq!(chain.completed(), 2);
    }
}
