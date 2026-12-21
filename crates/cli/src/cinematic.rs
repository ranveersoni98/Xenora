// SPDX-License-Identifier: GPL-3.0-or-later
//! PHOENIX_V70_CINEMATIC: native macOS movie decode/encode for the CLI.
//!
//! Decoding uses AVFoundation's AVAssetReader (VideoToolbox-backed H.264 /
//! HEVC decode on Apple Silicon) configured for 32BGRA pixel buffers, so
//! frames arrive in the decoder's native BGRA order, which is also Metal's
//! native `MTLPixelFormatBGRA8Unorm` order: a frame can be uploaded to a
//! Metal texture unchanged. Encoding for
//! authored test media uses AVAssetWriter with CMSampleBuffers built from
//! CVPixelBuffers. Playback pacing reuses the media sync core's 100 ns
//! timestamp units (presentation timestamps are converted from CMTime).

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use std::ffi::{CString, c_void};
use std::path::Path;

use objc2::__framework_prelude::*;
use objc2::rc::Retained as ObjRetained;
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2_av_foundation::{
    AVAsset, AVAssetReader, AVAssetReaderOutput, AVAssetReaderTrackOutput, AVAssetTrack,
    AVAssetWriter, AVAssetWriterInput, AVFileTypeMPEG4, AVMediaTypeVideo, AVVideoCodecKey,
    AVVideoCodecTypeH264, AVVideoColorPrimaries_ITU_R_709_2, AVVideoColorPrimariesKey,
    AVVideoColorPropertiesKey, AVVideoHeightKey, AVVideoTransferFunction_ITU_R_709_2,
    AVVideoTransferFunctionKey, AVVideoWidthKey, AVVideoYCbCrMatrix_ITU_R_709_2,
    AVVideoYCbCrMatrixKey,
};
use objc2_core_foundation::{CFAllocator, CFDictionary};
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime, CMTimeFlags,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, CVReturn,
    kCVPixelBufferHeightKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey,
    kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSObject, NSString, NSURL};

// vImage channel permute (Accelerate), declared locally following the
// metal crate's framework FFI pattern. The SDK documents
// `result[i] = srcPixel[permuteMap[i]]`, so the map [2, 1, 0, 3] swaps
// the first and third channels: BGRA -> RGBA on decode and the same
// map RGBA -> BGRA on encode (the permutation is its own inverse).
// `vImage_Buffer` field order is height before width, `vImagePixelCount`
// is `unsigned long`, `vImage_Error` is `ssize_t`, flags are `u32`.
#[repr(C)]
struct VImageBuffer {
    data: *mut c_void,
    height: usize,
    width: usize,
    row_bytes: usize,
}

#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    fn vImagePermuteChannels_ARGB8888(
        src: *const VImageBuffer,
        dest: *const VImageBuffer,
        permute_map: *const u8,
        flags: u32,
    ) -> isize;
}

const PERMUTE_SWAP_FIRST_THIRD: [u8; 4] = [2, 1, 0, 3];

/// Strided 4-channel permute with map [2, 1, 0, 3] via vImage.
/// Returns `true` on `kvImageNoError`; the caller falls back to the
/// scalar loop on `false` (including zero-sized frames).
///
/// # Safety
/// Both pointers must be valid for `height` rows of `row_bytes` bytes,
/// each row holding at least `width * 4` bytes, and must not overlap.
unsafe fn permute_channels_2103_vimage(
    src: *const u8,
    src_row_bytes: usize,
    dst: *mut u8,
    dst_row_bytes: usize,
    width: usize,
    height: usize,
) -> bool {
    if width == 0 || height == 0 || src.is_null() || dst.is_null() {
        return false;
    }
    let src_buffer = VImageBuffer {
        data: src as *mut c_void,
        height,
        width,
        row_bytes: src_row_bytes,
    };
    let dst_buffer = VImageBuffer {
        data: dst as *mut c_void,
        height,
        width,
        row_bytes: dst_row_bytes,
    };
    // SAFETY: buffer structs and the permute map outlive the call;
    // pointer/stride validity is the caller's contract above.
    let status = unsafe {
        vImagePermuteChannels_ARGB8888(
            &raw const src_buffer,
            &raw const dst_buffer,
            PERMUTE_SWAP_FIRST_THIRD.as_ptr(),
            0, // kvImageNoFlags
        )
    };
    status == 0
}

