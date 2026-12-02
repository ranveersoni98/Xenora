# Native video playback foundation

Xenora's native macOS video infrastructure lives in the Swift application
layer. It uses only public AVFoundation,
Core Media, Core Video, VideoToolbox and Metal interfaces. It is not a Bink implementation and does
not claim any console-specific or game video compatibility.

## Current behavior

`VideoPlayback` loads one local asset, selects its first video track and exposes
duration, natural size and nominal frame rate. It creates an
`AVAssetReader`/`AVAssetReaderTrackOutput` pair that decodes video samples to
32-bit BGRA pixel buffers, requesting Metal-compatible IOSurface backing. The
object is main-actor isolated, which serializes
state transitions and reader replacement rather than relying on unsynchronized
shared mutable state.

The state machine is intentionally explicit:

- `ready`: the asset has a video track and a zero-time decoder is configured;
- `playing`: `nextFrame()` may decode one frame;
- `paused`: decoding is cued but `nextFrame()` is rejected;
- `ended`: end of stream was reached and remains stable until an explicit seek;
- `failed`: the reader reported failure;
- `closed`: terminal cleanup state; further playback operations fail.

`seek(to:)` accepts a valid numeric time in the half-open range `[0, duration)`,
replaces the reader and enters `paused`. Seeking to or beyond the exact end,
negative times, invalid times and nonnumeric times fail with `invalidTime` in
this slice. This conservative range avoids silently restarting from zero when a
caller asks outside the media timeline.

Decoded frames retain their `CMSampleBuffer`, so the pixel-buffer ownership is
tied to the sample object rather than to decoder internals. Presentation
timestamps come from the sample. When AVFoundation returns an invalid sample
duration for a decoded frame, the object reports the nominal frame duration
instead of propagating NaN into caller-visible timing.

## Metal texture upload

`VideoTextureUploader` is a deliberately small copy-based bridge from decoded
32-bit BGRA `CVPixelBuffer` frames to native `MTLTexture` objects. It validates
the pixel format and dimensions, creates a non-mipmapped `bgra8Unorm` texture
with shader-read usage, locks the source buffer read-only and copies rows while
preserving the source row stride. The returned texture owns its uploaded texels
independently of the sample buffer after `replace` completes. This is upload
infrastructure only: it does not sample, present, schedule, color-convert or
synchronize frames.

## Zero-copy texture import and conversion

`VideoTextureCache` provides a separate import path for IOSurface-backed pixel
buffers up to 4096 by 4096 pixels. It uses
`CVMetalTextureCacheCreateTextureFromImage`, which creates a live binding to the
source buffer. The supported mappings are:

| Core Video format | Metal textures |
| --- | --- |
| 32-bit BGRA | `bgra8Unorm` |
| 8-bit two-plane 4:2:0 Y'CbCr (NV12), video range | `r8Unorm` luma, `rg8Unorm` interleaved Cb/Cr |
| 8-bit two-plane 4:2:0 Y'CbCr (NV12), full range | `r8Unorm` luma, `rg8Unorm` interleaved Cb/Cr |

