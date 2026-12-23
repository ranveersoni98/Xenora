// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded cross-queue GPU timelines built from Metal shared events.
//!
//! The scheduler is deliberately small: it orders trusted command encoding
//! already validated by callers; it does not interpret guest commands and it
//! is not a benchmark or display-timing claim.
//!
//! ## Submission sentinel and queue replacement
//!
//! Every submission ends with a tiny sentinel blit: an 8-byte copy of
//! the submission's timeline value from a CPU-written shared source
//! slot into the matching read-back slot of a per-queue sentinel
//! buffer pair (one blit per batch, before the fence signals). A
//! command buffer that reaches a terminal state without its mark
//! having landed is suspect: the work may have faulted, or the GPU may
//! have ended the whole queue, in which case every later buffer —
//! and every waiter — would freeze forever. Retirement therefore
//! flags the queue suspect, and the next wait/collect path runs a
//! lone probe buffer on that queue: if the probe's own mark lands the
//! queue is alive (only the faulted buffer failed); if it does not
//! land within the probe timeout the queue is replaced with a fresh
//! `MTLCommandQueue`, still-pending submissions on the old generation
//! fail explicitly, and a [`MetalTimelineReplacement`] is recorded for
//! the presenter to drain via
//! [`MetalTimeline::take_queue_replacements`] and rebuild its
//! swapchain against the new queue generation. Fence completion
//! semantics are unchanged: the epoch chains and status-poll
//! retirement still decide completion exactly as before; the sentinel
//! is additive evidence used only to detect and recover from a
//! GPU-ended queue.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlitCommandEncoder, MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder,
    MTLCommandQueue, MTLDevice, MTLResourceOptions, MTLSharedEvent,
};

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

/// GPU-idle instrumentation (diagnostics only, default off): when
/// `XENORA_GPU_IDLE_PROFILE=1`, each timeline completion records the host
/// interval between committing its command buffer and the GPU starting it,
/// and the GPU gap since the previous command buffer on the same queue
/// ended. Metal's `GPUStartTime`/`GPUEndTime` are host-clock seconds on the
/// mach absolute-time clock, so commit instants are sampled with
/// `mach_absolute_time` and converted through the mach timebase; an
/// `Instant` has an unrelated epoch and is never subtracted from them. When
/// the variable is unset no timestamp is sampled or converted.
const GPU_IDLE_PROFILE_ENV_VAR: &str = "XENORA_GPU_IDLE_PROFILE";

pub(crate) fn gpu_idle_profile_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var(GPU_IDLE_PROFILE_ENV_VAR).is_ok_and(|value| value == "1"))
}

#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
}

/// Host seconds from `mach_absolute_time()`, the clock domain of Metal's GPU
/// timestamps, or zero when GPU-idle profiling is disabled. The timebase is
/// queried once; a failed query falls back to 1/1 ticks as in
/// `crates/audio/src/native.rs`, which keeps deltas monotonic even if their
/// scale would be wrong.
pub(crate) fn mach_host_seconds() -> f64 {
    if !gpu_idle_profile_enabled() {
        return 0.0;
    }
    static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
    let &(numer, denom) = TIMEBASE.get_or_init(|| {
        let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
        // SAFETY: `info` is writable storage for the returned timebase.
        let result = unsafe { mach_timebase_info(&mut info) };
        if result == 0 && info.denom != 0 {
            (u64::from(info.numer), u64::from(info.denom))
        } else {
            (1, 1)
        }
    });
    // SAFETY: `mach_absolute_time` takes no arguments and advances monotonically.
    let ticks = unsafe { mach_absolute_time() };
    let nanoseconds = u128::from(ticks) * u128::from(numer) / u128::from(denom);
    nanoseconds as f64 / 1e9
}

/// Appends the GPU-idle fields to an existing wait-trace detail line; empty
/// when the instrumentation is disabled or Metal published no timestamps.
fn gpu_idle_trace_fields(completion: Option<&MetalTimelineCompletion>) -> String {
    let Some(completion) = completion else {
        return String::new();
    };
    let mut fields = String::new();
    if let Some(seconds) = completion.commit_to_gpu_start_seconds {
        fields.push_str(&format!(" commit_to_gpu_start_ms={:.3}", seconds * 1e3));
    }
    if let Some(seconds) = completion.gpu_gap_seconds {
        fields.push_str(&format!(" gpu_gap_ms={:.3}", seconds * 1e3));
    }
    fields
}

/// Per-present frame-time trace (diagnostics only, default off): when
/// `XENORA_FRAME_TRACE=1`, every collected timeline submission prints one
/// compact line with the wall time from submit to collection, the CPU time
/// spent waiting, encoding and committing, the GPU execution span, and the
/// GPU idle interval split into `idle_starved` and `idle_sched`.
///
/// The GPU fields come from the shared `XENORA_GPU_IDLE_PROFILE`
/// timestamps; without them the line still prints the CPU phases. The split
/// is an attribution, not a hardware measurement: the idle interval is the
/// GPU gap before this command buffer (or commit-to-start when it is the
/// first on its queue), and the CPU event-wait time measured on the
/// submitting thread before commit is charged to `idle_sched` (work was
/// ready but the CPU was blocked on an event wait). Everything else in the
/// interval is `idle_starved` (CPU-bound: no work was ready to submit yet).
const FRAME_TRACE_ENV_VAR: &str = "XENORA_FRAME_TRACE";

fn frame_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var(FRAME_TRACE_ENV_VAR).is_ok_and(|value| value == "1"))
}

/// How a GPU idle interval is attributed between a starved GPU (the CPU had
/// not produced work yet) and a scheduler wait (work was ready but the CPU
/// was blocked on an event wait). Both parts always sum to the interval.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct GpuIdleSplit {
    pub idle_starved_seconds: f64,
    pub idle_sched_seconds: f64,
}

/// Split `idle_seconds` by the CPU event-wait time that overlapped it.
/// `cpu_blocked_seconds` is clamped to the interval, so a wait longer than
/// the observed idle never produces a negative starved part; a degenerate or
/// non-finite interval yields no idle at all, and a non-finite blocked
/// duration is ignored.
pub(crate) fn split_gpu_idle(idle_seconds: f64, cpu_blocked_seconds: f64) -> GpuIdleSplit {
    if !idle_seconds.is_finite() || idle_seconds <= 0.0 {
        return GpuIdleSplit::default();
    }
    let blocked = if cpu_blocked_seconds.is_finite() {
        cpu_blocked_seconds.clamp(0.0, idle_seconds)
    } else {
        0.0
    };
    GpuIdleSplit {
        idle_starved_seconds: idle_seconds - blocked,
        idle_sched_seconds: blocked,
    }
}

/// CPU-side phase durations of one submission, recorded by `submit` and
/// printed by the per-present frame trace.
#[derive(Clone, Copy, Debug, Default)]
struct FramePhases {
    /// Blocked before encoding: dependency hold, suspect probes, order lock.
    cpu_wait_seconds: f64,
    encode_seconds: f64,
    commit_seconds: f64,
}