/// Scalar fallback for [`permute_channels_2103_vimage`] on one packed
/// row pair: swaps channels 0 and 2 of every pixel.
fn permute_channels_2103_scalar(src: &[u8], dst: &mut [u8]) {
    debug_assert_eq!(src.len(), dst.len());
    for (s, d) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0.iter_mut())
    {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
    }
}

/// Pack `height` rows of `width * 4` bytes from a strided source into
/// `dst`, dropping the padding between rows.
///
/// AVFoundation vends BGRA rows padded to the CVPixelBuffer row stride.
/// This is a plain row copy with no channel permutation: BGRA is both the
/// decoder's native order and a native Metal texture format
/// (`MTLPixelFormatBGRA8Unorm`), so the bytes can go to the GPU unchanged.
/// `dst` keeps its allocation across calls (`clear` + one `reserve`), so a
/// pacing loop can reuse one frame buffer.
///
/// # Safety
/// `src` must be valid for `height` rows of `row_bytes` bytes, each row
/// holding at least `width * 4` readable bytes.
unsafe fn pack_rows(
    src: *const u8,
    row_bytes: usize,
    dst: &mut Vec<u8>,
    width: usize,
    height: usize,
) {
    dst.clear();
    dst.reserve(width * height * 4);
    for y in 0..height {
        // SAFETY: the caller guarantees each row is readable for
        // width * 4 bytes at row_bytes spacing.
        let row = unsafe { std::slice::from_raw_parts(src.add(y * row_bytes), width * 4) };
        dst.extend_from_slice(row);
    }
}

/// One decoded movie frame: tightly packed BGRA8 bytes plus its
/// presentation timestamp in 100 ns units (the media sync core's unit).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedMovieFrame {
    pub width: u32,
    pub height: u32,
    pub pts_100ns: i64,
    /// Packed `MTLPixelFormatBGRA8Unorm` bytes (B, G, R, A per pixel), rows
    /// tightly packed. This is the decoder's native order, so no channel
    /// permutation is needed before a Metal upload.
    pub bgra: Vec<u8>,
}

/// Convert a presentation timestamp to 100 ns units, or `None` when the
/// timestamp cannot anchor a presentation clock: non-positive timescale,
/// missing `kCMTimeFlags_Valid`, an implied-value flag (+inf/-inf/
/// indefinite, whose value fields are ignored by definition), a nonzero
/// epoch (loop/sequence offset this slice does not model), a negative
/// value, or a result outside `i64`. Returning `0` for such stamps (the
/// old behavior) made every affected frame look due at t=0, so a pacing
/// loop dropped or flashed the opening frames and any audio-sync anchor
/// derived from the first stamp never advanced.
fn cm_time_to_100ns(time: &CMTime) -> Option<i64> {
    // CMTime is packed(4); copy fields out by value, never by reference.
    let (value, timescale, flags, epoch) = (time.value, time.timescale, time.flags, time.epoch);
    if timescale <= 0
        || !flags.contains(CMTimeFlags::Valid)
        || flags.intersects(CMTimeFlags::ImpliedValueFlagsMask)
        || epoch != 0
        || value < 0
    {
        return None;
    }
    let numerator = i128::from(value) * 10_000_000i128;
    // A timescale of 1 with a huge value overflows i64 after conversion;
    // saturating/wrapping would silently reorder the timeline.
    i64::try_from(numerator / i128::from(timescale)).ok()
}

/// Reject a frame whose presentation stamp does not strictly advance the
/// timeline (`pts <= last`). AVAssetReader normally delivers presentation
/// order, but reordered (B-frame decode-order) or duplicated stamps must
/// fail loudly here rather than run the caller's pacing/audio clock
/// backwards on the present path. Mirrors the Swift player's
/// `nextChecked` gate (numeric, epoch 0, >= 0, strictly increasing).
fn check_pts_monotonic(last: Option<i64>, pts: i64) -> Result<(), String> {
    match last {
        Some(prev) if pts <= prev => Err(format!(
            "movie frame presentation timestamp did not advance: {pts} <= {prev} (100ns units)"
        )),
        _ => Ok(()),
    }
}

