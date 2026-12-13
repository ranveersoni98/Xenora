// SPDX-License-Identifier: GPL-3.0-or-later

//! Consistency check between the two present routes for a two-plane frame.
//!
//! The loader composes a multi-plane present on the CPU
//! (`compose_present_planes` in `crates/loader/src/graphics/presentation.rs`):
//! the base plane is copied, then each overlay is blended over it. Its
//! default overlay interpretation is straight alpha (the overlay colour is
//! weighted by its own alpha; `XENORA_PRESENT_PREMULTIPLIED=1` restores the
//! premultiplied interpretation). The composed bytes then take the bytes
//! route through this crate's present quad.
//!
//! The texture route (`MetalPresenter::present_texture` /
//! `PresentFrame::encode_present_texture`) instead hands the present quad —
//! or a same-extent blit — a single caller-supplied `MTLTexture`. The
//! fragment stage is a pure sample (`return source.sample(samp, in.uv);`
//! with blending disabled in the pipeline descriptor), so by construction
//! it cannot composite a second plane: whatever texture it is given is
//! shown verbatim.
//!
//! This test pins the consequence with a small synthetic case, using
//! hand-derived expected pixels (hardcoded below, not recomputed with the
//! loader's formula):
//!
//! - the bytes route, fed the straight-alpha composite, reads back exactly
//!   those bytes — the quad itself is faithful, including at alpha < 255;
//! - the texture route, fed either plane alone, reads back that plane
//!   verbatim. Against the straight-alpha composite it diverges on every
//!   pixel except the two coincidences noted below: an opaque overlay
//!   pixel (shown correctly only if the overlay is the sampled texture)
//!   and a fully transparent overlay pixel (shown correctly only if the
//!   base is the sampled texture).
//!
//! So the routes do not agree for a two-plane present: any caller that
//! sends a multi-plane frame down the texture route loses one plane
//! entirely. That is the visible-bug shape to expect once a movie plane
//! and a UI plane are both present (for example, the UI plane vanishing,
//! or the movie showing through with the UI texture's transparent-pixel
//! RGB garbage where the UI should be invisible).

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLDevice, MTLOrigin, MTLPixelFormat, MTLRegion, MTLSize, MTLStorageMode, MTLTexture,
    MTLTextureDescriptor, MTLTextureUsage,
};
use xenora_metal::presentation::PRESENT_PIXEL_FORMAT;
use xenora_metal::{MetalError, MetalPresenter, NativeCompute, UpscaleFilter};

const WIDTH: usize = 4;
const HEIGHT: usize = 1;

/// Base plane (the "movie" plane): opaque except pixel 2, whose zero alpha
/// with non-zero RGB exercises the alpha channel of the blend.
const BASE: [[u8; 4]; WIDTH] = [
    [100, 100, 100, 255],
    [10, 20, 30, 255],
    [160, 40, 80, 0],
    [200, 150, 100, 255],
];

/// Overlay plane (the "UI" plane): half-alpha, fully transparent with RGB
/// that must contribute nothing under straight alpha, half-alpha over a
/// zero-alpha base, and opaque.
const OVERLAY: [[u8; 4]; WIDTH] = [
    [50, 0, 0, 128],
    [200, 100, 50, 0],
    [32, 180, 64, 128],
    [10, 240, 90, 255],
];

/// Straight-alpha composite of `BASE` under `OVERLAY`, derived by hand
/// from `out = src*a/255 + dst*(1-a/255)` per colour channel (with the
/// loader's `(x + 127) / 255` rounding) and the same blend for alpha:
///
/// - pixel 0, `a = 128`: R `(50*128+127)/255 + (100*127+127)/255 = 25 + 50
///   = 75`, G/B `0 + 50 = 50`, A `128 + 127 = 255`.
/// - pixel 1, `a = 0`: the overlay contributes nothing, whatever RGB it
///   carries; the base is unchanged.
/// - pixel 2, `a = 128` over a zero-alpha base: R `16 + 80 = 96`, G
///   `90 + 20 = 110`, B `32 + 40 = 72`, A `128 + 0 = 128`.
/// - pixel 3, `a = 255`: the opaque overlay replaces the base.
const STRAIGHT_ALPHA_COMPOSITE: [[u8; 4]; WIDTH] = [
    [75, 50, 50, 255],
    [10, 20, 30, 255],
    [96, 110, 72, 128],
    [10, 240, 90, 255],
];

/// Premultiplied composite of the same planes (the loader's
/// `XENORA_PRESENT_PREMULTIPLIED=1` mode), also derived by hand. It differs
/// from the straight-alpha result on pixels 0–2, which is what makes the
/// bytes-route assertion below able to tell the two modes apart: pixel 1's
/// transparent overlay RGB would add over the base instead of vanishing.
const PREMULTIPLIED_COMPOSITE: [[u8; 4]; WIDTH] = [
    [100, 50, 50, 255],
    [210, 120, 80, 255],
    [112, 200, 104, 128],
    [10, 240, 90, 255],
];