/// Print the compact per-present trace line when enabled.
fn frame_trace_log(
    queue: MetalTimelineQueue,
    value: u64,
    completion: &MetalTimelineCompletion,
    phases: FramePhases,
    wall_seconds: f64,
) {
    if !frame_trace_enabled() {
        return;
    }
    let option_ms = |seconds: Option<f64>| match seconds {
        Some(seconds) => format!("{:.3}", seconds * 1e3),
        None => "-".to_owned(),
    };
    // The true GPU idle interval is the gap since the previous command
    // buffer on this queue; for the first one, commit-to-start is the only
    // lower bound available.
    let idle = completion
        .gpu_gap_seconds
        .or(completion.commit_to_gpu_start_seconds);
    let (idle_ms, starved_ms, sched_ms) = match idle {
        Some(idle) => {
            let split = split_gpu_idle(idle, phases.cpu_wait_seconds);
            (
                format!("{:.3}", idle * 1e3),
                format!("{:.3}", split.idle_starved_seconds * 1e3),
                format!("{:.3}", split.idle_sched_seconds * 1e3),
            )
        }
        None => ("-".to_owned(), "-".to_owned(), "-".to_owned()),
    };
    eprintln!(
        "[frame-trace] timeline queue={queue:?} value={value} wall_ms={:.3} \
         cpu_wait_ms={:.3} encode_ms={:.3} commit_ms={:.3} gpu_ms={} idle_ms={idle_ms} \
         idle_starved_ms={starved_ms} idle_sched_ms={sched_ms}",
        wall_seconds * 1e3,
        phases.cpu_wait_seconds * 1e3,
        phases.encode_seconds * 1e3,
        phases.commit_seconds * 1e3,
        option_ms(completion.gpu_seconds),
    );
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
    /// Every queue lane, in slot order.
    pub const ALL: [Self; 3] = [Self::Compute, Self::Render, Self::Copy];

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

/// Number of sentinel mark slots per queue. It equals the in-flight
/// bound, which is what makes the ring safe: slot reuse for value `v`
/// happens only when `v - SENTINEL_SLOTS` is no longer pending (a full
/// window of 16 pending submissions blocks the reservation that would
/// reuse a live slot), and non-pending means its command buffer
/// reached a terminal state, so the GPU is finished with that slot.
pub const SENTINEL_SLOTS: usize = MAX_TIMELINE_IN_FLIGHT;

/// Sentinel slot reserved for lone queue-health probes; submission
/// marks never use it.
const SENTINEL_PROBE_SLOT: usize = SENTINEL_SLOTS;

/// How long a lone probe may take to land its mark before the queue is
/// declared GPU-ended. Matches the one-second wait bound elsewhere in
/// this scheduler; a probe only runs after a submission already
/// terminated without its mark, so the queue has already faulted once.
const SENTINEL_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
/// Probe wait slice: bounds how often the probe re-checks mark/status
/// when its wake event is unavailable, and the worst-case delay
/// before a terminal-without-mark probe is noticed. An alive probe
/// wakes via its signaled event immediately, not at slice expiry.
const SENTINEL_POLL_MS: u64 = 5;

/// Ring slot a submission value's sentinel mark uses.
const fn sentinel_slot_for(value: u64) -> usize {
    // Values start at one; value 0 is the reserved never-signalled
    // predecessor and never encodes a sentinel.
    (value.wrapping_sub(1) as usize) % SENTINEL_SLOTS
}

/// Whether a terminal submission's missing mark flags its queue for a
/// lone probe. Any terminal buffer whose end-of-submission copy did
/// not land is suspect, whether the buffer completed or errored: the
/// probe, not this check, decides whether the queue is dead.
const fn sentinel_suspect(mark_landed: bool) -> bool {
    !mark_landed
}

/// Outcome of one lone probe of a suspect queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SentinelProbeOutcome {
    /// The probe mark landed: the queue executed work after the
    /// suspect submission, so it is alive.
    Alive,
    /// The probe terminated in error or timed out without its mark:
    /// the queue no longer executes anything and must be replaced.
    Dead,
    /// The probe could not even be encoded (allocation failure);
    /// nothing was learned, so the queue stays suspect for a later try.
    Unknown,
}

const fn sentinel_probe_outcome(
    mark_landed: bool,
    terminal_error: bool,
    timed_out: bool,
) -> SentinelProbeOutcome {
    if mark_landed {
        SentinelProbeOutcome::Alive
    } else if terminal_error || timed_out {
        SentinelProbeOutcome::Dead
    } else {
        SentinelProbeOutcome::Unknown
    }
}

/// One wait slice for a timed shared-event poll, in whole milliseconds:
/// never zero while a budget remains, and never above `cap_ms`.
///
/// `MTLSharedEvent.wait(untilSignaledValue:timeoutMS:)` blocks for at
/// most the timeout it is given, so a zero-millisecond timeout leaves no
/// room to block: the call returns immediately and the caller's loop
/// busy-spins (here while holding the queue order lock). Truncating a
/// sub-millisecond remainder to whole milliseconds yields exactly zero,
/// so the slice is floored at one millisecond; the render fence does the
/// same (`.max(1)` in `render_parts/fence.rs::queue_wait`).
fn event_wait_slice_ms(remaining: Duration, cap_ms: u64) -> u64 {
    u64::try_from(remaining.as_millis())
        .unwrap_or(u64::MAX)
        .clamp(1, cap_ms.max(1))
}

/// Whether a submission on the current generation must encode the
/// GPU wait for its predecessor. The first value of a generation
/// (after queue replacement) has no same-generation predecessor: its
/// predecessor belonged to the dead queue and its pending entries
/// were failed explicitly at replacement, so waiting for it would
/// park the new queue on a signal that can never come.
const fn predecessor_wait_needed(value: u64, generation_first_value: u64) -> bool {
    value > generation_first_value
}

/// Per-queue sentinel buffers: a CPU-written shared source ring and a
/// GPU-written shared read-back ring, one 8-byte mark per slot. The
/// probe slot rides at the end of both rings.
struct QueueSentinel {
    source: Retained<ProtocolObject<dyn MTLBuffer>>,
    readback: Retained<ProtocolObject<dyn MTLBuffer>>,
}

impl QueueSentinel {
    fn new(
        device: &ProtocolObject<dyn MTLDevice>,
        queue: MetalTimelineQueue,
    ) -> Result<Self, MetalError> {
        let bytes = (SENTINEL_SLOTS + 1) * size_of::<u64>();
        let source = device
            .newBufferWithLength_options(bytes, MTLResourceOptions::StorageModeShared)
            .ok_or_else(|| {
                MetalError::new(
                    "timeline sentinel",
                    format!("shared sentinel source allocation failed for {queue:?}"),
                )
            })?;
        let readback = device
            .newBufferWithLength_options(bytes, MTLResourceOptions::StorageModeShared)
            .ok_or_else(|| {
                MetalError::new(
                    "timeline sentinel",
                    format!("shared sentinel readback allocation failed for {queue:?}"),
                )
            })?;
        let sentinel = Self { source, readback };
        // Buffer contents are not promised zeroed; clear every slot on
        // the CPU before any GPU copy can target it, so a missing mark
        // reads as 0 and can never alias a real submission value
        // (values start at one) or a probe mark.
        for slot in 0..=SENTINEL_SLOTS {
            sentinel.write_readback(slot, 0);
            sentinel.write_source(slot, 0);
        }
        Ok(sentinel)
    }

    fn word_ptr(buffer: &ProtocolObject<dyn MTLBuffer>, slot: usize) -> Option<*mut u64> {
        let base = buffer.contents().cast::<u64>().as_ptr();
        (!base.is_null()).then(|| {
            // SAFETY: slots are bounded by the ring allocation above
            // (`new` sizes both buffers for `SENTINEL_SLOTS + 1` words
            // and every caller passes a slot inside that ring).
            unsafe { base.add(slot) }
        })
    }

    fn write_source(&self, slot: usize, mark: u64) {
        if let Some(ptr) = Self::word_ptr(&self.source, slot) {
            // SAFETY: `ptr` is the shared source slot for this queue;
            // per-queue submission encoding is serialized by the queue
            // order lock, and the ring invariant (see
            // `SENTINEL_SLOTS`) guarantees the GPU is no longer reading
            // this slot for an earlier submission. Shared storage is
            // coherent without `didModifyRange` (that call is only
            // valid for managed buffers).
            unsafe { ptr.write(mark) };
        }
    }

    fn write_readback(&self, slot: usize, mark: u64) {
        if let Some(ptr) = Self::word_ptr(&self.readback, slot) {
            // SAFETY: same slot bounds as `write_source`; the read-back
            // ring is written by the CPU only before the queue's first
            // use or while holding the queue order lock for a probe.
            unsafe { ptr.write(mark) };
        }
    }

    fn read_readback(&self, slot: usize) -> Option<u64> {
        Self::word_ptr(&self.readback, slot).map(|ptr| {
            // SAFETY: slot within the ring allocation; shared memory
            // reads are coherent with the completed blit.
            unsafe { ptr.read() }
        })
    }

    fn mark_landed(&self, slot: usize, mark: u64) -> bool {
        self.read_readback(slot) == Some(mark)
    }
}

