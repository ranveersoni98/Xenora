// SPDX-License-Identifier: GPL-3.0-or-later

use std::ptr::NonNull;

use objc2_metal::{
    MTLBlitCommandEncoder, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLDevice,
    MTLOrigin, MTLPixelFormat, MTLRegion, MTLResource, MTLSize, MTLStorageMode, MTLTexture,
    MTLTextureDescriptor,
};
use xenora_metal::{MetalFxSpatialConfig, MetalFxSpatialScaler, MetalPresenter};

use super::{context, native};

fn shared_rgba8_texture(
    metal: &xenora_metal::NativeCompute,
    width: usize,
    height: usize,
    usage: objc2_metal::MTLTextureUsage,
) -> objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_metal::MTLTexture>> {
    // SAFETY: test dimensions are nonzero and within the 2D texture limit.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::RGBA8Unorm,
            width,
            height,
            false,
        )
    };
    descriptor.setStorageMode(MTLStorageMode::Shared);
    descriptor.setUsage(usage);
    metal
        .device()
        .newTextureWithDescriptor(&descriptor)
        .expect("shared RGBA8 test texture")
}

#[test]
fn metalfx_spatial_scales_1080p_uniform_input_to_4k_output() {
    let metal = context();
    let config = MetalFxSpatialConfig::rgba8(1920, 1080, 3840, 2160);
    if !MetalFxSpatialScaler::supports_device(metal.device()) {
        panic!(
            "CAPABILITY UNAVAILABLE on this device, not an implementation failure: MetalFX spatial scaling"
        );
    }
    let scaler = native(MetalFxSpatialScaler::new(metal.device(), config));
    assert_eq!(scaler.output_texture().width(), 3840);
    assert_eq!(scaler.output_texture().height(), 2160);
    assert_eq!(
        scaler.output_texture().storageMode(),
        MTLStorageMode::Private
    );

    let color = [41, 177, 92, 255];
    let input_pixels = vec![color; 1920 * 1080];
    let input = shared_rgba8_texture(
        &metal,
        1920,
        1080,
        scaler.required_input_usage() | objc2_metal::MTLTextureUsage::ShaderRead,
    );
    let region = MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width: 1920,
            height: 1080,
            depth: 1,
        },
    };
    let ptr = NonNull::new(input_pixels.as_ptr().cast_mut().cast()).expect("input bytes");
    // SAFETY: `ptr` refers to tightly packed RGBA8 data for the exact region.
    unsafe {
        input.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, ptr, 1920 * 4);
    }

    let command = metal
        .queue()
        .commandBuffer()
        .expect("MetalFX command buffer");
    native(scaler.encode(&input, &command));
    command.commit();
    command.waitUntilCompleted();

    let readback =
        shared_rgba8_texture(&metal, 3840, 2160, objc2_metal::MTLTextureUsage::ShaderRead);
    let copy = metal.queue().commandBuffer().expect("copy command buffer");
    let blit = copy.blitCommandEncoder().expect("copy blit encoder");
    // SAFETY: both textures are single-sample 2D RGBA8 textures with identical
    // extent/format, and the scaler command completed before this submission.
    unsafe {
        blit.copyFromTexture_toTexture(scaler.output_texture(), &readback);
    }
    blit.endEncoding();
    copy.commit();
    copy.waitUntilCompleted();

    // SAFETY: the copy command completed and no other encoder writes this texture.
    let pixels = native(unsafe { MetalPresenter::read_texture_rgba8(&readback, 3840, 2160) });
    assert_eq!(pixels.len(), 3840 * 2160 * 4);
    assert!(
        pixels.as_chunks::<4>().0.iter().all(|pixel| {
            pixel
                .iter()
                .zip(color)
                .all(|(actual, expected)| actual.abs_diff(expected) <= 1)
        }),
        "uniform input must remain uniform within one 8-bit step after spatial scaling"
    );
}