/// Opening-movie containers AVFoundation cannot decode, named by extension.
///
/// OpenScarlett keeps these off its platform media engine: its `mfplat_xs`
/// shim only claims H.264/HEVC (extension/Annex-B probe in
/// `DetectCodecFromUrlAndBytes`, `src/shims/mfplat_shim.cpp`), while Bink2
/// gets a separate streaming decoder (`src/shims/bink2_scarlett_shim.cpp`,
/// README "Media" row: `mfplat` H.264/HEVC + multi-frame `Bink2`).
/// gitlab.com/Ahmet-Dedeler/OpenScarlett
/// Sending a `.bk2`/`.wmv` to AVAssetReader only surfaces as an opaque
/// "failed to start" at open, so reject it here with the actual blocker.
fn unsupported_opening_movie_container(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "bk2" | "bik" | "bink" => Some(
            "Bink opening movie: AVAssetReader has no Bink decoder; \
             a dedicated Bink/Bink2 decoder is required",
        ),
        "wmv" | "asf" => Some(
            "Windows Media opening movie: AVAssetReader has no WMV/ASF decoder; \
             a dedicated WMV decoder is required",
        ),
        _ => None,
    }
}

/// Reader output for one video track, decoded to packed 32-bit BGRA.
///
/// `AVAssetReaderVideoOutput` (the class the previous implementation tried to
/// use) does not exist in the shipped AVFoundation runtime; the documented
/// concrete output is `AVAssetReaderTrackOutput`, which decodes a track to the
/// uncompressed format named by its output settings.

fn make_reader_video_output(
    track: &AVAssetTrack,
) -> Result<ObjRetained<AVAssetReaderOutput>, String> {
    // CVPixelBuffer attribute keys are the toll-free CFString constants
    // "PixelFormatType" / "Width" / "Height" (CVPixelBuffer.h).
    let format_key = NSString::from_str("PixelFormatType");
    let fmt_num = NSNumber::new_u32(kCVPixelFormatType_32BGRA);
    let settings = NSDictionary::<NSString, AnyObject>::from_slices(&[&*format_key], &[&*fmt_num]);
    // SAFETY: the track belongs to the reader's asset (the caller read it
    // from that asset) and the settings dictionary holds only the documented
    // uncompressed-video pixel-format key, so initialization cannot request
    // compressed output.
    let output = unsafe {
        AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
            track,
            Some(&settings),
        )
    };
    Ok(ObjRetained::into_super(output))
}

/// Streaming movie reader: pull frames one at a time for pacing loops.
pub struct CinematicPlayer {
    reader: ObjRetained<AVAssetReader>,
    output: ObjRetained<AVAssetReaderOutput>,
    /// Last accepted frame PTS (100 ns units) for monotonic pacing checks.
    last_pts_100ns: Option<i64>,
}

impl CinematicPlayer {
    /// Open a movie file and start reading its first video track.
    pub fn open(path: &Path) -> Result<Self, String> {
        let path_str = path.to_str().ok_or("movie path is not valid UTF-8")?;
        if let Some(reason) = unsupported_opening_movie_container(path) {
            return Err(reason.into());
        }
        let path_ns = NSString::from_str(path_str);
        let url = NSURL::fileURLWithPath(&path_ns);
        // SAFETY: URL and asset are valid by construction above.
        let asset = unsafe { AVAsset::assetWithURL(&url) };
        let media_type = unsafe { AVMediaTypeVideo }
            .ok_or("AVMediaTypeVideo unavailable on this OS")?
            .clone();
        let tracks: ObjRetained<NSArray<AVAssetTrack>> =
            // SAFETY: tracksWithMediaType: is a plain query on a live asset.
            unsafe { asset.tracksWithMediaType(&media_type) };
        if tracks.is_empty() {
            return Err("movie has no video track".into());
        }
        let track = tracks.objectAtIndex(0);
        let reader = match unsafe { AVAssetReader::assetReaderWithAsset_error(&asset) } {
            Ok(reader) => reader,
            Err(error) => return Err(format!("AVAssetReader creation failed: {error}")),
        };
        let output = make_reader_video_output(&track)?;
        // SAFETY: output is a freshly initialized reader output.
        unsafe { reader.addOutput(&output) };
        // SAFETY: startReading begins deterministic sequential sample delivery.
        if !unsafe { reader.startReading() } {
            return Err("AVAssetReader failed to start".into());
        }
        Ok(Self {
            reader,
            output,
            last_pts_100ns: None,
        })
    }