/// A queue that was replaced after its lone probe failed to land.
/// `generation` is the new queue's generation (the original queue is
/// generation 0). Presenters drain these to rebuild their swapchain
/// instead of waiting forever on the dead queue generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetalTimelineReplacement {
    pub queue: MetalTimelineQueue,
    pub generation: u64,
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
    /// Host seconds from commit to the GPU starting this command buffer;
    /// `None` unless `XENORA_GPU_IDLE_PROFILE=1` and Metal published a start
    /// timestamp.
    pub commit_to_gpu_start_seconds: Option<f64>,
    /// GPU idle seconds between the previous command buffer's end on the same
    /// queue and this one's start; `None` when unknown.
    pub gpu_gap_seconds: Option<f64>,
    pub host_seconds: f64,
    pub wait_seconds: f64,
}

/// Completion latch for one committed timeline command buffer.
///
/// Metal runs the buffer's completed handler at a terminal state (success
/// or error), on an internal thread; the handler marks this latch and wakes
/// a collector parked on it. A collector therefore sleeps until the GPU is
/// done instead of re-checking the fence event every 10 ms.
struct SubmissionCompletion {
    completed: Mutex<bool>,
    changed: Condvar,
}

impl SubmissionCompletion {
    fn new() -> Self {
        Self {
            completed: Mutex::new(false),
            changed: Condvar::new(),
        }
    }

    fn lock_completed(&self) -> MutexGuard<'_, bool> {
        self.completed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Record terminal completion and release every parked collector.
    fn mark_completed(&self) {
        let mut completed = self.lock_completed();
        *completed = true;
        drop(completed);
        self.changed.notify_all();
    }

    /// Park until completed or `timeout`; returns whether it completed.
    /// A mark that lands before the wait is observed immediately, so a
    /// completion can never be lost between the check and the park.
    fn wait_timeout(&self, timeout: Duration) -> bool {
        let mut completed = self.lock_completed();
        if !*completed && !timeout.is_zero() {
            let (guard, _) = self
                .changed
                .wait_timeout(completed, timeout)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            completed = guard;
        }
        *completed
    }
}

struct TimelineEntry {
    command: Option<Retained<ProtocolObject<dyn MTLCommandBuffer>>>,
    /// Marks when the committed command buffer reaches a terminal state;
    /// `collect` parks on it instead of polling the fence event.
    completion: Arc<SubmissionCompletion>,
    result: Option<Result<MetalTimelineCompletion, MetalError>>,
    queue: MetalTimelineQueue,
    value: u64,
    /// Queue generation the submission was committed on; replacement
    /// fails only still-pending entries of the replaced generation.
    generation: u64,
    submitted_at: Instant,
    /// Host-clock seconds (mach absolute time, the domain of Metal's
    /// `GPUStartTime`) sampled at commit; zero when GPU-idle profiling is
    /// disabled, so retirement skips the conversion entirely.
    committed_host_seconds: f64,
    /// CPU-side phases for the optional per-present frame trace; zero when
    /// the trace is disabled (the timers are still cheap, but the values
    /// are only read by `frame_trace_log`).
    cpu_wait_seconds: f64,
    encode_seconds: f64,
    commit_seconds: f64,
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
    /// Ids of entries whose `pending` flag is set — the retirement
    /// frontier. Invariant: `pending_ids` is exactly
    /// `{id | entries[id].pending}`; maintained at reservation,
    /// encode-failure removal, retirement conversion and generation
    /// failure. Bounded by [`MAX_TIMELINE_IN_FLIGHT`] (the reservation
    /// check refuses a 17th pending entry), so retiring visits at most
    /// that many entries no matter how many completed results are
    /// still awaiting collection. Completed entries are never scanned
    /// by retirement: an abandoned entry's removal happens at the
    /// moment it becomes removable — `release` removes a
    /// result-bearing entry directly, generation failure removes the
    /// abandoned entries it fails, and retirement removes an abandoned
    /// entry in the same call that converts it — so no non-pending
    /// abandoned entry can linger for a later scan to clean up.
    pending_ids: BTreeSet<u64>,
    /// Scratch lists reused across retirements (state-lock held, so no
    /// per-call allocation for the common empty case).
    retire_converted: Vec<u64>,
    retire_remove: Vec<u64>,
    suspect_generations_scratch: Vec<(usize, u64)>,
    suspect_signals_scratch: Vec<(MetalTimelineQueue, u64)>,
    chains: [FenceEpochChain<TimelineEvent>; 3],
    /// Current queue generation per queue (original queue is 0);
    /// bumped on sentinel-driven replacement.
    queue_generation: [u64; 3],
    /// First timeline value reserved on the current generation per
    /// queue; that submission encodes no predecessor wait.
    generation_first_value: [u64; 3],
    /// A terminal submission missed its sentinel mark on the current
    /// generation; a lone probe is owed before the queue is trusted.
    sentinel_suspect: [bool; 3],
    /// A probe of the current generation is running outside the state
    /// lock (claimed under it), so concurrent collectors do not probe
    /// the same queue twice.
    probing: [bool; 3],
    /// Replacements not yet drained by the presenter.
    replacements_pending: Vec<MetalTimelineReplacement>,
    /// Last GPU end time (host seconds) retired per queue, used only by the
    /// `XENORA_GPU_IDLE_PROFILE` instrumentation to attribute the GPU gap
    /// before the next start; all zero when profiling is disabled.
    gpu_last_end_seconds: [f64; 3],
}

impl TimelineState {
    fn in_flight(&self) -> usize {
        // O(1): the pending frontier (see `pending_ids`).
        self.pending_ids.len()
    }

    fn chain_mut(&mut self, queue: MetalTimelineQueue) -> &mut FenceEpochChain<TimelineEvent> {
        &mut self.chains[queue_slot(queue)]
    }
}

/// Release entry `id` through the single removal path shared by
/// `MetalTimeline::release` and `MetalTimelineTicket::drop`: a completed
/// result is removed immediately, an incomplete entry is marked abandoned
/// so retirement removes it once it completes. Idempotent: a second call
/// for an already-released (or already-collected) id does nothing, and ids
/// are never reused.
fn release_entry(state: &mut TimelineState, id: u64) {
    if let Some(entry) = state.entries.get_mut(&id) {
        if entry.result.is_some() {
            state.entries.remove(&id);
        } else {
            entry.abandoned = true;
        }
    }
}

