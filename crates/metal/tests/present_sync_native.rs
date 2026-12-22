// SPDX-License-Identifier: GPL-3.0-or-later

//! Presentation-synchronisation correctness for two Metal command queues.
//!
//! The resolve work and the presentation work are encoded on *separate*
//! `MTLCommandQueue`s and ordered only by an `MTLSharedEvent`, mirroring the
//! split between producing a frame and handing it to the display path. Each
//! synthetic frame is filled with a deterministic pattern derived from its
//! sequence identifier, so a readback can be classified as one of:
//!
//! * the exact sequence that should be on screen;
//! * a stale frame (a different, earlier sequence);
//! * a torn/overwritten frame (pixels from more than one sequence);
//! * an incomplete resolve (a matching prefix followed by untouched bytes).
//!
//! The CPU-side pattern and classifier tests below run as ordinary tests. The
//! tests that touch a Metal device are `#[ignore]`d; run them with:
//!
//! ```text
//! cargo test -p xenora-metal --test present_sync_native --features gpu-tests -- --ignored
//! ```
//!
//! They exercise command-queue ordering and texture readback. They are not
//! evidence about `CAMetalLayer`/WindowServer presentation itself.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

/// Width of every synthetic frame used by the tests.
pub const WIDTH: usize = 16;
/// Height of every synthetic frame used by the tests.
pub const HEIGHT: usize = 8;
/// Bytes in one RGBA8 frame.
pub const FRAME_BYTES: usize = WIDTH * HEIGHT * 4;

/// One deterministic RGBA8 pixel for `(sequence, x, y)`.
///
/// Alpha is always 255 and the colour is never all-zero, so untouched
/// (zero-filled) texture memory can never be mistaken for pattern data.
pub fn pattern_pixel(sequence: u32, x: usize, y: usize) -> [u8; 4] {
    let mut h = sequence
        .wrapping_mul(0x9E37_79B1)
        .wrapping_add((x as u32).wrapping_mul(0x85EB_CA77))
        .wrapping_add((y as u32).wrapping_mul(0xC2B2_AE3D));
    h ^= h >> 15;
    h = h.wrapping_mul(0x27D4_EB2F);
    h ^= h >> 13;
    h = h.wrapping_mul(0x1656_67B1);
    h ^= h >> 16;
    let r = (h & 0xFF) as u8;
    let g = ((h >> 8) & 0xFF) as u8;
    let b = ((h >> 16) & 0xFF) as u8;
    let (r, g, b) = if r == 0 && g == 0 && b == 0 {
        (1, 0, 0)
    } else {
        (r, g, b)
    };
    [r, g, b, 255]
}

/// The complete expected RGBA8 image for one sequence.
pub fn pattern(sequence: u32, width: usize, height: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            out.extend_from_slice(&pattern_pixel(sequence, x, y));
        }
    }
    out
}

/// What a presented-image readback actually contains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observed {
    /// Exactly the sequence that should have been on screen.
    Exact(u32),
    /// A complete frame from another sequence (stale or future frame).
    WrongSequence { expected: u32, found: u32 },
    /// A prefix of `sequence` followed by untouched (zero) bytes: the resolve
    /// did not complete before presentation.
    Partial {
        sequence: u32,
        matching_pixels: usize,
    },
    /// Pixels from no known sequence, or from more than one: torn/overwritten.
    Mixed,
}