    /// Next decoded frame in presentation order, or `None` at end of stream.
    pub fn next_frame(&mut self) -> Result<Option<DecodedMovieFrame>, String> {
        loop {
            // SAFETY: copyNextSampleBuffer is the documented synchronous pull API.
            let sample = match unsafe { self.output.copyNextSampleBuffer() } {
                Some(sample) => sample,
                None => return Ok(None),
            };
            // Marker-only buffers (zero samples) carry no pixels; skip them.
            // SAFETY: CMSampleBufferGetNumSamples on a live sample buffer.
            let num = unsafe { sample.num_samples() };
            if num == 0 {
                continue;
            }
            let image_buffer =
                unsafe { sample.image_buffer() }.ok_or("sample buffer has no image buffer")?;
            let frame = pixel_buffer_to_frame(&image_buffer, &sample)?;
            check_pts_monotonic(self.last_pts_100ns, frame.pts_100ns)?;
            self.last_pts_100ns = Some(frame.pts_100ns);
            return Ok(Some(frame));
        }
    }
}

fn pixel_buffer_to_frame(
    image_buffer: &CVImageBuffer,
    sample: &CMSampleBuffer,
) -> Result<DecodedMovieFrame, String> {
    // SAFETY: the buffer is owned by the sample we just pulled; lock/unlock
    // bracket the byte copies and all accesses stay inside plane 0 bounds.
    unsafe {
        let status: CVReturn =
            CVPixelBufferLockBaseAddress(image_buffer, CVPixelBufferLockFlags(0));
        if status != 0 {
            return Err(format!("CVPixelBufferLockBaseAddress failed: {status}"));
        }
        let width = CVPixelBufferGetWidth(image_buffer);
        let height = CVPixelBufferGetHeight(image_buffer);
        let row_bytes = CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 0);
        let base = CVPixelBufferGetBaseAddressOfPlane(image_buffer, 0);
        // The reader output is BGRA, the decoder's native order and a
        // native Metal texture format, so the rows are copied verbatim
        // (stride padding dropped) with no channel permutation. The buffer
        // is filled by the copy alone: no zero-fill pass, no shuffle pass.
        let mut bgra = Vec::new();
        // SAFETY: `base` is the locked plane-0 address and each of the
        // `height` rows is readable for `width * 4` bytes.
        pack_rows(
            base as *const u8,
            row_bytes as usize,
            &mut bgra,
            width as usize,
            height as usize,
        );
        CVPixelBufferUnlockBaseAddress(image_buffer, CVPixelBufferLockFlags(0));
        let pts_time = sample.presentation_time_stamp();
        let pts_100ns = cm_time_to_100ns(&pts_time)
            .ok_or("movie frame has no valid nonnegative presentation timestamp (100ns units)")?;
        Ok(DecodedMovieFrame {
            width: u32::try_from(width).map_err(|_| "frame width overflow")?,
            height: u32::try_from(height).map_err(|_| "frame height overflow")?,
            pts_100ns,
            bgra,
        })
    }
}

/// Decode up to `max_frames` frames from a movie file (synchronous helper
/// over [`CinematicPlayer`]).
pub fn decode_movie_rgba(path: &Path, max_frames: usize) -> Result<Vec<DecodedMovieFrame>, String> {
    let mut player = CinematicPlayer::open(path)?;
    let mut frames = Vec::new();
    while frames.len() < max_frames {
        match player.next_frame()? {
            Some(frame) => frames.push(frame),
            None => break,
        }
    }
    Ok(frames)
}