The importer checks the backing surface, pixel format and actual plane dimensions.
Unsupported buffers and import errors are reported explicitly. Import performs no
CPU copy, row replacement or staging upload. Each `ImportedVideoTextures` owns
its source pixel buffer, Core Video binding objects and Metal textures. Callers
must retain the entire owner until all Metal commands using those textures have
completed. The cache can be flushed while an owner remains live. Apple documents
the live binding and lifetime requirement in its public [Core Video texture cache
API](https://developer.apple.com/documentation/corevideo/cvmetaltexturecachecreatetexturefromimage(_:_:_:_:_:_:_:_:_:)).

`VideoColorConverter` optionally converts imported NV12 planes into a distinct
BGRA8 texture with a Metal compute kernel. The caller explicitly selects the
ITU-R BT.601 or BT.709 matrix; the pixel format identifies the video or full
range. The kernel uses nearest chroma samples (one pair per 2 by 2 luma block),
clamps the resulting RGB channels, and writes opaque alpha. This is matrix and
range conversion of nonlinear Y'CbCr to R'G'B', with no transfer-function,
primaries, HDR, chroma-location or display color management. Unsupported or
unknown matrix metadata requires a caller decision; the converter does not infer
metadata or silently select a default matrix. The conversion allocates a new
output texture, distinct from the zero-copy import. It allows one in-flight
command per converter and suspends the caller until Metal reports completion,
retaining the imported owner throughout. Public standards:
[BT.601](https://www.itu.int/rec/R-REC-BT.601) and
[BT.709](https://www.itu.int/rec/R-REC-BT.709).

## Hardware decoding

`VideoHardwareDecoder` is a separate actor for bounded local H.264 video. It
loads the first video track, accepts a single compressed format description and
limits the coded dimensions to 4096 by 4096 pixels. AVFoundation reads compressed
samples. VideoToolbox creates a decompression session with
`RequireHardwareAcceleratedVideoDecoder`, requesting an IOSurface-backed BGRA or
NV12 buffer. There is no software-decode fallback. `nextFrame` sends one compressed
sample (up to 64 MiB) to VideoToolbox. The reader can return marker-only buffers
with zero samples. This decoder skips at most 64 consecutive markers, as permitted
by the public [AVAssetReaderOutput API](https://developer.apple.com/documentation/avfoundation/avassetreaderoutput/copynextsamplebuffer()).
It refuses multi-sample buffers, checks the resulting callback and buffer dimensions,
and returns retained, read-only frame data in decode order. The presentation timestamp
must be numeric, and the duration is passed through as delivered, including an
invalid duration if absent. The actor keeps synchronous decompression separate
from the main actor. It rejects midstream format changes, decode failures and
frame drops, closes on error, and has stable end-of-stream and explicit close
behavior. Callers own presentation-order scheduling and must treat published
pixel buffers as read-only.

Every successful decoded frame is accompanied by the actual VideoToolbox
`UsingHardwareAcceleratedVideoDecoder` property, queried after decoding. A session
creation failure, false property or missing property is an error. Requesting the
hardware decoder alone is insufficient evidence of successful hardware decoding.
The public APIs are documented by Apple in
[VTDecompressionSession](https://developer.apple.com/documentation/videotoolbox/vtdecompressionsession),
[RequireHardwareAcceleratedVideoDecoder](https://developer.apple.com/documentation/videotoolbox/kvtvideodecoderspecification_requirehardwareacceleratedvideodecoder)
and [UsingHardwareAcceleratedVideoDecoder](https://developer.apple.com/documentation/videotoolbox/kvtdecompressionpropertykey_usinghardwareacceleratedvideodecoder).

## Native Media Player window

Open **File > Open Native Media Player** in Xenora, then choose a local movie.
The dedicated window uses `VideoHardwareDecoder` for H.264 and imports each
published buffer using `VideoTextureCache`. BGRA is the initial format choice.
NV12 requires selecting video or full range and explicitly selecting the source
BT.601 or BT.709 matrix before opening the file. The renderer samples the live
imported planes directly in a Metal fragment shader. No CPU readback, upload or
intermediate conversion texture is used on the presentation path. The window
preserves the coded frame aspect ratio with opaque black bars and nearest
sampling. It does not account for clean aperture or sample aspect ratio; tracks
with a nonidentity preferred transform are refused.

The player accepts unprotected local H.264 video with a finite positive timeline
of at most ten minutes and up to 36,000 decoded frames per opening or seek. It
requires nonnegative, strictly increasing presentation timestamps in decoder
output order; reordered streams are refused. Opening and seeking decode from
the beginning to preserve compressed-frame dependencies. Seek previews the
first frame at or after the target, or the last available frame near the end,
and remains paused until Play. Restart cues the first frame. Close cancels the
worker and replacement waits for the previous decoder to close before loading
another. The current imported owner is retained by the model and the native view
retains its in-flight frame until Metal command completion. Repeated view updates
coalesce while the GPU is busy.

Playing uses monotonic host uptime and an absolute media timestamp anchor. Pause
freezes the anchor and resume excludes the paused interval. A frame more than
100 ms late is dropped; this is a scheduling policy, not a measured latency.
Once input reaches its end, the same clock holds the final frame until the video
timeline ends. The displayed counters record frames submitted to the view and
late drops by this scheduler. A view may coalesce submitted frames, so these
counts do not measure drawable presentations, FPS or Xbox performance. The
hardware indicator is set only after a successful frame and a true live
VideoToolbox hardware-use property. Error cases stop the playback session.

The existing independent Audio/VFS fixture preview and offline checks remain
available. This window presents video without synchronized audio; audio clock
integration is a separate follow-up. There is no guest-media integration.

## Verification

`app/Tests/XenoraTests/VideoPlaybackTests.swift` generates small H.264 MOV
fixtures at test time using AVAssetWriter. The original controls check playback
lifecycle, timestamps, seeking and copy upload. New checks cover BGRA playback
frame import and a 128 by 96 H.264 asset with frame reordering disabled, decoding
five frames with runtime hardware-use confirmation and native NV12 import,
conversion and readback. A separate hardware decode test requests BGRA and
imports one frame. Negative controls include a remote URL and a decoder used
after close.

`app/Tests/XenoraTests/VideoTextureCacheTests.swift` creates independent,
IOSurface-backed BGRA and NV12 controls. Native Metal blits compare exact plane
bytes, including CPU updates visible through existing live bindings after a
cache flush and caller buffer release. Shader conversion is checked against
independently expanded CPU matrix coefficients and independently derived known
color vectors for both ranges and matrices, allowing one quantization unit in
RGB and requiring exact opaque alpha. Unsupported formats, missing IOSurfaces
and a 4097-pixel-wide IOSurface are explicit negative controls.

All 15 video tests passed locally on Apple M1 Max with macOS 27.2.1 (class A
synthetic local evidence), in an ARM64 Swift release test target containing the
same application video sources and tests. The host reported Metal API and GPU
validation enabled. Five H.264 NV12 frames and one H.264 BGRA frame returned
actual hardware-accelerated decoder property confirmation. The test executable
was confirmed ARM64 by `file` and `lipo`, and its dynamic libraries were checked
with `otool -L`. The application gate `scripts/build-app.sh --test` also passed on
the same host with Metal API and GPU validation enabled. It checked the native
ARM64 bundle and both helper executables, ran 128 Swift tests in 21 suites, and
completed the bundle lifecycle, audio/VFS and authored PE session smoke checks.
Independent maintainer acceptance remains open.

The verification scope is controlled local integration, not general codec
compatibility, real-time behavior or console middleware compatibility.

The Native Media Player adds five deterministic clock tests, four native Metal
presentation tests and three model lifecycle tests. On Apple M1 Max under macOS
27.2.1, all 12 passed with Metal API and GPU validation enabled. Independent
known-answer controls cover BGRA orientation and alpha, exact black bars, both
NV12 ranges and BT.601/709 matrices, separate backing storage, and retained
ownership after cache flush. Generated H.264 clips exercise pause, seek, restart,
replacement and close. A weak-owner witness confirms a closed model no longer
holds its previously published imported owner. The tests do not establish
physical display timing or absence of every system allocation.

After incorporating the merged MetalFX interpolation revision, the full Swift
suite completed serially with 280 discovered tests in 49 suites, six explicit
skips and no failures. Two parallel runs hit timing failures in existing
session and report tests, with one also timing out in the new media lifecycle
suite. The serial run kept the same test definitions and Metal validation.
The bundled lifecycle and Audio/VFS controls and authored PE session smoke
checks passed. The interactive window screenshot was not captured because the
native desktop tool timed out. The verification is class A local synthetic evidence.
Independent maintainer acceptance remains pending.

## Explicit limitations

The standalone player includes a bounded video clock and frame dropping policy.
Audio decoding and synchronization, streaming/network input, subtitles, multiple
video tracks, rotation/transform handling, clean aperture, sample aspect ratio,
complete color management,
DRM-protected media, Bink video or any undocumented console ABI. Hardware decode
support is determined at runtime for a requested H.264 session. Other codec
formats, reordered-frame presentation and additional hardware configurations are
unverified. Commercial game execution is unsupported.