/// Fail every still-pending entry of `queue` on `generation` after its
/// queue was replaced: those buffers were committed to a queue that no
/// longer executes, so collection must return an explicit error
/// instead of timing out forever. Entries that already retired keep
/// their result; other queues and generations are untouched. Abandoned
/// entries that just gained a result are removed, matching the retire
/// path. Pure over the entry map so the transition is testable without
/// a Metal device.
fn fail_pending_generation(
    entries: &mut BTreeMap<u64, TimelineEntry>,
    queue: MetalTimelineQueue,
    generation: u64,
    make_error: impl Fn() -> MetalError,
) -> Vec<u64> {
    let mut remove = Vec::new();
    let mut failed = Vec::new();
    for (&id, entry) in entries.iter_mut() {
        if entry.queue != queue || entry.generation != generation || !entry.pending {
            continue;
        }
        entry.pending = false;
        entry.command = None;
        entry.result = Some(Err(make_error()));
        failed.push(id);
        if entry.abandoned {
            remove.push(id);
        }
    }
    for id in remove {
        entries.remove(&id);
    }
    // Ids whose pending flag flipped, so the caller can prune the
    // retirement frontier (`pending_ids`) to match.
    failed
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
    /// Current queue object per lane. Behind a mutex so a GPU-ended
    /// queue can be replaced (see the module sentinel section) while
    /// other lanes keep submitting; clones are taken for encoding so
    /// no lock is held across a command-buffer encode.
    queues: Mutex<[Retained<ProtocolObject<dyn MTLCommandQueue>>; 3]>,
    sentinels: [QueueSentinel; 3],
    probe_counter: AtomicU64,
    compute_order: Mutex<()>,
    render_order: Mutex<()>,
    copy_order: Mutex<()>,
    state: Arc<Mutex<TimelineState>>,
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
            let device = self.device();
            let mut sentinels = Vec::with_capacity(3);
            for queue in [
                MetalTimelineQueue::Compute,
                MetalTimelineQueue::Render,
                MetalTimelineQueue::Copy,
            ] {
                sentinels.push(QueueSentinel::new(device, queue)?);
            }
            let mut sentinels = sentinels.into_iter();
            Ok(MetalTimeline {
                scheduler,
                device: Retained::from(device),
                queues: Mutex::new([
                    queues.next().expect("three queues"),
                    queues.next().expect("three queues"),
                    queues.next().expect("three queues"),
                ]),
                sentinels: [
                    sentinels.next().expect("three sentinels"),
                    sentinels.next().expect("three sentinels"),
                    sentinels.next().expect("three sentinels"),
                ],
                probe_counter: AtomicU64::new(1),
                compute_order: Mutex::default(),
                render_order: Mutex::default(),
                copy_order: Mutex::default(),
                state: Arc::new(Mutex::new(TimelineState {
                    next_submission: 0,
                    next_values: [0; 3],
                    entries: BTreeMap::new(),
                    pending_ids: BTreeSet::new(),
                    retire_converted: Vec::new(),
                    retire_remove: Vec::new(),
                    suspect_generations_scratch: Vec::new(),
                    suspect_signals_scratch: Vec::new(),
                    chains,
                    queue_generation: [0; 3],
                    generation_first_value: [1; 3],
                    sentinel_suspect: [false; 3],
                    probing: [false; 3],
                    replacements_pending: Vec::new(),
                    gpu_last_end_seconds: [0.0; 3],
                })),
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
    ///
    /// Every submission also encodes the sentinel copy-mark described
    /// in the module docs after the caller's work and before the fence
    /// signals; a queue flagged suspect by a missing mark is probed
    /// (and replaced if dead) before this submission commits.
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
        let submit_started = Instant::now();
        // Hold unsatisfied cross-queue dependencies on the CPU before taking
        // the ordering mutex or reserving a value. Producer completion needs
        // no scheduler lock (the producer buffer is already committed), and a
        // dependency can only name an already-returned submission, so this
        // wait cannot form a cycle. Signaled values are monotonic, so a
        // dependency observed satisfied here stays satisfied at encode time.
        self.wait_for_dependencies_on_cpu(waits)?;

        // Resolve any queue a terminal submission left suspect (missing
        // sentinel mark) before committing this submission to a queue:
        // a lone probe either clears the suspicion or replaces the
        // GPU-ended queue, so new work never encodes onto a dead queue
        // and freezes. No-op (one state-lock check) when nothing is
        // suspect. Probing happens here, before the order lock below,
        // because the probe itself takes that lock.
        let _ = self.run_suspect_probes();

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
        // Everything above blocked this thread (dependency hold, suspect
        // probes, order lock): that is the CPU wait the frame trace reports.
        let cpu_wait_seconds = submit_started.elapsed().as_secs_f64();
        autoreleasepool(|_| {
            let completion = Arc::new(SubmissionCompletion::new());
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
                let generation = state.queue_generation[slot];
                state.entries.insert(
                    id,
                    TimelineEntry {
                        command: None,
                        completion: Arc::clone(&completion),
                        result: None,
                        queue,
                        value,
                        generation,
                        submitted_at: Instant::now(),
                        committed_host_seconds: 0.0,
                        cpu_wait_seconds,
                        encode_seconds: 0.0,
                        commit_seconds: 0.0,
                        pending: true,
                        abandoned: false,
                    },
                );
                state.pending_ids.insert(id);
                (id, value)
            };

            let encode_started = Instant::now();
            let result = catch_unwind(AssertUnwindSafe(|| {
                self.encode_submission(queue, waits, value, encode)
            }));
            let encode_seconds = encode_started.elapsed().as_secs_f64();
            let result = match result {
                Ok(result) => result,
                Err(payload) => {
                    self.signal_failed_reservation(queue, value);
                    {
                        let mut state = self.state();
                        state.entries.remove(&id);
                        state.pending_ids.remove(&id);
                    }
                    resume_unwind(payload);
                }
            };
            let mut state = self.state();
            let entry = state.entries.get_mut(&id).expect("reserved submission");
            match result {
                Ok(command) => {
                    // Release-driven collector wake: the handler runs on
                    // Metal's completion thread at a terminal state, so a
                    // parked collector is woken exactly once per buffer
                    // instead of every 10 ms. It holds only a weak latch,
                    // so it can never keep a retired command alive.
                    let handler_completion = Arc::downgrade(&completion);
                    let handler =
                        RcBlock::new(move |_: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                            if let Some(completion) = handler_completion.upgrade() {
                                completion.mark_completed();
                            }
                        });
                    // SAFETY: Metal copies the block before the buffer can
                    // reach a terminal state; the handler touches only the
                    // completion latch, never the command buffer.
                    unsafe { command.addCompletedHandler(RcBlock::as_ptr(&handler)) };
                    entry.command = Some(command);
                    let commit_started = Instant::now();
                    entry
                        .command
                        .as_ref()
                        .expect("command just installed")
                        .commit();
                    entry.commit_seconds = commit_started.elapsed().as_secs_f64();
                    entry.encode_seconds = encode_seconds;
                    entry.committed_host_seconds = mach_host_seconds();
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
                    state.pending_ids.remove(&id);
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
        {
            let mut state = self.state();
            self.retire_locked(&mut state);
        }
        // A faulted queue is only ever flagged suspect by retirement;
        // polling completed values must also drive the lone probe (or
        // the presenter polling here would never see the replacement
        // and would spin on a dead generation forever). Healthy path:
        // no suspects, one extra state-lock check.
        let _ = self.run_suspect_probes();
        let mut state = self.state();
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
                let completion = match &collected {
                    Ok(Some(completion)) => Some(completion),
                    _ => None,
                };
                format!(
                    "queue={:?} value={} budget_ms={}{}",
                    submission.queue,
                    submission.value,
                    timeout.min(TIMELINE_WAIT_LIMIT).as_millis(),
                    gpu_idle_trace_fields(completion)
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
                let completion = match &collected {
                    Ok(Some(completion)) => Some(completion),
                    _ => None,
                };
                format!(
                    "queue={:?} value={} budget_ms={}{}",
                    ticket.queue,
                    ticket.value,
                    timeout.min(TIMELINE_WAIT_LIMIT).as_millis(),
                    gpu_idle_trace_fields(completion)
                )
            },
            trace_started,
            match &collected {
                Ok(Some(_)) => "ok",
                Ok(None) => "timeout",
                Err(_) => "err",
            },
        );
        if matches!(&collected, Ok(Some(_))) {
            // `collect` removed the entry: the ticket no longer owns
            // anything, so its drop must not release again.
            ticket.released.set(true);
        }
        collected
    }

    /// Give up a detached submission: its entry is released once complete.
    pub fn abandon(&self, ticket: MetalTimelineTicket) {
        if ticket.scheduler == self.scheduler {
            ticket.release();
        }
    }

    fn release(&self, id: u64) {
        let mut state = self.state();
        release_entry(&mut state, id);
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
            let completion = {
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
                    let wall_seconds = entry.submitted_at.elapsed().as_secs_f64();
                    let phases = FramePhases {
                        cpu_wait_seconds: entry.cpu_wait_seconds,
                        encode_seconds: entry.encode_seconds,
                        commit_seconds: entry.commit_seconds,
                    };
                    let mut result = entry.result.take().expect("result checked above")?;
                    result.wait_seconds = started.elapsed().as_secs_f64();
                    frame_trace_log(queue, value, &result, phases, wall_seconds);
                    return Ok(Some(result));
                }
                Arc::clone(&entry.completion)
            };
            // Retirement may have flagged this (or another) queue
            // suspect: probe it now, outside the state lock. A dead
            // queue is replaced and this entry fails explicitly, so
            // the next loop iteration collects the error instead of
            // burning the whole budget on a queue that never runs.
            let _ = self.run_suspect_probes();
            let remaining = budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Ok(None);
            }
            // Release-driven wait: the command buffer's completed handler
            // marks the latch at a terminal state, so this thread parks for
            // the whole remaining budget instead of waking every 10 ms to
            // re-check the fence event. A mark that landed already returns
            // immediately and the next iteration retires it.
            completion.wait_timeout(remaining);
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
        // A producer entry that already retired with an error never
        // satisfies a dependency, even if the chain later jumps past
        // its value (a replacement generation signalling in place).
        // While the entry is retained this keeps the CPU hold aimed
        // at the blocker check, which reports the producer's error.
        if let Some(entry) = state
            .entries
            .values()
            .find(|entry| entry.queue == wait.queue && entry.value == wait.value)
            && matches!(entry.result, Some(Err(_)))
        {
            return false;
        }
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
        let queue_object = self.queue_clone(queue);
        let command = queue_object.commandBuffer().ok_or_else(|| {
            MetalError::new("commandBuffer", "timeline command buffer creation failed")
        })?;
        // Sentinel source mark for this submission. Written before the
        // callback runs; the ring invariant (see `SENTINEL_SLOTS`)
        // guarantees the GPU has finished reading this slot for the
        // submission 16 values earlier. The matching read-back is
        // checked at retirement (see `retire_locked`).
        let sentinel = &self.sentinels[queue_slot(queue)];
        sentinel.write_source(sentinel_slot_for(value), value);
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
            // The first value of a generation encodes no predecessor
            // wait: its predecessor died with the replaced queue (see
            // `predecessor_wait_needed`).
            let generation_first = state.generation_first_value[queue_slot(queue)];
            if predecessor_wait_needed(value, generation_first)
                && let Some(target) = state.chain_mut(queue).encode_wait(value - 1)
            {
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
        // End-of-submission sentinel: one 8-byte blit per batch. It is
        // encoded after the caller's work and before the fence signals,
        // so a landed signal implies the mark copy executed before it —
        // and a terminal buffer without the mark is exactly the
        // GPU-ended-queue signature the probe exists to adjudicate.
        {
            let slot = sentinel_slot_for(value);
            let blit = command.blitCommandEncoder().ok_or_else(|| {
                MetalError::new("timeline sentinel", "blit encoder creation failed")
            })?;
            // SAFETY: both buffers are this queue's sentinel pair, sized
            // for `SENTINEL_SLOTS + 1` words; `slot` is a submission ring
            // slot; the copy is exactly one word within both buffers.
            unsafe {
                blit.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                    &sentinel.source,
                    slot * size_of::<u64>(),
                    &sentinel.readback,
                    slot * size_of::<u64>(),
                    size_of::<u64>(),
                );
            }
            blit.endEncoding();
        }
        for (event, raw) in &signal_targets {
            command.encodeSignalEvent_value((*event).as_ref(), *raw);
        }
        Ok(command)
    }

    fn retire_locked(&self, state: &mut TimelineState) {
        // Visit only the pending frontier (at most
        // `MAX_TIMELINE_IN_FLIGHT` ids): completed entries awaiting
        // collection are not retirement candidates, and abandoned
        // entries are removed at the moment they become removable
        // (see `pending_ids`), never by a later full-map scan.
        state.retire_converted.clear();
        state.retire_remove.clear();
        state.suspect_generations_scratch.clear();
        state.suspect_signals_scratch.clear();
        let mut gpu_last_end = state.gpu_last_end_seconds;
        for &id in &state.pending_ids {
            let Some(entry) = state.entries.get_mut(&id) else {
                // Frontier/entry mismatch cannot arise from the
                // maintenance sites above; prune defensively so the
                // frontier self-heals instead of leaking the id.
                state.retire_converted.push(id);
                continue;
            };
            if !entry.pending {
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
            let gpu_start = command.GPUStartTime();
            let gpu_end = command.GPUEndTime();
            let (commit_to_gpu_start, gpu_gap) = if gpu_idle_profile_enabled() {
                let commit_to_start = (gpu_start > 0.0 && entry.committed_host_seconds > 0.0)
                    .then(|| gpu_start - entry.committed_host_seconds)
                    .filter(|gap| gap.is_finite() && *gap >= 0.0);
                let slot = queue_slot(entry.queue);
                let previous_end = gpu_last_end[slot];
                let gap = (gpu_start > 0.0 && previous_end > 0.0 && gpu_start >= previous_end)
                    .then(|| gpu_start - previous_end)
                    .filter(|gap| gap.is_finite());
                if gpu_end > gpu_start {
                    gpu_last_end[slot] = gpu_end;
                }
                (commit_to_start, gap)
            } else {
                (None, None)
            };
            let result = check_command_status(command, status).map(|()| {
                let gpu_seconds = gpu_end - gpu_start;
                MetalTimelineCompletion {
                    queue: entry.queue,
                    value: entry.value,
                    gpu_seconds: (gpu_start > 0.0 && gpu_seconds.is_finite() && gpu_seconds > 0.0)
                        .then_some(gpu_seconds),
                    commit_to_gpu_start_seconds: commit_to_gpu_start,
                    gpu_gap_seconds: gpu_gap,
                    host_seconds,
                    wait_seconds: 0.0,
                }
            });
            // Sentinel check: a terminal buffer whose end-of-submission
            // mark did not land flags its (current-generation) queue
            // suspect for a lone probe. The result above is unchanged —
            // the probe only decides queue replacement, never rewrites
            // this submission's own outcome.
            let slot = queue_slot(entry.queue);
            let mark_landed =
                self.sentinels[slot].mark_landed(sentinel_slot_for(entry.value), entry.value);
            if sentinel_suspect(mark_landed) {
                // Applied after the entry loop: `queue_generation` is
                // read there to avoid borrowing `state` twice.
                state
                    .suspect_generations_scratch
                    .push((slot, entry.generation));
                // A terminal buffer whose mark did not land may also
                // have lost its encoded fence signal (the faulted
                // buffer never reached encodeSignalEvent): release
                // fence waiters by CPU-signaling the chain to this
                // value below. The submission's own result above
                // stays an explicit error for its collector.
                state
                    .suspect_signals_scratch
                    .push((entry.queue, entry.value));
            } else if result.is_err() {
                // The mark landed but the buffer still failed: it may
                // have died after the mark copy and before the encoded
                // fence signal, which no sentinel can rule out (the
                // signal is encoded after the mark). Owe the value on
                // the CPU as well; `cpu_signal` is monotonic, so a value
                // the GPU did signal makes this a no-op, while a lost
                // one would otherwise park every later wait on this
                // queue forever.
                state
                    .suspect_signals_scratch
                    .push((entry.queue, entry.value));
            }
            entry.pending = false;
            entry.command = None;
            entry.result = Some(result);
            state.retire_converted.push(id);
            if entry.abandoned {
                state.retire_remove.push(id);
            }
        }
        state.gpu_last_end_seconds = gpu_last_end;
        // Index loops over Copy elements: no borrow of the scratch
        // fields is held while the other fields are mutated.
        for index in 0..state.retire_converted.len() {
            let id = state.retire_converted[index];
            state.pending_ids.remove(&id);
        }
        for index in 0..state.retire_remove.len() {
            let id = state.retire_remove[index];
            state.entries.remove(&id);
        }
        for index in 0..state.suspect_generations_scratch.len() {
            let (slot, generation) = state.suspect_generations_scratch[index];
            if generation == state.queue_generation[slot] {
                state.sentinel_suspect[slot] = true;
            }
        }
        order_owed_signals(&mut state.suspect_signals_scratch);
        for index in 0..state.suspect_signals_scratch.len() {
            let (queue, value) = state.suspect_signals_scratch[index];
            let _ = state
                .chain_mut(queue)
                .cpu_signal(value, || self.device.newSharedEvent());
        }
    }

    fn queue_clone(
        &self,
        queue: MetalTimelineQueue,
    ) -> Retained<ProtocolObject<dyn MTLCommandQueue>> {
        self.queues.lock().unwrap_or_else(PoisonError::into_inner)[queue_slot(queue)].clone()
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

    /// Current generation of `queue` (the original queue is 0). A
    /// presenter that caches the generation it built its swapchain
    /// against rebuilds when this changes; replacements are also
    /// drained explicitly via [`Self::take_queue_replacements`].
    pub fn queue_generation(&self, queue: MetalTimelineQueue) -> u64 {
        self.state().queue_generation[queue_slot(queue)]
    }

    /// Drain queue replacements recorded since the last call, in the
    /// order they happened. Empty when every queue is on the
    /// generation the caller already built against.
    pub fn take_queue_replacements(&self) -> Vec<MetalTimelineReplacement> {
        std::mem::take(&mut self.state().replacements_pending)
    }

    /// Run lone sentinel probes for every queue currently flagged
    /// suspect (a terminal submission missed its mark) and return the
    /// replacements made. Waits/collects and submissions run this
    /// automatically; presenters that only poll [`Self::completed_value`]
    /// get the same recovery there. On the healthy path this is one
    /// state-lock check.
    pub fn check_suspect_queues(&self) -> Vec<MetalTimelineReplacement> {
        self.run_suspect_probes()
    }

    /// Probe every suspect queue once and replace the dead ones.
    /// Suspects are claimed under the state lock (`probing` flag) so
    /// concurrent collectors probe a queue at most once; the probe
    /// itself runs outside the state lock under that queue's order
    /// lock. Lock order is order → state → queues throughout.
    fn run_suspect_probes(&self) -> Vec<MetalTimelineReplacement> {
        let claimed: Vec<(MetalTimelineQueue, u64)> = {
            let mut state = self.state();
            let mut claimed = Vec::new();
            for queue in MetalTimelineQueue::ALL {
                let slot = queue_slot(queue);
                if state.sentinel_suspect[slot] && !state.probing[slot] {
                    state.probing[slot] = true;
                    claimed.push((queue, state.queue_generation[slot]));
                }
            }
            claimed
        };
        let mut replacements = Vec::new();
        for (queue, generation) in claimed {
            let slot = queue_slot(queue);
            match self.probe_queue(queue, generation) {
                SentinelProbeOutcome::Alive => {
                    let mut state = self.state();
                    if state.queue_generation[slot] == generation {
                        state.probing[slot] = false;
                        state.sentinel_suspect[slot] = false;
                    }
                }
                SentinelProbeOutcome::Unknown => {
                    let mut state = self.state();
                    if state.queue_generation[slot] == generation {
                        // Stay suspect: a later wait/submit retries.
                        state.probing[slot] = false;
                    }
                }
                SentinelProbeOutcome::Dead => match self.replace_queue(queue, generation) {
                    Some(replacement) => replacements.push(replacement),
                    None => {
                        let mut state = self.state();
                        if state.queue_generation[slot] == generation {
                            state.probing[slot] = false;
                        }
                    }
                },
            }
        }
        replacements
    }

    /// Encode and commit one lone sentinel blit on `queue`'s current
    /// queue object and wait (bounded) for its mark. Runs under the
    /// queue order lock so no submission can commit to the old queue
    /// between the generation check and the probe commit; the poll
    /// itself waits only on the probe buffer and read-back memory.
    fn probe_queue(&self, queue: MetalTimelineQueue, generation: u64) -> SentinelProbeOutcome {
        let slot = queue_slot(queue);
        let _order = self
            .order_lock(queue)
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        {
            let state = self.state();
            if state.queue_generation[slot] != generation || !state.sentinel_suspect[slot] {
                // Another collector already resolved this generation.
                return SentinelProbeOutcome::Alive;
            }
        }
        let sentinel = &self.sentinels[slot];
        let mark = 0x5EED_5EED_0000_0000 | self.probe_counter.fetch_add(1, Ordering::Relaxed);
        sentinel.write_source(SENTINEL_PROBE_SLOT, mark);
        sentinel.write_readback(SENTINEL_PROBE_SLOT, 0);
        let queue_object = self.queue_clone(queue);
        let Some(command) = queue_object.commandBuffer() else {
            return SentinelProbeOutcome::Unknown;
        };
        let Some(blit) = command.blitCommandEncoder() else {
            return SentinelProbeOutcome::Unknown;
        };
        // SAFETY: probe slot is inside the sentinel ring allocation;
        // the copy is exactly one word in both buffers, and no other
        // writer touches the probe slot (probes are serialized by the
        // queue order lock and claimed once per generation).
        unsafe {
            blit.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                &sentinel.source,
                SENTINEL_PROBE_SLOT * size_of::<u64>(),
                &sentinel.readback,
                SENTINEL_PROBE_SLOT * size_of::<u64>(),
                size_of::<u64>(),
            );
        }
        blit.endEncoding();
        // Wake-up for an alive probe: signal a fresh shared event
        // after the blit (same encode order as submissions), so the
        // poll below returns the moment the mark lands instead of at
        // the next sleep slice. The loop's mark/status/timeout checks
        // are unchanged — a signaled event can only follow a landed
        // blit, and a terminal-without-mark probe still exits via the
        // status check within one slice. Allocation failure falls
        // back to the sleep poll.
        let wake_event = self.device.newSharedEvent();
        if let Some(event) = &wake_event {
            command.encodeSignalEvent_value(event.as_ref(), 1);
        }
        command.commit();
        let started = Instant::now();
        loop {
            if sentinel.mark_landed(SENTINEL_PROBE_SLOT, mark) {
                return SentinelProbeOutcome::Alive;
            }
            let status = command.status();
            if is_terminal(status) {
                // Terminal without the mark: the probe buffer itself
                // was the only work, so the queue executed nothing (or
                // errored executing it).
                return sentinel_probe_outcome(
                    false,
                    status == MTLCommandBufferStatus::Error
                        || status == MTLCommandBufferStatus::Completed,
                    false,
                );
            }
            let remaining = SENTINEL_PROBE_TIMEOUT.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return sentinel_probe_outcome(false, false, true);
            }
            match &wake_event {
                Some(event) => {
                    event.waitUntilSignaledValue_timeoutMS(
                        1,
                        event_wait_slice_ms(remaining, SENTINEL_POLL_MS),
                    );
                }
                None => std::thread::sleep(Duration::from_millis(SENTINEL_POLL_MS).min(remaining)),
            }
        }
    }

    /// Replace `queue`'s generation-`generation` queue object with a
    /// fresh one, fail its still-pending submissions explicitly, and
    /// record the replacement for the presenter. Returns `None` when
    /// the generation already changed (another collector replaced it
    /// first). The fresh queue is allocated before the state lock so
    /// the lock is held only to swap references and fail entries.
    fn replace_queue(
        &self,
        queue: MetalTimelineQueue,
        generation: u64,
    ) -> Option<MetalTimelineReplacement> {
        let slot = queue_slot(queue);
        let created = autoreleasepool(|_| {
            let created = self.device.newCommandQueue()?;
            created.setLabel(Some(&NSString::from_str(queue.label())));
            Some(created)
        })?;
        let new_generation = generation.checked_add(1)?;
        let mut state = self.state();
        if state.queue_generation[slot] != generation {
            return None;
        }
        {
            let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
            queues[slot] = created;
        }
        state.queue_generation[slot] = new_generation;
        state.generation_first_value[slot] = state.next_values[slot].saturating_add(1);
        state.sentinel_suspect[slot] = false;
        state.probing[slot] = false;
        let replacement = MetalTimelineReplacement {
            queue,
            generation: new_generation,
        };
        state.replacements_pending.push(replacement);
        // Guest fence waits registered values on this queue's chain
        // for submissions that will now never execute: failing the
        // entries alone leaves those waits parked forever (the
        // shared events they poll are only signaled by the dead
        // queue's command buffers). CPU-signal the chain to the
        // highest failed value so fence-event polls release their
        // waiters; the submissions themselves still fail explicitly
        // to their collectors below.
        let max_failed = state
            .entries
            .values()
            .filter(|e| e.queue == queue && e.generation == generation && e.pending)
            .map(|e| e.value)
            .max();
        if let Some(value) = max_failed {
            let _ = state
                .chain_mut(queue)
                .cpu_signal(value, || self.device.newSharedEvent());
        }
        let failed_ids = fail_pending_generation(&mut state.entries, queue, generation, || {
            MetalError::new(
                "timeline queue replaced",
                format!(
                    "{queue:?} queue generation {generation} stopped executing work \
                     (sentinel probe landed no mark); failing this submission instead \
                     of waiting forever"
                ),
            )
        });
        for id in failed_ids {
            state.pending_ids.remove(&id);
        }
        drop(state);
        eprintln!(
            "[timeline] {queue:?} queue generation {generation} ended (sentinel probe \
             landed no mark); replaced with generation {new_generation} — presenter \
             should rebuild its swapchain"
        );
        Some(replacement)
    }
}

