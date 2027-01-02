// SPDX-License-Identifier: GPL-3.0-or-later

use std::process::ExitCode;
use std::thread::sleep;
use std::time::Duration;

use xenora_metal::{MetalPresenter, NativeCompute};

const DEFAULT_WIDTH: usize = xenora_metal::DEFAULT_PRESENT_WIDTH;
const DEFAULT_HEIGHT: usize = xenora_metal::DEFAULT_PRESENT_HEIGHT;
const DEFAULT_FRAMES: usize = 120;
const MAX_DEMO_FRAMES: usize = 60 * 60;
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

struct Options {
    mode: String,
    width: usize,
    height: usize,
    frames: usize,
    fullscreen: bool,
    aspect_16_by_9: bool,
}

pub fn command(args: Vec<String>) -> ExitCode {
    let options = match parse(args) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            eprintln!(
                "usage: xenora present [--mode headless|window] [--resolution 720p|1080p|1440p] [--width N] [--height N] [--fullscreen] [--frames N]"
            );
            return ExitCode::from(2);
        }
    };
    let result = match options.mode.as_str() {
        "headless" => run_headless(&options),
        "window" => run_window(&options),
        _ => unreachable!("parse accepts only headless and window"),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("present: {error}");
            ExitCode::FAILURE
        }
    }
}

fn parse(args: Vec<String>) -> Result<Options, String> {
    let mut options = Options {
        mode: "headless".to_string(),
        width: DEFAULT_WIDTH,
        height: DEFAULT_HEIGHT,
        frames: DEFAULT_FRAMES,
        fullscreen: false,
        aspect_16_by_9: false,
    };
    let mut index = 0;
    while index < args.len() {
        let value = |index: usize, name: &str| -> Result<&String, String> {
            args.get(index + 1)
                .ok_or_else(|| format!("missing argument for {name}"))
        };
        match args[index].as_str() {
            "--mode" => {
                options.mode = value(index, "--mode")?.clone();
                index += 2;
            }
            "--resolution" => {
                let raw = value(index, "--resolution")?;
                let preset = xenora_metal::PresentationPreset::parse(raw)
                    .ok_or_else(|| "--resolution needs 720p, 1080p or 1440p".to_string())?;
                let (w, h) = preset.extent();
                options.width = w;
                options.height = h;
                options.aspect_16_by_9 = true;
                index += 2;
            }
            "--width" => {
                options.width = parse_usize(value(index, "--width")?, "--width")?;
                index += 2;
            }
            "--height" => {
                options.height = parse_usize(value(index, "--height")?, "--height")?;
                index += 2;
            }
            "--fullscreen" => {
                options.fullscreen = true;
                index += 1;
            }
            "--frames" => {
                options.frames = parse_usize(value(index, "--frames")?, "--frames")?;
                index += 2;
            }
            other => return Err(format!("unknown present argument: {other}")),
        }
    }
    if xenora_metal::is_16_by_9(options.width, options.height) {
        options.aspect_16_by_9 = true;
    }
    if !matches!(options.mode.as_str(), "headless" | "window") {
        return Err(format!("unsupported presentation mode {}", options.mode));
    }
    if !(1..=4096).contains(&options.width) || !(1..=4096).contains(&options.height) {
        return Err("expected --width and --height in 1..=4096".to_string());
    }
    if !(1..=MAX_DEMO_FRAMES).contains(&options.frames) {
        return Err(format!("expected --frames in 1..={MAX_DEMO_FRAMES}"));
    }
    Ok(options)
}

fn parse_usize(value: &str, name: &str) -> Result<usize, String> {
    value
        .parse()
        .map_err(|_| format!("expected a positive integer for {name}"))
}

