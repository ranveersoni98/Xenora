// SPDX-License-Identifier: GPL-3.0-or-later

//! Live native macOS `NSWindow` + `CAMetalLayer` presentation loop for `xenora run --present-window`.

use std::error::Error;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use xenora::hosted_graphics::{PresentationConfig, WindowFrameObserver};

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub fn run_with_window_config<F>(
    config: PresentationConfig,
    worker_fn: F,
) -> Result<ExitCode, Box<dyn Error>>
where
    F: FnOnce(WindowFrameObserver, Arc<AtomicBool>) -> Result<ExitCode, String> + Send + 'static,
{
    use std::sync::mpsc::{self, TryRecvError};
    use std::thread;
    use std::time::{Duration, Instant};

    use objc2::MainThreadMarker;
    use objc2::msg_send;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEventMask, NSEventType,
        NSView, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
    };
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSString};
    use xenora_metal::{NativeCompute, PresentationPreset, UpscaleFilter, retina_drawable_extent};

    struct FramePacket {
        pixels: Vec<u8>,
        width: usize,
        height: usize,
        sequence: u64,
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
        if config.fullscreen {
            window.toggleFullScreen(None);
        }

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

        let (frame_tx, frame_rx) = mpsc::sync_channel::<FramePacket>(4);
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
        let window_closed = Arc::new(AtomicBool::new(false));
        let worker_closed = Arc::clone(&window_closed);

        let observer: WindowFrameObserver = Arc::new(move |pixels, width, height, sequence| {
            if worker_closed.load(Ordering::Acquire) {
                return;
            }
            let _ = frame_tx.send(FramePacket {
                pixels: pixels.to_vec(),
                width,
                height,
                sequence,
            });
        });

        let worker_stop = Arc::clone(&window_closed);
        let worker = thread::Builder::new()
            .name("xenora-guest-window-worker".into())
            .spawn(move || {
                let outcome = worker_fn(observer, worker_stop);
                let _ = done_tx.send(());
                outcome
            })?;

        let mut presented_count = 0u64;
        let mut dropped_count = 0u64;
        let mut first_seq: Option<u64> = None;
        let mut last_source_extent = (0usize, 0usize);
        let mut worker_finished = false;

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

        loop {
            while let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                Some(&NSDate::distantPast()),
                default_mode,
                true,
            ) {
                if event.r#type() == NSEventType::KeyDown
                    && let Some(chars) = event.charactersIgnoringModifiers()
                {
                    match chars.to_string().as_str() {
                        "1" => apply_preset_without_restart(PresentationPreset::P1080),
                        "2" => apply_preset_without_restart(PresentationPreset::P1440),
                        "f" | "F" => window.toggleFullScreen(None),
                        _ => {}
                    }
                }
                app.sendEvent(&event);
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

            // Latest-wins: drain everything queued, encode only the
            // newest packet. Stale packets are rendered obsolete by
            // the one behind them; counting them keeps
            // presented + dropped == frames sent by the guest.
            let mut drained_any = false;
            let mut latest: Option<FramePacket> = None;
            while let Ok(packet) = frame_rx.try_recv() {
                drained_any = true;
                if latest.is_some() {
                    dropped_count += 1;
                }
                latest = Some(packet);
            }
            if let Some(packet) = latest {
                if minimized {
                    dropped_count += 1;
                } else {
                    match presenter.acquire_frame() {
                        Ok(mut frame) => {
                            frame
                                .encode_present_rgba8_scaled(
                                    &packet.pixels,
                                    packet.width,
                                    packet.height,
                                    UpscaleFilter::Bilinear,
                                    aspect_fit,
                                )
                                .map_err(|e| e.to_string())?;
                            frame.finish().map_err(|e| e.to_string())?;
                            presented_count += 1;
                            last_source_extent = (packet.width, packet.height);
                            if first_seq.is_none() {
                                first_seq = Some(packet.sequence);
                                let out = presenter.extent();
                                eprintln!(
                                    "[first-light] first guest frame presented on native CAMetalLayer: sequence={} source={}x{} output={}x{} scale={}x",
                                    packet.sequence,
                                    packet.width,
                                    packet.height,
                                    out.0,
                                    out.1,
                                    scale
                                );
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
            if !drained_any {
                thread::sleep(Duration::from_millis(4));
            }
        }

        presenter.flush().map_err(|e| e.to_string())?;
        let stats = presenter.stats();
        let output_extent = presenter.extent();
        window.close();
        let join_result = worker.join();

        eprintln!(
            "window presentation: presented {} guest frames on native CAMetalLayer (dropped {} stale frames, first_seq={:?}, source={}x{}, output={}x{}, avg_encode_us={:.1}, tex_allocs={}, tex_reuses={})",
            presented_count,
            dropped_count,
            first_seq,
            last_source_extent.0,
            last_source_extent.1,
            output_extent.0,
            output_extent.1,
            stats.average_encode_ns() as f64 / 1000.0,
            stats.source_texture_allocations,
            stats.source_texture_reuses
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
            "window presentation on-glass: frames_presented_on_glass={} frames_never_presented={} last_present_delta_ns={} min_present_delta_ns={} max_present_delta_ns={}",
            stats.frames_presented_on_glass,
            stats.frames_never_presented,
            delta_text(stats.last_present_delta_ns),
            delta_text(stats.min_present_delta_ns),
            delta_text(stats.max_present_delta_ns)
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
    _worker_fn: F,
) -> Result<ExitCode, Box<dyn Error>>
where
    F: FnOnce(WindowFrameObserver, Arc<AtomicBool>) -> Result<ExitCode, String> + Send + 'static,
{
    Err("--present-window requires native ARM64 macOS".into())
}