/// Orders owed CPU chain signals by ascending value (queue slot breaks
/// ties) and drops exact duplicates. Each queue's epoch chain is
/// monotonic, so paying in this order only ever advances it; paying a
/// later value first would make the earlier signal a no-op for the
/// event while leaving its carry waiters to a separate pass.
fn order_owed_signals(signals: &mut Vec<(MetalTimelineQueue, u64)>) {
    signals.sort_unstable_by_key(|&(queue, value)| (value, queue_slot(queue)));
    signals.dedup();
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
            state: Arc::clone(&self.scheduler.state),
            id: self.id,
            queue: self.queue,
            value: self.value,
            released: Cell::new(false),
        };
        // The entry now belongs to the ticket, so dropping must not abandon.
        std::mem::forget(self);
        ticket
    }
}

/// A submission detached from its borrow of the scheduler.
#[must_use]
pub struct MetalTimelineTicket {
    scheduler: u64,
    /// Shared scheduler state, kept alive by the ticket so `drop` can
    /// release the entry even after the `MetalTimeline` itself is gone.
    state: Arc<Mutex<TimelineState>>,
    id: u64,
    queue: MetalTimelineQueue,
    value: u64,
    /// Set once the entry was released (dropped or abandoned) or
    /// collected by a successful [`MetalTimeline::wait_ticket`], so
    /// `drop` never releases twice.
    released: Cell<bool>,
}

