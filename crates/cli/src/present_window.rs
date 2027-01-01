// SPDX-License-Identifier: GPL-3.0-or-later

//! Live native macOS `NSWindow` + `CAMetalLayer` presentation loop for `xenora run --present-window`.

use std::error::Error;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use xenora::hosted_graphics::{
    PresentSlotGuard, PresentationConfig, WindowFrameObserver, WindowTextureFrameObserver,
};

use crate::runner::controller_input::{KeyEdge, SharedState};

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use std::cell::{Cell, RefCell};
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use std::rc::Rc;
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use std::sync::{Condvar, Mutex};

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use objc2::rc::{Allocated, Retained};
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly};
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSWindow, NSWindowOcclusionState};
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use objc2_foundation::{NSObject, NSObjectProtocol};
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use objc2_quartz_core::{CAMetalDisplayLink, CAMetalDisplayLinkDelegate, CAMetalDisplayLinkUpdate};
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
use xenora_metal::{MetalPresenter, UpscaleFilter};

/// Apple `QOS_CLASS_USER_INITIATED` raw value (`<sys/qos.h>` in the macOS
/// SDK: `USER_INTERACTIVE=0x21`, `USER_INITIATED=0x19`, `DEFAULT=0x15`,
/// `UTILITY=0x11`, `BACKGROUND=0x09`); passed to
/// `pthread_set_qos_class_self_np` as a `u32` so no libc QoS binding is
/// needed. The guest window worker produces frames against a ~33 ms
/// deadline, so it uses user-initiated rather than user-interactive.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
const QOS_CLASS_USER_INITIATED: u32 = 0x19;

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
unsafe extern "C" {
    // Available since macOS 10.10; `qos_class_t` is an unsigned int.
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    // QuartzCore's media-time clock (the timebase `targetTimestamp()` is
    // expressed in). objc2-quartz-core gates its typed wrapper behind
    // the `CABase` feature, which this crate does not enable, so bind
    // the C symbol directly (QuartzCore is already linked for
    // CAMetalLayer/CAMetalDisplayLink).
    fn CACurrentMediaTime() -> f64;
}

/// `CACurrentMediaTime()` wrapper; see the extern declaration above.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn ca_current_media_time() -> f64 {
    // SAFETY: CACurrentMediaTime is a pure clock read in QuartzCore.
    unsafe { CACurrentMediaTime() }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
static GUEST_WORKER_QOS_DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
/// PHOENIX_V85 research probe: `XENORA_IGNORE_OCCLUSION=1` presents guest
/// frames even when AppKit reports the window not visible. Off by default;
/// the occlusion log below reports the raw state either way.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
static OCCLUSION_IGNORED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn guest_worker_qos_disabled() -> bool {
    *GUEST_WORKER_QOS_DISABLED
        .get_or_init(|| std::env::var("XENORA_HOST_QOS").is_ok_and(|value| value == "0"))
}

/// Set the calling thread's QoS to user-initiated as the first statement of
/// the guest window worker closure. On macOS ARM64 this calls
/// `pthread_set_qos_class_self_np`; it never pins the thread and sets no
/// affinity. `XENORA_HOST_QOS=0` (read once) opts out, mirroring the loader
/// host-thread helper in `crates/loader/src/tasks.rs`.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn apply_guest_worker_qos() {
    if guest_worker_qos_disabled() {
        return;
    }
    // SAFETY: the symbol is in libSystem on macOS 10.10+ and takes the
    // calling thread's QoS class plus a relative priority of 0.
    let _ = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED, 0) };
}

/// One queued guest frame: either the legacy CPU byte packet (one
/// buffer-recycling copy in the observer, made outside the mailbox
/// lock, then a `replaceRegion` upload in the presenter) or a GPU
/// texture packet (the producer's retained texture, zero CPU copies;
/// the presenter samples/blits it in place). Both variants share the
/// depth-2 queue below, so the superseded-accounting is
/// identical either way. Module-level (not function-local) so the
/// `CAMetalDisplayLink` delegate below can drain the same mailbox.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
enum FramePacket {
    Pixels {
        pixels: Vec<u8>,
        width: usize,
        height: usize,
        sequence: u64,
    },
    Texture {
        texture: xenora_metal::presentation::TextureFrame,
        width: usize,
        height: usize,
        sequence: u64,
        /// Ring slot this texture came from; orders this present behind the
        /// resolve and records the present completion before slot reuse.
        /// Taken by the presenter before encoding.
        slot: Option<PresentSlotGuard>,
    },
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl FramePacket {
    fn width(&self) -> usize {
        match self {
            Self::Pixels { width, .. } | Self::Texture { width, .. } => *width,
        }
    }
    fn height(&self) -> usize {
        match self {
            Self::Pixels { height, .. } | Self::Texture { height, .. } => *height,
        }
    }
    fn sequence(&self) -> u64 {
        match self {
            Self::Pixels { sequence, .. } | Self::Texture { sequence, .. } => *sequence,
        }
    }
    /// Consume the packet, returning its pixel buffer for capacity
    /// recycling when it carries one; texture packets return `None`.
    /// The caller stashes the buffer in the mailbox spare slot so the
    /// next pixel packet reuses its capacity instead of allocating a
    /// fresh full-frame `Vec` (an 8.3 MB allocation/free per frame at
    /// 1440p, plus the associated page faults).
    fn into_pixel_buffer(self) -> Option<Vec<u8>> {
        match self {
            Self::Pixels { pixels, .. } => Some(pixels),
            Self::Texture { .. } => None,
        }
    }
    /// Take the ring-slot guard out of a texture packet so the presenter can
    /// order its queue and record completion around the present.
    fn take_slot(&mut self) -> Option<PresentSlotGuard> {
        match self {
            Self::Texture { slot, .. } => slot.take(),
            Self::Pixels { .. } => None,
        }
    }
}

/// Bounded mailbox state: a small FIFO queue holding at most
/// [`MAILBOX_QUEUE_CAPACITY`] queued packets (burst slack for
/// producer jitter; the display-link drain still presents at most
/// one packet per tick, so a burst drains over successive ticks
/// instead of superseding). The presenter (window loop, or the
/// display-link delegate callback when display-link pacing is active)
/// drains the NEWEST queued packet per tick/iteration via
/// [`drain_newest_packet`], folds any `superseded` count into its
/// dropped total at that moment, and retains the older slack packet
/// for the next drain. A supersession is counted only when a guest
/// push finds the queue full: the oldest packet is then dropped and
/// counted here (`superseded`), so presented + dropped == frames
/// sent still holds at the summary. Trade-off of newest-first
/// drains: if a later tick finds only the retained slack packet, it
/// presents that slightly older frame rather than presenting
/// nothing; adjacent frames can therefore swap order under burst
/// production, which is preferable to a dropped-frame hitch at a
/// steady tick rate.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
struct MailboxState {
    queue: std::collections::VecDeque<FramePacket>,
    superseded: u64,
    /// Recycled pixel-buffer capacity handed between the presenter
    /// (which returns the drained packet's buffer) and the pixel
    /// observer (which fills it for the next packet). Empty until the
    /// first pixel packet is presented or superseded; thereafter it
    /// retains the largest frame's capacity for the loop's lifetime,
    /// the same retention class as the presenter's source-texture ring.
    spare_pixel_buffer: Vec<u8>,
}

/// Shared mailbox handle: `(state, condvar)` as used by the guest
/// observers, the legacy loop, and the display-link delegate.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
type Mailbox = Arc<(Mutex<MailboxState>, Condvar)>;

/// Stash a just-consumed pixel buffer as the spare, unless a spare is
/// already stocked (a concurrent presenter return won the race while
/// this packet was in flight); the displaced buffer is then dropped.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn stash_spare_pixel_buffer(state: &mut MailboxState, buffer: Vec<u8>) {
    if state.spare_pixel_buffer.capacity() == 0 {
        state.spare_pixel_buffer = buffer;
    }
}

/// Maximum queued packets in the mailbox: burst slack for producer
/// jitter (the guest produces in clusters between display-link
/// ticks). A push beyond this drops the oldest queued packet (see
/// [`queue_packet`]). Raised 2 -> 6 after burst-supersession audits
/// showed ~73% of guest packets discarded while pacing gates never
/// deferred; drains still take exactly one packet per tick.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
const MAILBOX_QUEUE_CAPACITY: usize = 6;

/// Queue one guest packet (brief mailbox-lock hold by the caller).
/// When the queue is already full, the oldest packet is dropped,
/// counted in `superseded`, and returned so the caller can recycle
/// its pixel buffer outside the lock; otherwise nothing is dropped
/// and `None` is returned. This is the ONLY supersession site.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn queue_packet(state: &mut MailboxState, packet: FramePacket) -> Option<FramePacket> {
    state.queue.push_back(packet);
    if state.queue.len() > MAILBOX_QUEUE_CAPACITY {
        state.superseded += 1;
        state.queue.pop_front()
    } else {
        None
    }
}

/// Drain the newest queued packet for this tick/iteration, folding
/// the accumulated `superseded` count out for the caller to add to
/// its dropped total. The older slack packet (if any) stays queued
/// for the next drain. The single drain helper shared by the legacy
/// window loop and the display-link delegate.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn drain_newest_packet(state: &mut MailboxState) -> (Option<FramePacket>, u64) {
    let superseded = std::mem::take(&mut state.superseded);
    (state.queue.pop_back(), superseded)
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn mailbox_has_packet(state: &MailboxState) -> bool {
    !state.queue.is_empty()
}

/// Commit a wait for `event == value` on the presenter's queue. The next
/// command buffer committed to that queue (the presenting one) then cannot
/// start before the resolve that signals the value completed. Returns an
/// error instead of presenting unordered when the command buffer cannot be
/// created.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn encode_queue_wait(
    gpu: &xenora_metal::NativeCompute,
    event: &objc2::runtime::ProtocolObject<dyn objc2_metal::MTLSharedEvent>,
    value: u64,
) -> Result<(), String> {
    use objc2_metal::{MTLCommandBuffer as _, MTLCommandQueue as _};
    let command = gpu
        .queue()
        .commandBuffer()
        .ok_or("presenter queue command buffer unavailable for resolve wait")?;
    command.encodeWaitForEvent_value(event.as_ref(), value);
    command.commit();
    Ok(())
}

/// Commit a signal of `event == value` on the presenter's queue after the
/// presenting command buffer. It runs when that present completes, so the
/// resolve ring can observe final-consumer completion without a CPU wait.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn encode_queue_signal(
    gpu: &xenora_metal::NativeCompute,
    event: &objc2::runtime::ProtocolObject<dyn objc2_metal::MTLSharedEvent>,
    value: u64,
) -> Result<(), String> {
    use objc2_metal::{MTLCommandBuffer as _, MTLCommandQueue as _};
    let command = gpu
        .queue()
        .commandBuffer()
        .ok_or("presenter queue command buffer unavailable for present completion signal")?;
    command.encodeSignalEvent_value(event.as_ref(), value);
    command.commit();
    Ok(())
}

/// Queues the present-completion signal when it drops, i.e. after the
/// presenting command buffer was committed (or after the attempt failed). A
/// signal with no present behind it is harmless: it still runs in queue order
/// and only releases the ring slot.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
struct QueuedPresentCompletion {
    slot: Option<PresentSlotGuard>,
    gpu: Arc<xenora_metal::NativeCompute>,
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl Drop for QueuedPresentCompletion {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            let (event, value) = slot.present_completion();
            if let Err(error) = encode_queue_signal(&self.gpu, &event, value) {
                eprintln!(
                    "[present] completion signal could not be queued: {error} (ring slot stays busy)"
                );
            }
        }
    }
}

/// Sequence of the newest queued packet without draining it (`None`
/// when the queue is empty). The display-link retire gate peeks with
/// this so a deferred packet stays queued untouched: ordering and
/// superseded accounting are exactly as if the tick had not run.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn peek_newest_sequence(state: &MailboxState) -> Option<u64> {
    state.queue.back().map(|packet| packet.sequence())
}

/// Stale-replacement for the retire-gate stale transition: remove the
/// older slack packet queued BEHIND the newest packet, but only when
/// the newest packet is still `sequence` (the packet a peek observed
/// earlier in this tick). The newest packet itself is never removed
/// here -- it stays queued for a later tick to retry once the GPU
/// retirement completes, or for a newer guest push to supersede it
/// through [`queue_packet`]; GPU lag must not turn into a dropped
/// freshest frame. The slack packet behind it could only ever be
/// presented after that newest packet (out of order, and by then at
/// least the defer threshold old), so the caller discards it and
/// counts it as `dropped_stale` (a portion of its dropped total).
/// A sequence mismatch (a newer push landed between peek and here)
/// removes nothing and leaves `superseded` untouched; the next tick
/// peeks the newer packet with a fresh defer count. Only the oldest
/// slack packet is removed per stale transition; `pop_front` is
/// O(1) with no allocation.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn drain_stale_slack_if_newest_sequence(
    state: &mut MailboxState,
    sequence: u64,
) -> Option<FramePacket> {
    if peek_newest_sequence(state) != Some(sequence) || state.queue.len() <= 1 {
        return None;
    }
    state.queue.pop_front()
}

/// Packet kind of one successful present, mirroring the seam route
/// (`PresentRoute` in `runner_graphics`) and the delegate's existing
/// `texture_presented_count` split: `Pixels` packets encode via
/// `present_rgba8_with_drawable` / `encode_present_rgba8_scaled`,
/// `Texture` packets via `present_texture_with_drawable` /
/// `encode_present_texture`. Both kinds increment the bucket total;
/// the split exists so a run log proves the route mix in-band
/// instead of requiring seam sampling to tell them apart.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentedKind {
    Pixels,
    Texture,
}

/// One closed one-second presentation-telemetry bucket: how many
/// frames were presented (plain `presentDrawable:` issued on the
/// success path) inside the window, and the largest gap between
/// consecutive presents attributed to it. A bucket with
/// `presented == 0` is emitted too, so a stall shows up as an empty
/// bucket instead of silence in a long run's log.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
struct FpsBucket {
    index: u64,
    presented: u64,
    /// Portion of `presented` delivered as Pixels packets; always
    /// `presented == presented_pixels + presented_texture`.
    presented_pixels: u64,
    /// Portion of `presented` delivered as Texture packets.
    presented_texture: u64,
    /// Frames dropped (superseded at a full mailbox, encode/acquire
    /// refusals, occluded discards) during this bucket, as delta of
    /// the presenter's own dropped total -- never estimated here.
    dropped: u64,
    /// Display-link empty ticks during this bucket; `None` on the
    /// legacy path, which has no such counter (printed as `na`,
    /// never as a fabricated zero).
    empty_ticks: Option<u64>,
    /// Display-link budget-missed ticks during this bucket; `None`
    /// on the legacy path for the same reason as `empty_ticks`.
    budget_missed: Option<u64>,
    /// Display-link ticks deferred by the retire gate during this
    /// bucket (packet queued but not presented); `None` on the
    /// legacy path for the same reason as `empty_ticks`. Reuses the
    /// delegate's existing `retire_deferred_ticks` total.
    retire_deferred: Option<u64>,
    /// Display-link ticks deferred by the admission-side 30 Hz pacing
    /// gate during this bucket (packet queued but not yet eligible
    /// under `XENORA_PRESENT_30HZ_PACING=1`); `None` on the legacy
    /// path, where the presenter's own timed present enforces the cap.
    /// A pacing-deferred tick is never counted as an empty tick.
    pacing_deferred: Option<u64>,
    /// Stale slack packets discarded by the retire gate's
    /// stale-replacement during this bucket (a portion of `dropped`:
    /// each also increments the dropped total); `None` on the legacy
    /// path, which has no retire gate.
    dropped_stale: Option<u64>,
    /// Wall time the display-link callback spent acquiring the
    /// tick's drawable plus inside `present_*_with_drawable`
    /// (acquire + encode + present) for presents attempted during
    /// this bucket, folded from the callback's cumulative sampled
    /// total. `Some(0)` on a
    /// display-link bucket with no present attempt (known zero,
    /// distinct from unknown); `None` on the legacy path, which does
    /// not call that API and is never fabricated as zero.
    present_busy: Option<std::time::Duration>,
    /// Display-link callback ticks in this bucket (delta of the
    /// delegate's `tick_count`); `None` on the legacy path, which has
    /// no display-link ticks.
    ticks: Option<u64>,
    /// Portion of `ticks` that ended in a dropped frame (occluded
    /// ticks and encode/acquire refusals) -- the tick-level
    /// counterpart of `dropped`. One tick can drop more than one frame
    /// (occluded drain, mailbox supersession, stale slack), so
    /// `dropped` may exceed this; the tick conservation uses this
    /// field: see [`Self::tick_residual`].
    dropped_ticks: Option<u64>,
    /// GPU execution-time delta sampled from the presenter's
    /// `PresentationStats` for this bucket: frames retired with valid
    /// GPU timestamps and their summed GPU nanoseconds. `None` when no
    /// presenter snapshot was folded (legacy without telemetry, or a
    /// bucket closed before the first snapshot).
    gpu_frames: Option<u64>,
    gpu_ns: Option<u64>,
    /// On-glass deltas and percentile snapshot from the presenter's
    /// `PresentationStats`: frames the presented handler reported on
    /// glass (and never shown), and the most recent p50/p95/p99
    /// display intervals in nanoseconds. Percentiles are a snapshot of
    /// the presenter's 512-interval window, not a per-bucket delta.
    on_glass_frames: Option<u64>,
    never_presented: Option<u64>,
    present_percentiles_ns: Option<[u64; 3]>,
    max_gap: std::time::Duration,
}

