// SPDX-License-Identifier: GPL-3.0-or-later

use objc2_metal::{
    MTLDevice, MTLPixelFormat, MTLStorageMode, MTLTextureDescriptor, MTLTextureType,
};
use xenora_metal::{MAX_PRESENT_FRAMES_IN_FLIGHT, MetalPresenter};

use super::{context, native};

fn check_exact_frame(
    presenter: &mut MetalPresenter,
    sequence: u64,
    width: usize,
    height: usize,
    color: [u8; 4],
) {
    let frame = native(presenter.acquire_frame());
    assert_eq!(frame.sequence(), sequence);
    native(frame.encode_clear(color));
    let presented = native(frame.finish_and_wait());
    assert_eq!(presented.sequence, sequence);
    // SAFETY: The frame completed and no other encoder writes this texture.
    let pixels =
        native(unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, width, height) });
    assert_eq!(pixels.len(), width * height * 4);
    assert!(
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == color),
        "every presented pixel must be the exact RGBA8 clear color"
    );
}

#[test]
fn headless_ring_resizes_and_readbacks_exact_pixels() {
    let metal = context();
    let mut presenter = native(metal.new_headless_presenter(5, 3));
    assert!(presenter.layer().is_none());
    assert_eq!(presenter.extent(), (5, 3));

    check_exact_frame(&mut presenter, 1, 5, 3, [17, 91, 203, 255]);
    assert!(presenter.all_submissions_completed());
    native(presenter.resize(7, 2));
    assert_eq!(presenter.extent(), (7, 2));
    check_exact_frame(&mut presenter, 2, 7, 2, [240, 12, 77, 255]);
}

#[test]
fn invalid_headless_extent_is_rejected_before_allocation() {
    let metal = context();
    for (width, height) in [(0, 1), (1, 0), (4097, 1), (1, 4097)] {
        let Err(error) = metal.new_headless_presenter(width, height) else {
            panic!("invalid presentation extent {width}x{height} was accepted");
        };
        assert_eq!(error.operation, "presentation bounds");
    }
}

#[test]
fn ring_reuse_waits_for_the_frame_three_sequences_earlier() {
    let metal = context();
    let mut presenter = native(metal.new_headless_presenter(3, 3));
    let mut first_target = None;
    for index in 0..MAX_PRESENT_FRAMES_IN_FLIGHT {
        let frame = native(presenter.acquire_frame());
        assert_eq!(frame.sequence(), index as u64 + 1);
        native(frame.encode_clear([index as u8, 0, 0, 255]));
        let presented = native(frame.finish());
        if index == 0 {
            first_target = Some(presented.texture);
        }
    }

    // Acquiring sequence four must retire sequence one before reusing ring slot
    // zero. Object identity proves that slot zero is the ring texture being
    // reused; exact synchronous readback then proves the shared-event timeline
    // advanced without requiring wall-clock assumptions.
    let frame = native(presenter.acquire_frame());
    assert_eq!(frame.sequence(), 4);
    let fourth_target = frame.texture() as *const _;
    native(frame.encode_clear([9, 8, 7, 255]));
    let presented = native(frame.finish_and_wait());
    // SAFETY: The frame completed and no other encoder writes this texture.
    let pixels = native(unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, 3, 3) });
    assert!(
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == [9, 8, 7, 255])
    );
    let first_target = first_target.expect("first submitted ring texture");
    assert_eq!(fourth_target, objc2::rc::Retained::as_ptr(&first_target));
    assert!(presenter.completed_sequence() >= 4);
}

#[test]
fn readback_rejects_incompatible_real_texture_metadata() {
    let metal = context();
    let mut presenter = native(metal.new_headless_presenter(4, 3));
    let frame = native(presenter.acquire_frame());
    native(frame.encode_clear([17, 91, 203, 255]));
    let presented = native(frame.finish_and_wait());
    for (width, height) in [(3, 3), (5, 3), (4, 2), (4, 4)] {
        // SAFETY: The texture has completed and is never written during this check.
        let error =
            unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, width, height) }
                .expect_err("mismatched extent was accepted");
        assert_eq!(error.operation, "presentation readback");
    }

    // These are otherwise valid, allocated native textures; only the CPU
    // readback contract rejects their format, storage mode or shape.
    for (format, storage, texture_type, mipmapped) in [
        (
            MTLPixelFormat::RGBA16Float,
            MTLStorageMode::Shared,
            MTLTextureType::Type2D,
            false,
        ),
        (
            MTLPixelFormat::BGRA8Unorm,
            MTLStorageMode::Shared,
            MTLTextureType::Type2D,
            false,
        ),
        (
            MTLPixelFormat::RGBA8Unorm,
            MTLStorageMode::Private,
            MTLTextureType::Type2D,
            false,
        ),
        (
            MTLPixelFormat::RGBA8Unorm,
            MTLStorageMode::Shared,
            MTLTextureType::Type2DArray,
            false,
        ),
        (
            MTLPixelFormat::RGBA8Unorm,
            MTLStorageMode::Shared,
            MTLTextureType::Type2D,
            true,
        ),
    ] {
        // SAFETY: The requested extents are nonzero and all formats are valid
        // native texture formats. A 2D array uses its default one layer.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format, 4, 3, mipmapped,
            )
        };
        descriptor.setStorageMode(storage);
        descriptor.setTextureType(texture_type);
        let texture = metal
            .device()
            .newTextureWithDescriptor(&descriptor)
            .expect("valid alternative texture allocation failed");
        // SAFETY: The allocated texture has no pending CPU or GPU accesses.
        let error = unsafe { MetalPresenter::read_texture_rgba8(&texture, 4, 3) }
            .expect_err("incompatible texture metadata was accepted");
        assert_eq!(error.operation, "presentation readback");
    }
    // SAFETY: This frame is complete and the ring has not been reused.
    assert_eq!(
        native(unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, 4, 3) }).len(),
        48
    );
}

