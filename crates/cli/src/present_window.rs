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
    use std::cell::RefCell;
    use std::sync::mpsc::{self, TryRecvError};
    use std::thread;
    use std::time::{Duration, Instant};

    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEventMask, NSEventType,
        NSView, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
    };
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSString};
    use xenora_metal::{
        NativeCompute, PresentationEncodeOptions, PresentationPreset, PresentationResolution,
        retina_drawable_extent,
    };

    struct FramePacket {
        pixels: Vec<u8>,
        width: usize,
        height: usize,
        sequence: u64,
    }

    config.resolution.validate().map_err(|e| e.to_string())?;
    let (target_w, target_h) = config.resolution.extent();
    let window_aspect = config.resolution.aspect_ratio();

    objc2::rc::autoreleasepool(|_| {
        let mtm = MainThreadMarker::new().ok_or("--present-window must run on the main thread")?;
        let app = NSApplication::sharedApplication(mtm);
        if !app.setActivationPolicy(NSApplicationActivationPolicy::Regular) {
            return Err("could not activate a regular AppKit application policy".into());
        }
        app.finishLaunching();

        let metal = NativeCompute::new().map_err(|e| e.to_string())?;
        let mut presenter = metal
            .new_layer_presenter(target_w, target_h)
            .map_err(|e| e.to_string())?;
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
        if let Some((num, den)) = window_aspect {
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
        let mut pending_resize: Option<((usize, usize), Instant)> = None;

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
        let active_output = RefCell::new(if config.explicit_output_resolution {
            Some(config.resolution)
        } else {
            None
        });
        let mut last_extent_chain = None;
        let mut first_seq: Option<u64> = None;
        let mut last_source_extent = (0usize, 0usize);
        let mut worker_finished = false;

        // SAFETY: `NSDefaultRunLoopMode` is Foundation's immutable run-loop mode constant.
        let default_mode = unsafe { NSDefaultRunLoopMode };

        let apply_preset_without_restart = |preset: PresentationPreset| {
            *active_output.borrow_mut() = Some(PresentationResolution::Preset(preset));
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
                        "3" => apply_preset_without_restart(PresentationPreset::P2160),
                        "f" | "F" => window.toggleFullScreen(None),
                        _ => {}
                    }
                }
                app.sendEvent(&event);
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
                pending_resize = Some((observed_backing, Instant::now()));
                last_observed_backing = observed_backing;
            }
            if let Some((resize_extent, requested_at)) = pending_resize {
                if resize_extent == presenter.extent() {
                    pending_resize = None;
                } else if (presenter.all_submissions_completed()
                    && requested_at.elapsed() >= Duration::from_millis(50))
                    || requested_at.elapsed() >= Duration::from_millis(500)
                {
                    presenter
                        .resize(resize_extent.0, resize_extent.1)
                        .map_err(|e| e.to_string())?;
                    pending_resize = None;
                }
            }

            let mut drained_any = false;
            while let Ok(packet) = frame_rx.try_recv() {
                drained_any = true;
                if !minimized {
                    match presenter.acquire_frame() {
                        Ok(mut frame) => {
                            let stage = frame
                                .encode_present_rgba8_scaled_with_options(
                                    &packet.pixels,
                                    packet.width,
                                    packet.height,
                                    PresentationEncodeOptions {
                                        filter: config.upscaler,
                                        aspect_fit: Some((packet.width, packet.height)),
                                        output_extent: active_output
                                            .borrow()
                                            .map(|resolution| resolution.extent()),
                                        window_logical_extent: Some((
                                            bounds.size.width,
                                            bounds.size.height,
                                        )),
                                    },
                                )
                                .map_err(|e| e.to_string())?;
                            last_extent_chain = Some(stage.extent_chain);
                            frame.finish().map_err(|e| e.to_string())?;
                            presented_count += 1;
                            last_source_extent = (packet.width, packet.height);
                            if first_seq.is_none() {
                                first_seq = Some(packet.sequence);
                                let out = presenter.extent();
                                eprintln!(
                                    "[first-light] first guest frame presented on native CAMetalLayer: sequence={} source={}x{} drawable={}x{} scale={}x",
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
        let stats = presenter.stats().clone();
        let output_extent = presenter.extent();
        window.close();
        // The worker may be blocked in `send` on a full bounded channel after
        // the window closes. Dropping the receiver before joining releases
        // that send; undelivered frames are intentionally discarded because
        // their presentation target is gone.
        drop(frame_rx);
        let join_result = worker.join();

        eprintln!(
            "window presentation: presented {} guest frames on native CAMetalLayer (first_seq={:?}, source={}x{}, output={}x{}, drawable={}x{}, window={:?}, avg_encode_us={:.1}, tex_allocs={}, tex_reuses={}, output_tex_allocs={}, output_tex_reuses={}, owned_mib={:.1}, peak_owned_mib={:.1})",
            presented_count,
            first_seq,
            last_source_extent.0,
            last_source_extent.1,
            last_extent_chain
                .map(|chain| chain.upscaler_output_extent)
                .unwrap_or(output_extent)
                .0,
            last_extent_chain
                .map(|chain| chain.upscaler_output_extent)
                .unwrap_or(output_extent)
                .1,
            output_extent.0,
            output_extent.1,
            last_extent_chain.and_then(|chain| chain.window_logical_extent),
            stats.average_encode_ns() as f64 / 1000.0,
            stats.source_texture_allocations,
            stats.source_texture_reuses,
            stats.output_texture_allocations,
            stats.output_texture_reuses,
            stats.owned_texture_bytes as f64 / (1024.0 * 1024.0),
            stats.peak_owned_texture_bytes as f64 / (1024.0 * 1024.0)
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