/// Signed residual of the tick-outcome conservation
/// `ticks == presented + empty + retire_deferred + pacing_deferred +
/// dropped_ticks`. Zero means every display-link tick of the bucket was
/// classified exactly once; negative means more frames were dropped than
/// ticks (frame-level drops beyond one per tick), positive means a tick
/// was left unclassified. `i128` so no input combination can overflow.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn tick_residual(
    ticks: u64,
    presented: u64,
    empty: u64,
    retire_deferred: u64,
    pacing_deferred: u64,
    dropped_ticks: u64,
) -> i128 {
    i128::from(ticks)
        - i128::from(presented)
        - i128::from(empty)
        - i128::from(retire_deferred)
        - i128::from(pacing_deferred)
        - i128::from(dropped_ticks)
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl FpsBucket {
    /// Signed residual of the tick conservation for this bucket, or
    /// `None` when the bucket carries no tick counters (legacy path).
    /// Frame-level `dropped` is deliberately not the dropped term: it
    /// also counts frames lost to mailbox supersession, multi-frame
    /// occluded drains and stale slack, which are frame drops, not
    /// ticks.
    fn tick_residual(&self) -> Option<i128> {
        Some(tick_residual(
            self.ticks?,
            self.presented,
            self.empty_ticks.unwrap_or(0),
            self.retire_deferred.unwrap_or(0),
            self.pacing_deferred.unwrap_or(0),
            self.dropped_ticks?,
        ))
    }
}

/// Copyable slice of [`xenora_metal::presentation::PresentationStats`]
/// carrying what the `[fps]` line reports beyond the delegate counters:
/// GPU execution samples and on-glass presentation timing. Folded as
/// deltas (GPU frames/nanoseconds, on-glass frames) plus the latest
/// percentile snapshot; see [`FpsSampler::note_counters`]. Only built
/// when telemetry is enabled and a bucket is due, because `stats()`
/// clones the snapshot and sorts the 512-sample on-glass window.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PresenterSample {
    gpu_frames: u64,
    gpu_ns: u64,
    on_glass_frames: u64,
    never_presented: u64,
    present_p50_ns: u64,
    present_p95_ns: u64,
    present_p99_ns: u64,
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl PresenterSample {
    fn from_stats(stats: &xenora_metal::presentation::PresentationStats) -> Self {
        let [present_p50_ns, present_p95_ns, present_p99_ns] = stats.recent_present_percentiles_ns;
        Self {
            gpu_frames: stats.gpu_sampled_frames,
            gpu_ns: stats.gpu_ns_total,
            on_glass_frames: stats.frames_presented_on_glass,
            never_presented: stats.frames_never_presented,
            present_p50_ns,
            present_p95_ns,
            present_p99_ns,
        }
    }
}

/// Snapshot of presenter counter TOTALS folded into `[fps]` buckets
/// as per-bucket deltas by [`FpsSampler::note_counters`]. Callers
/// pass the counters they actually maintain (delegate: dropped,
/// empty-tick, budget-missed, retire-deferred, pacing-deferred,
/// dropped-stale, present-busy, tick and dropped-tick totals; legacy
/// loop: dropped only, with the delegate-only counters as `None`).
/// `presenter` carries the GPU/on-glass sample when the caller took one
/// at a bucket boundary.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[derive(Clone, Copy, Default)]
struct FpsCounters {
    dropped: u64,
    empty_ticks: Option<u64>,
    budget_missed: Option<u64>,
    retire_deferred: Option<u64>,
    pacing_deferred: Option<u64>,
    dropped_stale: Option<u64>,
    /// Cumulative time inside `present_*_with_drawable` (display-link
    /// callback only); folded as a per-bucket delta like the counts.
    present_busy: Option<std::time::Duration>,
    /// Display-link callback ticks (delegate only; `None` on legacy).
    ticks: Option<u64>,
    /// Ticks that ended in a dropped frame (delegate only).
    dropped_ticks: Option<u64>,
    /// Presenter GPU/on-glass snapshot, taken only when `[fps]`
    /// telemetry is enabled and a bucket is due (see [`PresenterSample`]).
    presenter: Option<PresenterSample>,
}

/// Sampled `[fps]` telemetry for proving sustained present rates over
/// a long run (e.g. 30 fps for ten uninterrupted minutes): fixed
/// one-second buckets anchored at sampler start, each reporting its
/// presented count and maximum inter-present gap.
///
/// Gating (see [`fps_telemetry_enabled`]): when disabled,
/// `record_presented`/`poll` return `None` without touching state and
/// callers do not even sample the clock, so lean runs pay nothing and
/// emit no per-second lines. When enabled the cost is clock reads
/// per present (the present timestamp, plus on the display-link
/// path the `present_*_with_drawable` busy bracketing) plus one
/// line per second.
///
/// Boundary semantics: a present that lands past a bucket boundary
/// closes the elapsed bucket(s) first (the closed bucket is returned
/// for logging) and is then counted in the fresh bucket, so its
/// incoming gap is attributed to the bucket it lands in. Callers
/// drain catch-up buckets with a `while let Some(..) = poll(..)` loop
/// after clock jumps (suspend, breakpoint), emitting one empty bucket
/// per elapsed second instead of skipping them silently.
///
/// `Copy` so the display-link delegate can hold it in a `Cell` and
/// read-modify-write it from the callback the same way it holds the
/// other counters.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[derive(Clone, Copy)]
struct FpsSampler {
    enabled: bool,
    bucket_start: std::time::Instant,
    bucket_index: u64,
    presented: u64,
    presented_pixels: u64,
    presented_texture: u64,
    dropped: u64,
    last_dropped_total: u64,
    empty_ticks: Option<u64>,
    last_empty_total: Option<u64>,
    budget_missed: Option<u64>,
    last_budget_total: Option<u64>,
    retire_deferred: Option<u64>,
    last_retire_total: Option<u64>,
    pacing_deferred: Option<u64>,
    last_pacing_total: Option<u64>,
    dropped_stale: Option<u64>,
    last_dropped_stale_total: Option<u64>,
    present_busy: Option<std::time::Duration>,
    last_present_busy_total: Option<std::time::Duration>,
    ticks: Option<u64>,
    last_ticks_total: Option<u64>,
    dropped_ticks: Option<u64>,
    last_dropped_ticks_total: Option<u64>,
    gpu_frames: Option<u64>,
    gpu_ns: Option<u64>,
    on_glass_frames: Option<u64>,
    never_presented: Option<u64>,
    present_percentiles_ns: Option<[u64; 3]>,
    last_presenter: Option<PresenterSample>,
    max_gap: std::time::Duration,
    last_presented_at: Option<std::time::Instant>,
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl FpsSampler {
    const BUCKET: std::time::Duration = std::time::Duration::from_secs(1);

    fn new(start: std::time::Instant, enabled: bool) -> Self {
        Self {
            enabled,
            bucket_start: start,
            bucket_index: 0,
            presented: 0,
            presented_pixels: 0,
            presented_texture: 0,
            dropped: 0,
            last_dropped_total: 0,
            empty_ticks: None,
            last_empty_total: None,
            budget_missed: None,
            last_budget_total: None,
            retire_deferred: None,
            last_retire_total: None,
            pacing_deferred: None,
            last_pacing_total: None,
            dropped_stale: None,
            last_dropped_stale_total: None,
            present_busy: None,
            last_present_busy_total: None,
            ticks: None,
            last_ticks_total: None,
            dropped_ticks: None,
            last_dropped_ticks_total: None,
            gpu_frames: None,
            gpu_ns: None,
            on_glass_frames: None,
            never_presented: None,
            present_percentiles_ns: None,
            last_presenter: None,
            max_gap: std::time::Duration::ZERO,
            last_presented_at: None,
        }
    }

    fn enabled(&self) -> bool {
        self.enabled
    }

    /// Fold a snapshot of presenter counter totals into the current
    /// bucket as deltas since the previous snapshot. Deltas that
    /// belong to a bucket already closed by a later `poll` in the
    /// same call sequence land in the then-current bucket; callers
    /// note counters before recording/polling so attribution stays
    /// with the second in which the drops were counted. A counter
    /// the caller does not maintain (`None`) stays unknown (`na`).
    fn note_counters(&mut self, counters: FpsCounters) {
        if !self.enabled {
            return;
        }
        self.dropped += counters.dropped.saturating_sub(self.last_dropped_total);
        self.last_dropped_total = counters.dropped;
        if let Some(total) = counters.empty_ticks {
            let previous = self.last_empty_total.unwrap_or(0);
            let bucket = self.empty_ticks.unwrap_or(0);
            self.empty_ticks = Some(bucket + total.saturating_sub(previous));
            self.last_empty_total = Some(total);
        }
        if let Some(total) = counters.budget_missed {
            let previous = self.last_budget_total.unwrap_or(0);
            let bucket = self.budget_missed.unwrap_or(0);
            self.budget_missed = Some(bucket + total.saturating_sub(previous));
            self.last_budget_total = Some(total);
        }
        if let Some(total) = counters.retire_deferred {
            let previous = self.last_retire_total.unwrap_or(0);
            let bucket = self.retire_deferred.unwrap_or(0);
            self.retire_deferred = Some(bucket.saturating_add(total.saturating_sub(previous)));
            self.last_retire_total = Some(total);
        }
        if let Some(total) = counters.pacing_deferred {
            let previous = self.last_pacing_total.unwrap_or(0);
            let bucket = self.pacing_deferred.unwrap_or(0);
            self.pacing_deferred = Some(bucket.saturating_add(total.saturating_sub(previous)));
            self.last_pacing_total = Some(total);
        }
        if let Some(total) = counters.dropped_stale {
            let previous = self.last_dropped_stale_total.unwrap_or(0);
            let bucket = self.dropped_stale.unwrap_or(0);
            self.dropped_stale = Some(bucket.saturating_add(total.saturating_sub(previous)));
            self.last_dropped_stale_total = Some(total);
        }
        if let Some(total) = counters.present_busy {
            let previous = self
                .last_present_busy_total
                .unwrap_or(std::time::Duration::ZERO);
            let bucket = self.present_busy.unwrap_or(std::time::Duration::ZERO);
            self.present_busy = Some(bucket.saturating_add(total.saturating_sub(previous)));
            self.last_present_busy_total = Some(total);
        }
        if let Some(total) = counters.ticks {
            let previous = self.last_ticks_total.unwrap_or(0);
            let bucket = self.ticks.unwrap_or(0);
            self.ticks = Some(bucket.saturating_add(total.saturating_sub(previous)));
            self.last_ticks_total = Some(total);
        }
        if let Some(total) = counters.dropped_ticks {
            let previous = self.last_dropped_ticks_total.unwrap_or(0);
            let bucket = self.dropped_ticks.unwrap_or(0);
            self.dropped_ticks = Some(bucket.saturating_add(total.saturating_sub(previous)));
            self.last_dropped_ticks_total = Some(total);
        }
        if let Some(sample) = counters.presenter {
            let previous = self.last_presenter.unwrap_or_default();
            self.gpu_frames = Some(
                self.gpu_frames
                    .unwrap_or(0)
                    .saturating_add(sample.gpu_frames.saturating_sub(previous.gpu_frames)),
            );
            self.gpu_ns = Some(
                self.gpu_ns
                    .unwrap_or(0)
                    .saturating_add(sample.gpu_ns.saturating_sub(previous.gpu_ns)),
            );
            self.on_glass_frames = Some(
                self.on_glass_frames.unwrap_or(0).saturating_add(
                    sample
                        .on_glass_frames
                        .saturating_sub(previous.on_glass_frames),
                ),
            );
            self.never_presented = Some(
                self.never_presented.unwrap_or(0).saturating_add(
                    sample
                        .never_presented
                        .saturating_sub(previous.never_presented),
                ),
            );
            // Percentiles are a window snapshot, not a delta: the
            // latest sample replaces the previous one.
            self.present_percentiles_ns = Some([
                sample.present_p50_ns,
                sample.present_p95_ns,
                sample.present_p99_ns,
            ]);
            self.last_presenter = Some(sample);
        }
    }

    fn take_bucket(&mut self) -> FpsBucket {
        let bucket = FpsBucket {
            index: self.bucket_index,
            presented: self.presented,
            presented_pixels: self.presented_pixels,
            presented_texture: self.presented_texture,
            dropped: self.dropped,
            empty_ticks: self.empty_ticks,
            budget_missed: self.budget_missed,
            retire_deferred: self.retire_deferred,
            pacing_deferred: self.pacing_deferred,
            dropped_stale: self.dropped_stale,
            present_busy: self.present_busy,
            ticks: self.ticks,
            dropped_ticks: self.dropped_ticks,
            gpu_frames: self.gpu_frames,
            gpu_ns: self.gpu_ns,
            on_glass_frames: self.on_glass_frames,
            never_presented: self.never_presented,
            present_percentiles_ns: self.present_percentiles_ns,
            max_gap: self.max_gap,
        };
        // Every display-link tick must be classified exactly once
        // (presented, empty, retire-deferred, pacing-deferred or
        // dropped). Debug-only: release runs keep logging even if a
        // future path misses a classification, the residual shows in
        // the bucket arithmetic.
        debug_assert!(
            bucket.tick_residual().is_none_or(|residual| residual == 0),
            "display-link tick conservation violated: ticks={:?} presented={} empty={:?} retire_deferred={:?} pacing_deferred={:?} dropped_ticks={:?}",
            bucket.ticks,
            bucket.presented,
            bucket.empty_ticks,
            bucket.retire_deferred,
            bucket.pacing_deferred,
            bucket.dropped_ticks,
        );
        self.bucket_index += 1;
        self.presented = 0;
        self.presented_pixels = 0;
        self.presented_texture = 0;
        self.dropped = 0;
        self.empty_ticks = None;
        self.budget_missed = None;
        self.retire_deferred = None;
        self.pacing_deferred = None;
        self.dropped_stale = None;
        self.present_busy = None;
        self.ticks = None;
        self.dropped_ticks = None;
        self.gpu_frames = None;
        self.gpu_ns = None;
        self.on_glass_frames = None;
        self.never_presented = None;
        self.present_percentiles_ns = None;
        self.max_gap = std::time::Duration::ZERO;
        bucket
    }

    /// Whether the bucket containing `now` has fully elapsed -- the exact
    /// condition [`Self::poll`] closes on. Callers check this before taking
    /// an expensive snapshot (the presenter stats) so it happens at most
    /// once per bucket instead of once per tick. `false` when disabled.
    fn bucket_due(&self, now: std::time::Instant) -> bool {
        self.enabled && now.duration_since(self.bucket_start) >= Self::BUCKET
    }

    /// Record one successful present of `kind` at `now`; returns the
    /// bucket this present closed (logged by the caller), if a
    /// boundary elapsed.
    fn record_presented(
        &mut self,
        now: std::time::Instant,
        kind: PresentedKind,
    ) -> Option<FpsBucket> {
        if !self.enabled {
            return None;
        }
        let closed = self.poll(now);
        if let Some(previous) = self.last_presented_at {
            let gap = now.duration_since(previous);
            if gap > self.max_gap {
                self.max_gap = gap;
            }
        }
        self.last_presented_at = Some(now);
        self.presented += 1;
        match kind {
            PresentedKind::Pixels => self.presented_pixels += 1,
            PresentedKind::Texture => self.presented_texture += 1,
        }
        closed
    }

    /// Close and return the current bucket when its full second has
    /// elapsed, advancing the grid anchor by exactly one bucket (so
    /// repeated polls after a clock jump drain one empty bucket per
    /// elapsed second). At most one bucket per call.
    fn poll(&mut self, now: std::time::Instant) -> Option<FpsBucket> {
        if !self.enabled || now.duration_since(self.bucket_start) < Self::BUCKET {
            return None;
        }
        let bucket = self.take_bucket();
        self.bucket_start += Self::BUCKET;
        Some(bucket)
    }

    /// Close the current (possibly partial) bucket at teardown so a
    /// run shorter than the remaining second still logs its tail.
    fn flush(&mut self) -> FpsBucket {
        self.take_bucket()
    }
}

/// Whether the sampled `[fps]` log line is enabled. Reuses existing
/// gates only, so lean runs stay lean: display-link runs (already
/// verbose: startup range line plus per-600-tick summaries), the
/// controller event trace (`XENORA_EVENT_TRACE=1`), and runs that
/// asked for the Metal HUD (`MTL_HUD_ENABLED` or `XENORA_METAL_HUD`
/// set to anything but `"0"` -- the same values the launcher exports
/// for HUD proof runs; the log line is the host-side counterpart of
/// the on-screen HUD counter). No new environment variable.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn fps_telemetry_enabled(display_link_enabled: bool) -> bool {
    display_link_enabled
        || std::env::var_os("XENORA_EVENT_TRACE").is_some_and(|value| value == "1")
        || metal_hud_env_requested()
}

/// Whether either HUD switch was requested in the environment (the
/// gate only decides whether the `[fps]` config/bucket lines print;
/// the HUD itself is armed by Metal's env read and, for
/// `XENORA_METAL_HUD`, by the layer property set at presenter
/// creation in `xenora-metal`).
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn metal_hud_env_requested() -> bool {
    std::env::var_os("MTL_HUD_ENABLED").is_some_and(|value| value != "0")
        || std::env::var_os("XENORA_METAL_HUD").is_some_and(|value| value != "0")
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn log_fps_bucket(bucket: &FpsBucket, mode: &str, is_final: bool) {
    let optional = |value: Option<u64>| match value {
        Some(value) => value.to_string(),
        None => "na".to_string(),
    };
    let present_busy_ms = match bucket.present_busy {
        Some(busy) => format!("{:.3}", busy.as_secs_f64() * 1000.0),
        None => "na".to_string(),
    };
    let optional_ms = |value: Option<u64>| match value {
        Some(ns) => format!("{:.3}", ns as f64 / 1_000_000.0),
        None => "na".to_string(),
    };
    let gpu_avg_ms = match (bucket.gpu_ns, bucket.gpu_frames) {
        (Some(total), Some(frames)) if frames > 0 => {
            format!("{:.3}", total as f64 / frames as f64 / 1_000_000.0)
        }
        _ => "na".to_string(),
    };
    let present_percentiles_ms = match bucket.present_percentiles_ns {
        Some([p50, p95, p99]) => format!(
            "{:.3}/{:.3}/{:.3}",
            p50 as f64 / 1_000_000.0,
            p95 as f64 / 1_000_000.0,
            p99 as f64 / 1_000_000.0
        ),
        None => "na".to_string(),
    };
    // Append-only suffix (`retire_deferred`, `present_busy_ms`,
    // `pacing_deferred`, `dropped_stale`, then the tick and presenter
    // fields after `mode`): existing fields keep their order and
    // meaning, so earlier positions in the line parse unchanged.
    eprintln!(
        "[fps] {}bucket={} presented={} presented_pixels={} presented_texture={} dropped={} empty_ticks={} budget_missed={} max_gap_ms={:.3} mode={} retire_deferred={} present_busy_ms={} pacing_deferred={} dropped_stale={} ticks={} dropped_ticks={} gpu_frames={} gpu_ms={} gpu_ms_avg={} on_glass={} never_presented={} present_p50_p95_p99_ms={}",
        if is_final { "final " } else { "" },
        bucket.index,
        bucket.presented,
        bucket.presented_pixels,
        bucket.presented_texture,
        bucket.dropped,
        optional(bucket.empty_ticks),
        optional(bucket.budget_missed),
        bucket.max_gap.as_secs_f64() * 1000.0,
        mode,
        optional(bucket.retire_deferred),
        present_busy_ms,
        optional(bucket.pacing_deferred),
        optional(bucket.dropped_stale),
        optional(bucket.ticks),
        optional(bucket.dropped_ticks),
        optional(bucket.gpu_frames),
        optional_ms(bucket.gpu_ns),
        gpu_avg_ms,
        optional(bucket.on_glass_frames),
        optional(bucket.never_presented),
        present_percentiles_ms,
    );
}

/// Record a successful present on a `Cell`-held sampler (the
/// display-link delegate's), logging any bucket this present closed
/// plus catch-up buckets from clock jumps. No-ops entirely -- no
/// clock read, no state copy, no presenter stats -- when telemetry is
/// disabled. `presenter_sample` is called at most once, and only when a
/// bucket boundary is due, because the presenter's `stats()` clones its
/// snapshot and sorts the 512-sample on-glass window.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn fps_note_presented(
    cell: &Cell<FpsSampler>,
    mode: &str,
    counters: FpsCounters,
    kind: PresentedKind,
    presenter_sample: impl FnOnce() -> Option<PresenterSample>,
) {
    if !cell.get().enabled() {
        return;
    }
    let mut sampler = cell.get();
    let now = std::time::Instant::now();
    let presenter = sampler.bucket_due(now).then(presenter_sample).flatten();
    // Record the present BEFORE folding this tick's counters: a present
    // landing past the boundary is attributed to the fresh bucket, and
    // the tick that carried it must land in the same bucket (the tick
    // conservation), not in the bucket it just closed.
    if let Some(bucket) = sampler.record_presented(now, kind) {
        log_fps_bucket(&bucket, mode, false);
    }
    let counters = FpsCounters {
        presenter,
        ..counters
    };
    sampler.note_counters(counters);
    // Catch-up buckets after a >1 s stall: re-fold the same counter
    // snapshot before each poll so every drained bucket reports its
    // (zero-delta) counters as known values instead of `na`. Without
    // the re-fold, `take_bucket` resets the per-bucket fields to
    // `None` and the second drained bucket -- which may hold the
    // present just recorded -- logs `na` counters (observed in
    // w2-nokeys buckets 64/96/106 et al.: `presented=1 ... na`).
    while let Some(bucket) = {
        sampler.note_counters(counters);
        sampler.poll(now)
    } {
        log_fps_bucket(&bucket, mode, false);
    }
    // No re-entrancy between get and set: this runs synchronously in
    // the single-threaded callback with no run-loop pump in between.
    cell.set(sampler);
}

/// Poll a `Cell`-held sampler (the display-link delegate's) so empty
/// buckets are emitted during present stalls, not only on the next
/// successful present. No-ops entirely when telemetry is disabled;
/// `presenter_sample` follows the same at-most-once-per-due-bucket rule
/// as in [`fps_note_presented`].
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn fps_poll(
    cell: &Cell<FpsSampler>,
    mode: &str,
    counters: FpsCounters,
    presenter_sample: impl FnOnce() -> Option<PresenterSample>,
) {
    if !cell.get().enabled() {
        return;
    }
    let mut sampler = cell.get();
    let now = std::time::Instant::now();
    let counters = if sampler.bucket_due(now) {
        FpsCounters {
            presenter: presenter_sample(),
            ..counters
        }
    } else {
        counters
    };
    // Re-fold the snapshot before each poll (see `fps_note_presented`):
    // the first drained bucket takes the real delta, catch-up buckets
    // take a zero delta and report known counters instead of `na`.
    while let Some(bucket) = {
        sampler.note_counters(counters);
        sampler.poll(now)
    } {
        log_fps_bucket(&bucket, mode, false);
    }
    cell.set(sampler);
}

/// Presenter GPU/on-glass snapshot for a `[fps]` bucket, read from the
/// live presenter through `stats()` only when the sampler asks (a bucket
/// is due): never per tick. `try_borrow` keeps a hypothetical re-entrant
/// borrow from panicking; the sample is then unknown (`na`) instead.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn delegate_presenter_sample(ivars: &DisplayLinkIvars) -> Option<PresenterSample> {
    let presenter = ivars.presenter.try_borrow().ok()?;
    Some(PresenterSample::from_stats(&presenter.stats()))
}

/// Counter-total snapshot for the delegate's `[fps]` buckets, read
/// from the same `Cell` counters the teardown summary reports.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn delegate_fps_counters(ivars: &DisplayLinkIvars) -> FpsCounters {
    FpsCounters {
        dropped: ivars.dropped_count.get(),
        empty_ticks: Some(ivars.empty_ticks.get()),
        budget_missed: Some(ivars.budget_missed_ticks.get()),
        retire_deferred: Some(ivars.retire_deferred_ticks.get()),
        pacing_deferred: Some(ivars.pacing_deferred_ticks.get()),
        dropped_stale: Some(ivars.dropped_stale_count.get()),
        present_busy: Some(ivars.present_busy_total.get()),
        ticks: Some(ivars.tick_count.get()),
        dropped_ticks: Some(ivars.dropped_ticks.get()),
        // Filled at bucket boundaries only (see `fps_note_presented` /
        // `fps_poll`): reading the presenter stats per tick would sort
        // the on-glass window on every callback.
        presenter: None,
    }
}

/// Whether the presenter's next acquire would block in its
/// frames-in-flight retirement: `acquire_frame_with_drawable` retires
/// through `next_sequence - flight_limit` before vending a frame, and
/// that retirement wait returns immediately once `completed_sequence`
/// covers the required frame (completed command statuses and the
/// shared event's signaled value are monotonic, so a passing check
/// cannot go stale in the blocking direction before the acquire).
/// Pure so the gate is testable without a GPU. `next_sequence` is the
/// presenter's, derived by the caller as `frames_submitted + 1`: the
/// presenter starts at sequence 1 and increments the sequence and the
/// submitted counter together on every successful `finish`.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn retire_gate_blocks(next_sequence: u64, flight_limit: u64, completed_sequence: u64) -> bool {
    next_sequence > flight_limit && completed_sequence < next_sequence - flight_limit
}

/// Frames-in-flight limit the layer presenter was constructed with,
/// in display-link mode. The presenter's own parse of
/// `XENORA_PRESENT_FRAMES_IN_FLIGHT` defaults to 2 when unset, but
/// display-link mode defaults to 3 (the drawable pool depth,
/// [`xenora_metal::presentation::MAX_PRESENT_FRAMES_IN_FLIGHT`]): the
/// retire gate must never admit a packet the presenter would then
/// block on, and the setup site in
/// `run_with_window_config_and_texture_observer` injects `"3"`
/// before presenter construction when the variable is unset, so the
/// live presenter and this gate agree. An explicit `"2"` is still
/// honored (the A/B baseline); any other value is refused at
/// presenter construction -- before a delegate can exist -- so the
/// fallback here (the display-link default, 3) is unreachable in a
/// live run. The presenter exposes no getter, and the value is read
/// once at delegate construction. The legacy (non-display-link)
/// path is untouched: it never reads this function and keeps the
/// presenter's unset default of 2.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn display_link_flight_limit_from_env(value: Option<std::ffi::OsString>) -> u64 {
    match value {
        Some(value) if value == "2" => 2,
        Some(value) if value == "3" => 3,
        _ => xenora_metal::presentation::MAX_PRESENT_FRAMES_IN_FLIGHT as u64,
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn display_link_flight_limit() -> u64 {
    display_link_flight_limit_from_env(std::env::var_os("XENORA_PRESENT_FRAMES_IN_FLIGHT"))
}

/// Whether the environment explicitly pins the legacy flights-in-flight
/// limit of 2 in display-link mode. The value is honored (see
/// [`display_link_flight_limit_from_env`]), but the setup site warns
/// in-band so a launch script exporting `"2"` -- overriding the
/// display-link pool-depth default of 3 the wave landed -- is visible
/// in the run log instead of silent. Pure so the predicate is
/// testable without mutating process env.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn display_link_flight_limit_explicitly_two(value: Option<std::ffi::OsString>) -> bool {
    value.is_some_and(|value| value == "2")
}

/// Parse a `XENORA_PRESENT_30HZ_PACING` value exactly as the Metal
/// presenter does at construction: only `"1"` enables the cap; unset,
/// empty, and every other value leave pacing off (plain present).
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn present_30hz_pacing_from_env(value: Option<std::ffi::OsString>) -> bool {
    value.is_some_and(|value| value == "1")
}

/// Minimum spacing between presented frames under the opt-in 30 Hz
/// pacing cap, in integer nanoseconds on the display link's
/// `CACurrentMediaTime` timebase: the same 1/30 s the presenter's
/// timed present requests (and the guest's 33,333 us frame
/// constant), enforced here at admission because a timed present
/// cannot be used under an active link. Integer division truncates
/// 33,333,333.33... ns to 33,333,333 ns -- sub-nanosecond, and far
/// inside the epsilon below.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
const PRESENT_30HZ_MIN_INTERVAL_NS: i64 = 1_000_000_000 / 30;

/// Grid tolerance for the pacing comparison (0.5 ms): target
/// timestamps sit on the vsync grid, so a nominally exact 1/30 s gap
/// may compute a hair under the interval; half a millisecond absorbs
/// that without admitting a tick a full vsync early (16.7 ms at
/// 60 Hz, still far below the threshold).
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
const PRESENT_30HZ_TARGET_EPSILON_NS: i64 = 500_000;

/// Convert a `CACurrentMediaTime`-timebase timestamp (seconds, the
/// only form the display-link API offers) to integer nanoseconds:
/// one multiply, one round, one float-to-int cast -- no allocation,
/// and evaluated only on ticks where the pacing gate is actually
/// consulted (a packet is peeked and the cap is enabled) plus once
/// per successful present to anchor the next comparison.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn media_time_ns(target_seconds: f64) -> i64 {
    (target_seconds * 1_000_000_000.0).round() as i64
}

/// Whether the admission-side 30 Hz pacing gate blocks this tick.
/// Pure integer compares only (one saturating subtraction, one
/// comparison) so the gate is allocation-free and testable without
/// a GPU or a run loop.
///
/// `last_present_target_ns` is [`media_time_ns`] of the
/// `targetTimestamp()` of the tick that last presented successfully
/// (`None` before the first present, which is never blocked);
/// `target_ns` is the current tick's, on the same timebase. Using
/// target timestamps (vsync-grid values) rather than callback wall
/// time keeps the comparison free of callback-start jitter. When
/// the cap is unset (`enabled == false`) nothing is ever blocked,
/// preserving the plain vsync present on every tick.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn present_30hz_pacing_blocks(
    enabled: bool,
    last_present_target_ns: Option<i64>,
    target_ns: i64,
) -> bool {
    enabled
        && last_present_target_ns.is_some_and(|last| {
            target_ns.saturating_sub(last)
                < PRESENT_30HZ_MIN_INTERVAL_NS - PRESENT_30HZ_TARGET_EPSILON_NS
        })
}

/// One computed wait on the guest frame grid: the deadline the loop
/// should block until, and whether its tick already passed.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameWait {
    deadline: std::time::Instant,
    /// The tick this wait targets is at or before `now`: the wait ends
    /// immediately and the caller re-anchors the grid.
    late: bool,
}

/// Compute the loop's next wait on the guest frame grid, one frame
/// period after the last drained frame (or one period from `now` with
/// no anchor yet). The late-wait rule: a wait begun after its tick
/// passed ends immediately (`deadline == now`, `late == true`) instead
/// of being pushed a whole period ahead. A slow guest therefore neither
/// drifts a full frame per wait nor spins through every missed period:
/// the caller consumes the passed tick by re-anchoring, so the next
/// wait is one full period out. Pure so the rule is testable without a
/// run loop.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn frame_wait(
    last_drained_at: Option<std::time::Instant>,
    now: std::time::Instant,
    period: std::time::Duration,
) -> FrameWait {
    match last_drained_at.map(|last| last.checked_add(period)) {
        Some(Some(deadline)) if deadline > now => FrameWait {
            deadline,
            late: false,
        },
        Some(_) => FrameWait {
            deadline: now,
            late: true,
        },
        None => FrameWait {
            deadline: now.checked_add(period).unwrap_or(now),
            late: false,
        },
    }
}