#[test]
fn flush_checks_every_asynchronous_submission_before_readback() {
    let metal = context();
    let mut presenter = native(metal.new_headless_presenter(2, 2));
    let colors = [[1, 2, 3, 255], [4, 5, 6, 255], [7, 8, 9, 255]];
    let mut submitted = Vec::new();
    for color in colors {
        let frame = native(presenter.acquire_frame());
        native(frame.encode_clear(color));
        submitted.push(native(frame.finish()));
    }
    native(presenter.flush());
    assert_eq!(presenter.completed_sequence(), 3);
    native(presenter.flush());
    for (frame, expected) in submitted.iter().zip(colors) {
        // SAFETY: flush checked every submission; no ring slot has been reused.
        let bytes = native(unsafe { MetalPresenter::read_texture_rgba8(&frame.texture, 2, 2) });
        assert_eq!(bytes.len(), 16);
        assert!(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == expected)
        );
    }
    check_exact_frame(&mut presenter, 4, 2, 2, [10, 11, 12, 255]);
    assert_eq!(presenter.completed_sequence(), 4);
}

#[test]
fn layer_resize_bounds_still_reject_oversized_axes() {
    let metal = context();
    let mut presenter = native(metal.new_layer_presenter(4, 4));
    for (width, height) in [(0, 4097), (4097, 0)] {
        let Err(error) = presenter.resize(width, height) else {
            panic!("invalid layer resize {width}x{height} was accepted");
        };
        assert_eq!(error.operation, "presentation bounds");
    }
}

#[test]
fn layer_without_a_device_reports_acquisition_loss() {
    let metal = context();
    let mut presenter = native(metal.new_layer_presenter(4, 4));
    let layer = presenter.layer().expect("layer-backed presenter");
    layer.setDevice(None);
    let Err(error) = presenter.acquire_frame() else {
        panic!("CAMetalLayer without a device unexpectedly supplied a drawable");
    };
    assert_eq!(error.operation, "nextDrawable");
}

#[test]
fn zero_sized_layer_resize_is_bounded_and_recoverable() {
    let metal = context();
    let mut presenter = native(metal.new_layer_presenter(4, 4));
    native(presenter.resize(0, 0));
    match presenter.acquire_frame() {
        Ok(frame) => {
            native(frame.encode_clear([7, 8, 9, 255]));
            let _ = native(frame.finish_and_wait());
            println!("detached zero-sized CAMetalLayer still supplied a drawable");
        }
        Err(error) => {
            assert_eq!(error.operation, "nextDrawable");
            println!("zero-sized CAMetalLayer reported drawable loss: {error}");
        }
    }
    native(presenter.resize(4, 4));
    match presenter.acquire_frame() {
        Ok(frame) => {
            native(frame.encode_clear([4, 5, 6, 255]));
            let _ = native(frame.finish_and_wait());
        }
        Err(error) => assert_eq!(error.operation, "nextDrawable"),
    }
}

#[test]
fn detached_layer_acquisition_is_explicitly_successful_or_lossy() {
    let metal = context();
    let mut presenter = native(metal.new_layer_presenter(4, 4));
    let layer = presenter.layer().expect("layer-backed presenter");
    assert_eq!(layer.pixelFormat(), objc2_metal::MTLPixelFormat::BGRA8Unorm);
    match presenter.acquire_frame() {
        Ok(frame) => {
            native(frame.encode_clear([1, 2, 3, 255]));
            let _ = native(frame.finish_and_wait());
            println!("detached CAMetalLayer supplied a drawable");
        }
        Err(error) => {
            assert_eq!(error.operation, "nextDrawable");
            println!("detached CAMetalLayer reported bounded drawable loss: {error}");
        }
    }
}