/// Write an authored test movie: solid-color RGBA frames at `fps` encoded
/// as H.264 MPEG-4. Used by tests to produce original media fixtures.
pub fn write_test_movie(
    path: &Path,
    width: u32,
    height: u32,
    fps: u32,
    frames_rgba: &[&[u8]],
) -> Result<(), String> {
    if frames_rgba.is_empty() || fps == 0 {
        return Err("test movie needs at least one frame and a nonzero fps".into());
    }
    let expected = (width * height * 4) as usize;
    for frame in frames_rgba {
        if frame.len() != expected {
            return Err("test movie frame byte length mismatch".into());
        }
    }
    let _ = std::fs::remove_file(path);
    let path_str = path.to_str().ok_or("movie path is not valid UTF-8")?;
    let path_ns = NSString::from_str(path_str);
    let url = NSURL::fileURLWithPath(&path_ns);
    let file_type = unsafe { AVFileTypeMPEG4 }
        .ok_or("AVFileTypeMPEG4 unavailable")?
        .clone();
    let writer = match unsafe { AVAssetWriter::assetWriterWithURL_fileType_error(&url, &file_type) }
    {
        Ok(writer) => writer,
        Err(error) => return Err(format!("AVAssetWriter creation failed: {error}")),
    };
    let codec_key: &NSString = unsafe { AVVideoCodecKey }.ok_or("AVVideoCodecKey unavailable")?;
    let codec_value = unsafe { AVVideoCodecTypeH264 }.ok_or("AVVideoCodecTypeH264 unavailable")?;
    let width_key: &NSString = unsafe { AVVideoWidthKey }.ok_or("AVVideoWidthKey unavailable")?;
    let height_key: &NSString =
        unsafe { AVVideoHeightKey }.ok_or("AVVideoHeightKey unavailable")?;
    let width_num = NSNumber::new_u32(width);
    let height_num = NSNumber::new_u32(height);
    // Tag the encoded track with the BT.709 primaries, transfer function and
    // matrix the encoder actually uses. Without the tags the decoder guesses
    // BT.601 for H.264 and a round trip shifts saturated colors by ~20 units.
    let color_key: &NSString =
        unsafe { AVVideoColorPropertiesKey }.ok_or("AVVideoColorPropertiesKey unavailable")?;
    let primaries_key: &NSString =
        unsafe { AVVideoColorPrimariesKey }.ok_or("AVVideoColorPrimariesKey unavailable")?;
    let transfer_key: &NSString =
        unsafe { AVVideoTransferFunctionKey }.ok_or("AVVideoTransferFunctionKey unavailable")?;
    let matrix_key: &NSString =
        unsafe { AVVideoYCbCrMatrixKey }.ok_or("AVVideoYCbCrMatrixKey unavailable")?;
    let primaries_709: &NSString = unsafe { AVVideoColorPrimaries_ITU_R_709_2 }
        .ok_or("AVVideoColorPrimaries_ITU_R_709_2 unavailable")?;
    let transfer_709: &NSString = unsafe { AVVideoTransferFunction_ITU_R_709_2 }
        .ok_or("AVVideoTransferFunction_ITU_R_709_2 unavailable")?;
    let matrix_709: &NSString = unsafe { AVVideoYCbCrMatrix_ITU_R_709_2 }
        .ok_or("AVVideoYCbCrMatrix_ITU_R_709_2 unavailable")?;
    let color_properties = NSDictionary::<NSString, AnyObject>::from_slices(
        &[primaries_key, transfer_key, matrix_key],
        &[primaries_709, transfer_709, matrix_709],
    );
    let settings = NSDictionary::<NSString, AnyObject>::from_slices(
        &[codec_key, width_key, height_key, color_key],
        &[codec_value, &*width_num, &*height_num, &*color_properties],
    );
    let media_type = unsafe { AVMediaTypeVideo }
        .ok_or("AVMediaTypeVideo unavailable")?
        .clone();
    // SAFETY: settings dictionary is built above from documented keys.
    let input = unsafe {
        AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(
            &media_type,
            Some(&settings),
        )
    };
    // SAFETY: expectsMediaDataInRealTime = NO selects file-paced encoding.
    unsafe { input.setExpectsMediaDataInRealTime(false) };
    // SAFETY: input is a freshly constructed writer input.
    unsafe { writer.addInput(&input) };
    if !unsafe { writer.startWriting() } {
        return Err(format!("AVAssetWriter failed to start: {:?}", unsafe {
            writer.error()
        }));
    }
    // SAFETY: startSessionAtSourceTime with a zero CMTime begins at time zero.
    unsafe { writer.startSessionAtSourceTime(objc2_core_media::CMTimeMake(0, 1)) };

    for (index, rgba) in frames_rgba.iter().enumerate() {
        // Wait for the input to accept more data (bounded spin on a local file).
        let mut spins = 0u32;
        while !unsafe { input.isReadyForMoreMediaData() } {
            spins += 1;
            if spins > 100_000 {
                return Err("AVAssetWriterInput never became ready".into());
            }
            std::thread::yield_now();
        }
        let pixel_buffer = make_bgra_pixel_buffer(width, height, rgba)?;
        let sample = make_sample_buffer(&pixel_buffer, index as i64, fps as i32)?;
        if !unsafe { input.appendSampleBuffer(&sample) } {
            return Err("AVAssetWriterInput rejected a sample buffer".into());
        }
    }
    // SAFETY: markAsFinished after the last append is the documented sequence.
    unsafe { input.markAsFinished() };
    #[allow(deprecated)]
    unsafe {
        writer.finishWriting()
    };
    // Poll for completion (bounded); finishWriting is asynchronous.
    for _ in 0..10_000 {
        let status = unsafe { writer.status() };
        if status == objc2_av_foundation::AVAssetWriterStatus::Completed {
            return Ok(());
        }
        if status == objc2_av_foundation::AVAssetWriterStatus::Failed {
            return Err(format!("AVAssetWriter failed: {:?}", unsafe {
                writer.error()
            }));
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    Err("AVAssetWriter did not finish in time".into())
}

fn make_bgra_pixel_buffer(
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<ObjRetained<CVPixelBuffer>, String> {
    let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
    let attrs: Option<&CFDictionary> = None;
    // SAFETY: arguments follow CVPixelBufferCreate's documented contract;
    // out receives a +1 retained buffer owned by the caller on success.
    let status = unsafe {
        CVPixelBufferCreate(
            None,
            width as usize,
            height as usize,
            kCVPixelFormatType_32BGRA,
            attrs,
            std::ptr::NonNull::new(&mut out).ok_or("pixel buffer out pointer")?,
        )
    };
    if status != 0 || out.is_null() {
        return Err(format!("CVPixelBufferCreate failed: {status}"));
    }
    let buffer = unsafe { ObjRetained::from_raw(out).ok_or("CVPixelBufferCreate returned null")? };
    // SAFETY: lock bracket; copies stay within plane bounds from the API.
    unsafe {
        let lock: CVReturn = CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
        if lock != 0 {
            return Err(format!("CVPixelBufferLockBaseAddress failed: {lock}"));
        }
        let row_bytes = CVPixelBufferGetBytesPerRowOfPlane(&buffer, 0);
        let base = CVPixelBufferGetBaseAddressOfPlane(&buffer, 0);
        // RGBA -> BGRA with the same [2, 1, 0, 3] map; vImage takes
        // the packed source stride and the CVPixelBuffer row stride.
        // SAFETY: `base` is the locked plane-0 address; `rgba` was
        // length-checked by the caller to width*height*4 bytes.
        let permuted = permute_channels_2103_vimage(
            rgba.as_ptr(),
            width as usize * 4,
            base as *mut u8,
            row_bytes as usize,
            width as usize,
            height as usize,
        );
        if !permuted {
            for y in 0..height as usize {
                let src = &rgba[y * width as usize * 4..(y + 1) * width as usize * 4];
                // SAFETY: row_bytes/width come from the locked buffer itself.
                let dst = std::slice::from_raw_parts_mut(
                    (base as *mut u8).add(y * row_bytes as usize),
                    width as usize * 4,
                );
                permute_channels_2103_scalar(src, dst);
            }
        }
        CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
    }
    Ok(buffer)
}

fn make_sample_buffer(
    pixel_buffer: &CVPixelBuffer,
    index: i64,
    fps: i32,
) -> Result<ObjRetained<CMSampleBuffer>, String> {
    use objc2_core_media::{CMSampleBuffer as SB, CMVideoFormatDescription};
    let mut format_description: *const CMVideoFormatDescription = std::ptr::null();
    // SAFETY: documented creation from a live image buffer.
    let status = unsafe {
        objc2_core_media::CMVideoFormatDescriptionCreateForImageBuffer(
            None,
            pixel_buffer,
            std::ptr::NonNull::new(&mut format_description)
                .ok_or("format description out pointer")?,
        )
    };
    if status != 0 || format_description.is_null() {
        return Err(format!(
            "CMVideoFormatDescriptionCreateFromImageBuffer failed: {status}"
        ));
    }
    let format_description = unsafe {
        ObjRetained::from_raw(format_description as *mut CMVideoFormatDescription)
            .ok_or("null format description")?
    };
    let timing = CMSampleTimingInfo {
        duration: unsafe { objc2_core_media::CMTimeMake(1, fps) },
        presentationTimeStamp: unsafe { objc2_core_media::CMTimeMake(index, fps) },
        decodeTimeStamp: unsafe { objc2_core_media::CMTimeMake(index, fps) },
    };
    let mut timing_ref = timing;
    let mut out: *mut CMSampleBuffer = std::ptr::null_mut();
    // SAFETY: timing array has exactly one entry, out receives a +1 buffer.
    let status = unsafe {
        SB::create_ready_with_image_buffer(
            None,
            pixel_buffer,
            &format_description,
            std::ptr::NonNull::new(&mut timing_ref).ok_or("timing pointer")?,
            std::ptr::NonNull::new(&mut out).ok_or("sample out pointer")?,
        )
    };
    if status != 0 || out.is_null() {
        return Err(format!(
            "CMSampleBufferCreateReadyWithImageBuffer failed: {status}"
        ));
    }
    unsafe { ObjRetained::from_raw(out).ok_or_else(|| "null sample buffer".to_string()) }
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            v.extend_from_slice(&rgba);
        }
        v
    }

    #[test]
    fn permute_2103_vimage_matches_scalar_packed_and_strided() {
        // Packed: 4x4 distinct bytes through vImage vs the scalar loop.
        let src: Vec<u8> = (0u8..64).collect();
        let mut expected = vec![0u8; src.len()];
        permute_channels_2103_scalar(&src, &mut expected);
        let mut got = vec![0u8; src.len()];
        // SAFETY: both buffers are 64 packed bytes, stride = 4 px * 4.
        let ok =
            unsafe { permute_channels_2103_vimage(src.as_ptr(), 16, got.as_mut_ptr(), 16, 4, 4) };
        assert!(ok, "vImagePermuteChannels_ARGB8888 reported an error");
        assert_eq!(got, expected);
        // The map swaps channels 0/2, so it is its own inverse.
        let mut back = vec![0u8; src.len()];
        permute_channels_2103_scalar(&got, &mut back);
        assert_eq!(back, src);

        // Strided: 3x2 pixels in 16-byte rows (4 pad bytes of 0xEE per
        // row) into a packed destination; padding must not leak across.
        let mut strided_src = vec![0xEEu8; 16 * 2];
        for i in 0..24usize {
            strided_src[(i / 12) * 16 + (i % 12)] = (i * 7 + 1) as u8;
        }
        let mut packed_expected = vec![0u8; 24];
        for y in 0..2 {
            permute_channels_2103_scalar(
                &strided_src[y * 16..y * 16 + 12],
                &mut packed_expected[y * 12..(y + 1) * 12],
            );
        }
        let mut packed_got = vec![0u8; 24];
        // SAFETY: source rows are 16 bytes with 12 used; destination is
        // packed 12-byte rows of exactly 24 bytes, non-overlapping.
        let ok = unsafe {
            permute_channels_2103_vimage(
                strided_src.as_ptr(),
                16,
                packed_got.as_mut_ptr(),
                12,
                3,
                2,
            )
        };
        assert!(ok, "strided vImage permute reported an error");
        assert_eq!(packed_got, packed_expected);
    }

    #[test]
    fn pack_rows_drops_stride_padding_in_decoder_order() {
        // 3x2 pixels in 16-byte rows (4 pad bytes of 0xEE per row): the
        // packed result must be exactly the 12 used bytes per row, in the
        // source's BGRA order, with no padding and no channel swap.
        let mut strided_src = vec![0xEEu8; 16 * 2];
        for i in 0..24usize {
            strided_src[(i / 12) * 16 + (i % 12)] = (i * 7 + 1) as u8;
        }
        let mut expected = vec![0u8; 24];
        for y in 0..2 {
            expected[y * 12..(y + 1) * 12].copy_from_slice(&strided_src[y * 16..y * 16 + 12]);
        }
        // A pre-sized buffer must be reused, not reallocated per row.
        let mut got: Vec<u8> = Vec::with_capacity(64);
        let ptr = got.as_ptr();
        // SAFETY: source rows are 16 bytes with 12 readable; 3x2 pixels.
        unsafe { pack_rows(strided_src.as_ptr(), 16, &mut got, 3, 2) };
        assert_eq!(got, expected);
        assert_eq!(got.as_ptr(), ptr, "pack_rows reallocated the frame buffer");
    }

    #[test]
    fn cm_time_to_100ns_rejects_unanchorable_stamps() {
        fn t(value: i64, timescale: i32, flags: CMTimeFlags, epoch: i64) -> CMTime {
            CMTime {
                value,
                timescale,
                flags,
                epoch,
            }
        }
        // 1.5 s at timescale 600 -> 15,000,000 x 100ns; HasBeenRounded stays valid.
        assert_eq!(
            cm_time_to_100ns(&t(900, 600, CMTimeFlags::Valid, 0)),
            Some(15_000_000)
        );
        assert_eq!(
            cm_time_to_100ns(&t(
                900,
                600,
                CMTimeFlags::Valid | CMTimeFlags::HasBeenRounded,
                0
            )),
            Some(15_000_000)
        );
        // Invalid / negative / implied-value / nonzero-epoch / overflow stamps
        // must not collapse to 0 (the old pacing-collapse bug).
        assert_eq!(cm_time_to_100ns(&t(1, 0, CMTimeFlags::Valid, 0)), None);
        assert_eq!(cm_time_to_100ns(&t(1, -600, CMTimeFlags::Valid, 0)), None);
        assert_eq!(cm_time_to_100ns(&t(1, 600, CMTimeFlags(0), 0)), None);
        assert_eq!(
            cm_time_to_100ns(&t(1, 600, CMTimeFlags::Valid | CMTimeFlags::Indefinite, 0)),
            None
        );
        assert_eq!(
            cm_time_to_100ns(&t(
                1,
                600,
                CMTimeFlags::Valid | CMTimeFlags::PositiveInfinity,
                0
            )),
            None
        );
        assert_eq!(cm_time_to_100ns(&t(-1, 600, CMTimeFlags::Valid, 0)), None);
        assert_eq!(cm_time_to_100ns(&t(1, 600, CMTimeFlags::Valid, 1)), None);
        assert_eq!(
            cm_time_to_100ns(&t(i64::MAX, 1, CMTimeFlags::Valid, 0)),
            None
        );
        // Monotonic gate: first frame anchors anywhere >= 0, then must advance.
        assert!(check_pts_monotonic(None, 0).is_ok());
        assert!(check_pts_monotonic(Some(0), 333_667).is_ok());
        assert!(check_pts_monotonic(Some(333_667), 333_667).is_err());
        assert!(check_pts_monotonic(Some(333_667), 0).is_err());
    }

    #[test]
    fn unsupported_opening_movie_containers_are_named_before_avassetreader() {
        // Bink/WMV opening movies (OpenScarlett routes Bink2 to a dedicated
        // decoder, not mfplat) must not die as opaque AVAssetReader failures.
        assert!(unsupported_opening_movie_container(Path::new("intro.BK2")).is_some());
        assert!(unsupported_opening_movie_container(Path::new("media/intro.bik")).is_some());
        assert!(unsupported_opening_movie_container(Path::new("intro.wmv")).is_some());
        assert!(unsupported_opening_movie_container(Path::new("intro.ASF")).is_some());
        assert!(unsupported_opening_movie_container(Path::new("intro.mp4")).is_none());
        assert!(unsupported_opening_movie_container(Path::new("intro.mov")).is_none());
        assert!(unsupported_opening_movie_container(Path::new("intro")).is_none());
    }

    #[test]
    fn cinematic_round_trip_solid_colors() {
        let dir =
            std::env::temp_dir().join(format!("xenora-cinematic-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("solid.mp4");
        let (w, h, fps) = (64u32, 64u32, 30u32);
        let red = solid(w, h, [255, 0, 0, 255]);
        let green = solid(w, h, [0, 255, 0, 255]);
        let blue = solid(w, h, [0, 0, 255, 255]);
        write_test_movie(&path, w, h, fps, &[&red, &green, &blue]).expect("write test movie");
        let frames = decode_movie_rgba(&path, 8).expect("decode test movie");
        assert_eq!(frames.len(), 3, "frames: {}", frames.len());
        for (frame, expected) in frames.iter().zip([[255, 0, 0], [0, 255, 0], [0, 0, 255]]) {
            assert_eq!((frame.width, frame.height), (w, h));
            assert_eq!(frame.bgra.len(), (w * h * 4) as usize);
            let center = (h / 2 * w + w / 2) as usize * 4;
            let px = &frame.bgra[center..center + 4];
            // Frames keep the decoder's native BGRA order, so the expected
            // RGBA color has its red and blue channels swapped.
            let expected_bgra = [expected[2], expected[1], expected[0]];
            for c in 0..3 {
                let diff = (i32::from(px[c]) - i32::from(expected_bgra[c])).abs();
                assert!(
                    diff <= 16,
                    "channel {c}: got {}, want {}",
                    px[c],
                    expected_bgra[c]
                );
            }
        }
        assert!(frames[0].pts_100ns <= frames[1].pts_100ns);
        assert!(frames[1].pts_100ns <= frames[2].pts_100ns);
        let _ = std::fs::remove_file(&path);
    }
}