/// Host-side wait after one window-loop iteration, or `None` when the
/// iteration needs none.
///
/// The window's `CAMetalLayer` keeps `displaySyncEnabled` on (the layer
/// default, and the presenter refuses to acquire a drawable without it), so
/// an acquired frame has already been paced: `nextDrawable` waits for the
/// display to recycle a drawable
/// (<https://developer.apple.com/documentation/quartzcore/cametallayer/nextdrawable()>),
/// and Apple's guidance for a vsync-on loop is to follow the display's
/// cadence rather than a fixed timer
/// (<https://raw.githubusercontent.com/apple/game-porting-toolkit/main/game-porting-skills/skills/presenting-metal-drawables/references/frame-pacing.md>).
/// Sleeping a fixed interval on top of that both drifts off the refresh grid
/// (16 ms is not a 60 Hz frame) and delays the next AppKit event pump. An
/// iteration that acquired nothing -- a minimized window's zero-sized layer
/// -- is not paced at all, so it keeps the fixed wait instead of spinning.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn iteration_wait(presented: bool) -> Option<Duration> {
    if presented {
        None
    } else {
        Some(FRAME_INTERVAL)
    }
}

fn color(sequence: u64) -> [u8; 4] {
    [
        (sequence.wrapping_mul(3) % 256) as u8,
        (64 + sequence.wrapping_mul(5) % 160) as u8,
        (255 - sequence.wrapping_mul(2) % 220) as u8,
        255,
    ]
}

fn metal() -> Result<NativeCompute, String> {
    NativeCompute::new().map_err(|error| error.to_string())
}

