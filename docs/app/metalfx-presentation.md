# MetalFX upscaling in the Guest Presentation window

The Guest Presentation window (Shift-Command-G in `Xenora.app`) shows the
frames an authored PE guest renders. Each frame is enlarged to fit the
window. An **Upscaling** menu chooses how that enlargement is done:
conventional bilinear filtering, or Apple's MetalFX spatial scaler.

This scaling is presentation-only. The guest chooses its own render
resolution, at most 256 by 256 pixels under the current session protocol, and
Xenora cannot change it. MetalFX therefore changes how an already rendered
frame looks on screen. It does not reduce the guest's rendering work and does
not make a guest run faster.

## Modes

| Mode | What runs |
| --- | --- |
| Off (default) | Bilinear filtering, as before this feature. |
| Automatic | MetalFX spatial scaling when the GPU supports it and the frame is enlarged; bilinear filtering otherwise. |
| MetalFX Spatial | Same rules as Automatic. The window states the reason whenever it uses bilinear filtering. |
| MetalFX Temporal | Not available in this window. Temporal scaling needs depth, motion vectors and jitter offsets, and the presentation stream carries color only. The window uses spatial scaling instead and says so. Xenora's own temporal path and test scene are described in [MetalFX temporal upscaling](metalfx-temporal.md). |

The status bar under the frame shows the path that actually ran, for example
`MetalFX spatial 256×256 → 1400×1400`, and the GPU time of the last
presentation command buffer. When the path differs from the selected mode, a
line underneath gives the reason.

Xenora uses bilinear filtering instead of MetalFX when:

- the GPU does not support MetalFX spatial scaling (`MTLFXSpatialScalerDescriptor.supportsDevice` answers no);
- there is no Metal device;
- the on-screen size is not larger than the frame on both axes, because the stage only enlarges;
- the on-screen size exceeds 16,384 pixels on either axis, the 2D texture limit in Apple's Metal feature set tables;
- the window is being resized. A MetalFX scaler has a fixed output size, so Xenora does not create one for every intermediate size. MetalFX resumes on the redraw that follows the resize;
- MetalFX refuses to create a scaler, or the input texture does not meet the scaler's documented usage requirements.

None of these cases is silent.

## Capability detection

`GraphicsCapabilities.probe(device:)` in
`app/Sources/Xenora/GraphicsCapabilities.swift` records what the Metal device
and macOS release support. Every answer comes from a documented query:

| Capability | Query |
| --- | --- |
| Apple GPU families 1 to 11 | `MTLDevice.supportsFamily(_:)` |
| Metal 3 | `supportsFamily(.metal3)` |
| Metal 4 | `supportsFamily(.metal4)`, macOS 26 or later |
| MetalFX spatial scaling | `MTLFXSpatialScalerDescriptor.supportsDevice(_:)` |
| MetalFX temporal scaling and its scale range | `MTLFXTemporalScalerDescriptor.supportsDevice(_:)`, `supportedInputContentMinScale(device:)`, `supportedInputContentMaxScale(device:)` |
| MetalFX frame interpolation | `MTLFXFrameInterpolatorDescriptor.supportsDevice(_:)`, macOS 26 or later |
| MetalFX denoised temporal scaling | `MTLFXTemporalDenoisedScalerDescriptor.supportsDevice(_:)`, macOS 26 or later |
| Unified memory, working-set size, buffer limit | `hasUnifiedMemory`, `recommendedMaxWorkingSetSize`, `maxBufferLength` |

No capability is inferred from a Mac's model or marketing name. Each
unavailable capability carries a reason that the app can show. The model
describes the host only. Frame interpolation and denoising are detected but
not used anywhere yet.

Class A local evidence: on an Apple M1 Max with macOS 27.2.1, the probe
reported Apple GPU families 1 to 7, Metal 3 and Metal 4, MetalFX spatial and
temporal scaling with a temporal scale range of 1.0 to 3.0, frame
interpolation and denoised temporal scaling. That result describes this Mac
only.

## Resource use

`MetalFXSpatialStage` (`app/Sources/Xenora/MetalFXSpatialStage.swift`) owns
one `MTLFXSpatialScaler` and one private output texture. Apple's header
requires a private output texture and publishes the minimum texture usage for
the scaler's input and output. The stage applies the output requirement and
checks the input texture against the input requirement before encoding.

- The stage validates sizes, the enlargement and pixel formats before calling MetalFX. It accepts `rgba8Unorm`, `bgra8Unorm` and `rgba16Float`. Apple publishes no format list for the spatial scaler, so Xenora refuses other formats instead of trying them. On the development Mac, MetalFX returned no scaler for `r8Uint`.
- The scaler and output texture are created again only when the input size, output size, pixel formats or color processing mode change. Each new guest frame at the same window size reuses them.
- Guest frames are 8-bit color stored display-encoded, so the stage uses the perceptual color processing mode.
- MetalFX work is encoded into the same command buffer as the final draw, before the render pass. Nothing waits for the GPU on the main thread.
- The stage releases the scaler and output texture whenever bilinear filtering runs, including while the window is resized and when Upscaling is Off. Command buffers already committed keep their own references.
- Extra memory while MetalFX is active is the output texture, which takes about width × height × 4 bytes at the on-screen size, plus MetalFX's internal allocations. MetalFX does not report the latter, and Xenora does not estimate them.