#[test]
fn wrong_readback_extent_is_refused_and_dropped_frame_reuses_sequence() {
    let metal = context();
    let mut presenter = native(metal.new_headless_presenter(3, 2));
    let frame = native(presenter.acquire_frame());
    assert_eq!(frame.sequence(), 1);
    drop(frame);
    let frame = native(presenter.acquire_frame());
    assert_eq!(frame.sequence(), 1);
    native(frame.encode_clear([1, 2, 3, 255]));
    let presented = native(frame.finish_and_wait());
    // SAFETY: The GPU is done and the wrong extent must be rejected before
    // the Metal readback call.
    let result = unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, 4, 2) };
    assert_eq!(result.unwrap_err().operation, "presentation readback");
    native(presenter.flush());
}

#[test]
fn scaled_1080p_and_1440p_presenter_reuses_textures_and_preserves_16_by_9() {
    use xenora_metal::{PresentationPreset, UpscaleFilter};

    let metal = context();
    for preset in [PresentationPreset::P1080, PresentationPreset::P1440] {
        let (dst_w, dst_h) = preset.extent();
        let mut presenter = native(metal.new_headless_presenter(dst_w, dst_h));
        let mut source = vec![0u8; 64 * 64 * 4];
        for seq in 1..=10u64 {
            // Paint source corners and center with distinct sequence-dependent colors.
            for chunk in source.as_chunks_mut::<4>().0 {
                *chunk = [seq as u8 * 20, 180, 40, 255];
            }
            let mut frame = native(presenter.acquire_frame());
            let stage = native(frame.encode_present_rgba8_scaled(
                &source,
                64,
                64,
                UpscaleFilter::Nearest,
                Some((16, 9)),
            ));
            assert_eq!(stage.viewport, (0, 0, dst_w, dst_h));
            let presented = native(frame.finish_and_wait());
            if seq == 1 || seq == 10 {
                let pixels = native(unsafe {
                    MetalPresenter::read_texture_rgba8(&presented.texture, dst_w, dst_h)
                });
                assert_eq!(pixels.len(), dst_w * dst_h * 4);
                assert_eq!(&pixels[0..4], &[seq as u8 * 20, 180, 40, 255]);
            }
        }
        let stats = presenter.stats();
        assert_eq!(stats.frames_submitted, 10);
        assert_eq!(
            stats.source_texture_allocations,
            MAX_PRESENT_FRAMES_IN_FLIGHT as u64
        );
        assert_eq!(stats.source_texture_reuses, 7);
        assert_eq!(stats.staging_buffer_allocations, 0);
    }
}

#[test]
fn letterbox_16_by_9_fills_black_outside_fitted_viewport() {
    use xenora_metal::UpscaleFilter;

    let metal = context();
    // 16:10 canvas (64x40) with 16:9 content -> viewport centered 64x36 at y=2..38, bars at y=0,1,38,39.
    let mut presenter = native(metal.new_headless_presenter(64, 40));
    let source = [220u8, 80, 40, 255].repeat(4 * 4);
    let mut frame = native(presenter.acquire_frame());
    let stage = native(frame.encode_present_rgba8_scaled(
        &source,
        4,
        4,
        UpscaleFilter::Nearest,
        Some((16, 9)),
    ));
    assert_eq!(stage.viewport, (0, 2, 64, 36));
    let presented = native(frame.finish_and_wait());
    let pixels = native(unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, 64, 40) });
    // Top bar pixel (y=0, x=0) is opaque black.
    assert_eq!(&pixels[0..4], &[0, 0, 0, 255]);
    // Inside fitted 16:9 viewport (y=20, x=32) is sampled source color.
    let mid = (20 * 64 + 32) * 4;
    assert_eq!(&pixels[mid..mid + 4], &[220, 80, 40, 255]);
}

#[test]
fn uhd_2160p_allocation_clear_and_readback_have_exact_dimensions() {
    let metal = context();
    let (width, height) = xenora_metal::PresentationPreset::P2160.extent();
    let mut presenter = native(metal.new_headless_presenter(width, height));
    let frame = native(presenter.acquire_frame());
    native(frame.encode_clear([31, 217, 119, 255]));
    let presented = native(frame.finish_and_wait());
    // SAFETY: finish_and_wait completed the GPU write and no later frame reused slot zero.
    let pixels =
        native(unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, width, height) });
    assert_eq!(pixels.len(), 3840 * 2160 * 4);
    assert_eq!(&pixels[0..4], &[31, 217, 119, 255]);
    let center = ((2160 / 2) * 3840 + (3840 / 2)) * 4;
    assert_eq!(&pixels[center..center + 4], &[31, 217, 119, 255]);
    assert!(presenter.stats().owned_texture_bytes >= 3 * 33_177_600);
}