fn run_headless(options: &Options) -> Result<(), String> {
    let metal = metal()?;
    let mut presenter = metal
        .new_headless_presenter(options.width, options.height)
        .map_err(|error| error.to_string())?;
    let mut checked = 0usize;
    for sequence in 1..=options.frames as u64 {
        let expected = color(sequence);
        let frame = presenter
            .acquire_frame()
            .map_err(|error| error.to_string())?;
        frame
            .encode_clear(expected)
            .map_err(|error| error.to_string())?;
        let presented = frame.finish_and_wait().map_err(|error| error.to_string())?;
        // SAFETY: finish_and_wait completed the command, and no subsequent
        // acquire or other encoder can write this ring texture until readback returns.
        let pixels = unsafe {
            MetalPresenter::read_texture_rgba8(&presented.texture, options.width, options.height)
        }
        .map_err(|error| error.to_string())?;
        if !pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == expected)
        {
            return Err(format!("headless readback mismatch in frame {sequence}"));
        }
        checked += pixels.len() / 4;
    }
    println!(
        "headless presentation: {} frames, {} exact RGBA8 pixels checked at {}x{}",
        options.frames, checked, options.width, options.height
    );
    Ok(())
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn run_window(options: &Options) -> Result<(), String> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSView, NSWindow,
        NSWindowCollectionBehavior, NSWindowStyleMask,
    };
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_foundation::NSString;

    objc2::rc::autoreleasepool(|_| {
        let mtm = MainThreadMarker::new().ok_or("window mode must run on the main thread")?;
        let app = NSApplication::sharedApplication(mtm);
        if !app.setActivationPolicy(NSApplicationActivationPolicy::Regular) {
            return Err("could not activate a regular AppKit application policy".to_string());
        }
        app.finishLaunching();

        let metal = metal()?;
        let mut presenter = metal
            .new_layer_presenter(options.width, options.height)
            .map_err(|error| error.to_string())?;
        let layer = presenter
            .layer()
            .ok_or("layer presenter did not expose its CAMetalLayer")?;

        let rect = CGRect::new(
            CGPoint::ZERO,
            CGSize::new(options.width as f64, options.height as f64),
        );
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        // SAFETY: The allocated window is initialized once on the main thread with
        // a bounded content rectangle and a buffered backing store.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                mtm.alloc(),
                rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // SAFETY: Retained owns the window and releases it when this function
        // exits. AppKit must not perform an additional release on close.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setCollectionBehavior(NSWindowCollectionBehavior::FullScreenPrimary);
        window.setTitle(&NSString::from_str("Xenora native Metal presentation"));
        let scale = window.backingScaleFactor().max(1.0);
        let logical_size = CGSize::new(
            (options.width as f64 / scale).round().max(1.0),
            (options.height as f64 / scale).round().max(1.0),
        );
        window.setContentSize(logical_size);
        if options.aspect_16_by_9 {
            window.setContentAspectRatio(CGSize::new(16.0, 9.0));
        }
        layer.setContentsScale(scale);
        let view = NSView::initWithFrame(mtm.alloc(), CGRect::new(CGPoint::ZERO, logical_size));
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        window.setContentView(Some(&view));
        window.center();
        window.makeKeyAndOrderFront(None);
        if options.fullscreen {
            window.toggleFullScreen(None);
        }
        let initial_scale = window.backingScaleFactor().max(1.0);
        presenter
            .resize(
                (view.bounds().size.width * initial_scale)
                    .round()
                    .min(4096.0) as usize,
                (view.bounds().size.height * initial_scale)
                    .round()
                    .min(4096.0) as usize,
            )
            .map_err(|error| error.to_string())?;

        let mut submitted = 0usize;
        for sequence in 1..=options.frames as u64 {
            pump_events(&app);
            let minimized = window.isMiniaturized();
            if !minimized && !window.isVisible() {
                break;
            }
            let bounds = view.bounds();
            let scale = window.backingScaleFactor().max(1.0);
            if (layer.contentsScale() - scale).abs() > f64::EPSILON {
                layer.setContentsScale(scale);
            }
            let (width, height) = if minimized {
                (0, 0)
            } else {
                xenora_metal::retina_drawable_extent(bounds.size.width, bounds.size.height, scale)
            };
            if (width, height) != presenter.extent() {
                presenter
                    .resize(width, height)
                    .map_err(|error| error.to_string())?;
            }
            let presented = match presenter.acquire_frame() {
                Ok(frame) => {
                    frame
                        .encode_clear(color(sequence))
                        .map_err(|error| error.to_string())?;
                    frame.finish().map_err(|error| error.to_string())?;
                    true
                }
                Err(error) if width == 0 || height == 0 => {
                    println!("presentation drawable unavailable while minimized: {error}");
                    false
                }
                Err(error) => return Err(error.to_string()),
            };
            if presented {
                submitted += 1;
            }
            if let Some(wait) = iteration_wait(presented) {
                sleep(wait);
            }
        }
        pump_events(&app);
        presenter.flush().map_err(|error| error.to_string())?;
        window.close();
        println!(
            "window presentation: submitted {} CAMetalLayer frames at an initial {}x{} content rectangle",
            submitted, options.width, options.height
        );
        Ok(())
    })
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
fn pump_events(app: &objc2_app_kit::NSApplication) {
    use objc2_app_kit::NSEventMask;
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode};

    // SAFETY: NSDefaultRunLoopMode is an immutable, process-wide run-loop mode
    // constant published by Foundation. It is only read to pump events.
    let default_mode = unsafe { NSDefaultRunLoopMode };
    while let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
        NSEventMask::Any,
        Some(&NSDate::distantPast()),
        default_mode,
        true,
    ) {
        app.sendEvent(&event);
    }
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
fn run_window(_options: &Options) -> Result<(), String> {
    Err("window presentation requires native ARM64 macOS".to_string())
}

// The window path itself needs a GPU and an AppKit run loop, so these cover
// only its pure pacing policy.
#[cfg(all(test, target_arch = "aarch64", target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn a_presented_iteration_adds_no_fixed_sleep_under_display_sync() {
        assert_eq!(iteration_wait(true), None);
    }

    #[test]
    fn an_unpaced_iteration_waits_one_frame_interval() {
        assert_eq!(iteration_wait(false), Some(FRAME_INTERVAL));
    }
}