/// Independently classifies a readback against the patterns of `known`
/// sequences.
pub fn classify(
    actual: &[u8],
    expected: u32,
    known: &[u32],
    width: usize,
    height: usize,
) -> Observed {
    assert_eq!(actual.len(), width * height * 4, "readback size");
    let expected_pattern = pattern(expected, width, height);
    if actual == expected_pattern.as_slice() {
        return Observed::Exact(expected);
    }
    for &sequence in known {
        if sequence != expected && actual == pattern(sequence, width, height).as_slice() {
            return Observed::WrongSequence {
                expected,
                found: sequence,
            };
        }
    }

    // Per pixel, which known sequence (if any) does this pixel equal?
    let pixels = actual.as_chunks::<4>().0;
    let total = pixels.len();
    let patterns: Vec<(u32, Vec<[u8; 4]>)> = known
        .iter()
        .map(|&s| (s, pattern(s, width, height).as_chunks::<4>().0.to_vec()))
        .collect();
    let owners: Vec<Option<u32>> = pixels
        .iter()
        .enumerate()
        .map(|(index, pixel)| {
            patterns
                .iter()
                .find(|(_, expected)| expected[index] == *pixel)
                .map(|(sequence, _)| *sequence)
        })
        .collect();

    let distinct: std::collections::BTreeSet<u32> = owners.iter().flatten().copied().collect();
    if owners.iter().all(Option::is_some) {
        // Every pixel belongs to some sequence. One owner would already have
        // matched exactly above, so this is a mixture.
        debug_assert!(distinct.len() > 1);
        return Observed::Mixed;
    }

    // A partial resolve leaves a matching prefix and zero-filled tail.
    let expected_pixels = expected_pattern.as_chunks::<4>().0;
    let matching_prefix = pixels
        .iter()
        .zip(expected_pixels.iter())
        .take_while(|(actual, expected)| actual == expected)
        .count();
    let tail_is_untouched = pixels[matching_prefix..]
        .iter()
        .all(|pixel| *pixel == [0, 0, 0, 0]);
    if matching_prefix > 0 && matching_prefix < total && tail_is_untouched {
        return Observed::Partial {
            sequence: expected,
            matching_pixels: matching_prefix,
        };
    }
    Observed::Mixed
}

#[cfg(test)]
mod cpu_tests {
    use super::*;

    #[test]
    fn patterns_are_distinct_and_never_zero() {
        let images: Vec<Vec<u8>> = (0..64u32).map(|s| pattern(s, WIDTH, HEIGHT)).collect();
        for image in &images {
            assert_eq!(image.len(), FRAME_BYTES);
            assert!(
                image
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| pixel[3] == 255 && *pixel != [0, 0, 0, 0]),
                "every pattern pixel must be opaque and non-zero"
            );
        }
        for a in 0..images.len() {
            for b in (a + 1)..images.len() {
                assert_ne!(images[a], images[b], "sequences {a} and {b} collide");
            }
        }
    }

    #[test]
    fn classifier_accepts_the_exact_sequence() {
        let known = [3, 4, 5];
        assert_eq!(
            classify(&pattern(4, WIDTH, HEIGHT), 4, &known, WIDTH, HEIGHT),
            Observed::Exact(4)
        );
    }

    #[test]
    fn classifier_reports_a_stale_frame() {
        let known = [3, 4, 5];
        assert_eq!(
            classify(&pattern(3, WIDTH, HEIGHT), 5, &known, WIDTH, HEIGHT),
            Observed::WrongSequence {
                expected: 5,
                found: 3
            }
        );
    }

    #[test]
    fn classifier_reports_an_incomplete_resolve() {
        let known = [4, 6];
        let mut half = pattern(4, WIDTH, HEIGHT);
        let half_bytes = FRAME_BYTES / 2;
        half[half_bytes..].fill(0);
        assert_eq!(
            classify(&half, 4, &known, WIDTH, HEIGHT),
            Observed::Partial {
                sequence: 4,
                matching_pixels: WIDTH * HEIGHT / 2
            }
        );
    }

    #[test]
    fn classifier_reports_a_torn_overwrite() {
        let known = [2, 9];
        let mut torn = pattern(2, WIDTH, HEIGHT);
        let half_bytes = FRAME_BYTES / 2;
        torn[half_bytes..].copy_from_slice(&pattern(9, WIDTH, HEIGHT)[half_bytes..]);
        assert_eq!(classify(&torn, 2, &known, WIDTH, HEIGHT), Observed::Mixed);
    }

    #[test]
    fn classifier_rejects_unrelated_bytes() {
        let known = [0, 1];
        let garbage = vec![0xAB; FRAME_BYTES];
        assert_eq!(
            classify(&garbage, 1, &known, WIDTH, HEIGHT),
            Observed::Mixed
        );
    }
}

#[cfg(feature = "gpu-tests")]
mod gpu {
    use std::ffi::c_void;
    use std::ptr::NonNull;

    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_metal::{
        MTLBlitCommandEncoder, MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
        MTLDevice, MTLOrigin, MTLPixelFormat, MTLRegion, MTLResourceOptions, MTLSharedEvent,
        MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage,
    };
    use xenora_metal::NativeCompute;

    use super::{HEIGHT, Observed, WIDTH, classify, pattern};

    fn context() -> NativeCompute {
        NativeCompute::new().expect("native Metal device and queue")
    }