/// The frame-rate range requested from the display link as
/// `(minimum, maximum, preferred)`: the guest frame rate pinned on all
/// three fields -- Apple documents that equal minimum and maximum is
/// equivalent to the older `preferredFramesPerSecond` -- capped to the
/// display's maximum refresh rate when that is known and lower.
///
/// The guest rate is A/B-configurable up to 240 Hz
/// (`xenora_loader::scheduler`), but a display may top out at 60 or
/// 120 Hz. `CAMetalDisplayLink.preferredFrameRateRange`'s documentation
/// says the system takes the device's hardware capabilities into
/// account, but a range entirely above what the display can do is a
/// request the link cannot honor; capping keeps the request inside the
/// hardware's range and lets the startup readback check distinguish a
/// real divergence from the expected clamp. A non-positive display
/// maximum (no screen yet, or an AppKit value of 0) means unknown and
/// applies no cap. Pure so the policy is testable without a window.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn display_link_frame_rate_range(guest_hz: f32, display_max_hz: Option<f32>) -> (f32, f32, f32) {
    let hz = match display_max_hz {
        Some(max) if max > 0.0 => guest_hz.min(max),
        _ => guest_hz,
    };
    (hz, hz, hz)
}

/// Pause update for one window-loop turn: `Some(desired)` when the
/// desired state differs from what the loop last applied, `None` when it
/// already matches. `CAMetalDisplayLink.isPaused` is an ordinary
/// property (Apple: "A Boolean value that indicates whether the system
/// suspends the display link's notifications to the target",
/// <https://developer.apple.com/documentation/quartzcore/cametaldisplaylink/ispaused>),
/// so re-setting an unchanged value every turn of the loop (once per
/// guest frame for the whole run) is a redundant Objective-C property
/// set. Applying it only on transitions leaves the link state identical
/// while removing that per-turn message; the delegate callback guards
/// its own sets with `isPaused` for the same reason. Pure so the
/// transition policy is testable without a run loop.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn display_link_pause_change(last_applied: Option<bool>, desired: bool) -> Option<bool> {
    (last_applied != Some(desired)).then_some(desired)
}

/// Consecutive display-link ticks one packet may be deferred by the
/// retire gate before it is classified stale. 30 ticks is ~1 s at
/// the 30 Hz link: the same budget the presenter's blocking
/// retirement wait allows, redistributed across ticks so the callback
/// itself never waits. Crossing this threshold does NOT drop the
/// peeked (newest) packet: it stays queued and later ticks keep
/// retrying, so GPU lag no longer converts into a lost freshest
/// frame (a terminally errored GPU frame therefore defers until a
/// newer guest push supersedes the packet in the mailbox, or
/// teardown accounts it dropped -- never a silent infinite spin in
/// the callback, which still returns at once every tick). Instead
/// the stale transition stale-replaces the older slack packet queued
/// behind the newest one, counted as `dropped_stale`.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
const DISPLAY_LINK_RETIRE_DEFER_MAX: u32 = 30;

/// Outcome of one retire-gate deferral recorded by
/// [`RetireDeferTracker::note_blocked`].
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetireDeferOutcome {
    /// Keep the packet queued and return from the tick. Also returned
    /// on ticks after the stale transition for the same packet, so
    /// the stale accounting is charged exactly once per packet.
    Deferred,
    /// The defer threshold was crossed on this tick for this packet
    /// (once per packet sequence): keep the newest packet queued and
    /// stale-replace the slack behind it, counted as `dropped_stale`.
    Stale,
}

/// Consecutive retire-gate deferrals of the packet currently at the
/// head of the gate, keyed by guest packet sequence. A different
/// packet (a newer push peeked instead, or the retained slack frame)
/// starts a fresh count, as does a presented frame. `Copy` so the
/// delegate holds it in a `Cell` like its other counters.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[derive(Clone, Copy, Default)]
struct RetireDeferTracker {
    sequence: Option<u64>,
    consecutive: u32,
    stale_reported: bool,
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl RetireDeferTracker {
    fn note_blocked(&mut self, sequence: u64) -> RetireDeferOutcome {
        if self.sequence != Some(sequence) {
            self.sequence = Some(sequence);
            self.consecutive = 0;
            self.stale_reported = false;
        }
        self.consecutive = self.consecutive.saturating_add(1);
        if self.consecutive > DISPLAY_LINK_RETIRE_DEFER_MAX && !self.stale_reported {
            self.stale_reported = true;
            RetireDeferOutcome::Stale
        } else {
            RetireDeferOutcome::Deferred
        }
    }

    fn reset(&mut self) {
        self.sequence = None;
        self.consecutive = 0;
        self.stale_reported = false;
    }
}

/// `CAMetalDisplayLink` delegate state (enabled by default when the
/// class is available; `XENORA_DISPLAY_LINK=0` opts out). See the setup
/// site in `run_with_window_config_and_texture_observer`.
///
/// Unlike the Phase 0/A spike, whose callback only counted ticks and
/// never presented (so nothing ever reached the glass through the
/// link), this delegate performs the production present: on each tick
/// it drains the latest-wins mailbox and encodes that frame into,
/// and plain-presents, `update.drawable()`.
///
/// Borrow discipline: the `Cell`s are mutated only from the delegate
/// callback itself, on the main run loop thread. The presenter is
/// shared as `Rc<RefCell<MetalPresenter>>` (the callback needs
/// `&mut`, because `PresentFrame` borrows the presenter mutably);
/// the window loop holds the same `Rc` clone and borrows it only in
/// short scopes that never span `nextEventMatchingMask_...` (the
/// call during which run-loop callbacks, including this delegate,
/// fire and would re-enter an outstanding borrow). The callback
/// uses `try_borrow_mut` so a hypothetical re-entrant borrow drops
/// the tick's frame instead of panicking. The loop's reads of the
/// counters happen after teardown invalidation, when no callback
/// can fire.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
struct DisplayLinkIvars {
    window: Retained<NSWindow>,
    app: Retained<NSApplication>,
    presenter: Rc<RefCell<MetalPresenter>>,
    /// Presenter device/queue, shared with the window loop so this callback
    /// can commit the resolve wait and present-completion signal command
    /// buffers onto the same queue the presenter uses.
    present_gpu: Arc<xenora_metal::NativeCompute>,
    mailbox: Mailbox,
    aspect_fit: Option<(usize, usize)>,
    tick_count: Cell<u64>,
    prev_target_timestamp: Cell<f64>,
    prev_target_presentation_timestamp: Cell<f64>,
    has_prev: Cell<bool>,
    presented_count: Cell<u64>,
    texture_presented_count: Cell<u64>,
    dropped_count: Cell<u64>,
    /// Ticks that ended in a dropped frame (occluded ticks, encode or
    /// acquire refusals): one per tick, unlike `dropped_count`, which can
    /// grow by several frames in one tick. Conserves ticks:
    /// `tick_count == presented + empty + retire_deferred +
    /// pacing_deferred + dropped_ticks`.
    dropped_ticks: Cell<u64>,
    occluded_dropped_count: Cell<u64>,
    first_sequence: Cell<Option<u64>>,
    last_source_extent: Cell<(usize, usize)>,
    empty_ticks: Cell<u64>,
    budget_missed_ticks: Cell<u64>,
    /// Ticks that returned without presenting because the retire gate
    /// deferred the peeked packet (mailbox not empty, so never folded
    /// into `empty_ticks`).
    retire_deferred_ticks: Cell<u64>,
    /// Admission-side 30 Hz pacing cap (`XENORA_PRESENT_30HZ_PACING=1`,
    /// captured before presenter construction; see the setup site).
    /// While set with a display link active, ticks whose target
    /// timestamp is closer than 1/30 s to the last successful present
    /// return without admitting a packet to the presenter.
    pacing_30hz: bool,
    /// Ticks that returned without presenting because the pacing gate
    /// deferred the peeked packet (mailbox not empty, so never folded
    /// into `empty_ticks` or `retire_deferred_ticks`).
    pacing_deferred_ticks: Cell<u64>,
    /// [`media_time_ns`] of the `targetTimestamp()` of the tick that
    /// last presented successfully; the pacing gate's spacing
    /// reference (integer nanoseconds, so the gate itself is integer
    /// compares only). `None` until the first successful present.
    last_pacing_present_target: Cell<Option<i64>>,
    /// Cumulative wall time spent inside `present_*_with_drawable`
    /// (acquire + encode + present), sampled per present attempt
    /// only when `[fps]` telemetry is enabled; folded into buckets
    /// as a delta by `delegate_fps_counters`. Stays zero when
    /// telemetry is disabled (the call site takes no clock then).
    present_busy_total: Cell<std::time::Duration>,
    /// Stale slack packets discarded by the retire gate's
    /// stale-replacement (each also counted in `dropped_count`).
    dropped_stale_count: Cell<u64>,
    retire_defer_tracker: Cell<RetireDeferTracker>,
    stale_replacement_logged: Cell<bool>,
    /// Presenter frames-in-flight limit, read once at construction
    /// (see [`display_link_flight_limit`]).
    flight_limit: u64,
    acquire_refused_logged: Cell<bool>,
    encode_refused_logged: Cell<bool>,
    fps_sampler: Cell<FpsSampler>,
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
objc2::define_class!(
    // SAFETY:
    // - `NSObject` has no subclassing requirements relevant here.
    // - `DisplayLinkDelegate` does not implement `Drop`; the runtime
    //   releases the ivars when the last strong reference (the retained
    //   local in the window loop) drops at scope end.
    // - The class is main-thread-only, matching the main run loop the
    //   display link is added to, so callbacks cannot race setup given
    //   on that same thread.
    #[unsafe(super(NSObject))]
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DisplayLinkIvars]
    struct DisplayLinkDelegate;

    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    unsafe impl NSObjectProtocol for DisplayLinkDelegate {}

    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    unsafe impl CAMetalDisplayLinkDelegate for DisplayLinkDelegate {
        #[unsafe(method(metalDisplayLink:needsUpdate:))]
        fn metalDisplayLink_needsUpdate(
            &self,
            link: &CAMetalDisplayLink,
            update: &CAMetalDisplayLinkUpdate,
        ) {
            let ivars = self.ivars();
            let tick = ivars.tick_count.get() + 1;
            ivars.tick_count.set(tick);
            let target = update.targetTimestamp();
            let target_presentation = update.targetPresentationTimestamp();
            let (dt_target_ms, dt_presentation_ms) = if ivars.has_prev.get() {
                (
                    (target - ivars.prev_target_timestamp.get()) * 1000.0,
                    (target_presentation - ivars.prev_target_presentation_timestamp.get()) * 1000.0,
                )
            } else {
                (f64::NAN, f64::NAN)
            };
            ivars.prev_target_timestamp.set(target);
            ivars
                .prev_target_presentation_timestamp
                .set(target_presentation);
            ivars.has_prev.set(true);

            // An occluded window never encodes, but it must keep ticking:
            // pausing the link here stops mailbox drains, so a guest that
            // presents every frame would block on a hidden window and the
            // whole title would stall (observed live: `paused=true
            // occluded=true` and `presented=0` while the guest kept
            // running behind the terminal). A real console keeps
            // simulating with its output hidden; only a minimized window
            // (no drawable at all) pauses the link. The drawable for an
            // occluded tick is left untouched and the system releases it
            // on return.
            let minimized = ivars.window.isMiniaturized();
            let raw_visible = ivars
                .window
                .occlusionState()
                .contains(NSWindowOcclusionState::Visible);
            // PHOENIX_V85: the occlusion decision is what stands between a
            // rendered guest frame and the CAMetalLayer. Record 75 presented
            // 370 guest frames and the window reported
            // `dropped 364 stale frames ... occluded_dropped=364`, i.e. the
            // occlusion branch swallowed almost every frame, while the
            // window was on screen (its Metal HUD was visible in a
            // screenshot). Make the raw state observable on every change,
            // and allow an explicit research probe that ignores it.
            let ignore = *OCCLUSION_IGNORED.get_or_init(|| {
                std::env::var_os("XENORA_IGNORE_OCCLUSION").is_some_and(|v| v == "1")
            });
            let occluded = minimized || (!raw_visible && !ignore);
            {
                use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
                static LAST_OCCLUDED: AtomicBool = AtomicBool::new(true);
                static TICKS: AtomicU64 = AtomicU64::new(0);
                let tick = TICKS.fetch_add(1, Ordering::Relaxed);
                let was = LAST_OCCLUDED.swap(occluded, Ordering::Relaxed);
                if was != occluded || tick < 3 || tick % 600 == 0 {
                    eprintln!(
                        "[display-link] occlusion raw_visible={raw_visible} minimized={minimized} ignore={ignore} occluded={occluded} window_visible={} app_active={} tick={tick}",
                        ivars.window.isVisible(),
                        ivars.app.isActive(),
                    );
                }
            }
            if ivars.window.isMiniaturized() {
                if !link.isPaused() {
                    link.setPaused(true);
                }
            }
            if occluded {
                // This tick is classified as dropped (one tick, however
                // many frames the occluded drain below discards), so the
                // tick conservation holds: `tick_count == presented +
                // empty + retire_deferred + pacing_deferred + dropped_ticks`.
                ivars.dropped_ticks.set(ivars.dropped_ticks.get() + 1);
                // Fold every queued packet into the dropped accounting
                // exactly as the legacy occluded path does (the loop
                // normally pauses the link first, so ticks while
                // occluded should be rare). The depth-2 queue is
                // drained whole here: occluded frames are never
                // presented later, slack included. Drained one packet
                // at a time (depth <= 2 lock holds, no Vec/collect --
                // allocation-free in the tick path); supersessions
                // are folded as they are taken.
                loop {
                    let packet = {
                        let mut state = ivars
                            .mailbox
                            .0
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let superseded = std::mem::take(&mut state.superseded);
                        ivars
                            .dropped_count
                            .set(ivars.dropped_count.get() + superseded);
                        state.queue.pop_front()
                    };
                    let Some(packet) = packet else { break };
                    ivars.dropped_count.set(ivars.dropped_count.get() + 1);
                    ivars
                        .occluded_dropped_count
                        .set(ivars.occluded_dropped_count.get() + 1);
                    if let Some(buffer) = packet.into_pixel_buffer() {
                        let mut state = ivars
                            .mailbox
                            .0
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        stash_spare_pixel_buffer(&mut state, buffer);
                    }
                }
                return;
            }
            if link.isPaused() {
                link.setPaused(false);
            }

            // Non-blocking retire gate. `present_*_with_drawable` ->
            // `acquire_frame_with_drawable` first retires through
            // `next_sequence - flight_limit`; that wait blocks this
            // callback (the main run-loop thread) on the shared
            // presentation event for up to the presenter's 1 s wait
            // timeout whenever the required frame has not completed
            // yet, overrunning the tick's target presentation time so
            // the link drops/coalesces ticks (steady buckets at the
            // 30 Hz link: ~15 presented/s, ~13 empty ticks/s and
            // 100-280 ms max gaps, while the guest produces ~25/s).
            // Peek the newest packet and proceed only when the
            // presenter's completed sequence already covers the
            // required frame -- exactly the condition under which the
            // acquire's retirement returns without waiting (see
            // [`retire_gate_blocks`]). A deferred packet stays queued
            // untouched, the tick's drawable is never acquired, and
            // the callback returns at once; the next tick retries.
            // After `DISPLAY_LINK_RETIRE_DEFER_MAX` consecutive defers
            // of one packet, that peeked packet is classified stale
            // (once per packet): it still stays queued untouched for
            // a later retry, and only the older slack packet behind
            // it is stale-replaced (discarded and counted as
            // `dropped_stale`). Dropping the freshest packet here --
            // the previous behaviour -- converted GPU lag into lost
            // frames and then presented the older slack out of order.
            // A shared-borrow refusal falls through to the existing
            // drain + `try_borrow_mut` refusal accounting below.
            let peeked_sequence = {
                let state = ivars
                    .mailbox
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                peek_newest_sequence(&state)
            };
            if let Some(peeked_sequence) = peeked_sequence {
                // Admission-side 30 Hz pacing (see
                // [`present_30hz_pacing_blocks`]): a timed present
                // asserts under an active display link, so when
                // `XENORA_PRESENT_30HZ_PACING=1` the cap is enforced
                // here instead -- the peeked packet stays queued
                // untouched, the tick's drawable is never acquired,
                // and the tick counts as pacing-deferred, never as
                // empty. Checked before the retire gate so a
                // pacing-deferred tick does not spend retire-defer
                // budget on a frame that could not be admitted yet.
                // The media-time conversion runs only when the cap
                // is enabled (short-circuit); the gate then compares
                // integers only.
                if ivars.pacing_30hz
                    && present_30hz_pacing_blocks(
                        true,
                        ivars.last_pacing_present_target.get(),
                        media_time_ns(target),
                    )
                {
                    ivars
                        .pacing_deferred_ticks
                        .set(ivars.pacing_deferred_ticks.get() + 1);
                    fps_poll(
                        &ivars.fps_sampler,
                        "display-link",
                        delegate_fps_counters(ivars),
                        || delegate_presenter_sample(ivars),
                    );
                    return;
                }
                let blocked = match ivars.presenter.try_borrow() {
                    Ok(presenter) => retire_gate_blocks(
                        presenter.stats().frames_submitted.saturating_add(1),
                        ivars.flight_limit,
                        presenter.completed_sequence(),
                    ),
                    Err(_) => false,
                };
                if blocked {
                    ivars
                        .retire_deferred_ticks
                        .set(ivars.retire_deferred_ticks.get() + 1);
                    let mut tracker = ivars.retire_defer_tracker.get();
                    let outcome = tracker.note_blocked(peeked_sequence);
                    ivars.retire_defer_tracker.set(tracker);
                    if matches!(outcome, RetireDeferOutcome::Deferred) {
                        fps_poll(
                            &ivars.fps_sampler,
                            "display-link",
                            delegate_fps_counters(ivars),
                            || delegate_presenter_sample(ivars),
                        );
                        return;
                    }
                    // Stale (once per packet): keep the peeked/newest
                    // packet queued untouched -- never park/drain the
                    // freshest frame here. Later ticks retry it once
                    // retirement completes, or a newer guest push
                    // supersedes it through the depth-2 mailbox. Only
                    // the older slack packet behind it is stale-
                    // replaced: it could only be presented after the
                    // newest packet (out of order, threshold-old), so
                    // it is discarded, counted as `dropped_stale` (and
                    // in the dropped total it is a portion of), and
                    // its pixel buffer recycled. The helper leaves the
                    // queue untouched on a sequence mismatch (a guest
                    // push landed between peek and here); the next
                    // tick peeks the newer packet with a fresh count.
                    // No allocation on this path: `pop_front` on the
                    // depth-2 queue plus `Cell` increments.
                    let stale_packet = {
                        let mut state = ivars
                            .mailbox
                            .0
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        drain_stale_slack_if_newest_sequence(&mut state, peeked_sequence)
                    };
                    if let Some(packet) = stale_packet {
                        let stale_sequence = packet.sequence();
                        ivars.dropped_count.set(ivars.dropped_count.get() + 1);
                        ivars
                            .dropped_stale_count
                            .set(ivars.dropped_stale_count.get() + 1);
                        if let Some(buffer) = packet.into_pixel_buffer() {
                            let mut state = ivars
                                .mailbox
                                .0
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            stash_spare_pixel_buffer(&mut state, buffer);
                        }
                        if !ivars.stale_replacement_logged.get() {
                            ivars.stale_replacement_logged.set(true);
                            eprintln!(
                                "[display-link] retire gate deferred {} ticks for sequence={peeked_sequence}; keeping newest packet queued, dropping stale slack sequence={stale_sequence} as dropped_stale",
                                DISPLAY_LINK_RETIRE_DEFER_MAX
                            );
                        }
                    }
                    fps_poll(
                        &ivars.fps_sampler,
                        "display-link",
                        delegate_fps_counters(ivars),
                        || delegate_presenter_sample(ivars),
                    );
                    return;
                }
                let mut tracker = ivars.retire_defer_tracker.get();
                tracker.reset();
                ivars.retire_defer_tracker.set(tracker);
            }

            // Drain the newest packet from the depth-2 mailbox
            // (folding guest-side supersessions into dropped, as the
            // legacy loop does; the older slack packet stays queued
            // for the next tick). With no frame queued this tick
            // presents nothing: the tick's drawable is released
            // unused when we return.
            let packet = {
                let mut state = ivars
                    .mailbox
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let (packet, superseded) = drain_newest_packet(&mut state);
                ivars
                    .dropped_count
                    .set(ivars.dropped_count.get() + superseded);
                packet
            };
            let Some(mut packet) = packet else {
                ivars.empty_ticks.set(ivars.empty_ticks.get() + 1);
                // Emit elapsed `[fps]` buckets even with no frame to
                // present, so a guest stall reads as empty buckets in
                // the log instead of a silent gap in the proof run.
                fps_poll(
                    &ivars.fps_sampler,
                    "display-link",
                    delegate_fps_counters(ivars),
                    || delegate_presenter_sample(ivars),
                );
                return;
            };

            // Encode budget for this tick: time left until the target
            // refresh on the CACurrentMediaTime timebase. Sampled
            // before acquiring the drawable so the number reflects
            // the work still ahead. A missed budget is counted but
            // the frame is still presented (plain presentDrawable:
            // lands on a later refresh; dropping would lose it).
            let budget_s = xenora_metal::presentation::display_link_encode_budget_seconds(
                target,
                ca_current_media_time(),
            );
            if budget_s <= 0.0 {
                ivars
                    .budget_missed_ticks
                    .set(ivars.budget_missed_ticks.get() + 1);
            }

            // `[fps]` present-busy sampling: bracket the tick's
            // drawable acquisition plus the `present_*_with_drawable`
            // call below (acquire + encode + present inside the
            // presenter), sampled per present attempt, never per tick.
            // The bracket starts BEFORE `update.drawable()` so a
            // drawable-vending stall (the w2-nokeys splash pattern:
            // bursts of ~3 presents separated by ~1033 ms gaps with
            // `present_busy_ms` ~6 ms and retire/pacing/budget all
            // zero) shows up in `present_busy_ms` if it blocks inside
            // `drawable()`, and stays ~0 if the system simply does
            // not vend ticks while the window is raw-occluded. No
            // clock read when telemetry is disabled (same gate as
            // `fps_note_presented`).
            let present_started = ivars
                .fps_sampler
                .get()
                .enabled()
                .then(std::time::Instant::now);
            // Acquire the tick's drawable as late as possible (only
            // now that a frame will actually be encoded into it),
            // then encode and plain-present it. The presenter's
            // display_link_active flag (set at link setup) makes
            // finish use plain presentDrawable: -- timed presents
            // assert under an active display link.
            let drawable = update.drawable();
            let sequence = packet.sequence();
            let source_extent = (packet.width(), packet.height());
            let is_texture = matches!(packet, FramePacket::Texture { .. });
            // Ring slot carried by a texture packet: order the presenter
            // queue behind the resolve, then signal this present's completion
            // behind the presenting command buffer. Both are ordinary queued
            // command buffers, never CPU waits.
            let mut slot = packet.take_slot();
            let mut ordering_error = None;
            if let Some(guard) = &slot {
                let (event, value) = guard.resolve_wait();
                if let Err(error) = encode_queue_wait(&ivars.present_gpu, &event, value) {
                    ordering_error = Some(error);
                }
            }
            let attempted_present = ordering_error.is_none();
            // Stringified errors: MetalError::new is crate-private to
            // xenora-metal, so the borrow-refusal tick cannot build one.
            let mut acquire_refused = false;
            let result: Result<xenora_metal::PresentedFrame, String> =
                if let Some(error) = ordering_error {
                    Err(error)
                } else {
                    match ivars.presenter.try_borrow_mut() {
                        Ok(mut presenter) => match &packet {
                            FramePacket::Pixels {
                                pixels,
                                width,
                                height,
                                ..
                            } => presenter
                                .present_rgba8_with_drawable(
                                    drawable.as_ref(),
                                    pixels,
                                    *width,
                                    *height,
                                    UpscaleFilter::Bilinear,
                                    ivars.aspect_fit,
                                )
                                .map_err(|e| e.to_string()),
                            FramePacket::Texture { texture, .. } => presenter
                                .acquire_frame_with_drawable(drawable.as_ref())
                                .and_then(|mut frame| {
                                    frame.encode_texture_frame(
                                        texture,
                                        UpscaleFilter::Bilinear,
                                        ivars.aspect_fit,
                                    )?;
                                    frame.finish()
                                })
                                .map_err(|e| e.to_string()),
                        },
                        Err(_) => {
                            acquire_refused = true;
                            Err(
                                "presenter borrowed by the window loop during display-link tick"
                                    .to_string(),
                            )
                        }
                    }
                };
            if attempted_present {
                // Queues the present-completion signal on drop, after the
                // presenting command buffer, whether it succeeded or failed.
                let _completion = QueuedPresentCompletion {
                    slot: slot.take(),
                    gpu: Arc::clone(&ivars.present_gpu),
                };
            }
            if let Some(present_started) = present_started
                && !acquire_refused
            {
                ivars.present_busy_total.set(
                    ivars
                        .present_busy_total
                        .get()
                        .saturating_add(present_started.elapsed()),
                );
            }
            // Return the drained packet's pixel buffer to the spare
            // slot on every outcome (texture packets return None).
            if let Some(buffer) = packet.into_pixel_buffer() {
                let mut state = ivars
                    .mailbox
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                stash_spare_pixel_buffer(&mut state, buffer);
            }
            match result {
                Ok(_) => {
                    ivars.presented_count.set(ivars.presented_count.get() + 1);
                    // Anchor the pacing gate at this tick's target
                    // timestamp; only a successful present moves the
                    // reference (a refused encode never reached the
                    // glass, so it must not pace the next frame).
                    // Converted only when the cap is enabled, so
                    // plain-vsync runs pay nothing here.
                    if ivars.pacing_30hz {
                        ivars
                            .last_pacing_present_target
                            .set(Some(media_time_ns(target)));
                    }
                    fps_note_presented(
                        &ivars.fps_sampler,
                        "display-link",
                        delegate_fps_counters(ivars),
                        if is_texture {
                            PresentedKind::Texture
                        } else {
                            PresentedKind::Pixels
                        },
                        || delegate_presenter_sample(ivars),
                    );
                    if is_texture {
                        ivars
                            .texture_presented_count
                            .set(ivars.texture_presented_count.get() + 1);
                    }
                    ivars.last_source_extent.set(source_extent);
                    if ivars.first_sequence.get().is_none() {
                        ivars.first_sequence.set(Some(sequence));
                        let (out_w, out_h) = ivars.presenter.borrow().extent();
                        eprintln!(
                            "[first-light] first guest frame presented on native CAMetalLayer via display link: sequence={} source={}x{} output={}x{} scale={}x",
                            sequence,
                            source_extent.0,
                            source_extent.1,
                            out_w,
                            out_h,
                            ivars.window.backingScaleFactor().max(1.0)
                        );
                    }
                }
                Err(error) => {
                    // The callback cannot propagate an error the way
                    // the legacy loop returns pixel-encode failures;
                    // count and log (once per kind) instead of
                    // silently dropping. One tick, one dropped frame:
                    // `dropped_ticks` keeps the tick conservation.
                    ivars.dropped_count.set(ivars.dropped_count.get() + 1);
                    ivars.dropped_ticks.set(ivars.dropped_ticks.get() + 1);
                    let logged = if acquire_refused {
                        &ivars.acquire_refused_logged
                    } else {
                        &ivars.encode_refused_logged
                    };
                    if !logged.get() {
                        logged.set(true);
                        eprintln!(
                            "[display-link] {} refused, frame dropped: {error}",
                            if is_texture {
                                "texture encode"
                            } else {
                                "pixel encode"
                            }
                        );
                    }
                }
            }

            // Periodic tick summary (the spike logged every tick; a
            // production run must not).
            if tick % 600 == 0 {
                eprintln!(
                    "[display-link] tick={} dt_target_ms={:.3} dt_presentation_ms={:.3} target_timestamp={:.6} target_presentation_timestamp={:.6} budget_ms={:.3} app_active={} link_paused={} presented={} empty_ticks={} budget_missed={} retire_deferred={} pacing_deferred={} dropped_stale={}",
                    tick,
                    dt_target_ms,
                    dt_presentation_ms,
                    target,
                    target_presentation,
                    budget_s * 1000.0,
                    ivars.app.isActive(),
                    link.isPaused(),
                    ivars.presented_count.get(),
                    ivars.empty_ticks.get(),
                    ivars.budget_missed_ticks.get(),
                    ivars.retire_deferred_ticks.get(),
                    ivars.pacing_deferred_ticks.get(),
                    ivars.dropped_stale_count.get()
                );
            }
        }
    }
);

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl DisplayLinkDelegate {
    #[allow(clippy::too_many_arguments)]
    fn new(
        mtm: MainThreadMarker,
        window: Retained<NSWindow>,
        app: Retained<NSApplication>,
        presenter: Rc<RefCell<MetalPresenter>>,
        present_gpu: Arc<xenora_metal::NativeCompute>,
        mailbox: Mailbox,
        aspect_fit: Option<(usize, usize)>,
        fps_sampler: FpsSampler,
        pacing_30hz: bool,
    ) -> Retained<Self> {
        let allocated: Allocated<Self> = mtm.alloc();
        let this = allocated.set_ivars(DisplayLinkIvars {
            window,
            app,
            presenter,
            present_gpu,
            mailbox,
            aspect_fit,
            tick_count: Cell::new(0),
            prev_target_timestamp: Cell::new(0.0),
            prev_target_presentation_timestamp: Cell::new(0.0),
            has_prev: Cell::new(false),
            presented_count: Cell::new(0),
            texture_presented_count: Cell::new(0),
            dropped_count: Cell::new(0),
            dropped_ticks: Cell::new(0),
            occluded_dropped_count: Cell::new(0),
            first_sequence: Cell::new(None),
            last_source_extent: Cell::new((0, 0)),
            empty_ticks: Cell::new(0),
            budget_missed_ticks: Cell::new(0),
            retire_deferred_ticks: Cell::new(0),
            pacing_30hz,
            pacing_deferred_ticks: Cell::new(0),
            last_pacing_present_target: Cell::new(None),
            present_busy_total: Cell::new(std::time::Duration::ZERO),
            dropped_stale_count: Cell::new(0),
            retire_defer_tracker: Cell::new(RetireDeferTracker::default()),
            stale_replacement_logged: Cell::new(false),
            flight_limit: display_link_flight_limit(),
            acquire_refused_logged: Cell::new(false),
            encode_refused_logged: Cell::new(false),
            fps_sampler: Cell::new(fps_sampler),
        });
        // SAFETY: `this` was just allocated with its ivars set; sending
        // `NSObject`'s `init` returns the retained, initialized object.
        unsafe { objc2::msg_send![super(this), init] }
    }

    fn tick_count(&self) -> u64 {
        self.ivars().tick_count.get()
    }

    /// Snapshot of the delegate-side presentation counters, read by
    /// the window loop only after the link is invalidated (so no
    /// callback can interleave with the read).
    fn counters(&self) -> DisplayLinkCounters {
        let ivars = self.ivars();
        DisplayLinkCounters {
            presented: ivars.presented_count.get(),
            texture_presented: ivars.texture_presented_count.get(),
            dropped: ivars.dropped_count.get(),
            occluded_dropped: ivars.occluded_dropped_count.get(),
            first_sequence: ivars.first_sequence.get(),
            last_source_extent: ivars.last_source_extent.get(),
            empty_ticks: ivars.empty_ticks.get(),
            budget_missed_ticks: ivars.budget_missed_ticks.get(),
            retire_deferred: ivars.retire_deferred_ticks.get(),
            pacing_deferred: ivars.pacing_deferred_ticks.get(),
            dropped_stale: ivars.dropped_stale_count.get(),
            present_busy_total: ivars.present_busy_total.get(),
            ticks: ivars.tick_count.get(),
            dropped_ticks: ivars.dropped_ticks.get(),
        }
    }

    /// Final partial `[fps]` bucket, read after invalidation at
    /// teardown like [`Self::counters`]. Folds a last presenter
    /// snapshot (one `stats()` read) so the final bucket reports the
    /// GPU and on-glass deltas of the tail second.
    fn fps_flush(&self, counters: FpsCounters) -> FpsBucket {
        let mut sampler = self.ivars().fps_sampler.get();
        let counters = FpsCounters {
            presenter: delegate_presenter_sample(self.ivars()),
            ..counters
        };
        sampler.note_counters(counters);
        sampler.flush()
    }
}

/// Tick-side presentation totals, folded into the window loop's
/// summary counts at teardown when the display link drove presenting.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
struct DisplayLinkCounters {
    presented: u64,
    texture_presented: u64,
    dropped: u64,
    occluded_dropped: u64,
    first_sequence: Option<u64>,
    last_source_extent: (usize, usize),
    empty_ticks: u64,
    budget_missed_ticks: u64,
    retire_deferred: u64,
    pacing_deferred: u64,
    dropped_stale: u64,
    /// Cumulative `present_*_with_drawable` busy time, for the
    /// final `[fps]` bucket flush at teardown.
    present_busy_total: std::time::Duration,
    /// Callback ticks and the portion of them that ended in a dropped
    /// frame, for the final `[fps]` bucket's tick conservation.
    ticks: u64,
    dropped_ticks: u64,
}

/// Preferred-frame-latency A/B selection for the display link:
/// `XENORA_DISPLAY_LINK_FRAME_LATENCY` parses as `f32`; `1.0` targets
/// lower latency, `2.0` (the Phase 0/A spike default) leaves more
/// encode headroom. Out-of-range or unparseable values fall back to
/// `2.0` so a typo never silently changes pacing.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn display_link_preferred_frame_latency() -> f32 {
    match std::env::var("XENORA_DISPLAY_LINK_FRAME_LATENCY") {
        Ok(value) => match value.trim().parse::<f32>() {
            Ok(latency) if (1.0..=2.0).contains(&latency) => latency,
            _ => 2.0,
        },
        Err(_) => 2.0,
    }
}