fn context() -> NativeCompute {
    NativeCompute::new().expect("native Metal device and queue")
}

/// Unwraps a native result the way the other native GPU tests do: a missing
/// device capability is reported apart from an implementation failure. Both
/// fail the test; neither counts as a pass.
fn native<T>(result: Result<T, MetalError>) -> T {
    result.unwrap_or_else(|error| {
        if error.is_capability_unavailable() {
            panic!("CAPABILITY UNAVAILABLE on this device, not an implementation failure: {error}")
        }
        panic!("IMPLEMENTATION FAILURE: {error}")
    })
}

fn flatten(pixels: &[[u8; 4]]) -> Vec<u8> {
    pixels.iter().flatten().copied().collect()
}

fn texel(pixels: &[u8], width: usize, x: usize, y: usize) -> [u8; 4] {
    let at = (y * width + x) * 4;
    pixels[at..at + 4].try_into().expect("texel")
}

/// A shared RGBA8 source texture holding `pixels`, shaped like the sources
/// the texture route accepts (see `validate_texture_source` in
/// `crates/metal/src/presentation.rs`): single-sample 2D, `ShaderRead`
/// usage, not framebuffer-only.
fn shared_rgba8_source(
    gpu: &NativeCompute,
    width: usize,
    height: usize,
    pixels: &[[u8; 4]],
) -> Retained<ProtocolObject<dyn MTLTexture>> {
    assert_eq!(pixels.len(), width * height);
    let bytes = flatten(pixels);
    // SAFETY: dimensions are the literals above and RGBA8Unorm is valid on
    // all Apple GPUs.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::RGBA8Unorm,
            width,
            height,
            false,
        )
    };
    descriptor.setStorageMode(MTLStorageMode::Shared);
    descriptor.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget);
    let texture = gpu
        .device()
        .newTextureWithDescriptor(&descriptor)
        .expect("source texture allocation");
    let region = MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width,
            height,
            depth: 1,
        },
    };
    let ptr = NonNull::new(bytes.as_ptr().cast_mut().cast::<c_void>()).unwrap();
    // SAFETY: `bytes` is exactly width*height*4 tightly packed bytes and
    // outlives this call.
    unsafe {
        texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, ptr, width * 4);
    }
    texture
}

/// Present one 4x1 source texture through the texture route into a headless
/// ring twice the target size, so the sampling quad (not the same-extent
/// blit shortcut) carries it: each source pixel replicates to a 2x1 block.
/// Returns the ring readback.
fn texture_route_readback_scaled(gpu: &NativeCompute, source_pixels: &[[u8; 4]]) -> Vec<u8> {
    let source = shared_rgba8_source(gpu, WIDTH, HEIGHT, source_pixels);
    let mut presenter = native(gpu.new_headless_presenter(WIDTH * 2, HEIGHT));
    let presented = native(presenter.present_texture(&source, UpscaleFilter::Nearest, None));
    native(presenter.flush());
    let stats = presenter.stats();
    assert_eq!(stats.texture_frames_presented, 1);
    assert_eq!(
        stats.texture_blit_frames_presented, 0,
        "scaled extents must take the sampling quad, not the blit"
    );
    // SAFETY: `flush` completed every submitted frame writing the retained
    // ring texture, and no later acquire can reuse it yet.
    native(unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, WIDTH * 2, HEIGHT) })
}

/// Present one 4x1 source texture through the same-extent texture route
/// (the blit shortcut) into a headless ring. Returns the ring readback.
fn texture_route_readback_blit(gpu: &NativeCompute, source_pixels: &[[u8; 4]]) -> Vec<u8> {
    let source = shared_rgba8_source(gpu, WIDTH, HEIGHT, source_pixels);
    let mut presenter = native(gpu.new_headless_presenter(WIDTH, HEIGHT));
    let presented = native(presenter.present_texture(&source, UpscaleFilter::Nearest, None));
    native(presenter.flush());
    let stats = presenter.stats();
    assert_eq!(stats.texture_frames_presented, 1);
    assert_eq!(
        stats.texture_blit_frames_presented, 1,
        "identical RGBA8 extents on a headless (non-framebuffer-only) ring must blit"
    );
    // SAFETY: `flush` completed every submitted frame writing the retained
    // ring texture, and no later acquire can reuse it yet.
    native(unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, WIDTH, HEIGHT) })
}

/// Present the straight-alpha composite through the bytes route (the path
/// CPU-composed loader frames take) into a headless ring. Returns the ring
/// readback.
fn bytes_route_readback(gpu: &NativeCompute, pixels: &[[u8; 4]]) -> Vec<u8> {
    let mut presenter = native(gpu.new_headless_presenter(WIDTH, HEIGHT));
    let mut frame = native(presenter.acquire_frame());
    native(frame.encode_present_rgba8_scaled(
        &flatten(pixels),
        WIDTH,
        HEIGHT,
        UpscaleFilter::Nearest,
        None,
    ));
    let presented = native(frame.finish_and_wait());
    // SAFETY: the frame completed and no other encoder writes this texture.
    native(unsafe { MetalPresenter::read_texture_rgba8(&presented.texture, WIDTH, HEIGHT) })
}