impl std::fmt::Debug for MetalTimelineTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetalTimelineTicket")
            .field("scheduler", &self.scheduler)
            .field("id", &self.id)
            .field("queue", &self.queue)
            .field("value", &self.value)
            .finish_non_exhaustive()
    }
}

// SAFETY: the ticket reaches the shared state only under its mutex, and the
// entries it moves are covered by the `Send` impl on `TimelineEntry`; this is
// the same synchronization argument as `MetalTimeline`'s `Send`/`Sync` impls.
// `Cell<bool>` is not `Sync`, but a ticket is never shared across threads.
unsafe impl Send for MetalTimelineTicket {}

impl MetalTimelineTicket {
    /// Release this ticket's entry at most once.
    fn release(&self) {
        if self.released.replace(true) {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        release_entry(&mut state, self.id);
    }
}

impl Drop for MetalTimelineTicket {
    fn drop(&mut self) {
        // A detached ticket dropped without a wait or abandon would
        // otherwise leak its entry (and a pending entry's command buffer).
        self.release();
    }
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
    use std::time::{Duration, Instant};

    use super::{
        DEPENDENCY_POLL_MS, FenceEpochChain, GpuIdleSplit, MAX_TIMELINE_DEPENDENCIES, MetalError,
        MetalTimelineDependency, MetalTimelineQueue, QOS_CLASS_BACKGROUND, QOS_CLASS_DEFAULT,
        QOS_CLASS_UNSPECIFIED, QOS_CLASS_USER_INITIATED, QOS_CLASS_USER_INTERACTIVE,
        QOS_CLASS_UTILITY, SENTINEL_POLL_MS, SENTINEL_PROBE_SLOT, SENTINEL_SLOTS,
        SentinelProbeOutcome, SubmissionCompletion, TimelineEntry, TimelineSharedEvent,
        event_wait_slice_ms, fail_pending_generation, first_not_satisfied,
        hold_dependencies_on_cpu, order_owed_signals, predecessor_wait_needed,
        sentinel_probe_outcome, sentinel_slot_for, sentinel_suspect, split_gpu_idle,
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

    #[test]
    fn sentinel_slots_ring_over_in_flight_window_and_probe_is_separate() {
        // One full in-flight window occupies distinct slots; the next
        // value reuses slot 0 only after that window must have retired.
        let slots: Vec<usize> = (1..=SENTINEL_SLOTS as u64).map(sentinel_slot_for).collect();
        let mut distinct = slots.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(
            distinct.len(),
            SENTINEL_SLOTS,
            "window slots must be distinct"
        );
        assert_eq!(sentinel_slot_for(SENTINEL_SLOTS as u64 + 1), slots[0]);
        assert_eq!(SENTINEL_SLOTS, super::MAX_TIMELINE_IN_FLIGHT);
        assert_eq!(SENTINEL_PROBE_SLOT, SENTINEL_SLOTS);
        assert!(!slots.contains(&SENTINEL_PROBE_SLOT));
    }

    #[test]
    fn sentinel_suspect_and_probe_outcome_table() {
        // Landed mark: never suspect. Missing mark: always suspect —
        // retirement cannot distinguish a faulted buffer from a dead
        // queue, which is exactly what the lone probe decides.
        assert!(!sentinel_suspect(true));
        assert!(sentinel_suspect(false));
        use SentinelProbeOutcome::*;
        // Probe landed: alive, whatever else was observed.
        assert_eq!(sentinel_probe_outcome(true, false, false), Alive);
        assert_eq!(sentinel_probe_outcome(true, true, false), Alive);
        assert_eq!(sentinel_probe_outcome(true, false, true), Alive);
        // Probe terminal without mark, or timed out without mark: dead.
        assert_eq!(sentinel_probe_outcome(false, true, false), Dead);
        assert_eq!(sentinel_probe_outcome(false, false, true), Dead);
        assert_eq!(sentinel_probe_outcome(false, true, true), Dead);
        // Neither landed, terminal, nor timed out is not a verdict.
        assert_eq!(sentinel_probe_outcome(false, false, false), Unknown);
    }

    #[test]
    fn probe_wait_slice_never_requests_a_zero_millisecond_wait() {
        // A sub-millisecond remainder truncates to zero whole milliseconds.
        // A zero-millisecond timed wait cannot block, so the probe would
        // busy-spin while holding the queue order lock; the slice must be
        // floored at one millisecond instead.
        assert_eq!(
            event_wait_slice_ms(Duration::from_micros(1), SENTINEL_POLL_MS),
            1
        );
        assert_eq!(
            event_wait_slice_ms(Duration::from_micros(999), SENTINEL_POLL_MS),
            1
        );
        assert_eq!(
            event_wait_slice_ms(Duration::from_millis(1), SENTINEL_POLL_MS),
            1
        );
        // A zero remainder is only reachable through callers that already
        // returned on it, but it still never yields a no-block wait.
        assert_eq!(event_wait_slice_ms(Duration::ZERO, SENTINEL_POLL_MS), 1);
    }

    #[test]
    fn probe_wait_slice_keeps_whole_milliseconds_up_to_the_cap() {
        assert_eq!(
            event_wait_slice_ms(Duration::from_millis(3), SENTINEL_POLL_MS),
            3
        );
        // Boundary included: a remainder equal to the cap is not shortened.
        assert_eq!(
            event_wait_slice_ms(Duration::from_millis(SENTINEL_POLL_MS), SENTINEL_POLL_MS),
            SENTINEL_POLL_MS
        );
        // The one-second probe budget never turns into a longer block than
        // the poll slice, so mark/status are always re-checked in time.
        assert_eq!(
            event_wait_slice_ms(
                Duration::from_millis(SENTINEL_POLL_MS + 1),
                SENTINEL_POLL_MS
            ),
            SENTINEL_POLL_MS
        );
        assert_eq!(
            event_wait_slice_ms(Duration::from_secs(1), SENTINEL_POLL_MS),
            SENTINEL_POLL_MS
        );
    }

    #[test]
    fn predecessor_wait_skips_only_the_first_value_of_a_generation() {
        // Generation starting at value 5 (values 1..=4 died with the
        // replaced queue): only value 5 skips its predecessor wait.
        assert!(!predecessor_wait_needed(5, 5));
        assert!(predecessor_wait_needed(6, 5));
        assert!(predecessor_wait_needed(100, 5));
        // Original generation shape: value 1 waits on reserved value 0
        // (already satisfied), later values wait on their predecessor.
        assert!(!predecessor_wait_needed(1, 1));
        assert!(predecessor_wait_needed(2, 1));
        // Simulation of the replacement transition over a fake chain:
        // old generation signalled 4 then died with 5 unlanded; value 5
        // on the new generation signals in place with no wait, and
        // values after it chain normally again.
        let mut chain = fake_chain(0);
        let signals = chain
            .encode_signal(4, || panic!("in-place signal must not allocate"))
            .expect("old generation signals 4");
        gpu_land(&signals);
        assert_eq!(chain.completed(), 4);
        assert!(
            !predecessor_wait_needed(5, 5),
            "new generation skips the dead wait"
        );
        let signals = chain
            .encode_signal(5, || panic!("in-place signal must not allocate"))
            .expect("new generation first signal advances in place");
        gpu_land(&signals);
        assert_eq!(chain.completed(), 5);
        assert!(predecessor_wait_needed(6, 5));
        assert!(chain.wait_satisfied(5));
    }

    #[test]
    fn frame_trace_idle_split_classifies_sched_and_starved() {
        // Synthetic timestamps in seconds; no GPU involved.
        // No CPU event wait during the idle interval: nothing was ready to
        // run, so the whole span is CPU-bound (starved).
        let split = split_gpu_idle(0.010, 0.0);
        assert_eq!(split.idle_sched_seconds, 0.0);
        assert!((split.idle_starved_seconds - 0.010).abs() < 1e-12);
        // Work was ready but the CPU spent 4 ms blocked on an event wait:
        // that part is scheduler idle, the rest stays starved.
        let split = split_gpu_idle(0.010, 0.004);
        assert!((split.idle_sched_seconds - 0.004).abs() < 1e-12);
        assert!((split.idle_starved_seconds - 0.006).abs() < 1e-12);
        // The two parts always reconstruct the measured interval.
        assert!((split.idle_sched_seconds + split.idle_starved_seconds - 0.010).abs() < 1e-12);
        // Blocked time longer than the idle window is clamped: the split
        // never exceeds the interval.
        let split = split_gpu_idle(0.005, 0.020);
        assert!((split.idle_sched_seconds - 0.005).abs() < 1e-12);
        assert_eq!(split.idle_starved_seconds, 0.0);
        // Degenerate intervals classify as no idle at all.
        assert_eq!(split_gpu_idle(0.0, 0.001), GpuIdleSplit::default());
        assert_eq!(split_gpu_idle(-1.0, 0.001), GpuIdleSplit::default());
        assert_eq!(split_gpu_idle(f64::NAN, 0.001), GpuIdleSplit::default());
        // A non-finite blocked duration is ignored rather than poisoning
        // the split.
        let split = split_gpu_idle(0.008, f64::NAN);
        assert!((split.idle_starved_seconds - 0.008).abs() < 1e-12);
        assert_eq!(split.idle_sched_seconds, 0.0);
    }

    fn test_entry(
        queue: MetalTimelineQueue,
        value: u64,
        generation: u64,
        pending: bool,
        abandoned: bool,
    ) -> TimelineEntry {
        TimelineEntry {
            command: None,
            completion: Arc::new(SubmissionCompletion::new()),
            result: None,
            queue,
            value,
            generation,
            submitted_at: std::time::Instant::now(),
            committed_host_seconds: 0.0,
            cpu_wait_seconds: 0.0,
            encode_seconds: 0.0,
            commit_seconds: 0.0,
            pending,
            abandoned,
        }
    }

    #[test]
    fn queue_replacement_fails_only_pending_entries_of_the_dead_generation() {
        // No Metal device: entries here carry no command buffers; the
        // generation-failure transition is pure entry-map state.
        let mut entries: std::collections::BTreeMap<u64, TimelineEntry> =
            std::collections::BTreeMap::new();
        entries.insert(1, test_entry(MetalTimelineQueue::Render, 7, 0, true, false));
        entries.insert(2, test_entry(MetalTimelineQueue::Render, 8, 0, true, true));
        entries.insert(3, test_entry(MetalTimelineQueue::Render, 9, 1, true, false));
        entries.insert(
            4,
            test_entry(MetalTimelineQueue::Compute, 3, 0, true, false),
        );
        // Entry 5 already retired on the dead generation: untouched.
        let mut retired = test_entry(MetalTimelineQueue::Render, 6, 0, false, false);
        retired.result = Some(Err(MetalError::new("waitUntilCompleted", "gpu fault")));
        entries.insert(5, retired);

        fail_pending_generation(&mut entries, MetalTimelineQueue::Render, 0, || {
            MetalError::new("timeline queue replaced", "dead generation")
        });

        // Pending dead-generation entries fail explicitly...
        let failed = entries.get(&1).expect("collected entry retained");
        assert!(!failed.pending);
        assert_eq!(
            failed
                .result
                .as_ref()
                .expect("result set")
                .as_ref()
                .expect_err("failed")
                .operation,
            "timeline queue replaced"
        );
        // ...the abandoned one is removed (retire-path cleanup)...
        assert!(!entries.contains_key(&2));
        // ...other generations and queues stay pending...
        assert!(entries[&3].pending && entries[&3].result.is_none());
        assert!(entries[&4].pending && entries[&4].result.is_none());
        // ...and the already-retired entry keeps its original error.
        assert_eq!(
            entries[&5]
                .result
                .as_ref()
                .expect("result kept")
                .as_ref()
                .expect_err("original error kept")
                .operation,
            "waitUntilCompleted"
        );
    }

    #[test]
    fn owed_signals_are_paid_in_ascending_value_order_and_deduped() {
        let mut signals = vec![
            (MetalTimelineQueue::Render, 5),
            (MetalTimelineQueue::Compute, 3),
            (MetalTimelineQueue::Render, 5),
            (MetalTimelineQueue::Copy, 9),
            (MetalTimelineQueue::Compute, 1),
        ];
        order_owed_signals(&mut signals);
        assert_eq!(
            signals,
            vec![
                (MetalTimelineQueue::Compute, 1),
                (MetalTimelineQueue::Compute, 3),
                (MetalTimelineQueue::Render, 5),
                (MetalTimelineQueue::Copy, 9),
            ]
        );
    }

    #[test]
    fn submission_completion_wakes_a_parked_waiter_on_mark() {
        // OS threading only, no Metal: a collector parked on the latch
        // must be released by the completed handler's mark, not by its
        // timeout. The 30 s timeout makes a timeout-driven return
        // impossible inside the test's 5 s bound.
        let completion = Arc::new(SubmissionCompletion::new());
        let waiter_completion = Arc::clone(&completion);
        let waiter = std::thread::spawn(move || {
            let started = Instant::now();
            let completed = waiter_completion.wait_timeout(Duration::from_secs(30));
            (completed, started.elapsed())
        });
        std::thread::sleep(Duration::from_millis(20));
        completion.mark_completed();
        let (completed, elapsed) = waiter.join().expect("waiter thread");
        assert!(completed, "waiter was not released by the mark");
        assert!(
            elapsed < Duration::from_secs(5),
            "waiter returned via timeout instead of the mark: {elapsed:?}"
        );
    }

    #[test]
    fn submission_completion_timeout_is_bounded_and_an_early_mark_is_observed() {
        let completion = SubmissionCompletion::new();
        let started = Instant::now();
        assert!(!completion.wait_timeout(Duration::from_millis(20)));
        assert!(started.elapsed() >= Duration::from_millis(20));
        // A mark that lands before the next wait is never lost: the
        // collector does not need to re-check the fence event first.
        completion.mark_completed();
        let started = Instant::now();
        assert!(completion.wait_timeout(Duration::from_secs(30)));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn dropped_detached_ticket_releases_its_entry_exactly_once() {
        let gpu = crate::compute::NativeCompute::new().expect("native Metal device");
        let timeline = gpu.new_timeline_scheduler().expect("timeline scheduler");
        let queue = MetalTimelineQueue::Compute;
        let baseline = timeline.tracked();

        // Dropping a detached ticket releases its entry: an incomplete one is
        // abandoned and removed by retirement once the command buffer ends.
        let ticket = timeline
            .submit(queue, &[], |_| Ok(()))
            .expect("submit")
            .detach();
        assert_eq!(timeline.tracked(), baseline + 1);
        drop(ticket);
        let deadline = Instant::now() + Duration::from_secs(5);
        while timeline.tracked() > baseline {
            assert!(
                Instant::now() < deadline,
                "abandoned ticket entry was never retired"
            );
            let _ = timeline.completed_value(queue);
            std::thread::sleep(Duration::from_millis(1));
        }

        // A waited ticket already had its entry removed by `collect`:
        // dropping it must not release (or remove) anything a second time.
        let ticket = timeline
            .submit(queue, &[], |_| Ok(()))
            .expect("submit")
            .detach();
        let completion = timeline
            .wait_ticket(&ticket, Duration::from_secs(5))
            .expect("wait ticket");
        assert!(completion.is_some(), "empty command buffer completes");
        assert_eq!(timeline.tracked(), baseline);
        drop(ticket);
        assert_eq!(timeline.tracked(), baseline);
    }
}
