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
use std::cell::Cell;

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

/// Phase 0/A `CAMetalDisplayLink` spike state (opt-in via
/// `XENORA_DISPLAY_LINK=1`; inert otherwise, see the setup site in
/// `run_with_window_config_and_texture_observer`).
///
/// Borrow discipline: this is the only mutable tick state, and it is
/// private to the delegate object. The `Cell`s are mutated only from the
/// delegate callback itself, on the main run loop thread. The window
/// loop never borrows these ivars -- in particular never across
/// `nextEventMatchingMask_...`, the call during which run-loop callbacks
/// (including this delegate) fire and would re-enter an outstanding
/// borrow. The loop's one read is after teardown invalidation. There is
/// no shared `Rc<RefCell<...>>` state for the callback to alias.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
struct DisplayLinkSpikeIvars {
    window: Retained<NSWindow>,
    app: Retained<NSApplication>,
    tick_count: Cell<u64>,
    prev_target_timestamp: Cell<f64>,
    prev_target_presentation_timestamp: Cell<f64>,
    has_prev: Cell<bool>,
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
objc2::define_class!(
    // SAFETY:
    // - `NSObject` has no subclassing requirements relevant here.
    // - `DisplayLinkSpikeDelegate` does not implement `Drop`; the runtime
    //   releases the ivars when the last strong reference (the retained
    //   local in the window loop) drops at scope end.
    // - The class is main-thread-only, matching the main run loop the
    //   display link is added to, so callbacks cannot race setup given
    //   on that same thread.
    #[unsafe(super(NSObject))]
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DisplayLinkSpikeIvars]
    struct DisplayLinkSpikeDelegate;

    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    unsafe impl NSObjectProtocol for DisplayLinkSpikeDelegate {}

    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    unsafe impl CAMetalDisplayLinkDelegate for DisplayLinkSpikeDelegate {
        #[unsafe(method(metalDisplayLink:needsUpdate:))]
        fn metalDisplayLink_needsUpdate(
            &self,
            link: &CAMetalDisplayLink,
            update: &CAMetalDisplayLinkUpdate,
        ) {
            let ivars = self.ivars();
            let tick = ivars.tick_count.get() + 1;
            ivars.tick_count.set(tick);
            // Spike rule: never touch `update.drawable()` here. Phase A
            // must not present from the callback, and retaining the
            // pre-acquired drawable would starve the layer's drawable
            // pool; the system releases it when this callback returns.
            let target = update.targetTimestamp();
            let target_presentation = update.targetPresentationTimestamp();
            let (dt_target_ms, dt_presentation_ms) = if ivars.has_prev.get() {
                (
                    format!(
                        "{:.3}",
                        (target - ivars.prev_target_timestamp.get()) * 1000.0
                    ),
                    format!(
                        "{:.3}",
                        (target_presentation - ivars.prev_target_presentation_timestamp.get())
                            * 1000.0
                    ),
                )
            } else {
                ("n/a".to_string(), "n/a".to_string())
            };
            ivars.prev_target_timestamp.set(target);
            ivars
                .prev_target_presentation_timestamp
                .set(target_presentation);
            ivars.has_prev.set(true);
            let occluded = !ivars
                .window
                .occlusionState()
                .contains(NSWindowOcclusionState::Visible);
            eprintln!(
                "[display-link] tick={} dt_target_ms={} dt_presentation_ms={} target_timestamp={:.6} target_presentation_timestamp={:.6} occluded={} window_visible={} app_active={} link_paused={}",
                tick,
                dt_target_ms,
                dt_presentation_ms,
                target,
                target_presentation,
                occluded,
                ivars.window.isVisible(),
                ivars.app.isActive(),
                link.isPaused()
            );
        }
    }
);

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl DisplayLinkSpikeDelegate {
    fn new_spike(
        mtm: MainThreadMarker,
        window: Retained<NSWindow>,
        app: Retained<NSApplication>,
    ) -> Retained<Self> {
        let allocated: Allocated<Self> = mtm.alloc();
        let this = allocated.set_ivars(DisplayLinkSpikeIvars {
            window,
            app,
            tick_count: Cell::new(0),
            prev_target_timestamp: Cell::new(0.0),
            prev_target_presentation_timestamp: Cell::new(0.0),
            has_prev: Cell::new(false),
        });
        // SAFETY: `this` was just allocated with its ivars set; sending
        // `NSObject`'s `init` returns the retained, initialized object.
        unsafe { objc2::msg_send![super(this), init] }
    }

    fn tick_count(&self) -> u64 {
        self.ivars().tick_count.get()
    }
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

    // One queued guest frame: either the legacy CPU byte packet (one
    // `pixels.to_vec()` copy in the observer, made outside the
    // mailbox lock, then a `replaceRegion` upload in the presenter)
    // or a GPU texture packet (the producer's retained texture, zero
    // CPU copies; the presenter samples/blits it in place). Both
    // variants share the single latest-wins slot below, so the
    // superseded-accounting is identical either way.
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
    }

    // Latest-wins mailbox state: at most one queued packet. A guest-side
    // replacement of a still-queued packet increments `superseded`; the
    // window loop folds that count into its dropped total when it next
    // takes the packet, so presented + dropped == frames sent.
    struct MailboxState {
        packet: Option<FramePacket>,
        superseded: u64,
    }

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
            // makes this `to_vec` the single unavoidable owning copy:
            // the queued packet must outlive the caller's borrowed
            // frame. It runs under the submit lock only, never under
            // the mailbox lock.
            let _submit_guard = observer_submit_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let packet = FramePacket::Pixels {
                pixels: pixels.to_vec(),
                width,
                height,
                sequence,
            };
            // Brief mailbox-lock hold: move the packet into the slot
            // (no clone) and fold a superseded queued packet into the
            // dropped accounting here, under the lock, as before. The
            // replaced packet is dropped after the lock is released,
            // so freeing its frame buffer cannot stall the window
            // thread either.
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
            drop(replaced);
            guest_mailbox.1.notify_all();
        });

        // Texture twin of the pixel observer above: same closed check,
        // same submit serialization, same latest-wins slot, same
        // supersession accounting, and the same notify. The only
        // difference is the payload -- a retained texture clone (a
        // refcount bump, no texel copy) instead of a full-frame
        // `to_vec`. Dropping this observer (the legacy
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
                drop(replaced);
                guest_mailbox.1.notify_all();
            })
        };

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
        // Guest frame grid (~30 fps): the loop wait below expires on this
        // period anchored at the last drained frame instead of polling.
        const FRAME_PERIOD: Duration = Duration::from_micros(33_333);
        let mut last_drained_at: Option<Instant> = None;
        let lock_mailbox = || {
            mailbox
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        };

        // SAFETY: `NSDefaultRunLoopMode` is Foundation's immutable run-loop mode constant.
        let default_mode = unsafe { NSDefaultRunLoopMode };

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

        // Phase 0/A CAMetalDisplayLink spike, opt-in only: with
        // `XENORA_DISPLAY_LINK` unset or not `"1"` this is `None`, no
        // link is created, `set_display_link_active` is never called,
        // and the loop below is the legacy loop unchanged. When enabled
        // the link only counts ticks in its delegate (which never
        // presents and never touches `update.drawable()`); the legacy
        // loop still does all presenting for this phase.
        //
        // The delegate and link are retained strongly in this local for
        // the whole loop (the link's `delegate` property is weak, so
        // dropping either local early would silently stop ticks). The
        // loop body never borrows the delegate's ivars; see
        // `DisplayLinkSpikeIvars`. No app activation is performed here,
        // preserving the startup invariant above: Phase A's question is
        // precisely whether ticks fire while never activated.
        let display_link_spike = if std::env::var("XENORA_DISPLAY_LINK")
            .is_ok_and(|value| value == "1")
        {
            let delegate = DisplayLinkSpikeDelegate::new_spike(mtm, window.clone(), app.clone());
            let link = CAMetalDisplayLink::initWithMetalLayer(mtm.alloc(), &layer);
            link.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            link.setPreferredFrameLatency(2.0);
            link.setPreferredFrameRateRange(CAFrameRateRange {
                minimum: 30.0,
                maximum: 30.0,
                preferred: 30.0,
            });
            link.setPaused(false);
            let run_loop = NSRunLoop::currentRunLoop();
            // SAFETY: added on the main thread to that thread's current
            // run loop in common modes, matching the modes the legacy
            // loop pumps via `nextEventMatchingMask_...` below.
            unsafe { link.addToRunLoop_forMode(&run_loop, NSRunLoopCommonModes) };
            // Only after the link is on the run loop: this flag makes
            // the presenter refuse timed presents (which assert under an
            // active display link). No callback can interleave between
            // the add and this call, because callbacks only fire when
            // this thread pumps the run loop, i.e. inside the loop.
            presenter.set_display_link_active(true);
            let range = link.preferredFrameRateRange();
            let maximum_frames_per_second = match window.screen() {
                Some(screen) => screen.maximumFramesPerSecond().to_string(),
                None => "unavailable".to_string(),
            };
            eprintln!(
                "[display-link] spike enabled XENORA_DISPLAY_LINK=1 latency={} range_readback={}/{}/{} maximumFramesPerSecond={} app_active={} occluded={}",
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
            let mut first_event = None;
            if mailbox_pending || worker_finished {
                first_event = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask::Any,
                    Some(&NSDate::distantPast()),
                    default_mode,
                    true,
                );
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
                    NSDate::distantPast()
                } else {
                    NSDate::dateWithTimeIntervalSinceNow(remaining.as_secs_f64())
                };
                first_event = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask::Any,
                    Some(&expiration),
                    default_mode,
                    true,
                );
                if first_event.is_none() {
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
            }

            // Handle the event the blocking wait returned (if any), then
            // drain the rest non-blockingly as before.
            let mut pending_event = first_event;
            while let Some(event) = pending_event.take().or_else(|| {
                app.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask::Any,
                    Some(&NSDate::distantPast()),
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
                            shared.record_key(event.keyCode(), true);
                            consumed = true;
                        }
                        NSEventType::KeyUp => {
                            shared.record_key(event.keyCode(), false);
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
            if let Some(shared) = &controller {
                for edge in shared.take_key_edges() {
                    post_synthetic_key(&app, &edge);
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
                if observed_backing != presenter.extent() {
                    presenter
                        .resize(observed_backing.0, observed_backing.1)
                        .map_err(|e| e.to_string())?;
                }
                last_observed_backing = observed_backing;
            }

            // Latest-wins mailbox: take the sole queued packet (if any),
            // folding guest-side supersessions into dropped. Counting
            // them keeps presented + dropped == frames sent by the guest.
            let mut drained_any = false;
            let latest = {
                let mut state = lock_mailbox();
                dropped_count += state.superseded;
                state.superseded = 0;
                let latest = state.packet.take();
                if latest.is_some() {
                    drained_any = true;
                    last_drained_at = Some(Instant::now());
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
                    match presenter.acquire_frame() {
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
                                        let out = presenter.extent();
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

        // Spike teardown (no-op when the gate was off): pause and
        // invalidate before clearing the presenter flag, and read the
        // final tick count only after invalidation -- the loop is no
        // longer pumping the run loop, so no callback can fire between
        // the invalidate and this read. The retained locals themselves
        // drop at scope end, releasing delegate and link.
        if let Some((delegate, link)) = &display_link_spike {
            link.setPaused(true);
            link.invalidate();
            presenter.set_display_link_active(false);
            eprintln!(
                "[display-link] spike stopped ticks={} (no callback presented)",
                delegate.tick_count()
            );
        }

        presenter.flush().map_err(|e| e.to_string())?;
        let stats = presenter.stats();
        if stats.spatial_encoded_frames + stats.spatial_bypassed_frames > 0 {
            eprintln!(
                "window spatial scaling encoded={} bypassed={}",
                stats.spatial_encoded_frames, stats.spatial_bypassed_frames
            );
        }
        let output_extent = presenter.extent();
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