## Quality presets

`UpscalingQuality` defines Xenora's output-to-render ratios per axis. Apple
does not define these values. All of them lie inside the temporal scale range
reported by the development Mac. A device that reports a narrower range must
be checked against `GraphicsCapabilities.temporalInputScaleRange`.

| Preset | Ratio | Render size for 1920×1080 output |
| --- | --- | --- |
| Ultra Quality | 1.3 | 1477×831 |
| Quality | 1.5 | 1280×720 |
| Balanced | 1.7 | 1129×635 |
| Performance | 2.0 | 960×540 |
| Ultra Performance | 3.0 | 640×360 |

Custom ratios from 1.0 to 3.0 are accepted. The presets apply only to
renderers that Xenora drives at an internal resolution it chooses. They do not
apply to the Guest Presentation window, whose input size the guest fixes, and
no such renderer uses them yet.

## Settings

The Upscaling choice is stored in the app's defaults under `GraphicsSettings`
as versioned JSON (`schemaVersion` 1). An unknown mode value resets only that
field. Unreadable JSON is replaced with defaults on the next change. JSON
written by a newer schema is never overwritten: the app uses defaults, says
so in the window, and keeps changes for the current run only.

## Tests

Run from the repository root after building the Rust static library (see
`scripts/build-app.sh`):

```sh
MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1 swift test --package-path app --arch arm64 \
    -Xlinker -L -Xlinker "$PWD/target/aarch64-apple-darwin/release" \
    --filter "PresentationScaling|UpscalingQuality|AspectFitPixels|GraphicsSettings|GraphicsCapabilities|MetalFXSpatialStage|GuestPresentationScaling"
```

- CPU-only tests check every rule of the scaling decision, the preset render sizes, whole-pixel aspect fitting, and settings decoding and storage, including the newer-schema case.
- The capability tests compare the probe with Apple's queries on the real device.
- The MetalFX stage tests run on the GPU. They check that a uniform color stays uniform within one 8-bit step, and that pixels at least 8 output pixels from a hard black-and-white edge keep their side's color within one step. They also cover scaler reuse and recreation, refusal of invalid sizes, non-enlarging outputs and unsupported formats before MetalFX is called, mismatched input textures, the `rgba16Float` linear configuration, and repeated creation and release.
- The presentation tests drive the window's real encoder into an offscreen BGRA8 target. They check pillarboxes, the fitted MetalFX rectangle, conventional filtering during resize, the refusal to shrink with MetalFX, scaler reuse, and memory release when Upscaling is switched off.

The expected pixels come from the definition of an upscaler, not from MetalFX
output. With the MetalFX encode call removed, the uniform, edge and
fitted-rectangle tests fail. The GPU suites are disabled, not passed, on a Mac
whose GPU MetalFX does not support.

Class A local evidence: on the Apple M1 Max above, all 48 tests in these seven
suites ran and passed with Metal API and GPU validation enabled; none was
skipped. In `scripts/build-app.sh --test`, 171 app tests passed and 6 were
skipped: the opt-in benchmark below and five tests that other environment
variables enable. Swift Testing's summary line reports all 177 as passed
because it counts skipped tests.

## Measurements

`app/Tests/XenoraTests/MetalFXPresentationBenchmark.swift` times the
presentation command buffer with bilinear filtering and with MetalFX spatial
scaling. Both draw the same guest frame into the same target. It is disabled
unless `XENORA_METALFX_BENCHMARK=1` is set:

```sh
XENORA_METALFX_BENCHMARK=1 swift test --package-path app -c release --arch arm64 \
    -Xlinker -L -Xlinker "$PWD/target/aarch64-apple-darwin/release" \
    --filter MetalFXPresentationBenchmark
```

Preliminary local measurement: Apple M1 Max, macOS 27.2.1, Xcode 27.2
(Swift 6.4.2), release build, Metal validation off. Each figure is from 200
command buffers after 20 warm-up buffers. Other jobs were running, and the
load average was 21 to 25, so these numbers are not from an idle machine. The
same run also counted one scaler creation for all 220 MetalFX command buffers.

| Frame → on-screen size | Bilinear median / p95 (ms) | MetalFX spatial median / p95 (ms) |
| --- | --- | --- |
| 256×256 → 1400×1400 | 0.097 / 0.259 | 0.505 / 0.745 |
| 960×540 → 1920×1080 | 0.043 / 0.091 | 0.281 / 0.337 |
| 1280×720 → 2560×1440 | 0.055 / 0.092 | 0.446 / 0.528 |

These are GPU times of whole presentation command buffers. The difference is
the cost of MetalFX in this presenter. Image quality has not been compared
objectively with bilinear filtering or a native-resolution render.

## Limitations

- Temporal scaling is not used in this window, because the presentation stream supplies color only. It runs only in the authored fixture window described in [MetalFX temporal upscaling](metalfx-temporal.md). Frame interpolation and denoising are not used anywhere.
- Scaling is presentation-only and does not reduce guest rendering work.
- HDR presentation and wide-gamut color are not handled. Guest frames are treated as 8-bit display-encoded color.
- No physical display, compositor or external-display behavior was measured.
- The development Mac was an Apple M1 Max. No other Apple GPU has been tested.
- Nothing here concerns Xbox hardware or commercial software.

The separate Rust MetalFX wrapper proposed in #2437 is a different component
and is not used by the app.
