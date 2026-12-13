// SPDX-License-Identifier: GPL-3.0-or-later

//! Live native macOS `NSWindow` + `CAMetalLayer` presentation loop for `xenora run --present-window`.

use std::error::Error;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use xenora::hosted_graphics::{
    PresentationConfig, WindowFrameObserver, WindowTextureFrameObserver,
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
use objc2_app_kit::{NSApplication, NSWindow, NSWindowOcclusionState};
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
/// single latest-wins slot below, so the superseded-accounting is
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
        texture: xenora_metal::presentation::TextureFrameSource,
        width: usize,
        height: usize,
        sequence: u64,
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
}

/// Latest-wins mailbox state: at most one queued packet. A guest-side
/// replacement of a still-queued packet increments `superseded`; the
/// presenter (window loop, or the display-link delegate callback when
/// `XENORA_DISPLAY_LINK=1`) folds that count into its dropped total
/// when it next takes the packet, so presented + dropped == frames sent.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
struct MailboxState {
    packet: Option<FramePacket>,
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

/// `CAMetalDisplayLink` delegate state (opt-in via
/// `XENORA_DISPLAY_LINK=1`; inert otherwise, see the setup site in
/// `run_with_window_config_and_texture_observer`).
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
    mailbox: Mailbox,
    aspect_fit: Option<(usize, usize)>,
    tick_count: Cell<u64>,
    prev_target_timestamp: Cell<f64>,
    prev_target_presentation_timestamp: Cell<f64>,
    has_prev: Cell<bool>,
    presented_count: Cell<u64>,
    texture_presented_count: Cell<u64>,
    dropped_count: Cell<u64>,
    occluded_dropped_count: Cell<u64>,
    first_sequence: Cell<Option<u64>>,
    last_source_extent: Cell<(usize, usize)>,
    empty_ticks: Cell<u64>,
    budget_missed_ticks: Cell<u64>,
    acquire_refused_logged: Cell<bool>,
    encode_refused_logged: Cell<bool>,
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