/// One-shot window shortcuts the loop's KeyDown path owns.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowShortcut {
    Preset1080,
    Preset1440,
    ToggleFullScreen,
}

/// Classify a KeyDown's characters into a one-shot window shortcut and
/// whether it should fire now. Holding a key down makes AppKit deliver
/// repeated KeyDown events (`-[NSEvent isARepeat]`), and an AppKit key
/// equivalent runs once per press, so a repeat is still consumed here
/// (swallowed, never forwarded to AppKit, which would beep for an
/// unhandled key) but performs nothing: re-running the action per
/// repeat would toggle fullscreen at the repeat rate and re-create the
/// title string and resize the window for a preset already applied.
/// Pure so the repeat policy is testable without a run loop.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn window_shortcut(characters: &str, is_repeat: bool) -> Option<(WindowShortcut, bool)> {
    let shortcut = match characters {
        "1" => WindowShortcut::Preset1080,
        "2" => WindowShortcut::Preset1440,
        "f" | "F" => WindowShortcut::ToggleFullScreen,
        _ => return None,
    };
    Some((shortcut, !is_repeat))
}

/// Modifier flag a macOS virtual key code reports through
/// `flagsChanged`, or `None` for a key that arrives as keyDown/keyUp.
/// The key codes are the `kVK_*` values `xenora_input::keyboard::keycode`
/// binds: kVK_Command 0x37, kVK_RightCommand 0x36, kVK_Shift 0x38,
/// kVK_RightShift 0x3C, kVK_CapsLock 0x39, kVK_Option 0x3A,
/// kVK_RightOption 0x3D, kVK_Control 0x3B, kVK_RightControl 0x3E.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn modifier_flag_for(key_code: u16) -> Option<NSEventModifierFlags> {
    use NSEventModifierFlags as Flags;
    match key_code {
        0x36 | 0x37 => Some(Flags::Command),
        0x38 | 0x3C => Some(Flags::Shift),
        0x39 => Some(Flags::CapsLock),
        0x3A | 0x3D => Some(Flags::Option),
        0x3B | 0x3E => Some(Flags::Control),
        _ => None,
    }
}

/// Held state of the AppKit modifier keys, fed by `flagsChanged`
/// events. AppKit reports modifier keys (Shift, Control, Option,
/// Command, Caps Lock) only through `flagsChanged`, never as
/// keyDown/keyUp, so this is the only source of their press/release
/// edges for the guest pad. One bit per held virtual key code keeps the
/// left/right keys distinct: both Shift keys can be held at once, and
/// the aggregate `Shift` flag alone cannot tell which one was released.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ModifierKeyState {
    /// Bit `key_code` set while that modifier key is held.
    held: u64,
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl ModifierKeyState {
    /// Apply one `flagsChanged` event and return the edge to record:
    /// `Some((key_code, down))` for a modifier key, `None` otherwise.
    /// `flags` is the event's post-change `modifierFlags` (the pressed
    /// modifier keys; the lower 16 bits are device-dependent, so only
    /// the named flags are read).
    ///
    /// Caps Lock is a lock, not a held key: one `flagsChanged` per
    /// press toggles the flag, so the flag itself is the edge state.
    /// For the other modifiers the aggregate flag is shared by the left
    /// and right key, so it only decides whether the key can be down;
    /// the per-key bit tracks which side actually went down or up.
    fn observe(&mut self, key_code: u16, flags: NSEventModifierFlags) -> Option<(u16, bool)> {
        let flag = modifier_flag_for(key_code)?;
        // Every modifier key code is in 0x36..=0x3F, below the 64-bit
        // width, so the shift cannot overflow.
        let bit = 1u64 << key_code;
        let down = if flag == NSEventModifierFlags::CapsLock {
            flags.contains(flag)
        } else if !flags.contains(flag) {
            self.held &= !bit;
            false
        } else if self.held & bit == 0 {
            self.held |= bit;
            true
        } else {
            self.held &= !bit;
            false
        };
        Some((key_code, down))
    }
}

/// Warmup input-hold drain window: release this long after the first
/// guest packet once the mailbox is empty (see [`WarmupInputHold`]).
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
const WARMUP_HOLD_DRAIN: std::time::Duration = std::time::Duration::from_secs(3);

/// Warmup input-hold stuck-tail cap: release at this point even if the
/// drain condition never fires (mirrors the reference emulator's 90 s
/// tail rule for a nearly drained compile queue).
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
const WARMUP_HOLD_CAP: std::time::Duration = std::time::Duration::from_secs(90);

/// Pipeline-warmup input hold for the window loop's keyboard path.
///
/// Xenora compiles pipelines synchronously at creation, so the guest
/// thread blocks inside create instead of filling an async compile
/// queue; there is no PSO-creation counter reachable from this loop.
/// The observable proxies are the guest worker spawn (engagement, just
/// before the worker starts creating pipelines) and the first guest
/// packet (the batch that produced it has been created). The hold
/// releases at the first empty-mailbox check at least
/// [`WARMUP_HOLD_DRAIN`] after that packet, or at [`WARMUP_HOLD_CAP`]
/// regardless. While active the loop records no keys for the guest pad
/// and drops synthetic key edges; keys pressed during the hold stay
/// swallowed in the loop until their key-up (see `hold_swallowed_keys`
/// in the window loop), so a key still down at release cannot leak in
/// as a late press. This file owns only the keyboard recording path:
/// physical-pad snapshots and synthetic pulses are published by the
/// controller poll thread, which bypasses the window loop entirely.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
struct WarmupInputHold {
    engaged_at: std::time::Instant,
    first_packet_at: Option<std::time::Instant>,
    released: bool,
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl WarmupInputHold {
    fn new(now: std::time::Instant, enabled: bool) -> Self {
        Self {
            engaged_at: now,
            first_packet_at: None,
            released: !enabled,
        }
    }

    fn is_active(&self) -> bool {
        !self.released
    }

    fn observe_packet(&mut self, now: std::time::Instant) {
        if self.first_packet_at.is_none() {
            self.first_packet_at = Some(now);
        }
    }

    /// True when a time condition alone could release the hold, so the
    /// caller only takes the mailbox lock past this point.
    fn time_due(&self, now: std::time::Instant) -> bool {
        if self.released {
            return false;
        }
        if now.duration_since(self.engaged_at) >= WARMUP_HOLD_CAP {
            return true;
        }
        self.first_packet_at
            .is_some_and(|first| now.duration_since(first) >= WARMUP_HOLD_DRAIN)
    }

    fn should_release(&self, now: std::time::Instant, mailbox_empty: bool) -> bool {
        if self.released {
            return false;
        }
        if now.duration_since(self.engaged_at) >= WARMUP_HOLD_CAP {
            return true;
        }
        mailbox_empty
            && self
                .first_packet_at
                .is_some_and(|first| now.duration_since(first) >= WARMUP_HOLD_DRAIN)
    }

    fn release(&mut self) {
        self.released = true;
    }

    fn elapsed(&self, now: std::time::Instant) -> std::time::Duration {
        now.duration_since(self.engaged_at)
    }
}

/// `NSActivityUserInitiated` options bitmask (macOS SDK
/// `NSProcessInfo.h`): `(0x00FFFFFF | NSActivityIdleSystemSleepDisabled)`;
/// the idle-sleep bit is already inside `0x00FFFFFF`, so the value is
/// `0x00FFFFFF`.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
const NS_ACTIVITY_USER_INITIATED: u64 = 0x00FF_FFFF;

/// `NSActivityLatencyCritical` options bitmask (macOS SDK
/// `NSProcessInfo.h`): "the highest amount of timer and I/O precision
/// available". Combined with user-initiated it is what keeps App Nap
/// from throttling the guest worker/run-loop timers (and cutting the
/// frame rate) while the window is backgrounded.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
const NS_ACTIVITY_LATENCY_CRITICAL: u64 = 0xFF_0000_0000;

/// Options for the present-window App Nap hold:
/// `NSActivityUserInitiated | NSActivityLatencyCritical`.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
const NS_ACTIVITY_PRESENT_WINDOW: u64 = NS_ACTIVITY_USER_INITIATED | NS_ACTIVITY_LATENCY_CRITICAL;

/// RAII App Nap hold for the present-window session: begun by
/// [`begin_app_nap_activity`], ended by `Drop` (`endActivity:` with
/// the exact token its begin returned on the same `NSProcessInfo`).
/// The holding local in `run_with_window_config_and_texture_observer`
/// lives until that scope exits -- after the presenter loop, flush
/// and teardown logging -- so the assertion covers the presenter's
/// whole lifetime, and every exit path (normal return, early `?`,
/// unwind) releases it exactly once. No explicit end call exists.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
struct AppNapActivity {
    info: Retained<objc2::runtime::AnyObject>,
    token: Retained<objc2::runtime::AnyObject>,
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl Drop for AppNapActivity {
    fn drop(&mut self) {
        use objc2::msg_send;
        // SAFETY: `token` was returned by this info's
        // beginActivityWithOptions:reason: in begin_app_nap_activity.
        let _: () = unsafe { msg_send![&*self.info, endActivity: &*self.token] };
    }
}

/// Begin the latency-critical App Nap assertion for the
/// present-window session, or `None` when the selectors are
/// unavailable. Without it, App Nap can throttle the guest
/// worker/run loop timers while the window is backgrounded.
/// `objc2-foundation`'s typed `NSProcessInfo` activity API is behind
/// a feature this crate does not enable, so this uses the same
/// respondsToSelector-guarded `msg_send` idiom as the thermal sampler
/// below.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn begin_app_nap_activity() -> Option<AppNapActivity> {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};
    let class = AnyClass::get(c"NSProcessInfo")?;
    // SAFETY: +[NSProcessInfo processInfo] is the Foundation singleton.
    let info: Option<Retained<AnyObject>> = unsafe { msg_send![class, processInfo] };
    let info = info?;
    let begin_sel = objc2::sel!(beginActivityWithOptions:reason:);
    let end_sel = objc2::sel!(endActivity:);
    if !unsafe { msg_send![&*info, respondsToSelector: begin_sel] }
        || !unsafe { msg_send![&*info, respondsToSelector: end_sel] }
    {
        return None;
    }
    let reason = objc2_foundation::NSString::from_str("Xenora present window");
    // SAFETY: selector confirmed above; options is the documented
    // UserInitiated|LatencyCritical bitmask (see the constants above)
    // and reason is a valid NSString.
    let token: Option<Retained<AnyObject>> = unsafe {
        msg_send![&*info, beginActivityWithOptions: NS_ACTIVITY_PRESENT_WINDOW, reason: &*reason]
    };
    let token = token?;
    Some(AppNapActivity { info, token })
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
#[derive(Clone, Copy)]
enum WorkerState {
    Running,
    Succeeded,
    Failed,
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl WorkerState {
    fn should_stop(self, drained_any: bool) -> bool {
        match self {
            Self::Running => false,
            Self::Succeeded => !drained_any,
            // A queued packet may never get another display-link tick.
            // Teardown accounts for it after invalidating the link.
            Self::Failed => true,
        }
    }
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn only_failed_workers_stop_with_frames_pending() {
    assert!(WorkerState::Failed.should_stop(true));
    assert!(WorkerState::Failed.should_stop(false));
    assert!(!WorkerState::Succeeded.should_stop(true));
    assert!(WorkerState::Succeeded.should_stop(false));
    assert!(!WorkerState::Running.should_stop(true));
    assert!(!WorkerState::Running.should_stop(false));
}

/// Run the window loop with the original pixel-only worker contract.
///
/// The worker receives only the RGBA8 pixel observer, exactly as
/// before this texture path existed; texture frames are not supplied
/// on this entry point. Prefer
/// [`run_with_window_config_and_texture_observer`] in new callers that
/// can pass a GPU texture observer through to the frame producer.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub fn run_with_window_config<F>(
    config: PresentationConfig,
    controller: Option<Arc<SharedState>>,
    worker_fn: F,
) -> Result<ExitCode, Box<dyn Error>>
where
    F: FnOnce(WindowFrameObserver, Arc<AtomicBool>) -> Result<ExitCode, String> + Send + 'static,
{
    run_with_window_config_and_texture_observer(
        config,
        controller,
        move |pixels, _texture, stop| worker_fn(pixels, stop),
    )
}

/// Run the window loop handing the worker both observers: the pixel
/// observer (`&[u8]`, unchanged) and a texture observer carrying the
/// producer's retained `MTLTexture`. Both feed the same latest-wins
/// mailbox, so presented + dropped still accounts for every frame
/// sent; texture packets prefer the zero-copy GPU path
/// (`encode_present_texture`: blit when formats/extents match a
/// blit-able target, sampling quad otherwise) and fall back to
/// counted drops only when the texture itself is refused. No pixel
/// bytes are carried for texture packets, so a refused texture frame
/// is dropped, never silently re-encoded from bytes that do not exist.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub fn run_with_window_config_and_texture_observer<F>(
    config: PresentationConfig,
    controller: Option<Arc<SharedState>>,
    worker_fn: F,
) -> Result<ExitCode, Box<dyn Error>>
where
    F: FnOnce(
            WindowFrameObserver,
            WindowTextureFrameObserver,
            Arc<AtomicBool>,
        ) -> Result<ExitCode, String>
        + Send
        + 'static,
{
    use std::sync::mpsc::{self, TryRecvError};
    use std::sync::{Condvar, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use objc2::MainThreadMarker;
    use objc2::msg_send;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, ProtocolObject};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEventMask, NSEventType,
        NSView, NSWindow, NSWindowCollectionBehavior, NSWindowOcclusionState, NSWindowStyleMask,
    };
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_foundation::{
        NSDate, NSDefaultRunLoopMode, NSRunLoop, NSRunLoopCommonModes, NSString,
    };
    use objc2_quartz_core::{CAFrameRateRange, CAMetalDisplayLink};
    use xenora_metal::{NativeCompute, PresentationPreset, UpscaleFilter, retina_drawable_extent};

    // FramePacket / MailboxState / stash_spare_pixel_buffer are
    // module-level (above) so the CAMetalDisplayLink delegate drains
    // the same mailbox type.
    config.resolution.validate().map_err(|e| e.to_string())?;
    let (target_w, target_h) = config.resolution.extent();
    let aspect_fit = config.resolution.aspect_ratio();