    fn texture(
        device: &ProtocolObject<dyn MTLDevice>,
        width: usize,
        height: usize,
    ) -> Retained<ProtocolObject<dyn MTLTexture>> {
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::RGBA8Unorm,
                width,
                height,
                false,
            )
        };
        descriptor.setTextureType(MTLTextureType::Type2D);
        descriptor.setStorageMode(MTLStorageMode::Shared);
        descriptor.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget);
        device
            .newTextureWithDescriptor(&descriptor)
            .expect("shared RGBA8 texture")
    }

    fn buffer(
        device: &ProtocolObject<dyn MTLDevice>,
        bytes: &[u8],
    ) -> Retained<ProtocolObject<dyn MTLBuffer>> {
        let buffer = device
            .newBufferWithLength_options(bytes.len(), MTLResourceOptions::StorageModeShared)
            .expect("shared staging buffer");
        // SAFETY: the buffer is at least `bytes.len()` bytes of shared memory
        // and nothing else writes it before the GPU copy is submitted.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                buffer.contents().cast::<u8>().as_ptr(),
                bytes.len(),
            );
        }
        buffer
    }

    fn queue(
        device: &ProtocolObject<dyn MTLDevice>,
    ) -> Retained<ProtocolObject<dyn MTLCommandQueue>> {
        device.newCommandQueue().expect("second command queue")
    }

    fn event(
        device: &ProtocolObject<dyn MTLDevice>,
    ) -> Retained<ProtocolObject<dyn MTLSharedEvent>> {
        device.newSharedEvent().expect("shared event")
    }

    fn read_texture(
        texture: &ProtocolObject<dyn MTLTexture>,
        width: usize,
        height: usize,
    ) -> Vec<u8> {
        let row = width * 4;
        let mut out = vec![0u8; row * height];
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width,
                height,
                depth: 1,
            },
        };
        // SAFETY: `out` is one tightly packed RGBA8 image, the region is the
        // whole single-mip texture, and the caller waited for GPU completion.
        unsafe {
            texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::new(out.as_mut_ptr().cast::<c_void>()).expect("non-null readback"),
                row,
                region,
                0,
            );
        }
        out
    }

    /// Stages `bytes` into `texture` on `queue`, signalling `event` afterwards.
    fn upload_and_signal(
        queue: &ProtocolObject<dyn MTLCommandQueue>,
        event: &ProtocolObject<dyn MTLSharedEvent>,
        texture: &ProtocolObject<dyn MTLTexture>,
        staging: &ProtocolObject<dyn MTLBuffer>,
        bytes: &[u8],
        signal: u64,
    ) {
        let command = queue.commandBuffer().expect("resolve command buffer");
        let blit = command.blitCommandEncoder().expect("resolve blit encoder");
        // SAFETY: `staging` holds exactly `bytes`, rows are WIDTH*4 bytes and
        // the destination is the whole WIDTH x HEIGHT RGBA8 texture.
        unsafe {
            blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                staging,
                0,
                WIDTH * 4,
                bytes.len(),
                MTLSize {
                    width: WIDTH,
                    height: HEIGHT,
                    depth: 1,
                },
                texture,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
            );
        }
        blit.endEncoding();
        command.encodeSignalEvent_value(event.as_ref(), signal);
        command.commit();
    }

    /// Copies `source` into `destination` on `queue`, after `event >= wait`.
    fn present(
        queue: &ProtocolObject<dyn MTLCommandQueue>,
        event: &ProtocolObject<dyn MTLSharedEvent>,
        wait: u64,
        source: &ProtocolObject<dyn MTLTexture>,
        destination: &ProtocolObject<dyn MTLTexture>,
    ) -> Retained<ProtocolObject<dyn MTLCommandBuffer>> {
        let command = queue.commandBuffer().expect("present command buffer");
        command.encodeWaitForEvent_value(event.as_ref(), wait);
        let blit = command.blitCommandEncoder().expect("present blit encoder");
        // SAFETY: both textures are WIDTH x HEIGHT RGBA8 single-mip and the
        // copy covers the whole image.
        unsafe {
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                source,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize {
                    width: WIDTH,
                    height: HEIGHT,
                    depth: 1,
                },
                destination,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
            );
        }
        blit.endEncoding();
        command.commit();
        command
    }

    struct Frame {
        sequence: u32,
        resolve: Retained<ProtocolObject<dyn MTLTexture>>,
        staging: Retained<ProtocolObject<dyn MTLBuffer>>,
        bytes: Vec<u8>,
    }

    fn frames(device: &ProtocolObject<dyn MTLDevice>, sequences: &[u32]) -> Vec<Frame> {
        sequences
            .iter()
            .map(|&sequence| {
                let bytes = pattern(sequence, WIDTH, HEIGHT);
                Frame {
                    sequence,
                    resolve: texture(device, WIDTH, HEIGHT),
                    staging: buffer(device, &bytes),
                    bytes,
                }
            })
            .collect()
    }

    #[test]
    #[ignore = "requires a native Metal device (one GPU job); run: cargo test -p xenora-metal --test present_sync_native --features gpu-tests -- --ignored"]
    fn separate_queues_burst_with_delayed_consumer_presents_latest() {
        let gpu = context();
        let device = gpu.device();
        let resolve_queue = queue(device);
        let present_queue = queue(device);
        let event = event(device);
        let presented = texture(device, WIDTH, HEIGHT);
        let frames = frames(device, &[0, 1, 2, 3, 4]);
        let latest = frames.last().expect("frames").sequence;

        // Burst: every resolve is committed before any present work exists.
        for frame in &frames {
            upload_and_signal(
                &resolve_queue,
                &event,
                &frame.resolve,
                &frame.staging,
                &frame.bytes,
                u64::from(frame.sequence) + 1,
            );
        }
        // Delayed consumer: every present packet waits for the *last* signal,
        // so the queue cannot start consuming before all resolves landed.
        let mut last = None;
        for frame in &frames {
            last = Some(present(
                &present_queue,
                &event,
                u64::from(latest) + 1,
                &frame.resolve,
                &presented,
            ));
        }
        last.expect("present work").waitUntilCompleted();

        let actual = read_texture(&presented, WIDTH, HEIGHT);
        let known: Vec<u32> = frames.iter().map(|frame| frame.sequence).collect();
        assert_eq!(
            classify(&actual, latest, &known, WIDTH, HEIGHT),
            Observed::Exact(latest),
            "delayed consumer must present the latest sequence, not a stale one"
        );
    }

    #[test]
    #[ignore = "requires a native Metal device (one GPU job); run: cargo test -p xenora-metal --test present_sync_native --features gpu-tests -- --ignored"]
    fn dropped_packet_is_never_presented() {
        let gpu = context();
        let device = gpu.device();
        let resolve_queue = queue(device);
        let present_queue = queue(device);
        let event = event(device);
        let presented = texture(device, WIDTH, HEIGHT);
        // Sequence 2 is dropped: never resolved, never presented.
        let frames = frames(device, &[0, 1, 3]);
        let known = [0, 1, 2, 3];

        for frame in &frames {
            upload_and_signal(
                &resolve_queue,
                &event,
                &frame.resolve,
                &frame.staging,
                &frame.bytes,
                u64::from(frame.sequence) + 1,
            );
        }
        let mut last = None;
        for frame in &frames {
            last = Some(present(
                &present_queue,
                &event,
                u64::from(frame.sequence) + 1,
                &frame.resolve,
                &presented,
            ));
        }
        last.expect("present work").waitUntilCompleted();

        let actual = read_texture(&presented, WIDTH, HEIGHT);
        assert_eq!(
            classify(&actual, 3, &known, WIDTH, HEIGHT),
            Observed::Exact(3)
        );
        assert_ne!(
            classify(&actual, 3, &known, WIDTH, HEIGHT),
            Observed::WrongSequence {
                expected: 3,
                found: 2
            },
            "a dropped packet must never appear on screen"
        );
    }

    #[test]
    #[ignore = "requires a native Metal device (one GPU job); run: cargo test -p xenora-metal --test present_sync_native --features gpu-tests -- --ignored"]
    fn paced_submission_presents_every_sequence_exactly() {
        let gpu = context();
        let device = gpu.device();
        let resolve_queue = queue(device);
        let present_queue = queue(device);
        let event = event(device);
        let presented = texture(device, WIDTH, HEIGHT);
        let sequences = [0u32, 1, 2, 3];
        let frames = frames(device, &sequences);

        for frame in &frames {
            upload_and_signal(
                &resolve_queue,
                &event,
                &frame.resolve,
                &frame.staging,
                &frame.bytes,
                u64::from(frame.sequence) + 1,
            );
            present(
                &present_queue,
                &event,
                u64::from(frame.sequence) + 1,
                &frame.resolve,
                &presented,
            )
            .waitUntilCompleted();
            let actual = read_texture(&presented, WIDTH, HEIGHT);
            assert_eq!(
                classify(&actual, frame.sequence, &sequences, WIDTH, HEIGHT),
                Observed::Exact(frame.sequence),
                "paced frame {} must be presented exactly once",
                frame.sequence
            );
        }
    }

    #[test]
    #[ignore = "requires a native Metal device (one GPU job); run: cargo test -p xenora-metal --test present_sync_native --features gpu-tests -- --ignored"]
    fn incomplete_resolve_is_detected_not_presented_as_complete() {
        let gpu = context();
        let device = gpu.device();
        let resolve_queue = queue(device);
        let present_queue = queue(device);
        let event = event(device);
        let presented = texture(device, WIDTH, HEIGHT);
        let bytes = pattern(6, WIDTH, HEIGHT);
        let staging = buffer(device, &bytes);
        let resolve = texture(device, WIDTH, HEIGHT);

        // Fault injection: copy only the top half of the pattern, then signal.
        let command = resolve_queue
            .commandBuffer()
            .expect("resolve command buffer");
        let blit = command.blitCommandEncoder().expect("resolve blit encoder");
        // SAFETY: the staging buffer holds the full pattern and the region is
        // the top half of the destination texture.
        unsafe {
            blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                &staging,
                0,
                WIDTH * 4,
                WIDTH * 4 * (HEIGHT / 2),
                MTLSize {
                    width: WIDTH,
                    height: HEIGHT / 2,
                    depth: 1,
                },
                &resolve,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
            );
        }
        blit.endEncoding();
        command.encodeSignalEvent_value(event.as_ref(), 7);
        command.commit();

        present(&present_queue, &event, 7, &resolve, &presented).waitUntilCompleted();
        let actual = read_texture(&presented, WIDTH, HEIGHT);
        assert_eq!(
            classify(&actual, 6, &[6], WIDTH, HEIGHT),
            Observed::Partial {
                sequence: 6,
                matching_pixels: WIDTH * (HEIGHT / 2)
            },
            "an incomplete resolve must not read as a complete frame"
        );
    }

    #[test]
    #[ignore = "requires a native Metal device (one GPU job); run: cargo test -p xenora-metal --test present_sync_native --features gpu-tests -- --ignored"]
    fn torn_overwrite_is_detected_as_mixed() {
        let gpu = context();
        let device = gpu.device();
        let resolve_queue = queue(device);
        let present_queue = queue(device);
        let event = event(device);
        let presented = texture(device, WIDTH, HEIGHT);
        let old = pattern(2, WIDTH, HEIGHT);
        let new = pattern(9, WIDTH, HEIGHT);
        let old_staging = buffer(device, &old);
        let new_staging = buffer(device, &new);
        let resolve = texture(device, WIDTH, HEIGHT);

        // Fault injection: write the top half from sequence 2 and the bottom
        // half from sequence 9 into the same texture before signalling.
        let command = resolve_queue
            .commandBuffer()
            .expect("resolve command buffer");
        let blit = command.blitCommandEncoder().expect("resolve blit encoder");
        // SAFETY: both staging buffers hold full patterns and each region is
        // within the destination texture.
        unsafe {
            blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                &old_staging,
                0,
                WIDTH * 4,
                WIDTH * 4 * (HEIGHT / 2),
                MTLSize {
                    width: WIDTH,
                    height: HEIGHT / 2,
                    depth: 1,
                },
                &resolve,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
            );
            blit.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                &new_staging,
                0,
                WIDTH * 4,
                WIDTH * 4 * (HEIGHT / 2),
                MTLSize {
                    width: WIDTH,
                    height: HEIGHT / 2,
                    depth: 1,
                },
                &resolve,
                0,
                0,
                MTLOrigin {
                    x: 0,
                    y: (HEIGHT / 2) as usize,
                    z: 0,
                },
            );
        }
        blit.endEncoding();
        command.encodeSignalEvent_value(event.as_ref(), 10);
        command.commit();

        present(&present_queue, &event, 10, &resolve, &presented).waitUntilCompleted();
        let actual = read_texture(&presented, WIDTH, HEIGHT);
        assert_eq!(
            classify(&actual, 2, &[2, 9], WIDTH, HEIGHT),
            Observed::Mixed,
            "a torn overwrite matches no single sequence"
        );
    }
}