#[test]
fn texture_route_of_either_plane_diverges_from_straight_alpha_composite() {
    let gpu = context();

    // Sanity: the ring the texture route reads back from is the non-sRGB
    // RGBA8 format the quad writes, so expected bytes compare directly.
    assert_eq!(PRESENT_PIXEL_FORMAT, MTLPixelFormat::RGBA8Unorm);

    // The bytes route is faithful: fed the hand-derived straight-alpha
    // composite it shows exactly those bytes, including the half-alpha
    // pixel 2 output and pixel 1's base colours where the transparent
    // overlay contributes nothing. It also does not match the
    // premultiplied composite on pixels 0-2, so this expectation separates
    // the loader's two alpha modes on real GPU readback.
    let bytes = bytes_route_readback(&gpu, &STRAIGHT_ALPHA_COMPOSITE);
    for x in 0..WIDTH {
        assert_eq!(
            texel(&bytes, WIDTH, x, 0),
            STRAIGHT_ALPHA_COMPOSITE[x],
            "bytes route pixel {x} must be the straight-alpha composite"
        );
        if x < 3 {
            assert_ne!(
                texel(&bytes, WIDTH, x, 0),
                PREMULTIPLIED_COMPOSITE[x],
                "bytes route pixel {x} must not be the premultiplied composite"
            );
        }
    }

    // Texture route with the overlay as the sampled texture (the sampling
    // quad, scaled): the overlay is shown verbatim. Against the
    // straight-alpha composite that diverges on pixels 0-2 — pixel 0 shows
    // the unweighted overlay colour and alpha over nothing, pixel 1 shows
    // the transparent overlay's RGB garbage instead of the base, pixel 2
    // loses the base contribution — and agrees only on pixel 3, where the
    // opaque overlay replaces the base under straight alpha too.
    let overlay_quad = texture_route_readback_scaled(&gpu, &OVERLAY);
    for x in 0..WIDTH {
        for replicated in [2 * x, 2 * x + 1] {
            assert_eq!(
                texel(&overlay_quad, WIDTH * 2, replicated, 0),
                OVERLAY[x],
                "texture route (overlay source) pixel {x} must be the overlay verbatim"
            );
        }
        let shown = texel(&overlay_quad, WIDTH * 2, 2 * x, 0);
        if x == 3 {
            assert_eq!(
                shown, STRAIGHT_ALPHA_COMPOSITE[x],
                "texture route (overlay source) pixel 3 coincides: opaque overlay"
            );
        } else {
            assert_ne!(
                shown, STRAIGHT_ALPHA_COMPOSITE[x],
                "texture route (overlay source) pixel {x} diverges from the \
                 straight-alpha composite"
            );
        }
    }
    // Pixel 2's alpha happens to agree (both are the overlay's 128); its
    // colours do not.
    assert_eq!(texel(&overlay_quad, WIDTH * 2, 4, 0)[3], 128);
    assert_ne!(
        texel(&overlay_quad, WIDTH * 2, 4, 0)[..3],
        STRAIGHT_ALPHA_COMPOSITE[2][..3]
    );

    // Texture route with the base as the sampled texture: the base is shown
    // verbatim and the overlay is lost entirely. It agrees with the
    // straight-alpha composite only on pixel 1, where the transparent
    // overlay contributes nothing; pixels 0, 2 and 3 diverge (pixel 3 is
    // the visible loss of an opaque UI element over the movie).
    let base_quad = texture_route_readback_scaled(&gpu, &BASE);
    for x in 0..WIDTH {
        let shown = texel(&base_quad, WIDTH * 2, 2 * x, 0);
        assert_eq!(
            shown, BASE[x],
            "texture route (base source) pixel {x} must be the base verbatim"
        );
        if x == 1 {
            assert_eq!(
                shown, STRAIGHT_ALPHA_COMPOSITE[x],
                "texture route (base source) pixel 1 coincides: transparent overlay"
            );
        } else {
            assert_ne!(
                shown, STRAIGHT_ALPHA_COMPOSITE[x],
                "texture route (base source) pixel {x} diverges from the \
                 straight-alpha composite"
            );
        }
    }

    // The same-extent texture route takes the blit shortcut and has the
    // same single-plane behaviour: the overlay verbatim, no compositing.
    let overlay_blit = texture_route_readback_blit(&gpu, &OVERLAY);
    for x in 0..WIDTH {
        assert_eq!(
            texel(&overlay_blit, WIDTH, x, 0),
            OVERLAY[x],
            "texture route blit pixel {x} must be the overlay verbatim"
        );
    }
    assert_ne!(
        texel(&overlay_blit, WIDTH, 0, 0),
        STRAIGHT_ALPHA_COMPOSITE[0],
        "texture route blit pixel 0 diverges from the straight-alpha composite"
    );
}