    objc2::rc::autoreleasepool(|_| {
        let mtm = MainThreadMarker::new().ok_or("--present-window must run on the main thread")?;
        let app = NSApplication::sharedApplication(mtm);
        if !app.setActivationPolicy(NSApplicationActivationPolicy::Regular) {
            return Err("could not activate a regular AppKit application policy".into());
        }
        app.finishLaunching();

        // An application-level icon replaces the raw executable's generic Dock
        // tile. The window and CAMetalLayer are independent of icon loading.
        {
            use objc2::AnyThread;
            use objc2_app_kit::NSImage;
            use std::path::PathBuf;
            let mut folders = Vec::new();
            let args: Vec<_> = std::env::args_os().collect();
            for pair in args.windows(2) {
                if pair[0] == "--pe" {
                    if let Some(p) = std::path::Path::new(&pair[1]).parent() {
                        folders.push(p.to_path_buf());
                    }
                }
            }
            if let Some(pe) = std::env::var_os("PE") {
                if let Some(p) = std::path::Path::new(&pe).parent() {
                    folders.push(p.to_path_buf());
                }
            }
            if let Ok(cwd) = std::env::current_dir() {
                folders.push(cwd);
            }
            let mut candidates: Vec<PathBuf> = std::env::var_os("XENORA_APP_ICON")
                .map(PathBuf::from)
                .into_iter()
                .collect();
            for folder in folders {
                for filename in [
                    "xbs_logo_480.png",
                    "xbs_logo_480.PNG",
                    "xbs_logo_480.jpg",
                    "xbs_logo_480.jpeg",
                    "xbs_logo_480.webp",
                    "xbs_logo_480.ico",
                    "xbs_logo_480.icns",
                    "xbs_logo_480",
                ] {
                    candidates.push(folder.join(filename));
                }
            }
            for path in candidates {
                if !path
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.len() <= 16 * 1024 * 1024)
                {
                    continue;
                }
                let Some(path_str) = path.to_str() else {
                    continue;
                };
                if let Some(image) =
                    NSImage::initWithContentsOfFile(NSImage::alloc(), &NSString::from_str(path_str))
                {
                    // SAFETY: main-thread AppKit call, initialized image,
                    // non-null argument retained by the application.
                    unsafe {
                        app.setApplicationIconImage(Some(&image));
                    }
                    break;
                }
            }
        }

        let metal = Arc::new(NativeCompute::new().map_err(|e| e.to_string())?);
        // 30 Hz pacing under an active display link: the presenter's
        // timed present (`presentDrawable:afterMinimumDuration:`,
        // requested by `XENORA_PRESENT_30HZ_PACING=1`) asserts while a
        // CAMetalDisplayLink is active, so the presenter refuses it
        // and plain-presents -- the requested cap was honoured nowhere.
        // When both switches are on, capture the request here, clear
        // the variable before presenter construction (its only reader,
        // on this thread) so the presenter stays in plain-present mode
        // without the refusal, and pass the captured request to the
        // display-link delegate, which enforces the same 1/30 s cap at
        // admission (`present_30hz_pacing_blocks`). With the display
        // link off the variable is left untouched and the presenter's
        // timed pacing applies exactly as before.
        let display_link_will_be_enabled = display_link_requested(
            std::env::var_os("XENORA_DISPLAY_LINK").as_deref(),
            AnyClass::get(c"CAMetalDisplayLink").is_some(),
        );
        let pacing_30hz_requested =
            present_30hz_pacing_from_env(std::env::var_os("XENORA_PRESENT_30HZ_PACING"));
        if display_link_will_be_enabled && pacing_30hz_requested {
            // SAFETY: this runs on the main thread before the guest
            // worker spawns (below) and before the presenter is
            // constructed; the variable's only reader is that
            // construction on this same thread, and the captured bool
            // above carries the request to the delegate, so no
            // concurrent environment access can observe the removal.
            unsafe { std::env::remove_var("XENORA_PRESENT_30HZ_PACING") };
            eprintln!(
                "[present-window] XENORA_PRESENT_30HZ_PACING=1 with the display link enabled: timed presents assert under an active display link, so the 30 Hz cap is enforced at display-link admission instead (plain presentDrawable: no sooner than 1/30 s after the previous present)"
            );
        }
        // Display-link frames-in-flight default: with no explicit
        // `XENORA_PRESENT_FRAMES_IN_FLIGHT`, the presenter would use
        // its generic default of 2 while the display-link retire gate
        // defaults to the pool depth of 3 (see
        // `display_link_flight_limit_from_env`) -- admitting on a
        // limit the presenter does not have would reintroduce the
        // blocking acquire the gate exists to avoid. So in
        // display-link mode only, inject `"3"` before presenter
        // construction (its only reader, on this thread) so gate and
        // presenter agree at the pool depth. An explicit `"2"`/`"3"`
        // is honored untouched; with the display link off nothing is
        // injected and the legacy default of 2 applies exactly as
        // before. The delegate reads the same variable once at its
        // construction on this thread, before the worker spawns.
        if display_link_will_be_enabled
            && std::env::var_os("XENORA_PRESENT_FRAMES_IN_FLIGHT").is_none()
        {
            // SAFETY: this runs on the main thread before the guest
            // worker spawns (below) and before the presenter is
            // constructed; the variable's readers are that
            // construction and the delegate's flight-limit read, both
            // on this same thread before any concurrent access can
            // observe the insertion.
            unsafe { std::env::set_var("XENORA_PRESENT_FRAMES_IN_FLIGHT", "3") };
            eprintln!(
                "[present-window] display link enabled with XENORA_PRESENT_FRAMES_IN_FLIGHT unset: defaulting display-link flights-in-flight to 3 (drawable pool depth; set XENORA_PRESENT_FRAMES_IN_FLIGHT=2 for the legacy limit)"
            );
        } else if display_link_will_be_enabled
            && display_link_flight_limit_explicitly_two(std::env::var_os(
                "XENORA_PRESENT_FRAMES_IN_FLIGHT",
            ))
        {
            // Explicit env still wins over the display-link default
            // above; warn in-band so a launch script pinning `"2"`
            // (w2-nokeys.zsh line 106 in the measured run) does not
            // silently override the pool-depth default of 3.
            eprintln!(
                "[present-window] display link enabled with XENORA_PRESENT_FRAMES_IN_FLIGHT=2: honoring the explicit legacy limit of 2 below the display-link default of 3 (drawable pool depth); unset it or set =3 to use the pool-depth limit"
            );
        }
        let mut presenter = metal
            .new_layer_presenter(target_w, target_h)
            .map_err(|e| e.to_string())?;
        // MetalFxMode::Off yields no processor here, so the default
        // present path is unchanged; requested modes log their refusal
        // (unsupported OS, bindings pending, or interpolation) and fall
        // back to conventional scaling. See xenora-metal's metalfx module.
        presenter.set_post_processor(xenora_metal::metalfx::post_processor_for_mode(
            config.metalfx,
        ));
        let layer = presenter
            .layer()
            .ok_or("layer presenter did not expose its CAMetalLayer")?;

        let initial_rect =
            CGRect::new(CGPoint::ZERO, CGSize::new(target_w as f64, target_h as f64));
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        // SAFETY: Initialized once on the main thread with a bounded content rect.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                mtm.alloc(),
                initial_rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // SAFETY: `Retained<NSWindow>` owns the window lifetime; AppKit must not double-release.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setCollectionBehavior(NSWindowCollectionBehavior::FullScreenPrimary);

        let initial_scale = window.backingScaleFactor().max(1.0);
        let logical_w = (target_w as f64 / initial_scale).round().max(1.0);
        let logical_h = (target_h as f64 / initial_scale).round().max(1.0);
        let content_size = CGSize::new(logical_w, logical_h);
        window.setContentSize(content_size);
        if let Some((num, den)) = aspect_fit {
            window.setContentAspectRatio(CGSize::new(num as f64, den as f64));
        }

        layer.setContentsScale(initial_scale);
        let view_rect = CGRect::new(CGPoint::ZERO, content_size);
        let view = NSView::initWithFrame(mtm.alloc(), view_rect);
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        window.setContentView(Some(&view));
        window.setTitle(&NSString::from_str(&format!(
            "Xenora — Native Metal ({})",
            config.resolution.label()
        )));
        window.center();
        window.makeKeyAndOrderFront(None);
        // Opt-in activation for unattended/FPS runs: without it the window
        // can sit fully occluded (NSWindowOcclusionStateVisible clear) and
        // every guest frame is dropped before Metal encode. Default
        // remains non-activating (no focus steal).
        if std::env::var_os("XENORA_ACTIVATE_WINDOW").is_some_and(|v| v == "1") {
            NSApplication::sharedApplication(mtm).activate();
            eprintln!("[present-window] XENORA_ACTIVATE_WINDOW=1: app activated at startup");
        }
        // Deliberately do NOT activate the app at startup by default: the
        // window appears without stealing focus (the user switches to it
        // from the Dock themselves). Fullscreen/key input work once
        // focused; the 'f' handler activates explicitly because the user
        // is already interacting with this window then.
        // Defer the startup fullscreen toggle to the first loop turn:
        // toggling before the run loop services the window is ignored
        // by AppKit on some macOS versions.
        let mut pending_fullscreen = config.fullscreen;

        let initial_bounds = view.bounds();
        let initial_observed = retina_drawable_extent(
            initial_bounds.size.width,
            initial_bounds.size.height,
            window.backingScaleFactor().max(1.0),
        );
        let mut last_observed_backing = if initial_observed.0 > 0 && initial_observed.1 > 0 {
            if initial_observed != (target_w, target_h) {
                presenter
                    .resize(initial_observed.0, initial_observed.1)
                    .map_err(|e| e.to_string())?;
            }
            initial_observed
        } else {
            (target_w, target_h)
        };

        // From here on the presenter is shared as Rc<RefCell<...>> so
        // the CAMetalDisplayLink delegate (gate on) can borrow it
        // mutably inside its callback to encode into
        // update.drawable(). Every borrow below is a short scope that
        // never spans a run-loop pump (nextEventMatchingMask_... /
        // sendEvent), the calls during which callbacks fire. With the
        // gate off the legacy loop borrows it the same way, per frame.
        let presenter = Rc::new(RefCell::new(presenter));

        // App Nap assertion for the present-window session: hold a
        // UserInitiated|LatencyCritical activity so App Nap does not
        // throttle the guest worker / run-loop timers while the
        // window is merely backgrounded. Best-effort: unavailable
        // selectors log once and the session runs without the
        // assertion. The RAII guard releases it on drop when this
        // scope exits (after the presenter loop and teardown), on
        // normal return and on every early `?` path alike.
        let app_nap_activity = begin_app_nap_activity();
        match &app_nap_activity {
            Some(_) => eprintln!(
                "[present-window] App Nap activity held (UserInitiated|LatencyCritical, released on drop)"
            ),
            None => eprintln!("[present-window] App Nap activity unavailable"),
        }

        // Non-blocking guest -> window mailbox: the guest side queues
        // packets (depth 2, see MailboxState) under a briefly held lock and never waits for
        // the window loop (the previous bounded sync_channel send could
        // stall the guest when the window fell behind). The window side
        // waits on the condvar with a timeout tied to the frame deadline
        // (see the loop below).
        let mailbox = Arc::new((
            Mutex::new(MailboxState {
                queue: std::collections::VecDeque::new(),
                superseded: 0,
                spare_pixel_buffer: Vec::new(),
            }),
            Condvar::new(),
        ));
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let window_closed = Arc::new(AtomicBool::new(false));
        let worker_closed = Arc::clone(&window_closed);
        let guest_mailbox = Arc::clone(&mailbox);

        // Serializes the guest observers across the owning copy in the
        // pixel observer below: that copy must not happen under the
        // mailbox lock (the window thread needs the mailbox lock to
        // check, drain and fold supersessions), but concurrent guest
        // calls must still queue in call order rather than in
        // post-copy mailbox-lock order, as they did when the copy was
        // under the mailbox lock. The window thread never takes this
        // lock, so it cannot stall behind a frame copy; on the
        // production path the loader present is single-threaded and
        // this lock is uncontended.
        let submit_lock = Arc::new(Mutex::new(()));
        let observer_submit_lock = Arc::clone(&submit_lock);

        let observer: WindowFrameObserver = Arc::new(move |pixels, width, height, sequence| {
            if worker_closed.load(Ordering::Acquire) {
                return;
            }
            // The `&[u8]` observer contract (the loader presenter seam)
            // makes the memcpy the single unavoidable owning copy: the
            // queued packet must outlive the caller's borrowed frame.
            // The copy runs under the submit lock only, never under the
            // mailbox lock, and fills the recycled spare buffer (taken
            // under a brief mailbox lock, returned by the presenter /
            // supersession path below) so it does not allocate a fresh
            // full-frame `Vec` per frame.
            let _submit_guard = observer_submit_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut buffer = {
                let mut state = guest_mailbox
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                std::mem::take(&mut state.spare_pixel_buffer)
            };
            buffer.clear();
            buffer.extend_from_slice(pixels);
            let packet = FramePacket::Pixels {
                pixels: buffer,
                width,
                height,
                sequence,
            };
            // Brief mailbox-lock hold: queue the packet (no clone).
            // Only a full queue supersedes: `queue_packet` drops the
            // oldest packet and counts it under the lock; that
            // dropped packet is handled after the lock is released,
            // so recycling its buffer cannot stall the window thread.
            let replaced = {
                let mut state = guest_mailbox
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                queue_packet(&mut state, packet)
            };
            // Recycle a superseded pixel packet's buffer capacity into
            // the spare slot instead of freeing it (texture packets
            // carry no CPU buffer and return `None`).
            if let Some(buffer) = replaced.and_then(FramePacket::into_pixel_buffer) {
                let mut state = guest_mailbox
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                stash_spare_pixel_buffer(&mut state, buffer);
            }
            guest_mailbox.1.notify_all();
        });

        // Texture twin of the pixel observer above: same closed check,
        // same submit serialization, same depth-2 mailbox, same
        // supersession accounting, and the same notify. The only
        // difference is the payload -- a retained texture clone (a
        // refcount bump, no texel copy) instead of a full-frame
        // buffer fill. Dropping this observer (the legacy
        // `run_with_window_config` wrapper does) simply means no
        // texture packets are ever queued.
        let texture_observer: WindowTextureFrameObserver = {
            let guest_mailbox = Arc::clone(&mailbox);
            let worker_closed = Arc::clone(&window_closed);
            let texture_submit_lock = Arc::clone(&submit_lock);
            Arc::new(move |texture, width, height, sequence, slot| {
                if worker_closed.load(Ordering::Acquire) {
                    return;
                }
                // Shared with the pixel observer so a pixel and a
                // texture packet racing for the depth-2 queue still
                // queue in call order. Move all retained planes together
                // and release the replaced packet outside the mailbox lock.
                let _submit_guard = texture_submit_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let packet = FramePacket::Texture {
                    texture,
                    width,
                    height,
                    sequence,
                    slot,
                };
                let replaced = {
                    let mut state = guest_mailbox
                        .0
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    queue_packet(&mut state, packet)
                };
                // Recycle a superseded pixel packet's buffer capacity into
                // the spare slot instead of freeing it (texture packets
                // carry no CPU buffer and return `None`).
                if let Some(buffer) = replaced.and_then(FramePacket::into_pixel_buffer) {
                    let mut state = guest_mailbox
                        .0
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    stash_spare_pixel_buffer(&mut state, buffer);
                }
                guest_mailbox.1.notify_all();
            })
        };

        // Warmup input hold (see WarmupInputHold): engage before the
        // worker spawns so no key recorded from here on can reach the
        // guest pad during pipeline warmup. Clearing goes through the
        // existing SharedState accessors (pressed_keys + record_key);
        // at this point the window loop is the only key recorder, so
        // the set is normally empty already.
        let warmup_hold_enabled = controller.is_some()
            && std::env::var_os("XENORA_INPUT_HOLD_WARMUP").is_none_or(|value| value != "0");
        let mut warmup_hold = WarmupInputHold::new(Instant::now(), warmup_hold_enabled);
        if warmup_hold.is_active() {
            if let Some(shared) = &controller {
                for keycode in shared.pressed_keys() {
                    shared.record_key(keycode, false);
                }
            }
            eprintln!(
                "[input-hold] warmup hold engaged (release at first guest packet +3s with mailbox drained, 90s cap; XENORA_INPUT_HOLD_WARMUP=0 disables)"
            );
        }

        let worker_stop = Arc::clone(&window_closed);
        let worker = thread::Builder::new()
            .name("xenora-guest-window-worker".into())
            .spawn(move || {
                apply_guest_worker_qos();
                let outcome = worker_fn(observer, texture_observer, worker_stop);
                let _ = done_tx.send(if outcome.is_err() {
                    WorkerState::Failed
                } else {
                    WorkerState::Succeeded
                });
                outcome
            })?;

        let mut presented_count = 0u64;
        let mut texture_presented_count = 0u64;
        let mut dropped_count = 0u64;
        let mut occluded_dropped_count = 0u64;
        let mut first_seq: Option<u64> = None;
        let mut last_source_extent = (0usize, 0usize);
        let mut worker_state = WorkerState::Running;
        // Key codes pressed while the warmup hold is active (or still
        // down from it after release). Their repeats are not recorded
        // and their key-up does not touch the shared state; removal
        // happens only on that key-up.
        let mut hold_swallowed_keys = std::collections::BTreeSet::<u16>::new();
        // Modifier keys arrive only as `flagsChanged`; this is their held
        // state, used to derive one press/release edge per event.
        let mut modifier_keys = ModifierKeyState::default();
        // Guest frame grid: the loop wait below expires on this period
        // anchored at the last drained frame instead of polling. Single
        // source of truth is `xenora_loader::scheduler::guest_frame_interval()`
        // (default 30 Hz -> 33,333 us, the title's display-rate table
        // entry; overridden for A/B runs by `XENORA_GUEST_FRAME_RATE_HZ`;
        // see the oracle rule in `crates/loader/src/scheduler.rs`). Never
        // a local literal here: present pacing must not diverge from the
        // scheduler's injected-clock frame interval, or the guest sim
        // (whose shortest step is 1/rate) runs at a multiple of its speed.
        // Parsed once in the loader (latched), so this grid, the
        // display-link range below, and the scheduler interval all read
        // the same selected rate.
        let frame_period: Duration = xenora_loader::scheduler::guest_frame_interval();
        debug_assert_eq!(
            frame_period.as_micros(),
            u128::from(xenora_loader::scheduler::guest_frame_interval_us())
        );
        let mut last_drained_at: Option<Instant> = None;
        let lock_mailbox = || {
            mailbox
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        };

        // SAFETY: `NSDefaultRunLoopMode` is Foundation's immutable run-loop mode constant.
        let default_mode = unsafe { NSDefaultRunLoopMode };

        // Hoisted once instead of recreated (retain/release churn) on
        // every loop turn and every drained-event poll below:
        // `distantPast` is Foundation's immutable past-date singleton,
        // safe to reuse as the non-blocking expiration for the whole loop.
        let distant_past = NSDate::distantPast();

        let apply_preset_without_restart = |preset: PresentationPreset| {
            let (pw, ph) = preset.extent();
            let scale = window.backingScaleFactor().max(1.0);
            window.setContentSize(CGSize::new(
                (pw as f64 / scale).round().max(1.0),
                (ph as f64 / scale).round().max(1.0),
            ));
            window.setTitle(&NSString::from_str(&format!(
                "Xenora — Native Metal ({})",
                preset.name()
            )));
        };

        // Logging-only thermal/power timeline: these values never feed
        // pacing or quality decisions. objc2-foundation 0.3.2 exposes
        // typed `thermalState`/`isLowPowerModeEnabled` getters behind its
        // `NSProcessInfo` feature (not enabled by this crate) and the
        // change-notification statics additionally behind `NSNotification`
        // (enabled by no dependency here), so sample via
        // respondsToSelector-guarded `msg_send` (doctor_devices idiom) and
        // poll on the loop cadence below instead of observing.
        // NSProcessInfoThermalState raw values per the SDK NS_ENUM order:
        // Nominal=0, Fair=1, Serious=2, Critical=3.
        fn thermal_state_name(state: isize) -> &'static str {
            match state {
                0 => "nominal",
                1 => "fair",
                2 => "serious",
                3 => "critical",
                _ => "unknown",
            }
        }

        // Posts one synthetic keyboard-mode controller transition as an
        // NSEvent to this application, so it arrives through the same
        // KeyDown handling as a physical key. Construction is
        // respondsToSelector-guarded msg_send (the doctor_devices idiom);
        // the typed postEvent_atStart then delivers it. Any failure is
        // logged once and drops the edge: posting must never stall the
        // frame loop. NSEventType raw values per the SDK NS_ENUM order:
        // KeyDown=10, KeyUp=11.
        fn post_synthetic_key(app: &NSApplication, edge: &KeyEdge) {
            static UNAVAILABLE: AtomicBool = AtomicBool::new(false);
            let fail = |why: &str| {
                if !UNAVAILABLE.swap(true, Ordering::AcqRel) {
                    eprintln!("[controller] keyboard mode unavailable: {why}");
                }
            };
            let Some(class) = AnyClass::get(c"NSEvent") else {
                fail("no NSEvent class");
                return;
            };
            if !unsafe {
                msg_send![class, respondsToSelector: objc2::sel!(keyEventWithType:location:modifierFlags:timestamp:windowNumber:context:characters:charactersIgnoringModifiers:isARepeat:keyCode:)]
            } {
                fail("keyEventWithType:... selector missing");
                return;
            }
            let empty = NSString::from_str("");
            let event_type: isize = if edge.down { 10 } else { 11 };
            // SAFETY: the selector was confirmed above and every argument
            // matches the SDK declaration (NSPoint zero, no modifiers,
            // nil context, empty character strings, Carbon key code).
            let built: Option<Retained<AnyObject>> = unsafe {
                msg_send![class,
                    keyEventWithType: event_type,
                    location: CGPoint::ZERO,
                    modifierFlags: 0u64,
                    timestamp: 0.0f64,
                    windowNumber: 0isize,
                    context: std::ptr::null_mut::<AnyObject>(),
                    characters: &*empty,
                    charactersIgnoringModifiers: &*empty,
                    isARepeat: false,
                    keyCode: edge.keycode]
            };
            let Some(built) = built else {
                fail("key event construction returned nil");
                return;
            };
            // SAFETY: `built` was just created by the NSEvent class method
            // above, so it is an NSEvent.
            let event: Retained<objc2_app_kit::NSEvent> =
                unsafe { Retained::cast_unchecked::<objc2_app_kit::NSEvent>(built) };
            app.postEvent_atStart(&event, true);
        }

        let sample_thermal_power = || -> Option<(isize, bool)> {
            let class = AnyClass::get(c"NSProcessInfo")?;
            // SAFETY: +[NSProcessInfo processInfo] is the Foundation
            // singleton getter; msg_send retains the autoreleased result.
            let info: Option<Retained<AnyObject>> = unsafe { msg_send![class, processInfo] };
            let info = info?;
            // SAFETY: each getter is sent only after respondsToSelector:
            // confirms it (thermalState since macOS 10.10.3,
            // isLowPowerModeEnabled since macOS 12.0), so an older OS
            // reports None instead of raising an unrecognized selector.
            let thermal_state: isize =
                if unsafe { msg_send![&*info, respondsToSelector: objc2::sel!(thermalState)] } {
                    unsafe { msg_send![&*info, thermalState] }
                } else {
                    return None;
                };
            let low_power: bool = if unsafe {
                msg_send![&*info, respondsToSelector: objc2::sel!(isLowPowerModeEnabled)]
            } {
                unsafe { msg_send![&*info, isLowPowerModeEnabled] }
            } else {
                return None;
            };
            Some((thermal_state, low_power))
        };

        let window_started = Instant::now();
        let mut last_thermal_power = sample_thermal_power();
        match last_thermal_power {
            Some((state, low_power)) => eprintln!(
                "[thermal] start thermal_state={}({}) low_power={}",
                thermal_state_name(state),
                state,
                low_power
            ),
            None => eprintln!("[thermal] start thermal_state=unavailable low_power=unavailable"),
        }
        let mut last_thermal_check = window_started;