#[test]
fn offscreen_output_stage_composites_into_smaller_drawable_and_reports_extents() {
    use xenora_metal::{PresentationEncodeOptions, PresentationScalingPath, UpscaleFilter};

    let metal = context();
    let mut presenter = native(metal.new_headless_presenter(640, 360));
    let source = [200u8, 30, 90, 255].repeat(64 * 64);
    let mut frame = native(presenter.acquire_frame());
    let stage = native(frame.encode_present_rgba8_scaled_with_options(
        &source,
        64,
        64,
        PresentationEncodeOptions {
            filter: UpscaleFilter::Nearest,
            output_extent: Some((3840, 2160)),
            ..PresentationEncodeOptions::default()
        },
    ));
    assert_eq!(stage.scaling_path, PresentationScalingPath::OffscreenOutput);
    assert_eq!(stage.extent_chain.guest_render_extent, (64, 64));
    assert_eq!(stage.extent_chain.internal_render_extent, (64, 64));
    assert_eq!(stage.extent_chain.upscaler_output_extent, (3840, 2160));
    assert_eq!(stage.extent_chain.drawable_extent, (640, 360));
    assert_eq!(stage.viewport, (0, 0, 3840, 2160));
    let presented = native(frame.finish_and_wait());
    // SAFETY: finish_and_wait completed the two GPU passes before readback.
    let pixels =
        native(unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, 640, 360) });
    assert_eq!(pixels.len(), 640 * 360 * 4);
    assert_eq!(&pixels[0..4], &[200, 30, 90, 255]);
    let stats = presenter.stats();
    assert_eq!(stats.offscreen_output_passes, 1);
    assert_eq!(stats.direct_present_passes, 0);
    assert_eq!(stats.output_texture_allocations, 1);
    assert!(stats.owned_texture_bytes >= 3 * 640 * 360 * 4 + 33_177_600);
}

#[test]
fn repeated_output_resolution_switching_reuses_stable_resources() {
    use xenora_metal::{PresentationEncodeOptions, UpscaleFilter};

    let metal = context();
    let mut presenter = native(metal.new_headless_presenter(640, 360));
    let source = [80u8, 160, 240, 255].repeat(64 * 64);
    let outputs = [(1280, 720), (1920, 1080), (3840, 2160), (1280, 720)];
    for (sequence, output) in outputs.into_iter().enumerate() {
        let mut frame = native(presenter.acquire_frame());
        native(frame.encode_present_rgba8_scaled_with_options(
            &source,
            64,
            64,
            PresentationEncodeOptions {
                filter: UpscaleFilter::Bilinear,
                output_extent: Some(output),
                ..PresentationEncodeOptions::default()
            },
        ));
        let presented = native(frame.finish_and_wait());
        assert_eq!(presented.sequence, sequence as u64 + 1);
    }
    let stats = presenter.stats();
    assert_eq!(stats.frames_submitted, 4);
    assert_eq!(stats.output_ring_reconfigures, 4);
    assert_eq!(stats.output_texture_allocations, 4);
    assert!(stats.owned_texture_bytes < stats.peak_owned_texture_bytes);
}

#[test]
fn offscreen_output_stage_preserves_source_aspect_inside_output_texture() {
    use xenora_metal::{PresentationEncodeOptions, UpscaleFilter};

    let metal = context();
    let mut presenter = native(metal.new_headless_presenter(640, 360));
    // A square guest source constrained to its own aspect inside a 16:9 output
    // occupies 2160x2160 centered in a 3840x2160 output plane.
    let source = [10u8, 220, 30, 255].repeat(64 * 64);
    let mut frame = native(presenter.acquire_frame());
    let stage = native(frame.encode_present_rgba8_scaled_with_options(
        &source,
        64,
        64,
        PresentationEncodeOptions {
            filter: UpscaleFilter::Nearest,
            aspect_fit: Some((64, 64)),
            output_extent: Some((3840, 2160)),
            ..PresentationEncodeOptions::default()
        },
    ));
    assert_eq!(stage.viewport, (840, 0, 2160, 2160));
    native(frame.finish_and_wait());
}

#[test]
fn zero_aspect_ratio_is_rejected_before_allocation_or_encoding() {
    use xenora_metal::UpscaleFilter;

    let metal = context();
    let mut presenter = native(metal.new_headless_presenter(16, 16));
    let source = [0u8, 0, 0, 255].repeat(4 * 4);
    let mut frame = native(presenter.acquire_frame());
    let error = frame
        .encode_present_rgba8_scaled(&source, 4, 4, UpscaleFilter::Bilinear, Some((16, 0)))
        .unwrap_err();
    assert!(error.to_string().contains("invalid zero aspect ratio"));
}