            // Pause-when-occluded is driven by the window loop (it owns
            // the link there); the callback re-checks so a tick racing
            // the pause never encodes into an occluded window. The
            // drawable for this tick is left untouched and the system
            // releases it on return.
            let occluded = ivars.window.isMiniaturized()
                || !ivars
                    .window
                    .occlusionState()
                    .contains(NSWindowOcclusionState::Visible);
            if occluded {
                if !link.isPaused() {
                    link.setPaused(true);
                }
                // Fold any queued packet into the dropped accounting
                // exactly as the legacy occluded path does (the loop
                // normally pauses the link first, so ticks while
                // occluded should be rare).
                let drained = {
                    let mut state = ivars
                        .mailbox
                        .0
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let superseded = state.superseded;
                    state.superseded = 0;
                    ivars
                        .dropped_count
                        .set(ivars.dropped_count.get() + superseded);
                    state.packet.take()
                };
                if let Some(packet) = drained {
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

            // Drain the latest-wins mailbox (folding guest-side
            // supersessions into dropped, as the legacy loop does).
            // With no frame queued this tick presents nothing: the
            // tick's drawable is released unused when we return.
            let packet = {
                let mut state = ivars
                    .mailbox
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let superseded = state.superseded;
                state.superseded = 0;
                ivars
                    .dropped_count
                    .set(ivars.dropped_count.get() + superseded);
                state.packet.take()
            };
            let Some(packet) = packet else {
                ivars.empty_ticks.set(ivars.empty_ticks.get() + 1);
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
            // Stringified errors: MetalError::new is crate-private to
            // xenora-metal, so the borrow-refusal tick cannot build one.
            let mut acquire_refused = false;
            let result: Result<xenora_metal::PresentedFrame, String> =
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
                            .present_texture_with_drawable(
                                drawable.as_ref(),
                                &texture.0,
                                UpscaleFilter::Bilinear,
                                ivars.aspect_fit,
                            )
                            .map_err(|e| e.to_string()),
                    },
                    Err(_) => {
                        acquire_refused = true;
                        Err(
                            "presenter borrowed by the window loop during display-link tick"
                                .to_string(),
                        )
                    }
                };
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
                    // silently dropping.
                    ivars.dropped_count.set(ivars.dropped_count.get() + 1);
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
                    "[display-link] tick={} dt_target_ms={:.3} dt_presentation_ms={:.3} target_timestamp={:.6} target_presentation_timestamp={:.6} budget_ms={:.3} app_active={} link_paused={} presented={} empty_ticks={} budget_missed={}",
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
                    ivars.budget_missed_ticks.get()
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
        mailbox: Mailbox,
        aspect_fit: Option<(usize, usize)>,
    ) -> Retained<Self> {
        let allocated: Allocated<Self> = mtm.alloc();
        let this = allocated.set_ivars(DisplayLinkIvars {
            window,
            app,
            presenter,
            mailbox,
            aspect_fit,
            tick_count: Cell::new(0),
            prev_target_timestamp: Cell::new(0.0),
            prev_target_presentation_timestamp: Cell::new(0.0),
            has_prev: Cell::new(false),
            presented_count: Cell::new(0),
            texture_presented_count: Cell::new(0),
            dropped_count: Cell::new(0),
            occluded_dropped_count: Cell::new(0),
            first_sequence: Cell::new(None),
            last_source_extent: Cell::new((0, 0)),
            empty_ticks: Cell::new(0),
            budget_missed_ticks: Cell::new(0),
            acquire_refused_logged: Cell::new(false),
            encode_refused_logged: Cell::new(false),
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
        }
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

/// Begin an `NSActivityUserInitiated` App Nap assertion for the
/// present-window session and return the retained token (plus the
/// `NSProcessInfo` singleton it must be ended on), or `None` when the
/// selectors are unavailable. Without it, App Nap can throttle the
/// guest worker/run loop timers while the window is backgrounded.
/// `objc2-foundation`'s typed `NSProcessInfo` activity API is behind
/// a feature this crate does not enable, so this uses the same
/// respondsToSelector-guarded `msg_send` idiom as the thermal sampler
/// below. Options value is `NSActivityUserInitiated`
/// (`0x00FFFFFF`, which already includes `IdleSystemSleepDisabled`).
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn begin_app_nap_activity() -> Option<(
    Retained<objc2::runtime::AnyObject>,
    Retained<objc2::runtime::AnyObject>,
)> {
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
    // NSActivityUserInitiated bitmask and reason is a valid NSString.
    let token: Option<Retained<AnyObject>> =
        unsafe { msg_send![&*info, beginActivityWithOptions: 0x00FF_FFFFu64, reason: &*reason] };
    let token = token?;
    Some((info, token))
}

/// End an activity begun by [`begin_app_nap_activity`]. Safe to call
/// with the exact retained pair it returned; a no-op otherwise.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn end_app_nap_activity(
    pair: &(
        Retained<objc2::runtime::AnyObject>,
        Retained<objc2::runtime::AnyObject>,
    ),
) {
    use objc2::msg_send;
    // SAFETY: `token` was returned by this info's
    // beginActivityWithOptions:reason: in begin_app_nap_activity.
    let _: () = unsafe { msg_send![&*pair.0, endActivity: &*pair.1] };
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

        let metal = NativeCompute::new().map_err(|e| e.to_string())?;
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
        // UserInitiated activity so App Nap does not throttle the
        // guest worker / run-loop timers while the window is merely
        // backgrounded. Best-effort: unavailable selectors log once
        // and the session runs without the assertion. Ended at
        // teardown (after the loop); early `?` exits drop the token
        // and the assertion dies with the process.
        let app_nap_activity = begin_app_nap_activity();
        match &app_nap_activity {
            Some(_) => eprintln!("[present-window] App Nap activity held (UserInitiated)"),
            None => eprintln!("[present-window] App Nap activity unavailable"),
        }

        // Non-blocking guest -> window mailbox: the guest side replaces
        // any queued packet under a briefly held lock and never waits for
        // the window loop (the previous bounded sync_channel send could
        // stall the guest when the window fell behind). The window side
        // waits on the condvar with a timeout tied to the frame deadline
        // (see the loop below).
        let mailbox = Arc::new((
            Mutex::new(MailboxState {
                packet: None,
                superseded: 0,
                spare_pixel_buffer: Vec::new(),
            }),
            Condvar::new(),
        ));
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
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
            // Brief mailbox-lock hold: move the packet into the slot
            // (no clone) and fold a superseded queued packet into the
            // dropped accounting here, under the lock, as before. The
            // replaced packet is handled after the lock is released,
            // so recycling its buffer cannot stall the window thread.
            let replaced = {
                let mut state = guest_mailbox
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let replaced = state.packet.replace(packet);
                if replaced.is_some() {
                    state.superseded += 1;
                }
                replaced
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
        // same submit serialization, same latest-wins slot, same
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
            Arc::new(move |texture, width, height, sequence| {
                if worker_closed.load(Ordering::Acquire) {
                    return;
                }
                // Shared with the pixel observer so a pixel and a
                // texture packet racing for the single slot still queue
                // in call order; the retained-texture clone and the
                // replaced packet's release happen outside the mailbox
                // lock (see the pixel observer).
                let _submit_guard = texture_submit_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let packet = FramePacket::Texture {
                    texture: texture.clone(),
                    width,
                    height,
                    sequence,
                };
                let replaced = {
                    let mut state = guest_mailbox
                        .0
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let replaced = state.packet.replace(packet);
                    if replaced.is_some() {
                        state.superseded += 1;
                    }
                    replaced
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
                let _ = done_tx.send(());
                outcome
            })?;

        let mut presented_count = 0u64;
        let mut texture_presented_count = 0u64;
        let mut dropped_count = 0u64;
        let mut occluded_dropped_count = 0u64;
        let mut first_seq: Option<u64> = None;
        let mut last_source_extent = (0usize, 0usize);
        let mut worker_finished = false;
        // Key codes pressed while the warmup hold is active (or still
        // down from it after release). Their repeats are not recorded
        // and their key-up does not touch the shared state; removal
        // happens only on that key-up.
        let mut hold_swallowed_keys = std::collections::BTreeSet::<u16>::new();
        // Guest frame grid: the loop wait below expires on this period
        // anchored at the last drained frame instead of polling. Single
        // source of truth is `xenora_loader::scheduler::GUEST_FRAME_INTERVAL`
        // (30 Hz -> 33,333 us, the title's display-rate table entry; see
        // the oracle rule in `crates/loader/src/scheduler.rs`). Never a
        // local literal here: present pacing must not diverge from the
        // scheduler's injected-clock frame interval, or the guest sim
        // (whose shortest step is 1/rate) runs at a multiple of its speed.
        const FRAME_PERIOD: Duration = xenora_loader::scheduler::GUEST_FRAME_INTERVAL;
        debug_assert_eq!(
            FRAME_PERIOD.as_micros(),
            u128::from(xenora_loader::scheduler::GUEST_FRAME_INTERVAL_US)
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

        // CAMetalDisplayLink-driven presenting, opt-in only: with
        // `XENORA_DISPLAY_LINK` unset or not `"1"` this is `None`, no
        // link is created, `set_display_link_active` is never called,
        // and the loop below is the legacy loop unchanged. When
        // enabled the delegate callback drains the mailbox and
        // encodes + plain-presents into `update.drawable()` on each
        // tick (plain `presentDrawable:` because timed presents assert
        // under an active link); the loop below then only pumps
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
        let display_link_enabled =
            std::env::var("XENORA_DISPLAY_LINK").is_ok_and(|value| value == "1");
        let display_link = if display_link_enabled {
            let delegate = DisplayLinkDelegate::new(
                mtm,
                window.clone(),
                app.clone(),
                Rc::clone(&presenter),
                Arc::clone(&mailbox),
                aspect_fit,
            );
            let link = CAMetalDisplayLink::initWithMetalLayer(mtm.alloc(), &layer);
            link.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            link.setPreferredFrameLatency(display_link_preferred_frame_latency());
            // Pin the display link to the same 30 Hz guest interval as
            // the legacy `FRAME_PERIOD` grid above (single source:
            // `xenora_loader::scheduler::GUEST_FRAME_RATE_HZ`). Raising
            // this to the display's 60/120 Hz without the guest sim's
            // own rate site would double/quadruple game speed — the
            // longroad oracle's `Kind::SimRate` rule.
            let guest_frame_rate_hz = xenora_loader::scheduler::GUEST_FRAME_RATE_HZ as f32;
            link.setPreferredFrameRateRange(CAFrameRateRange {
                minimum: guest_frame_rate_hz,
                maximum: guest_frame_rate_hz,
                preferred: guest_frame_rate_hz,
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
            if range.preferred != guest_frame_rate_hz {
                eprintln!(
                    "[display-link] WARNING: preferred frame rate readback {} Hz diverged from the guest frame-interval rate {} Hz (xenora_loader::scheduler::GUEST_FRAME_RATE_HZ); present pacing and guest sim interval disagree, so guest speed may be wrong",
                    range.preferred, guest_frame_rate_hz
                );
            }
            let maximum_frames_per_second = match window.screen() {
                Some(screen) => screen.maximumFramesPerSecond().to_string(),
                None => "unavailable".to_string(),
            };
            eprintln!(
                "[display-link] enabled XENORA_DISPLAY_LINK=1 latency={} range_readback={}/{}/{} maximumFramesPerSecond={} app_active={} occluded={}",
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

        loop {
            if pending_fullscreen {
                pending_fullscreen = false;
                window.toggleFullScreen(None);
                eprintln!("[window] fullscreen requested at startup (key f toggles)");
            }
            // Deadline-anchored wait (replaces the distantPast poll plus
            // 4 ms sleep, ~250 wakeups/s even when idle): when no packet
            // is queued, block in AppKit until the next event or the
            // frame deadline on the FRAME_PERIOD grid from the last
            // drained frame (now + one period when no frame has arrived
            // yet or the grid point already passed under a slow guest).
            // If that expires with no event, wait on the mailbox condvar
            // for a guest packet for at most one more period past the
            // AppKit deadline: a packet landing mid-wait wakes instantly,
            // idle wakeups stay bounded, and queued AppKit events are
            // delayed by at most that bounded period. A queued packet or
            // a finished worker makes the AppKit call non-blocking.
            let mailbox_pending = lock_mailbox().packet.is_some();
            let first_event = if !display_link_enabled && (mailbox_pending || worker_finished) {
                app.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask::Any,
                    Some(&distant_past),
                    default_mode,
                    true,
                )
            } else {
                let now = Instant::now();
                let frame_deadline = match last_drained_at {
                    Some(last) => match last.checked_add(FRAME_PERIOD) {
                        Some(deadline) if deadline > now => deadline,
                        _ => now.checked_add(FRAME_PERIOD).unwrap_or(now),
                    },
                    None => now.checked_add(FRAME_PERIOD).unwrap_or(now),
                };
                let remaining = frame_deadline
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
                if timed_event.is_none() && !display_link_enabled {
                    let condvar_deadline = frame_deadline
                        .checked_add(FRAME_PERIOD)
                        .unwrap_or(frame_deadline);
                    let mut state = lock_mailbox();
                    while state.packet.is_none() {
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
                {
                    match chars.to_string().as_str() {
                        "1" => {
                            apply_preset_without_restart(PresentationPreset::P1080);
                            consumed = true;
                        }
                        "2" => {
                            apply_preset_without_restart(PresentationPreset::P1440);
                            consumed = true;
                        }
                        "f" | "F" => {
                            app.activate();
                            window.toggleFullScreen(None);
                            consumed = true;
                        }
                        _ => {}
                    }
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
            // With a display link driving presenting, pause it while
            // occluded/minimized (the callback also guards, but
            // pausing stops ticks entirely instead of burning them).
            if let Some((_, link)) = &display_link {
                link.setPaused(minimized || occluded);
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
                }
                last_observed_backing = observed_backing;
            }

            // Latest-wins mailbox: take the sole queued packet (if any),
            // folding guest-side supersessions into dropped. Counting
            // them keeps presented + dropped == frames sent by the guest.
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
                if state.packet.is_some() {
                    drained_any = true;
                    let now = Instant::now();
                    last_drained_at = Some(now);
                    warmup_hold.observe_packet(now);
                }
                None
            } else {
                let mut state = lock_mailbox();
                dropped_count += state.superseded;
                state.superseded = 0;
                let latest = state.packet.take();
                if latest.is_some() {
                    drained_any = true;
                    let now = Instant::now();
                    last_drained_at = Some(now);
                    warmup_hold.observe_packet(now);
                }
                latest
            };
            if let Some(packet) = latest {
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
                            // Texture packets take the zero-copy GPU
                            // path: the presenter's quad (or blit, when
                            // the target allows it) samples the
                            // producer's texture in place. A refused
                            // texture (wrong device, framebuffer-only,
                            // no ShaderRead, ...) drops this frame and
                            // is counted/logged -- there are no pixel
                            // bytes to fall back to. Pixel packets keep
                            // the original encode-and-fail behaviour.
                            let encoded = match &packet {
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
                                    .encode_present_texture(
                                        &texture.0,
                                        UpscaleFilter::Bilinear,
                                        aspect_fit,
                                    )
                                    .map_err(|e| e.to_string()),
                            };
                            match encoded {
                                Ok(_) => {
                                    frame.finish().map_err(|e| e.to_string())?;
                                    presented_count += 1;
                                    if matches!(packet, FramePacket::Texture { .. }) {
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
                    let mailbox_empty = lock_mailbox().packet.is_none();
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

            if !worker_finished {
                match done_rx.try_recv() {
                    Ok(()) | Err(TryRecvError::Disconnected) => {
                        worker_finished = true;
                    }
                    Err(TryRecvError::Empty) => {}
                }
            }

            if worker_finished && !drained_any {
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
                "[display-link] stopped ticks={} empty_ticks={} budget_missed={} presented={}",
                delegate.tick_count(),
                counters.empty_ticks,
                counters.budget_missed_ticks,
                counters.presented
            );
        }

        presenter.borrow().flush().map_err(|e| e.to_string())?;
        let stats = presenter.borrow().stats();
        if let Some(pair) = &app_nap_activity {
            end_app_nap_activity(pair);
        }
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
            if state.packet.take().is_some() {
                dropped_count += 1;
            }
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
            Ok(Ok(code)) => Ok(code),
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
