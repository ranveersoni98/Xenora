// SPDX-License-Identifier: GPL-3.0-or-later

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