#[test]
fn metalfx_spatial_reuses_stable_configuration_and_rejects_mismatched_input() {
    let metal = context();
    let config = MetalFxSpatialConfig::rgba8(32, 24, 96, 72);
    if !MetalFxSpatialScaler::supports_device(metal.device()) {
        panic!(
            "CAPABILITY UNAVAILABLE on this device, not an implementation failure: MetalFX spatial scaling"
        );
    }
    let mut scaler = native(MetalFxSpatialScaler::new(metal.device(), config));
    assert!(!native(scaler.prepare(metal.device(), config)));
    let larger = MetalFxSpatialConfig::rgba8(48, 24, 144, 72);
    assert!(native(scaler.prepare(metal.device(), larger)));
    assert_eq!(scaler.config(), larger);

    let wrong = shared_rgba8_texture(
        &metal,
        32,
        24,
        scaler.required_input_usage() | objc2_metal::MTLTextureUsage::ShaderRead,
    );
    let command = metal
        .queue()
        .commandBuffer()
        .expect("validation command buffer");
    let error = scaler
        .encode(&wrong, &command)
        .expect_err("mismatched input dimensions must be rejected before encoding");
    assert_eq!(error.operation, "MetalFX spatial input");
}

#[test]
fn metalfx_spatial_preserves_hard_edge_regions_away_from_the_edge() {
    let metal = context();
    let config = MetalFxSpatialConfig::rgba8(64, 64, 256, 256);
    if !MetalFxSpatialScaler::supports_device(metal.device()) {
        panic!(
            "CAPABILITY UNAVAILABLE on this device, not an implementation failure: MetalFX spatial scaling"
        );
    }
    let scaler = native(MetalFxSpatialScaler::new(metal.device(), config));
    let black = [0, 0, 0, 255];
    let white = [255, 255, 255, 255];
    let input_pixels: Vec<[u8; 4]> = (0..64 * 64)
        .map(|index| if index % 64 < 32 { black } else { white })
        .collect();
    let input = shared_rgba8_texture(
        &metal,
        64,
        64,
        scaler.required_input_usage() | objc2_metal::MTLTextureUsage::ShaderRead,
    );
    let region = MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width: 64,
            height: 64,
            depth: 1,
        },
    };
    let ptr = NonNull::new(input_pixels.as_ptr().cast_mut().cast()).expect("input bytes");
    // SAFETY: `ptr` refers to tightly packed RGBA8 data for the exact region.
    unsafe {
        input.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, ptr, 64 * 4);
    }
    let command = metal
        .queue()
        .commandBuffer()
        .expect("MetalFX command buffer");
    native(scaler.encode(&input, &command));
    command.commit();
    command.waitUntilCompleted();

    let readback = shared_rgba8_texture(&metal, 256, 256, objc2_metal::MTLTextureUsage::ShaderRead);
    let copy = metal.queue().commandBuffer().expect("copy command buffer");
    let blit = copy.blitCommandEncoder().expect("copy blit encoder");
    // SAFETY: both textures are single-sample 2D RGBA8 textures with identical
    // extent/format, and the scaler command completed before this submission.
    unsafe {
        blit.copyFromTexture_toTexture(scaler.output_texture(), &readback);
    }
    blit.endEncoding();
    copy.commit();
    copy.waitUntilCompleted();

    // SAFETY: the copy command completed and no other encoder writes this texture.
    let pixels = native(unsafe { MetalPresenter::read_texture_rgba8(&readback, 256, 256) });
    for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let x = index % 256;
        let expected = if x <= 119 {
            Some(black)
        } else if x >= 136 {
            Some(white)
        } else {
            None
        };
        if let Some(expected) = expected {
            assert!(
                pixel
                    .iter()
                    .zip(expected)
                    .all(|(actual, expected)| actual.abs_diff(expected) <= 1),
                "pixel {x} away from the scaled edge must keep its source side within one step"
            );
        }
    }
}