        // Use the display link by default when available. An explicit
        // XENORA_DISPLAY_LINK=0 selects the legacy loop. When
        // enabled the delegate callback drains the mailbox and
        // encodes + plain-presents into `update.drawable()` on each
        // tick (plain `presentDrawable:` because timed presents assert
        // under an active link; when `XENORA_PRESENT_30HZ_PACING=1`
        // the delegate's admission gate enforces the 1/30 s cap
        // instead, see the capture site before presenter
        // construction); the loop below then only pumps
        // events, handles resize/occlusion (pausing the link while
        // occluded), and termination. Preferred frame latency is A/B
        // selectable via XENORA_DISPLAY_LINK_FRAME_LATENCY (1.0 or
        // 2.0; default 2.0, the Phase 0/A spike value).
        //
        // The delegate and link are retained strongly in this local for
        // the whole loop (the link's `delegate` property is weak, so
        // dropping either local early would silently stop ticks). The
        // loop body never borrows the delegate's ivars mid-loop; see
        // `DisplayLinkIvars` for the borrow discipline. No app
        // activation is performed here, preserving the startup
        // invariant above.
        let display_link_enabled = display_link_will_be_enabled;
        // Sampled `[fps]` telemetry (see `FpsSampler`): on only under
        // the existing verbose gates, so lean runs emit no bucket
        // lines and sample no per-present clock. The legacy loop and
        // the display-link delegate each own a sampler; exactly one
        // of them is enabled (the presenting path), the other is
        // inert.
        let fps_enabled = fps_telemetry_enabled(display_link_enabled);
        let fps_mode: &'static str = if display_link_enabled {
            "display-link"
        } else {
            "legacy"
        };
        let mut fps_sampler = FpsSampler::new(Instant::now(), fps_enabled && !display_link_enabled);
        // Last paused state applied to the display link; transitions are
        // logged once here because a paused link otherwise fails
        // silently (delegate ticks stop, producer frames supersede).
        let mut last_link_paused: Option<bool> = None;
        let display_link = if display_link_enabled {
            let delegate = DisplayLinkDelegate::new(
                mtm,
                window.clone(),
                app.clone(),
                Rc::clone(&presenter),
                Arc::clone(&metal),
                Arc::clone(&mailbox),
                aspect_fit,
                FpsSampler::new(Instant::now(), fps_enabled),
                pacing_30hz_requested,
            );
            let link = CAMetalDisplayLink::initWithMetalLayer(mtm.alloc(), &layer);
            link.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            link.setPreferredFrameLatency(display_link_preferred_frame_latency());
            // Pin the display link to the same guest interval as the
            // legacy frame-period grid above (single source:
            // `xenora_loader::scheduler::guest_frame_rate_hz()`, default
            // 30 Hz, A/B-overridable via `XENORA_GUEST_FRAME_RATE_HZ`).
            // Raising this to the display's 60/120 Hz without the guest
            // sim's own rate site would double/quadruple game speed —
            // the longroad oracle's `Kind::SimRate` rule.
            let guest_frame_rate_hz = xenora_loader::scheduler::guest_frame_rate_hz() as f32;
            // Query the display's own maximum before requesting a range:
            // the guest rate can be set above it (up to 240 Hz), and the
            // link can only run at rates the display supports. The same
            // value is logged below and used to cap the request.
            let maximum_frames_per_second = window
                .screen()
                .map(|screen| screen.maximumFramesPerSecond());
            let display_max_hz = maximum_frames_per_second
                .filter(|max| *max > 0)
                .map(|max| max as f32);
            let requested_range =
                display_link_frame_rate_range(guest_frame_rate_hz, display_max_hz);
            link.setPreferredFrameRateRange(CAFrameRateRange {
                minimum: requested_range.0,
                maximum: requested_range.1,
                preferred: requested_range.2,
            });
            link.setPaused(false);
            let run_loop = NSRunLoop::currentRunLoop();
            // SAFETY: added on the main thread to that thread's current
            // run loop in common modes, matching the modes the legacy
            // loop pumps via `nextEventMatchingMask_...` below.
            unsafe { link.addToRunLoop_forMode(&run_loop, NSRunLoopCommonModes) };
            // Only after the link is on the run loop: this flag makes
            // the presenter refuse timed presents (which assert under an
            // active display link) and take plain presentDrawable:.
            // No callback can interleave between the add and this call,
            // because callbacks only fire when this thread pumps the
            // run loop, i.e. inside the loop.
            presenter.borrow_mut().set_display_link_active(true);
            let range = link.preferredFrameRateRange();
            if range.preferred != requested_range.2 {
                eprintln!(
                    "[display-link] WARNING: preferred frame rate readback {} Hz diverged from the requested {} Hz (guest frame-interval rate {} Hz from xenora_loader::scheduler::guest_frame_rate_hz, XENORA_GUEST_FRAME_RATE_HZ; the request is capped to the display maximum when lower); present pacing and guest sim interval may disagree",
                    range.preferred, requested_range.2, guest_frame_rate_hz
                );
            }
            let maximum_frames_per_second = match maximum_frames_per_second {
                Some(maximum) => maximum.to_string(),
                None => "unavailable".to_string(),
            };
            eprintln!(
                "[display-link] enabled (default when available; XENORA_DISPLAY_LINK=0 opts out) latency={} range_readback={}/{}/{} maximumFramesPerSecond={} app_active={} occluded={}",
                link.preferredFrameLatency(),
                range.minimum,
                range.maximum,
                range.preferred,
                maximum_frames_per_second,
                app.isActive(),
                !window
                    .occlusionState()
                    .contains(NSWindowOcclusionState::Visible)
            );
            Some((delegate, link))
        } else {
            None
        };

        // One-time HUD/pacing readback when `[fps]` telemetry is on,
        // so a proof run's log shows the configuration the HUD number
        // was measured under instead of assuming it: whether the
        // programmatic HUD property is actually set on the layer
        // (`mode=main`, set by `xenora-metal` when `XENORA_METAL_HUD`
        // is requested; the `MTL_HUD_ENABLED` path sets no property,
        // so `hud_properties=none` with the env requested still means
        // the system HUD is armed), the drawable pool depth, and the
        // vsync/timeout switches that pace presents. Values are read
        // back from the live layer, not re-derived from the env.
        if fps_enabled {
            eprintln!(
                "[fps] telemetry on mode={} hud_properties={} mtl_hud_env={} xenora_hud_env={} maximum_drawable_count={} display_sync={} presents_with_transaction={} next_drawable_timeout={}",
                fps_mode,
                if layer.developerHUDProperties().is_some() {
                    "present"
                } else {
                    "none"
                },
                std::env::var_os("MTL_HUD_ENABLED").is_some_and(|value| value != "0"),
                std::env::var_os("XENORA_METAL_HUD").is_some_and(|value| value != "0"),
                layer.maximumDrawableCount(),
                layer.displaySyncEnabled(),
                layer.presentsWithTransaction(),
                layer.allowsNextDrawableTimeout(),
            );
        }

        loop {
            if pending_fullscreen {
                pending_fullscreen = false;
                window.toggleFullScreen(None);
                eprintln!("[window] fullscreen requested at startup (key f toggles)");
            }
            // Deadline-anchored wait (replaces the distantPast poll plus
            // 4 ms sleep, ~250 wakeups/s even when idle): when no packet
            // is queued, block in AppKit until the next event or the
            // frame deadline on the frame_period grid from the last
            // drained frame (now + one period when no frame has arrived
            // yet). The late-wait rule (see [`frame_wait`]): a wait
            // begun after its tick passed ends immediately, consuming
            // the passed tick by re-anchoring the grid, instead of
            // waiting a whole period ahead and drifting under a slow
            // guest. If that expires with no event, wait on the mailbox
            // condvar for a guest packet for at most one more period
            // past the AppKit deadline -- but never on a late wait: its
            // tick is already due. A packet landing mid-wait wakes
            // instantly, idle wakeups stay bounded, and queued AppKit
            // events are delayed by at most that bounded period. A
            // queued packet or a finished worker makes the AppKit call
            // non-blocking. The display-link delegate owns the drain.
            // Avoid contending with the producer for a queue observation
            // only legacy uses.
            let poll_events = !display_link_enabled
                && (!matches!(worker_state, WorkerState::Running)
                    || mailbox_has_packet(&lock_mailbox()));
            let first_event = if poll_events {
                app.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask::Any,
                    Some(&distant_past),
                    default_mode,
                    true,
                )
            } else {
                let now = Instant::now();
                let frame_wait = frame_wait(last_drained_at, now, frame_period);
                if frame_wait.late {
                    // Consume the passed tick: with the grid re-anchored
                    // here, the next wait is a full period out (no spin,
                    // no one-frame-per-wait drift).
                    last_drained_at = Some(now);
                }
                let remaining = frame_wait
                    .deadline
                    .checked_duration_since(now)
                    .unwrap_or(Duration::ZERO);
                let expiration = if remaining.is_zero() {
                    distant_past.clone()
                } else {
                    NSDate::dateWithTimeIntervalSinceNow(remaining.as_secs_f64())
                };
                let timed_event = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask::Any,
                    Some(&expiration),
                    default_mode,
                    true,
                );
                if timed_event.is_none() && !display_link_enabled && !frame_wait.late {
                    let condvar_deadline = frame_wait
                        .deadline
                        .checked_add(frame_period)
                        .unwrap_or(frame_wait.deadline);
                    let mut state = lock_mailbox();
                    while !mailbox_has_packet(&state) {
                        let wait_now = Instant::now();
                        if wait_now >= condvar_deadline {
                            break;
                        }
                        let wait = condvar_deadline
                            .checked_duration_since(wait_now)
                            .unwrap_or(Duration::ZERO);
                        state = match mailbox.1.wait_timeout(state, wait) {
                            Ok((guard, _)) => guard,
                            Err(poisoned) => poisoned.into_inner().0,
                        };
                    }
                }
                timed_event
            };

            // Handle the event the blocking wait returned (if any), then
            // drain the rest non-blockingly as before.
            let mut pending_event = first_event;
            while let Some(event) = pending_event.take().or_else(|| {
                app.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask::Any,
                    Some(&distant_past),
                    default_mode,
                    true,
                )
            }) {
                // Keys this loop handles itself are consumed here and
                // never forwarded to AppKit: forwarding a key with no
                // responder makes AppKit beep, even though we already
                // recorded it for the guest virtual pad.
                let mut consumed = false;
                if event.r#type() == NSEventType::KeyDown
                    && let Some(chars) = event.charactersIgnoringModifiers()
                    && let Some((shortcut, fire)) =
                        window_shortcut(&chars.to_string(), event.isARepeat())
                {
                    if fire {
                        match shortcut {
                            WindowShortcut::Preset1080 => {
                                apply_preset_without_restart(PresentationPreset::P1080);
                            }
                            WindowShortcut::Preset1440 => {
                                apply_preset_without_restart(PresentationPreset::P1440);
                            }
                            WindowShortcut::ToggleFullScreen => {
                                app.activate();
                                window.toggleFullScreen(None);
                            }
                        }
                    }
                    consumed = true;
                }
                // Physical keyboard -> virtual pad (keyboard controller
                // mode): record held keys so the poll thread publishes
                // them as guest XInput/GameInput slot 0. This wiring was
                // missing: record_key had no caller in the window loop,
                // so Enter/Space/Tab never reached the guest.
                if let Some(shared) = &controller {
                    match event.r#type() {
                        NSEventType::KeyDown => {
                            // Warmup hold: record nothing for the guest
                            // pad, and swallow the key until its key-up
                            // so a repeat after release cannot leak it.
                            if warmup_hold.is_active()
                                || hold_swallowed_keys.contains(&event.keyCode())
                            {
                                hold_swallowed_keys.insert(event.keyCode());
                            } else {
                                shared.record_key(event.keyCode(), true);
                            }
                            consumed = true;
                        }
                        NSEventType::KeyUp => {
                            let swallowed = hold_swallowed_keys.remove(&event.keyCode());
                            if !swallowed {
                                shared.record_key(event.keyCode(), false);
                            }
                            consumed = true;
                        }
                        NSEventType::FlagsChanged => {
                            // Modifier keys (Shift, Control, Option,
                            // Command, Caps Lock) never produce
                            // keyDown/keyUp, so this is their only edge
                            // source. Warmup swallows them exactly like
                            // the key edges above.
                            if let Some((key_code, down)) =
                                modifier_keys.observe(event.keyCode(), event.modifierFlags())
                            {
                                if warmup_hold.is_active()
                                    || hold_swallowed_keys.contains(&key_code)
                                {
                                    if down {
                                        hold_swallowed_keys.insert(key_code);
                                    } else {
                                        hold_swallowed_keys.remove(&key_code);
                                    }
                                } else {
                                    shared.record_key(key_code, down);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if !consumed {
                    app.sendEvent(&event);
                }
            }

            // Keyboard-mode controller edges queued by the poll thread:
            // post each as a synthetic key event to this application.
            // This is the loop's only controller input region; `auto`
            // mode never reaches here because its edges stay empty.
            // While the warmup hold is active the edges are drained and
            // dropped instead: posting them would re-enter through the
            // gated KeyDown path as synthetic events, and the poll
            // thread's edge diff does not re-emit a still-held button.
            if let Some(shared) = &controller {
                if warmup_hold.is_active() {
                    let _ = shared.take_key_edges();
                } else {
                    for edge in shared.take_key_edges() {
                        post_synthetic_key(&app, &edge);
                    }
                }
            }

            // At most once per second of loop time, and logged only on
            // change; the sample is logging-only and alters no behavior.
            if last_thermal_check.elapsed() >= Duration::from_secs(1) {
                last_thermal_check = Instant::now();
                if let Some(current) = sample_thermal_power() {
                    if let Some(previous) = last_thermal_power
                        && previous != current
                    {
                        let (prev_state, prev_low_power) = previous;
                        let (state, low_power) = current;
                        eprintln!(
                            "[thermal] thermal_state {}->{} ({}->{}) low_power {}->{} elapsed={}s",
                            thermal_state_name(prev_state),
                            thermal_state_name(state),
                            prev_state,
                            state,
                            prev_low_power,
                            low_power,
                            window_started.elapsed().as_secs()
                        );
                    }
                    last_thermal_power = Some(current);
                }
            }

            // Legacy-path `[fps]` buckets: poll every loop turn so
            // elapsed seconds with no present still emit (empty
            // buckets), not only on the next successful present. In
            // display-link mode this sampler is disabled -- the
            // delegate owns the buckets -- so this is a no-op there.
            if fps_sampler.enabled() {
                // Legacy path maintains only the dropped total; the
                // delegate-only empty/budget/retire/pacing/stale/busy
                // counters and the tick counters stay `na`. The
                // presenter snapshot is read only when a bucket is due:
                // `stats()` sorts the on-glass window.
                let now = Instant::now();
                let presenter = fps_sampler
                    .bucket_due(now)
                    .then(|| PresenterSample::from_stats(&presenter.borrow().stats()));
                fps_sampler.note_counters(FpsCounters {
                    dropped: dropped_count,
                    presenter,
                    ..FpsCounters::default()
                });
                while let Some(bucket) = fps_sampler.poll(now) {
                    log_fps_bucket(&bucket, fps_mode, false);
                }
            }

            let minimized = window.isMiniaturized();
            // NSWindowOcclusionStateVisible (1 << 1) is clear when the
            // window is fully occluded; such frames skip encode below
            // (events are still drained at the top of the loop).
            let occluded = !window
                .occlusionState()
                .contains(NSWindowOcclusionState::Visible);
            if !minimized && !window.isVisible() {
                window_closed.store(true, Ordering::Release);
                break;
            }
            // With a display link driving presenting, pause it only while
            // minimized: an occluded window still ticks and drops its
            // frames (the callback owns that drop), because pausing on
            // occlusion halts mailbox drains and blocks a presenting
            // guest forever (live: `paused=true occluded=true`,
            // `presented=0`). Occlusion is logged below for visibility.
            if let Some((_, link)) = &display_link {
                let paused = minimized;
                if let Some(paused) = display_link_pause_change(last_link_paused, paused) {
                    eprintln!(
                        "[display-link] paused={paused} minimized={minimized} occluded={occluded} active={}",
                        app.isActive()
                    );
                    last_link_paused = Some(paused);
                    link.setPaused(paused);
                }
            }

            let scale = window.backingScaleFactor().max(1.0);
            if (layer.contentsScale() - scale).abs() > f64::EPSILON {
                layer.setContentsScale(scale);
            }
            let bounds = view.bounds();
            let observed_backing =
                retina_drawable_extent(bounds.size.width, bounds.size.height, scale);
            if !minimized
                && observed_backing.0 > 0
                && observed_backing.1 > 0
                && observed_backing != last_observed_backing
            {
                if observed_backing != presenter.borrow().extent() {
                    presenter
                        .borrow_mut()
                        .resize(observed_backing.0, observed_backing.1)
                        .map_err(|e| e.to_string())?;
                    #[cfg(feature = "diagnostics")]
                    eprintln!(
                        "[window] startup={target_w}x{target_h} drawable={}x{} scale={scale}",
                        observed_backing.0, observed_backing.1
                    );
                }
                last_observed_backing = observed_backing;
            }

            // Depth-2 mailbox: drain the newest queued packet (if
            // any) via shared helper, folding guest-side
            // supersessions into dropped. Counting them keeps
            // presented + dropped == frames sent by the guest. The
            // older slack packet stays queued for the next iteration.
            let mut drained_any = false;
            // Legacy mode (gate off): take the packet here and present
            // below. Link mode (gate on): the delegate callback already
            // drained/presented it during the wait above; fold any
            // supersessions it has not yet folded and report whether a
            // packet is still queued so termination waits for a tick.
            let latest = if display_link_enabled {
                // Do not fold `superseded` here: the delegate folds it
                // at drain time into its own counters (adopted at
                // teardown), and folding it into the legacy local too
                // would lose it when that local is overwritten.
                let state = lock_mailbox();
                if mailbox_has_packet(&state) {
                    drained_any = true;
                    let now = Instant::now();
                    last_drained_at = Some(now);
                    warmup_hold.observe_packet(now);
                }
                None
            } else {
                let mut state = lock_mailbox();
                let (latest, superseded) = drain_newest_packet(&mut state);
                dropped_count += superseded;
                if latest.is_some() {
                    drained_any = true;
                    let now = Instant::now();
                    last_drained_at = Some(now);
                    warmup_hold.observe_packet(now);
                }
                latest
            };
            if let Some(mut packet) = latest {
                if minimized {
                    dropped_count += 1;
                } else if occluded {
                    dropped_count += 1;
                    occluded_dropped_count += 1;
                } else {
                    // Acquire as late as possible: nextDrawable can
                    // block this (main) thread up to the layer's
                    // drawable timeout (~1 s) on a starved pool, so it
                    // runs only once a packet is actually in hand.
                    // The RefCell guard lives across encode+finish;
                    // no run-loop pump happens in between, so the
                    // display-link callback cannot re-enter it.
                    let mut presenter_guard = presenter.borrow_mut();
                    match presenter_guard.acquire_frame() {
                        Ok(mut frame) => {
                            // Order this queue behind the resolve before the
                            // presenting command buffer is committed, and
                            // queue the present-completion signal on drop.
                            let mut slot = packet.take_slot();
                            let mut ordering_error = None;
                            if let Some(guard) = &slot {
                                let (event, value) = guard.resolve_wait();
                                if let Err(error) = encode_queue_wait(&metal, &event, value) {
                                    ordering_error = Some(error);
                                }
                            }
                            let _completion = QueuedPresentCompletion {
                                slot: slot.take(),
                                gpu: Arc::clone(&metal),
                            };
                            // Texture packets take the zero-copy GPU
                            // path: the presenter's quad (or blit, when
                            // the target allows it) samples the
                            // producer's texture in place. A refused
                            // texture (wrong device, framebuffer-only,
                            // no ShaderRead, ...) drops this frame and
                            // is counted/logged -- there are no pixel
                            // bytes to fall back to. Pixel packets keep
                            // the original encode-and-fail behaviour.
                            let encoded = if let Some(error) = ordering_error {
                                Err(error)
                            } else {
                                match &packet {
                                    FramePacket::Pixels {
                                        pixels,
                                        width,
                                        height,
                                        ..
                                    } => frame
                                        .encode_present_rgba8_scaled(
                                            pixels,
                                            *width,
                                            *height,
                                            UpscaleFilter::Bilinear,
                                            aspect_fit,
                                        )
                                        .map_err(|e| e.to_string()),
                                    FramePacket::Texture { texture, .. } => frame
                                        .encode_texture_frame(
                                            texture,
                                            UpscaleFilter::Bilinear,
                                            aspect_fit,
                                        )
                                        .map_err(|e| e.to_string()),
                                }
                            };
                            match encoded {
                                Ok(_) => {
                                    frame.finish().map_err(|e| e.to_string())?;
                                    presented_count += 1;
                                    let presented_kind =
                                        if matches!(packet, FramePacket::Texture { .. }) {
                                            PresentedKind::Texture
                                        } else {
                                            PresentedKind::Pixels
                                        };
                                    if fps_sampler.enabled() {
                                        // The presenter is already
                                        // mutably borrowed by
                                        // `presenter_guard`, so the
                                        // snapshot goes through that
                                        // guard; read only when a
                                        // bucket is due.
                                        let now = Instant::now();
                                        let presenter = fps_sampler.bucket_due(now).then(|| {
                                            PresenterSample::from_stats(&presenter_guard.stats())
                                        });
                                        fps_sampler.note_counters(FpsCounters {
                                            dropped: dropped_count,
                                            presenter,
                                            ..FpsCounters::default()
                                        });
                                        if let Some(bucket) =
                                            fps_sampler.record_presented(now, presented_kind)
                                        {
                                            log_fps_bucket(&bucket, fps_mode, false);
                                        }
                                    }
                                    if presented_kind == PresentedKind::Texture {
                                        texture_presented_count += 1;
                                    }
                                    last_source_extent = (packet.width(), packet.height());
                                    if first_seq.is_none() {
                                        first_seq = Some(packet.sequence());
                                        let out = presenter_guard.extent();
                                        eprintln!(
                                            "[first-light] first guest frame presented on native CAMetalLayer: sequence={} source={}x{} output={}x{} scale={}x",
                                            packet.sequence(),
                                            packet.width(),
                                            packet.height(),
                                            out.0,
                                            out.1,
                                            scale
                                        );
                                    }
                                }
                                Err(error) if matches!(packet, FramePacket::Texture { .. }) => {
                                    dropped_count += 1;
                                    eprintln!(
                                        "[texture-present] texture encode refused, frame dropped: {error}"
                                    );
                                }
                                Err(error) => return Err(error.into()),
                            }
                        }
                        Err(error) => {
                            dropped_count += 1;
                            eprintln!("[first-light] drawable acquire skipped: {error}");
                        }
                    }
                }
                // Return the drained packet's pixel buffer to the spare
                // slot for the guest observer's next packet (texture
                // packets carry no CPU buffer and return `None`); this
                // covers the presented, texture-refused, minimized and
                // occluded paths alike, so capacity survives every drain.
                if let Some(buffer) = packet.into_pixel_buffer() {
                    let mut state = lock_mailbox();
                    stash_spare_pixel_buffer(&mut state, buffer);
                }
            }

            // Warmup hold release (see WarmupInputHold): the mailbox
            // lock is taken only once a time condition is due. The
            // swallowed-key set deliberately survives release; each
            // entry clears on its key-up in the event drain above.
            if warmup_hold.is_active() {
                let now = Instant::now();
                if warmup_hold.time_due(now) {
                    let mailbox_empty = !mailbox_has_packet(&lock_mailbox());
                    if warmup_hold.should_release(now, mailbox_empty) {
                        let elapsed = warmup_hold.elapsed(now);
                        warmup_hold.release();
                        eprintln!(
                            "[input-hold] warmup hold released after {:.1}s{}",
                            elapsed.as_secs_f64(),
                            if elapsed >= WARMUP_HOLD_CAP {
                                " (90s stuck-tail cap)"
                            } else {
                                " (first guest packet +3s drain)"
                            }
                        );
                    }
                }
            }

            if matches!(worker_state, WorkerState::Running) {
                worker_state = match done_rx.try_recv() {
                    Ok(state) => state,
                    Err(TryRecvError::Disconnected) => WorkerState::Failed,
                    Err(TryRecvError::Empty) => WorkerState::Running,
                };
            }

            if worker_state.should_stop(drained_any) {
                break;
            }
            // No sleep here: the next iteration's deadline-anchored wait
            // at the top of the loop blocks in AppKit / on the mailbox
            // condvar until the next event, packet, or frame deadline.
        }

        // Display-link teardown (no-op when the gate was off): pause
        // and invalidate before clearing the presenter flag, and read
        // the delegate counters only after invalidation -- the loop is
        // no longer pumping the run loop, so no callback can fire
        // between the invalidate and this read. The retained locals
        // themselves drop at scope end, releasing delegate and link.
        // In link mode the delegate did all presenting, so its
        // counters replace the (untouched) legacy locals here.
        if let Some((delegate, link)) = &display_link {
            link.setPaused(true);
            link.invalidate();
            presenter.borrow_mut().set_display_link_active(false);
            let counters = delegate.counters();
            presented_count = counters.presented;
            texture_presented_count = counters.texture_presented;
            dropped_count = counters.dropped;
            occluded_dropped_count = counters.occluded_dropped;
            first_seq = counters.first_sequence;
            last_source_extent = counters.last_source_extent;
            eprintln!(
                "[display-link] stopped ticks={} empty_ticks={} budget_missed={} retire_deferred={} presented={} pacing_deferred={} dropped_stale={}",
                delegate.tick_count(),
                counters.empty_ticks,
                counters.budget_missed_ticks,
                counters.retire_deferred,
                counters.presented,
                counters.pacing_deferred,
                counters.dropped_stale
            );
            if fps_enabled {
                let bucket = delegate.fps_flush(FpsCounters {
                    dropped: counters.dropped,
                    empty_ticks: Some(counters.empty_ticks),
                    budget_missed: Some(counters.budget_missed_ticks),
                    retire_deferred: Some(counters.retire_deferred),
                    pacing_deferred: Some(counters.pacing_deferred),
                    dropped_stale: Some(counters.dropped_stale),
                    present_busy: Some(counters.present_busy_total),
                    ticks: Some(counters.ticks),
                    dropped_ticks: Some(counters.dropped_ticks),
                    // `fps_flush` folds the last presenter snapshot.
                    presenter: None,
                });
                log_fps_bucket(&bucket, fps_mode, true);
            }
        }

        if fps_sampler.enabled() {
            fps_sampler.note_counters(FpsCounters {
                dropped: dropped_count,
                // The legacy path has no display-link ticks; the
                // presenter snapshot still feeds the GPU/on-glass tail.
                presenter: Some(PresenterSample::from_stats(&presenter.borrow().stats())),
                ..FpsCounters::default()
            });
            let bucket = fps_sampler.flush();
            log_fps_bucket(&bucket, fps_mode, true);
        }

        let flush_result = presenter.borrow().flush().map_err(|e| e.to_string());
        if let Err(error) = &flush_result {
            eprintln!("[present] final flush failed: {error}");
        }
        let stats = presenter.borrow().stats();
        // No explicit App Nap end here: `app_nap_activity`'s Drop
        // releases it when this scope exits, after teardown below.
        if stats.spatial_encoded_frames + stats.spatial_bypassed_frames > 0 {
            eprintln!(
                "window spatial scaling encoded={} bypassed={}",
                stats.spatial_encoded_frames, stats.spatial_bypassed_frames
            );
        }
        let output_extent = presenter.borrow().extent();
        window.close();
        let join_result = worker.join();

        // Fold any packet/supersessions still queued at exit (the
        // window-closed break above skips the in-loop take) so presented
        // + dropped still accounts for every frame the guest sent. On
        // the normal worker-finished path the mailbox is already empty
        // here and this adds zero.
        {
            let mut state = lock_mailbox();
            dropped_count += state.superseded;
            // Every packet still queued at exit (0, 1, or the depth-2
            // slack pair) was sent but never presented.
            dropped_count += state.queue.len() as u64;
            state.queue.clear();
        }

        eprintln!(
            "window presentation: presented {} guest frames on native CAMetalLayer (dropped {} stale frames, first_seq={:?}, source={}x{}, output={}x{}, avg_encode_us={:.1}, tex_allocs={}, tex_reuses={}, occluded_dropped={}, texture_presented={})",
            presented_count,
            dropped_count,
            first_seq,
            last_source_extent.0,
            last_source_extent.1,
            output_extent.0,
            output_extent.1,
            stats.average_encode_ns() as f64 / 1000.0,
            stats.source_texture_allocations,
            stats.source_texture_reuses,
            occluded_dropped_count,
            texture_presented_count
        );
        // On-glass cadence: snapshot_into maps the internal no-delta state
        // (min sentinel u64::MAX, max/last 0) to min/max/last all 0, and a
        // recorded delta is always > 0, so max == 0 means no delta yet.
        let delta_text = |value: u64| {
            if stats.max_present_delta_ns == 0 {
                "n/a".to_string()
            } else {
                value.to_string()
            }
        };
        eprintln!(
            "window presentation on-glass: frames_presented_on_glass={} frames_never_presented={} last_present_delta_ns={} min_present_delta_ns={} max_present_delta_ns={} recent_p50_p95_p99_ns={:?}",
            stats.frames_presented_on_glass,
            stats.frames_never_presented,
            delta_text(stats.last_present_delta_ns),
            delta_text(stats.min_present_delta_ns),
            delta_text(stats.max_present_delta_ns),
            stats.recent_present_percentiles_ns
        );

        match join_result {
            Ok(Ok(code)) => flush_result.map(|_| code).map_err(Into::into),
            Ok(Err(err)) => Err(err.into()),
            Err(_) => Err("guest worker thread panicked".into()),
        }
    })
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
pub fn run_with_window_config<F>(
    _config: PresentationConfig,
    _controller: Option<Arc<SharedState>>,
    _worker_fn: F,
) -> Result<ExitCode, Box<dyn Error>>
where
    F: FnOnce(WindowFrameObserver, Arc<AtomicBool>) -> Result<ExitCode, String> + Send + 'static,
{
    Err("--present-window requires native ARM64 macOS".into())
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
pub fn run_with_window_config_and_texture_observer<F>(
    _config: PresentationConfig,
    _controller: Option<Arc<SharedState>>,
    _worker_fn: F,
) -> Result<ExitCode, Box<dyn Error>>
where
    F: FnOnce(
            WindowFrameObserver,
            WindowTextureFrameObserver,
            Arc<AtomicBool>,
        ) -> Result<ExitCode, String>
        + Send
        + 'static,
{
    Err("--present-window requires native ARM64 macOS".into())
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn guest_worker_qos_class_constant_matches_apple_sys_qos_h() {
    assert_eq!(QOS_CLASS_USER_INITIATED, 0x19);
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn app_nap_activity_options_match_sdk_nsprocessinfo_h() {
    // SDK NSProcessInfo.h: NSActivityLatencyCritical = 0xFF00000000ULL
    // and NSActivityUserInitiated = (0x00FFFFFFULL |
    // NSActivityIdleSystemSleepDisabled), the latter bit already
    // inside 0x00FFFFFF. The present-window hold combines both.
    assert_eq!(NS_ACTIVITY_LATENCY_CRITICAL, 0xFF00_0000_00);
    assert_eq!(NS_ACTIVITY_USER_INITIATED, 0x00FF_FFFF);
    assert_eq!(NS_ACTIVITY_PRESENT_WINDOW, 0xFF_00FF_FFFF);
    assert_eq!(
        NS_ACTIVITY_PRESENT_WINDOW & NS_ACTIVITY_LATENCY_CRITICAL,
        NS_ACTIVITY_LATENCY_CRITICAL
    );
    assert_eq!(
        NS_ACTIVITY_PRESENT_WINDOW & NS_ACTIVITY_USER_INITIATED,
        NS_ACTIVITY_USER_INITIATED
    );
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn window_shortcut_fires_once_per_press_and_consumes_repeats() {
    // A fresh press fires the one-shot action.
    assert_eq!(
        window_shortcut("1", false),
        Some((WindowShortcut::Preset1080, true))
    );
    assert_eq!(
        window_shortcut("2", false),
        Some((WindowShortcut::Preset1440, true))
    );
    assert_eq!(
        window_shortcut("f", false),
        Some((WindowShortcut::ToggleFullScreen, true))
    );
    assert_eq!(
        window_shortcut("F", false),
        Some((WindowShortcut::ToggleFullScreen, true))
    );
    // Repeats from a held key stay consumed (the loop must not forward
    // them to AppKit) but perform nothing.
    for characters in ["1", "2", "f", "F"] {
        let (_, fire) = window_shortcut(characters, true).expect("shortcut key stays consumed");
        assert!(!fire, "{characters} repeat must not re-fire");
    }
    // Unrelated keys are not consumed by this path.
    assert_eq!(window_shortcut("x", false), None);
    assert_eq!(window_shortcut("", false), None);
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn modifier_flags_changed_tracks_each_side_and_caps_lock_lock_state() {
    use objc2_app_kit::NSEventModifierFlags as Flags;
    let mut keys = ModifierKeyState::default();

    // Modifier keys never arrive as keyDown: flagsChanged is their only
    // edge source. Each side is tracked separately even though both
    // share one aggregate flag.
    assert_eq!(keys.observe(0x38, Flags::Shift), Some((0x38, true)));
    assert_eq!(keys.observe(0x3C, Flags::Shift), Some((0x3C, true)));
    // Releasing the left Shift while the right one is still held keeps
    // the aggregate Shift flag set; only the per-key state yields the
    // correct up edge.
    assert_eq!(keys.observe(0x38, Flags::Shift), Some((0x38, false)));
    assert_eq!(keys.observe(0x3C, Flags::empty()), Some((0x3C, false)));
    // Option and Command edges, with the flags accumulating across keys.
    assert_eq!(keys.observe(0x3A, Flags::Option), Some((0x3A, true)));
    assert_eq!(
        keys.observe(0x37, Flags::Option | Flags::Command),
        Some((0x37, true))
    );
    assert_eq!(keys.observe(0x3A, Flags::Command), Some((0x3A, false)));
    // Caps Lock is a lock: the flag is the state, so a press with the
    // flag set is down and the next press (flag clear) is up.
    assert_eq!(keys.observe(0x39, Flags::CapsLock), Some((0x39, true)));
    assert_eq!(keys.observe(0x39, Flags::empty()), Some((0x39, false)));
    // A release for a key never seen down cannot fabricate a press.
    assert_eq!(keys.observe(0x3B, Flags::empty()), Some((0x3B, false)));
    // Ordinary keys stay on the keyDown/keyUp path.
    assert_eq!(keys.observe(0x00, Flags::Shift), None);
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn warmup_hold_releases_three_seconds_after_first_packet_when_drained() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut hold = WarmupInputHold::new(start, true);
    assert!(hold.is_active());
    // No packet yet: the drain condition cannot fire.
    assert!(!hold.should_release(start + Duration::from_secs(10), true));
    hold.observe_packet(start + Duration::from_secs(1));
    // Before the 3 s drain window, and while the mailbox is not empty.
    assert!(!hold.should_release(start + Duration::from_secs(3), true));
    assert!(!hold.should_release(start + Duration::from_secs(4), false));
    assert!(hold.should_release(start + Duration::from_secs(4), true));
    hold.release();
    assert!(!hold.is_active());
    assert!(!hold.should_release(start + Duration::from_secs(5), true));
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn warmup_hold_releases_at_the_ninety_second_cap_without_a_drain() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut hold = WarmupInputHold::new(start, true);
    hold.observe_packet(start);
    assert!(hold.time_due(start + WARMUP_HOLD_CAP));
    assert!(hold.should_release(start + WARMUP_HOLD_CAP, false));
    // A disabled hold never engages.
    let disabled = WarmupInputHold::new(start, false);
    assert!(!disabled.is_active());
    assert!(!disabled.should_release(start + WARMUP_HOLD_CAP, true));
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn fps_sampler_counts_presents_and_max_gap_per_bucket() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut sampler = FpsSampler::new(start, true);
    let frame = Duration::from_millis(33);
    // First present has no predecessor, so it contributes no gap.
    assert!(
        sampler
            .record_presented(start, PresentedKind::Pixels)
            .is_none()
    );
    assert!(
        sampler
            .record_presented(start + frame, PresentedKind::Pixels)
            .is_none()
    );
    // A 100 ms hitch inside the same bucket becomes its max gap.
    assert!(
        sampler
            .record_presented(
                start + frame + Duration::from_millis(100),
                PresentedKind::Pixels
            )
            .is_none()
    );
    let bucket = sampler
        .poll(start + Duration::from_secs(1))
        .expect("first bucket closes at 1s");
    assert_eq!(bucket.index, 0);
    assert_eq!(bucket.presented, 3);
    assert_eq!(bucket.presented_pixels, 3);
    assert_eq!(bucket.presented_texture, 0);
    assert_eq!(bucket.max_gap, Duration::from_millis(100));
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn fps_sampler_disabled_never_emits() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut sampler = FpsSampler::new(start, false);
    assert!(!sampler.enabled());
    assert!(
        sampler
            .record_presented(start + Duration::from_secs(5), PresentedKind::Pixels)
            .is_none()
    );
    assert!(sampler.poll(start + Duration::from_secs(5)).is_none());
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn fps_sampler_drains_empty_buckets_after_a_clock_jump() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut sampler = FpsSampler::new(start, true);
    assert!(
        sampler
            .record_presented(start, PresentedKind::Pixels)
            .is_none()
    );
    // Polling 3.5 s later drains one bucket per elapsed second: the
    // bucket holding the single present, then two empty ones.
    let now = start + Duration::from_millis(3500);
    let first = sampler.poll(now).expect("bucket 0 closes");
    assert_eq!((first.index, first.presented), (0, 1));
    assert_eq!((first.presented_pixels, first.presented_texture), (1, 0));
    let second = sampler.poll(now).expect("bucket 1 closes");
    assert_eq!((second.index, second.presented), (1, 0));
    assert_eq!((second.presented_pixels, second.presented_texture), (0, 0));
    let third = sampler.poll(now).expect("bucket 2 closes");
    assert_eq!((third.index, third.presented), (2, 0));
    assert_eq!((third.presented_pixels, third.presented_texture), (0, 0));
    // The remaining half second is not yet a full bucket.
    assert!(sampler.poll(now).is_none());
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn fps_sampler_attributes_boundary_present_to_the_new_bucket() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut sampler = FpsSampler::new(start, true);
    assert!(
        sampler
            .record_presented(start, PresentedKind::Pixels)
            .is_none()
    );
    // Present just past the boundary: the closed bucket keeps only
    // the first present, and the boundary present's 1 s gap lands in
    // the next bucket.
    let closed = sampler
        .record_presented(start + Duration::from_millis(1001), PresentedKind::Pixels)
        .expect("boundary present closes bucket 0");
    assert_eq!((closed.index, closed.presented), (0, 1));
    assert_eq!((closed.presented_pixels, closed.presented_texture), (1, 0));
    let flushed = sampler.flush();
    assert_eq!((flushed.index, flushed.presented), (1, 1));
    assert_eq!(
        (flushed.presented_pixels, flushed.presented_texture),
        (1, 0)
    );
    assert_eq!(flushed.max_gap, Duration::from_millis(1001));
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn fps_sampler_folds_counter_totals_as_per_bucket_deltas() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut sampler = FpsSampler::new(start, true);
    let counters = |dropped,
                    empty_ticks,
                    budget_missed,
                    retire_deferred,
                    pacing_deferred,
                    dropped_stale,
                    present_busy| {
        FpsCounters {
            dropped,
            empty_ticks,
            budget_missed,
            retire_deferred,
            pacing_deferred,
            dropped_stale,
            present_busy,
            ..FpsCounters::default()
        }
    };
    // Bucket 0: totals grow to dropped=2, empty=3, budget=1,
    // retire=4, pacing=5, dropped_stale=1 (a portion of dropped),
    // busy=12ms.
    sampler.note_counters(counters(
        2,
        Some(3),
        Some(1),
        Some(4),
        Some(5),
        Some(1),
        Some(Duration::from_millis(12)),
    ));
    let bucket0 = sampler
        .poll(start + Duration::from_secs(1))
        .expect("bucket 0 closes");
    assert_eq!(bucket0.dropped, 2);
    assert_eq!(bucket0.empty_ticks, Some(3));
    assert_eq!(bucket0.budget_missed, Some(1));
    assert_eq!(bucket0.retire_deferred, Some(4));
    assert_eq!(bucket0.pacing_deferred, Some(5));
    assert_eq!(bucket0.dropped_stale, Some(1));
    assert_eq!(bucket0.present_busy, Some(Duration::from_millis(12)));
    // Bucket 1: only the increments since the last snapshot count;
    // a `None` snapshot (legacy-style) leaves that counter unknown
    // for the bucket instead of fabricating a zero.
    sampler.note_counters(counters(5, None, Some(4), None, None, None, None));
    let flushed = sampler.flush();
    assert_eq!(flushed.dropped, 3);
    assert_eq!(flushed.empty_ticks, None);
    assert_eq!(flushed.budget_missed, Some(3));
    assert_eq!(flushed.retire_deferred, None);
    assert_eq!(flushed.pacing_deferred, None);
    assert_eq!(flushed.dropped_stale, None);
    assert_eq!(flushed.present_busy, None);
    // A disabled sampler folds nothing.
    let mut disabled = FpsSampler::new(start, false);
    disabled.note_counters(counters(
        9,
        Some(9),
        Some(9),
        Some(9),
        Some(9),
        Some(9),
        Some(Duration::from_millis(9)),
    ));
    let disabled_bucket = disabled.flush();
    assert_eq!(disabled_bucket.dropped, 0);
    assert_eq!(disabled_bucket.retire_deferred, None);
    assert_eq!(disabled_bucket.pacing_deferred, None);
    assert_eq!(disabled_bucket.dropped_stale, None);
    assert_eq!(disabled_bucket.present_busy, None);
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn fps_sampler_folds_retire_deferred_and_present_busy_deltas() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut sampler = FpsSampler::new(start, true);
    let counters = |retire_deferred, present_busy| FpsCounters {
        dropped: 0,
        empty_ticks: Some(0),
        budget_missed: Some(0),
        retire_deferred: Some(retire_deferred),
        pacing_deferred: Some(0),
        dropped_stale: Some(0),
        present_busy: Some(present_busy),
        ..FpsCounters::default()
    };
    // Bucket 0: the callback spent 5 ms in present calls and 2
    // ticks were retire-deferred.
    sampler.note_counters(counters(2, Duration::from_millis(5)));
    let bucket0 = sampler
        .poll(start + Duration::from_secs(1))
        .expect("bucket 0 closes");
    assert_eq!(bucket0.retire_deferred, Some(2));
    assert_eq!(bucket0.pacing_deferred, Some(0));
    assert_eq!(bucket0.present_busy, Some(Duration::from_millis(5)));
    // Bucket 1: totals unchanged (a present-free bucket on the
    // display-link path) -- known zeros, not `None`: the delegate
    // snapshot is always `Some`, so zero busy is measured, unlike
    // the legacy path's `None` above.
    sampler.note_counters(counters(2, Duration::from_millis(5)));
    let bucket1 = sampler
        .poll(start + Duration::from_secs(2))
        .expect("bucket 1 closes");
    assert_eq!(bucket1.retire_deferred, Some(0));
    assert_eq!(bucket1.present_busy, Some(Duration::ZERO));
    // Bucket 2 (tail flush): only the increments count.
    sampler.note_counters(counters(5, Duration::from_millis(15)));
    let flushed = sampler.flush();
    assert_eq!(flushed.retire_deferred, Some(3));
    assert_eq!(flushed.present_busy, Some(Duration::from_millis(10)));
    // The decomposition never feeds the presented split.
    assert_eq!(flushed.presented, 0);
    assert_eq!(
        flushed.presented,
        flushed.presented_pixels + flushed.presented_texture
    );
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn fps_sampler_counts_pixels_and_texture_presents_separately() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut sampler = FpsSampler::new(start, true);
    let frame = Duration::from_millis(33);
    // The Pixels route (the multiplane-present route in the wr114
    // log) increments both the total and the pixels split; a
    // Texture-route present increments the texture split instead.
    // Neither kind is filtered out of the total.
    assert!(
        sampler
            .record_presented(start, PresentedKind::Pixels)
            .is_none()
    );
    assert!(
        sampler
            .record_presented(start + frame, PresentedKind::Texture)
            .is_none()
    );
    assert!(
        sampler
            .record_presented(start + frame * 2, PresentedKind::Pixels)
            .is_none()
    );
    let bucket = sampler
        .poll(start + Duration::from_secs(1))
        .expect("first bucket closes at 1s");
    assert_eq!(bucket.presented, 3);
    assert_eq!(bucket.presented_pixels, 2);
    assert_eq!(bucket.presented_texture, 1);
    assert_eq!(
        bucket.presented,
        bucket.presented_pixels + bucket.presented_texture
    );
    // A boundary Texture present closes the empty bucket 1
    // untouched and lands in the fresh bucket's texture split only.
    let closed = sampler
        .record_presented(start + Duration::from_secs(2), PresentedKind::Texture)
        .expect("boundary present closes the empty bucket 1");
    assert_eq!((closed.index, closed.presented), (1, 0));
    assert_eq!((closed.presented_pixels, closed.presented_texture), (0, 0));
    let flushed = sampler.flush();
    assert_eq!((flushed.index, flushed.presented), (2, 1));
    assert_eq!(
        (flushed.presented_pixels, flushed.presented_texture),
        (0, 1)
    );
    // A disabled sampler records neither kind.
    let mut disabled = FpsSampler::new(start, false);
    assert!(
        disabled
            .record_presented(start, PresentedKind::Pixels)
            .is_none()
    );
    assert!(
        disabled
            .record_presented(start, PresentedKind::Texture)
            .is_none()
    );
    let flushed = disabled.flush();
    assert_eq!(
        (
            flushed.presented,
            flushed.presented_pixels,
            flushed.presented_texture
        ),
        (0, 0, 0)
    );
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn fps_sampler_ticks_conserve_tick_outcomes_in_every_bucket() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut sampler = FpsSampler::new(start, true);
    // Bucket 0: 10 presents plus 3 empty, 1 retire-deferred, 1
    // pacing-deferred and 1 dropped tick = 16 ticks.
    for i in 0..10 {
        assert!(
            sampler
                .record_presented(start + Duration::from_millis(i * 30), PresentedKind::Pixels,)
                .is_none()
        );
    }
    sampler.note_counters(FpsCounters {
        dropped: 1,
        empty_ticks: Some(3),
        budget_missed: Some(0),
        retire_deferred: Some(1),
        pacing_deferred: Some(1),
        dropped_stale: Some(0),
        present_busy: Some(Duration::ZERO),
        ticks: Some(16),
        dropped_ticks: Some(1),
        presenter: None,
    });
    let bucket0 = sampler
        .poll(start + Duration::from_secs(1))
        .expect("bucket 0 closes");
    assert_eq!(bucket0.ticks, Some(16));
    assert_eq!(bucket0.dropped_ticks, Some(1));
    assert_eq!(bucket0.tick_residual(), Some(0));
    assert_eq!(
        bucket0.ticks.unwrap(),
        bucket0.presented
            + bucket0.empty_ticks.unwrap()
            + bucket0.retire_deferred.unwrap()
            + bucket0.pacing_deferred.unwrap()
            + bucket0.dropped_ticks.unwrap()
    );
    // Bucket 1 folds only deltas: 4 presents, 2 empty, 1 retire, 0
    // pacing and 1 dropped tick = 8 ticks.
    for i in 0..4 {
        assert!(
            sampler
                .record_presented(
                    start + Duration::from_millis(1000 + i * 30),
                    PresentedKind::Texture,
                )
                .is_none()
        );
    }
    sampler.note_counters(FpsCounters {
        dropped: 1,
        empty_ticks: Some(5),
        budget_missed: Some(0),
        retire_deferred: Some(2),
        pacing_deferred: Some(1),
        dropped_stale: Some(0),
        present_busy: Some(Duration::ZERO),
        ticks: Some(24),
        dropped_ticks: Some(2),
        presenter: None,
    });
    let bucket1 = sampler.flush();
    assert_eq!(bucket1.ticks, Some(8));
    assert_eq!(bucket1.dropped_ticks, Some(1));
    assert_eq!(bucket1.tick_residual(), Some(0));
    // The residual detects a genuine mismatch in either direction.
    assert_eq!(tick_residual(30, 28, 0, 0, 0, 0), 2);
    assert_eq!(tick_residual(30, 30, 1, 0, 0, 0), -1);
    assert_eq!(tick_residual(30, 28, 1, 0, 0, 1), 0);
    // The legacy path carries no tick counters: unknown, not a
    // fabricated zero.
    let legacy = FpsSampler::new(start, true).flush();
    assert_eq!(legacy.ticks, None);
    assert_eq!(legacy.dropped_ticks, None);
    assert_eq!(legacy.tick_residual(), None);
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn fps_sampler_folds_presenter_gpu_and_on_glass_deltas() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut sampler = FpsSampler::new(start, true);
    let sample = |gpu_frames, gpu_ns, on_glass, never, percentiles: [u64; 3]| PresenterSample {
        gpu_frames,
        gpu_ns,
        on_glass_frames: on_glass,
        never_presented: never,
        present_p50_ns: percentiles[0],
        present_p95_ns: percentiles[1],
        present_p99_ns: percentiles[2],
    };
    sampler.note_counters(FpsCounters {
        presenter: Some(sample(3, 30_000_000, 5, 1, [10, 20, 30])),
        ..FpsCounters::default()
    });
    let bucket0 = sampler
        .poll(start + Duration::from_secs(1))
        .expect("bucket 0 closes");
    assert_eq!(bucket0.gpu_frames, Some(3));
    assert_eq!(bucket0.gpu_ns, Some(30_000_000));
    assert_eq!(bucket0.on_glass_frames, Some(5));
    assert_eq!(bucket0.never_presented, Some(1));
    assert_eq!(bucket0.present_percentiles_ns, Some([10, 20, 30]));
    // Bucket 1: only increments; the percentiles are the latest
    // window snapshot, not a delta.
    sampler.note_counters(FpsCounters {
        presenter: Some(sample(4, 50_000_000, 6, 2, [11, 22, 33])),
        ..FpsCounters::default()
    });
    let bucket1 = sampler
        .poll(start + Duration::from_secs(2))
        .expect("bucket 1 closes");
    assert_eq!(bucket1.gpu_frames, Some(1));
    assert_eq!(bucket1.gpu_ns, Some(20_000_000));
    assert_eq!(bucket1.on_glass_frames, Some(1));
    assert_eq!(bucket1.never_presented, Some(1));
    assert_eq!(bucket1.present_percentiles_ns, Some([11, 22, 33]));
    // No snapshot in the tail: unknown, not a fabricated zero.
    let flushed = sampler.flush();
    assert_eq!(flushed.gpu_frames, None);
    assert_eq!(flushed.gpu_ns, None);
    assert_eq!(flushed.on_glass_frames, None);
    assert_eq!(flushed.present_percentiles_ns, None);
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn fps_presenter_snapshot_runs_at_most_once_and_only_for_a_due_bucket() {
    use std::cell::Cell;
    use std::time::{Duration, Instant};
    let now = Instant::now();
    let calls = Cell::new(0u32);
    let mut sample = || {
        calls.set(calls.get() + 1);
        None
    };
    // Disabled sampler: the closure never runs.
    let disabled = Cell::new(FpsSampler::new(now, false));
    fps_note_presented(
        &disabled,
        "display-link",
        FpsCounters::default(),
        PresentedKind::Pixels,
        &mut sample,
    );
    assert_eq!(calls.get(), 0);
    // Enabled but inside the bucket: still no snapshot.
    let fresh = Cell::new(FpsSampler::new(now, true));
    fps_note_presented(
        &fresh,
        "display-link",
        FpsCounters::default(),
        PresentedKind::Pixels,
        &mut sample,
    );
    assert_eq!(calls.get(), 0);
    // A due bucket takes exactly one snapshot, however many catch-up
    // buckets the poll then drains.
    let due = Cell::new(FpsSampler::new(now - Duration::from_millis(1500), true));
    fps_note_presented(
        &due,
        "display-link",
        FpsCounters::default(),
        PresentedKind::Pixels,
        &mut sample,
    );
    assert_eq!(calls.get(), 1);
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn late_frame_wait_ends_immediately_and_reanchors_the_grid() {
    use std::time::{Duration, Instant};
    let base = Instant::now();
    let period = Duration::from_millis(16);
    // No anchor yet: wait one full period.
    let wait = frame_wait(None, base, period);
    assert_eq!(wait.deadline, base + period);
    assert!(!wait.late);
    // On the grid: the upcoming tick is the deadline.
    let wait = frame_wait(Some(base), base + Duration::from_millis(5), period);
    assert_eq!(wait.deadline, base + period);
    assert!(!wait.late);
    // At or past the tick: the wait ends immediately instead of being
    // pushed a full period ahead.
    for late_by in [
        Duration::ZERO,
        Duration::from_millis(1),
        Duration::from_millis(7),
    ] {
        let now = base + period + late_by;
        let wait = frame_wait(Some(base), now, period);
        assert_eq!(wait.deadline, now, "late wait at +{late_by:?}");
        assert!(wait.late, "late wait at +{late_by:?}");
    }
    // The caller consumes the passed tick by re-anchoring; the next
    // wait is a full period out (no drift, no spin).
    let now = base + period + Duration::from_millis(7);
    let wait = frame_wait(Some(now), now + Duration::from_millis(1), period);
    assert_eq!(wait.deadline, now + period);
    assert!(!wait.late);
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
fn test_packet(sequence: u64) -> FramePacket {
    FramePacket::Pixels {
        pixels: Vec::new(),
        width: 1,
        height: 1,
        sequence,
    }
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn mailbox_queue_retains_one_slack_frame_and_supersedes_only_when_full() {
    let mut state = MailboxState {
        queue: std::collections::VecDeque::new(),
        superseded: 0,
        spare_pixel_buffer: Vec::new(),
    };
    // Burst depth: six pushes (MAILBOX_QUEUE_CAPACITY) drop nothing.
    for seq in 1..=6 {
        assert!(queue_packet(&mut state, test_packet(seq)).is_none());
    }
    assert!(mailbox_has_packet(&state));
    assert_eq!(state.superseded, 0);
    // Seventh push on a full queue drops the OLDEST (seq 1) and counts it.
    let dropped =
        queue_packet(&mut state, test_packet(7)).expect("full queue supersedes the oldest packet");
    assert_eq!(dropped.sequence(), 1);
    assert_eq!(state.superseded, 1);
    // Drain is newest-first (seq 7), folds the superseded count out
    // exactly once, and retains the burst slack (seq 6 next).
    let (first, superseded) = drain_newest_packet(&mut state);
    assert_eq!(first.expect("newest packet").sequence(), 7);
    assert_eq!(superseded, 1);
    assert_eq!(state.superseded, 0);
    let (second, superseded) = drain_newest_packet(&mut state);
    assert_eq!(second.expect("slack packet").sequence(), 6);
    assert_eq!(superseded, 0);
    for seq in [5, 4, 3, 2] {
        let (next, _) = drain_newest_packet(&mut state);
        assert_eq!(next.expect("burst slack packet").sequence(), seq);
    }
    let (third, _) = drain_newest_packet(&mut state);
    assert!(third.is_none());
    assert!(!mailbox_has_packet(&state));
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn peek_newest_sequence_reads_newest_without_draining() {
    let mut state = MailboxState {
        queue: std::collections::VecDeque::new(),
        superseded: 0,
        spare_pixel_buffer: Vec::new(),
    };
    assert_eq!(peek_newest_sequence(&state), None);
    assert!(queue_packet(&mut state, test_packet(7)).is_none());
    assert!(queue_packet(&mut state, test_packet(9)).is_none());
    // Peek sees the newest packet and leaves both packets queued.
    assert_eq!(peek_newest_sequence(&state), Some(9));
    assert_eq!(state.queue.len(), 2);
    let (drained, _) = drain_newest_packet(&mut state);
    assert_eq!(drained.expect("newest packet").sequence(), 9);
    assert_eq!(peek_newest_sequence(&state), Some(7));
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn retire_gate_blocks_until_completed_covers_required_frame() {
    // No retirement is needed at or below the flight limit, however
    // little has completed.
    assert!(!retire_gate_blocks(1, 2, 0));
    assert!(!retire_gate_blocks(2, 2, 0));
    assert!(!retire_gate_blocks(3, 3, 0));
    // Past the limit the acquire retires through next - limit: with
    // limit 2, sequence 3 requires frame 1 completed, sequence 4
    // requires frame 2, and coverage is inclusive.
    assert!(retire_gate_blocks(3, 2, 0));
    assert!(!retire_gate_blocks(3, 2, 1));
    assert!(retire_gate_blocks(4, 2, 1));
    assert!(!retire_gate_blocks(4, 2, 2));
    // Limit 3 (env override): sequence 5 requires frame 2.
    assert!(retire_gate_blocks(5, 3, 1));
    assert!(!retire_gate_blocks(5, 3, 2));
    // Saturation-adjacent values do not wrap the subtraction.
    assert!(!retire_gate_blocks(u64::MAX, 2, u64::MAX - 2));
    assert!(retire_gate_blocks(u64::MAX, 2, u64::MAX - 3));
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn display_link_flight_limit_defaults_to_three_when_unset() {
    // Display-link mode: unset defaults to the drawable pool depth
    // (3), NOT the presenter's generic unset default (2) -- the
    // setup site injects `"3"` before presenter construction when
    // unset, so the live presenter agrees with this gate.
    let pool = xenora_metal::presentation::MAX_PRESENT_FRAMES_IN_FLIGHT as u64;
    assert_eq!(pool, 3);
    assert_eq!(display_link_flight_limit_from_env(None), 3);
    // An explicit `"2"` is still honored (the legacy A/B baseline),
    // as is an explicit `"3"`.
    assert_eq!(display_link_flight_limit_from_env(Some("2".into())), 2);
    assert_eq!(display_link_flight_limit_from_env(Some("3".into())), 3);
    // Values the presenter's construction refuses (so no delegate can
    // exist under them) fall back to the display-link default here.
    assert_eq!(display_link_flight_limit_from_env(Some("4".into())), 3);
    assert_eq!(display_link_flight_limit_from_env(Some("".into())), 3);
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn display_link_flight_limit_explicitly_two_matches_only_the_legacy_pin() {
    // Only the exact explicit `"2"` pin warns at display-link setup;
    // unset (default 3 injected), `"3"` (pool depth), and refused
    // values stay silent.
    assert!(display_link_flight_limit_explicitly_two(Some("2".into())));
    assert!(!display_link_flight_limit_explicitly_two(None));
    assert!(!display_link_flight_limit_explicitly_two(Some("3".into())));
    assert!(!display_link_flight_limit_explicitly_two(Some("".into())));
    assert!(!display_link_flight_limit_explicitly_two(Some("4".into())));
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn display_link_frame_rate_range_caps_guest_rate_to_display_maximum() {
    // The ordinary case: a 30 Hz guest on a 120 Hz display stays pinned
    // to 30 (equal min/max is the fixed-rate form Apple documents).
    assert_eq!(
        display_link_frame_rate_range(30.0, Some(120.0)),
        (30.0, 30.0, 30.0)
    );
    // The guest rate is configurable up to 240 Hz; a 120 Hz display must
    // never be asked for a range entirely above its capability.
    assert_eq!(
        display_link_frame_rate_range(240.0, Some(120.0)),
        (120.0, 120.0, 120.0)
    );
    // Exactly at the display maximum is not a cap.
    assert_eq!(
        display_link_frame_rate_range(60.0, Some(60.0)),
        (60.0, 60.0, 60.0)
    );
    // Unknown display rate (no screen yet, or AppKit reports 0): the
    // guest rate is requested unchanged.
    assert_eq!(
        display_link_frame_rate_range(240.0, None),
        (240.0, 240.0, 240.0)
    );
    assert_eq!(
        display_link_frame_rate_range(240.0, Some(0.0)),
        (240.0, 240.0, 240.0)
    );
    // A display slower than the guest still yields a valid fixed range.
    assert_eq!(
        display_link_frame_rate_range(30.0, Some(24.0)),
        (24.0, 24.0, 24.0)
    );
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn fps_sampler_catch_up_buckets_after_a_stall_fold_zero_deltas_not_na() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut sampler = FpsSampler::new(start, true);
    let counters = FpsCounters {
        dropped: 5,
        empty_ticks: Some(10),
        budget_missed: Some(1),
        retire_deferred: Some(2),
        pacing_deferred: Some(3),
        dropped_stale: Some(1),
        present_busy: Some(Duration::from_millis(12)),
        ..FpsCounters::default()
    };
    // Fold the snapshot, then a present landing >3 s after the bucket
    // anchor closes bucket 0 with the real deltas and lands in bucket 1.
    sampler.note_counters(counters);
    let now = start + Duration::from_millis(3500);
    let bucket0 = sampler
        .record_presented(now, PresentedKind::Pixels)
        .expect("stall present closes bucket 0");
    assert_eq!((bucket0.index, bucket0.presented), (0, 0));
    assert_eq!(bucket0.dropped, 5);
    assert_eq!(bucket0.empty_ticks, Some(10));
    assert_eq!(bucket0.retire_deferred, Some(2));
    assert_eq!(bucket0.pacing_deferred, Some(3));
    assert_eq!(bucket0.dropped_stale, Some(1));
    assert_eq!(bucket0.present_busy, Some(Duration::from_millis(12)));
    // Catch-up drain with the fixed helper sequence (re-fold the same
    // snapshot before each poll): bucket 1 holds the stall present
    // and bucket 2 is empty; both report known zero deltas, never
    // `na` (the pre-fix drain reset the fields to `None` after
    // bucket 0 and logged `presented=1 ... na`).
    let bucket1 = {
        sampler.note_counters(counters);
        sampler.poll(now).expect("bucket 1 closes in catch-up")
    };
    assert_eq!((bucket1.index, bucket1.presented), (1, 1));
    assert_eq!(bucket1.dropped, 0);
    assert_eq!(bucket1.empty_ticks, Some(0));
    assert_eq!(bucket1.budget_missed, Some(0));
    assert_eq!(bucket1.retire_deferred, Some(0));
    assert_eq!(bucket1.pacing_deferred, Some(0));
    assert_eq!(bucket1.dropped_stale, Some(0));
    assert_eq!(bucket1.present_busy, Some(Duration::ZERO));
    let bucket2 = {
        sampler.note_counters(counters);
        sampler.poll(now).expect("bucket 2 closes in catch-up")
    };
    assert_eq!((bucket2.index, bucket2.presented), (2, 0));
    assert_eq!(bucket2.empty_ticks, Some(0));
    assert_eq!(bucket2.present_busy, Some(Duration::ZERO));
    // The remaining half second is not yet a full bucket.
    sampler.note_counters(counters);
    assert!(sampler.poll(now).is_none());
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn retire_defer_tracker_marks_stale_once_per_packet_and_resets_per_packet() {
    let mut tracker = RetireDeferTracker::default();
    // The first DISPLAY_LINK_RETIRE_DEFER_MAX blocked ticks of one
    // packet defer; the next one reports Stale exactly once. The
    // packet is NOT dropped or reset: later blocked ticks for the
    // same packet defer again (kept queued for retry) without
    // re-charging the stale accounting.
    for _ in 0..DISPLAY_LINK_RETIRE_DEFER_MAX {
        assert_eq!(tracker.note_blocked(42), RetireDeferOutcome::Deferred);
    }
    assert_eq!(tracker.note_blocked(42), RetireDeferOutcome::Stale);
    for _ in 0..DISPLAY_LINK_RETIRE_DEFER_MAX {
        assert_eq!(tracker.note_blocked(42), RetireDeferOutcome::Deferred);
    }
    // A different packet (newer push or slack frame) starts fresh, so
    // a burst of fresh packets never inherits a stale count.
    let mut tracker = RetireDeferTracker::default();
    for _ in 0..DISPLAY_LINK_RETIRE_DEFER_MAX {
        assert_eq!(tracker.note_blocked(1), RetireDeferOutcome::Deferred);
    }
    assert_eq!(tracker.note_blocked(1), RetireDeferOutcome::Stale);
    assert_eq!(tracker.note_blocked(2), RetireDeferOutcome::Deferred);
    // An explicit reset (gate passed / frame presented) also restarts:
    // the same sequence can go stale again under a fresh count.
    tracker.reset();
    for _ in 0..DISPLAY_LINK_RETIRE_DEFER_MAX {
        assert_eq!(tracker.note_blocked(2), RetireDeferOutcome::Deferred);
    }
    assert_eq!(tracker.note_blocked(2), RetireDeferOutcome::Stale);
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn present_30hz_pacing_env_parse_mirrors_presenter() {
    // Only the exact `"1"` the presenter construction reads enables
    // the cap; every other value (including unset) leaves plain
    // vsync presenting untouched.
    assert!(present_30hz_pacing_from_env(Some("1".into())));
    assert!(!present_30hz_pacing_from_env(None));
    assert!(!present_30hz_pacing_from_env(Some("".into())));
    assert!(!present_30hz_pacing_from_env(Some("0".into())));
    assert!(!present_30hz_pacing_from_env(Some("true".into())));
    assert!(!present_30hz_pacing_from_env(Some("2".into())));
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn present_30hz_pacing_gate_blocks_inside_the_interval_only() {
    // Integer nanoseconds (100 s on the media timebase); the gate
    // itself compares integers only.
    let last: i64 = 100_000_000_000;
    // Unset cap: never blocks, whatever the spacing (plain vsync).
    assert!(!present_30hz_pacing_blocks(false, Some(last), last));
    assert!(!present_30hz_pacing_blocks(
        false,
        Some(last),
        last + 1_000_000
    ));
    // First present (no predecessor) is never blocked.
    assert!(!present_30hz_pacing_blocks(true, None, last));
    // Inside 1/30 s after the last present: blocked, including a
    // same-tick repeat and a tick one 60 Hz vsync later.
    assert!(present_30hz_pacing_blocks(true, Some(last), last));
    assert!(present_30hz_pacing_blocks(
        true,
        Some(last),
        last + 16_666_667
    ));
    assert!(present_30hz_pacing_blocks(
        true,
        Some(last),
        last + 32_000_000
    ));
    // At (within the grid epsilon of) and beyond 1/30 s: allowed.
    assert!(!present_30hz_pacing_blocks(
        true,
        Some(last),
        last + PRESENT_30HZ_MIN_INTERVAL_NS
    ));
    assert!(!present_30hz_pacing_blocks(
        true,
        Some(last),
        last + 34_000_000
    ));
    assert!(!present_30hz_pacing_blocks(
        true,
        Some(last),
        last + PRESENT_30HZ_MIN_INTERVAL_NS + 16_666_667
    ));
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn present_30hz_pacing_gate_admits_one_frame_per_two_60hz_ticks() {
    // Simulate a 60 Hz tick stream with the cap on, anchoring the
    // reference only on admitted ticks (the delegate's success path):
    // admission must settle at exactly one present per 1/30 s.
    // Tick sources stay on the API's f64 timebase and go through
    // the same conversion the delegate uses, so this covers
    // conversion + integer gate together.
    let mut last: Option<i64> = None;
    let mut admitted = 0u64;
    for tick in 0..60u64 {
        let target_ns = media_time_ns(tick as f64 / 60.0);
        if !present_30hz_pacing_blocks(true, last, target_ns) {
            admitted += 1;
            last = Some(target_ns);
        }
    }
    assert_eq!(admitted, 30);
    // Ticks 0, 2, ..., 58 admitted; tick 59 is one vsync after 58.
    assert_eq!(last, Some(966_666_667));
    // The same stream with the cap unset admits every tick.
    let mut last: Option<i64> = None;
    let mut admitted = 0u64;
    for tick in 0..60u64 {
        let target_ns = media_time_ns(tick as f64 / 60.0);
        if !present_30hz_pacing_blocks(false, last, target_ns) {
            admitted += 1;
            last = Some(target_ns);
        }
    }
    assert_eq!(admitted, 60);
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn present_30hz_pacing_gate_epsilon_grid_and_120hz_stream_admit_thirty() {
    // The float->integer conversion the delegate performs per
    // consulted tick (round to nearest ns).
    assert_eq!(media_time_ns(0.0), 0);
    assert_eq!(media_time_ns(1.5), 1_500_000_000);
    assert_eq!(media_time_ns(1.0 / 60.0), 16_666_667);
    let last: i64 = 100_000_000_000;
    // Epsilon grid: a nominally exact 1/30 s gap that computes a
    // hair under the interval (within the 0.5 ms tolerance) is
    // admitted, while one computing just outside the tolerance is
    // still blocked -- the tolerance absorbs grid/rounding error
    // without admitting a tick a full vsync early. The exact
    // threshold itself admits; one nanosecond under it blocks.
    assert!(!present_30hz_pacing_blocks(
        true,
        Some(last),
        last + PRESENT_30HZ_MIN_INTERVAL_NS - 400_000,
    ));
    assert!(present_30hz_pacing_blocks(
        true,
        Some(last),
        last + PRESENT_30HZ_MIN_INTERVAL_NS - 600_000,
    ));
    assert!(!present_30hz_pacing_blocks(
        true,
        Some(last),
        last + PRESENT_30HZ_MIN_INTERVAL_NS - PRESENT_30HZ_TARGET_EPSILON_NS,
    ));
    assert!(present_30hz_pacing_blocks(
        true,
        Some(last),
        last + PRESENT_30HZ_MIN_INTERVAL_NS - PRESENT_30HZ_TARGET_EPSILON_NS - 1,
    ));
    // A 120 Hz tick stream over one second admits exactly 30,
    // anchoring only on admitted ticks (the delegate's success
    // path): ticks 0, 4, ..., 116, never two presents closer than
    // 1/30 s apart (minus the epsilon above).
    let mut last: Option<i64> = None;
    let mut admitted = 0u64;
    let mut previous_admitted: Option<i64> = None;
    for tick in 0..120u64 {
        let target_ns = media_time_ns(tick as f64 / 120.0);
        if !present_30hz_pacing_blocks(true, last, target_ns) {
            if let Some(previous) = previous_admitted {
                assert!(
                    target_ns - previous
                        >= PRESENT_30HZ_MIN_INTERVAL_NS - PRESENT_30HZ_TARGET_EPSILON_NS,
                    "admitted presents closer than 1/30 s: {previous} -> {target_ns}"
                );
            }
            previous_admitted = Some(target_ns);
            admitted += 1;
            last = Some(target_ns);
        }
    }
    assert_eq!(admitted, 30);
    assert_eq!(last, Some(966_666_667));
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn drain_newest_stale_slack_keeps_newest_and_drops_only_slack_behind_it() {
    let mut state = MailboxState {
        queue: std::collections::VecDeque::new(),
        superseded: 0,
        spare_pixel_buffer: Vec::new(),
    };
    assert!(queue_packet(&mut state, test_packet(7)).is_none());
    assert!(queue_packet(&mut state, test_packet(9)).is_none());
    state.superseded = 3;
    // A stale peek (seq 7) whose newest has since become seq 9:
    // stale-replace nothing, queue and superseded accounting
    // untouched, so the fresh packet is not dropped in its place.
    let stale = drain_stale_slack_if_newest_sequence(&mut state, 7);
    assert!(stale.is_none());
    assert_eq!(state.queue.len(), 2);
    assert_eq!(state.superseded, 3);
    assert_eq!(peek_newest_sequence(&state), Some(9));
    // The matching newest sequence (seq 9) is KEPT queued untouched;
    // only the slack packet behind it (seq 7) is removed for the
    // caller to count as dropped_stale. The superseded count is not
    // folded here -- it stays for the normal drain that follows.
    let stale = drain_stale_slack_if_newest_sequence(&mut state, 9);
    assert_eq!(stale.expect("slack packet").sequence(), 7);
    assert_eq!(state.queue.len(), 1);
    assert_eq!(state.superseded, 3);
    assert_eq!(peek_newest_sequence(&state), Some(9));
    // With only the newest packet left, further stale-replacement
    // removes nothing: the freshest packet is never dropped here.
    let stale = drain_stale_slack_if_newest_sequence(&mut state, 9);
    assert!(stale.is_none());
    assert_eq!(peek_newest_sequence(&state), Some(9));
    // An empty queue never matches.
    state.queue.clear();
    let stale = drain_stale_slack_if_newest_sequence(&mut state, 7);
    assert!(stale.is_none());
}

fn display_link_requested(value: Option<&std::ffi::OsStr>, available: bool) -> bool {
    available && value.is_none_or(|v| v == "1")
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn display_link_defaults_to_available_and_respects_opt_out() {
    use std::ffi::OsStr;
    assert!(display_link_requested(None, true));
    assert!(!display_link_requested(None, false));
    assert!(!display_link_requested(Some(OsStr::new("0")), true));
    assert!(!display_link_requested(Some(OsStr::new("1")), false));
}

#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
#[test]
fn display_link_pause_applies_only_on_state_transitions() {
    // First turn applies (the loop has not set the property yet).
    assert_eq!(display_link_pause_change(None, false), Some(false));
    assert_eq!(display_link_pause_change(None, true), Some(true));
    // Unchanged desired state: no redundant property set.
    assert_eq!(display_link_pause_change(Some(false), false), None);
    assert_eq!(display_link_pause_change(Some(true), true), None);
    // Transitions apply exactly the new state.
    assert_eq!(display_link_pause_change(Some(false), true), Some(true));
    assert_eq!(display_link_pause_change(Some(true), false), Some(false));
}
