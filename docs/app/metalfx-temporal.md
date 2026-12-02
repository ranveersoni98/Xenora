# MetalFX temporal upscaling

MetalFX temporal scaling rebuilds a high-resolution image from several
low-resolution frames. Each frame is rendered with a small subpixel offset
(jitter), and the scaler reuses earlier frames' samples by following each
pixel's motion vector. It needs three inputs per frame: color, depth and
motion vectors. Color alone is not enough.

Xenora's guest frames carry color only, so the Guest Presentation window still
cannot use temporal scaling (see [MetalFX upscaling](metalfx-presentation.md)).
This page describes what Xenora has instead:

- a versioned contract for the inputs a renderer must supply;
- a MetalFX temporal stage that checks those inputs and manages history;
- an animated test scene that Xenora renders itself with real depth and
  motion vectors, shown in the MetalFX Temporal Fixture window.

The scene is Xenora's own test content. It shows that the temporal path works.
It says nothing about game compatibility, and no guest renderer uses the path
yet.

## The fixture window

Choose File > Open MetalFX Temporal Fixture. The window renders the scene at a
reduced resolution and enlarges it to the window with one of three paths:

| Scaling | What runs |
| --- | --- |
| Bilinear | The GPU's bilinear filter. |
| MetalFX Spatial | The spatial scaler, with linear color processing because the scene's color is linear. |
| MetalFX Temporal | The temporal scaler, with jitter, depth and motion vectors. |

The Quality menu sets the output-to-render ratio (1.3× to 3.0×). Here Xenora
chooses the render size, so the render size is the window size divided by that
ratio, and scaling does reduce rendering work. Pause motion stops the scene but
not the jitter, so a still image keeps refining. Camera Cut switches to a
second scene and reports a cut, which resets history.

The status bar shows the path and any fallback reason, how many times history
was reset and why, how many scalers were created, and the GPU time of whole
frames (median and 95th percentile over the last 120). That GPU time includes
the scene, the scaling and the presentation. No GPU time has been measured or
published for this page.

When temporal scaling cannot run, the window says why and uses spatial
scaling. That happens when the GPU does not support temporal scaling, when the
ratio is outside the range MetalFX reports, and while the window is resized
(conventional filtering then).

## Temporal frame contract, version 1

`TemporalFrameMetadata` (`app/Sources/Xenora/TemporalFrameInputs.swift`)
carries one frame's metadata:

| Field | Meaning |
| --- | --- |
| `contractVersion` | 1. Other versions are refused. |
| `renderSize` | Size of the color, depth and motion textures. |
| `outputSize` | Size of the upscaled image. |
| `jitter` | Where the renderer sampled, in render pixels, each component from -0.5 to 0.5. |
| `motionVectorScale` | Multiplies stored motion values to give render pixels. |
| `depthReversed` | Whether depth 0 is the farthest distance. |
| `cameraCut` | The renderer's own history break. |
| `sessionID` | A new value starts a new session. |
| `renderTargetGeneration` | Changes whenever the renderer recreates its targets. |

Conventions, from `MTLFXTemporalScaler.h` in the macOS 27.2 SDK:

- **Motion vectors** are stored at render resolution. With a scale of 1, each
  vector points from its pixel to where the same surface was in the previous
  frame, in render pixels, with the origin at the upper-left corner. A surface
  that moved 10 pixels right and 10 down has the vector (-10, -10). Vectors
  exclude jitter.
- **Jitter**: the contract stores where the renderer sampled. MetalFX's
  `jitterOffsetX` and `jitterOffsetY` take the offset that returns to the
  unjittered frame, which is the opposite. `MetalFXTemporalStage` negates it.
  The header's wording supports this reading. A fixture test confirms it:
  passing the sampling offset unchanged gives roughly four times the error
  (see [Measured results](#measured-results)).
- **Depth**: 1 is the farthest distance unless `depthReversed` is set.

Before anything reaches MetalFX, `TemporalFrameContract.validate` refuses a
frame when:

- depth or motion vectors are missing;
- a texture is not 2D or not the render size;
- a texture uses a pixel format outside the contract;
- jitter or the motion scale is outside its range or not finite;
- the output is smaller than the render size;
- the two axes are scaled differently by more than one pixel of rounding;
- the ratio is outside the range MetalFX reports for the GPU.

Accepted formats:

| Texture | Formats |
| --- | --- |
| Color and output | `rgba8Unorm`, `bgra8Unorm`, `rgba16Float` |
| Depth | `depth32Float` |
| Motion vectors | `rg16Float`, `rg32Float` |

Apple publishes no format list for the temporal scaler. These are the formats
Xenora uses or accepts in its checks; the tests run `rgba16Float`,
`depth32Float` and `rg16Float`. The stage also checks each texture's usage
against the minimum the scaler reports.

## History

MetalFX keeps earlier frames as history. History must be discarded whenever it
no longer matches the new frame, or the old image bleeds into the new one.
`TemporalHistoryTracker` resets it before a frame for these reasons:

| Reason | Detected from |
| --- | --- |
| First frame | No earlier frame. |
| New session | `sessionID` changed. |
| Render size changed | `renderSize` changed. |
| Output size changed | `outputSize` changed, for example after a window resize. |
| Render targets recreated | `renderTargetGeneration` changed. |
| Camera cut | `cameraCut` is set. |
| Scaling mode changed | The caller reports it; the fixture window does so when the user leaves temporal scaling. |

The scaler's descriptor fixes the render and output sizes, so a size change
also creates a new scaler. Xenora does not use MetalFX dynamic resolution,
where one scaler accepts a varying render size. That belongs to the dynamic
resolution work (phase A3.4). The fixture window releases the scaler and its
output texture as soon as it leaves the temporal path. Apple does not document
whether a command buffer keeps a scaler's internal state alive, so each command
buffer holds the scaler until the GPU finishes with it.

The stage reports the bytes of its output texture. MetalFX does not report its
own history allocations, so they are not included.

Not used in version 1:

- reactive masks and exposure textures: the fixture has no content that needs
  them;
- the macOS 27 options for motion vectors at output resolution or with jitter
  included: CI builds with the macOS 26 SDK, which does not have them.

## The authored scene

`TemporalFixtureRenderer` (`app/Sources/Xenora/TemporalFixtureRenderer.swift`)
draws:

- a zone plate, rings whose frequency rises with distance from the center, so
  part of the image has detail finer than the render resolution can hold;
- a slowly panning camera;
- three striped quads that move, rotate and overlap at different depths.

Each frame writes three textures at the render size:

| Target | Format | Contents |
| --- | --- | --- |
| Color | `rgba16Float` | Linear color. |
| Depth | `depth32Float` | Each quad's depth; 1 for the background. |
| Motion | `rg16Float` | For each vertex, its previous position minus its current position, in render pixels. |

Both positions come from the scene description, so the motion vectors are
exact for the scene's rigid motion and contain no jitter. A frame rendered
without a previous frame has zero motion and must reset history. The jitter
sequence is the 2, 3 Halton sequence centered on zero, repeating every 32
frames.

## Measured results

Class A local evidence: one Apple M1 Max, macOS 27.2.1, Xcode 27.2, with Metal
API and shader validation on. The tests render a 128 × 128 image and scale it
to 256 × 256. Each result is compared with a reference image of the same scene
rendered at 256 × 256 and averaged over an 8 × 8 grid of sample positions per
pixel. The number is the mean absolute difference over the RGB channels (0 to
1 scale); lower is closer.

| Case | Result |
| --- | --- |
| Still scene: one bilinear frame | 0.114 |
| Still scene: temporal after 32 frames | 0.049 |
| Still scene: temporal, jitter passed with the wrong sign | 0.202 |
| Panning camera, 32 frames: genuine motion vectors | 0.099 |
| Panning camera: zero motion vectors | 0.221 |
| Panning camera: reversed motion vectors | 0.219 |
| Camera cut after 24 frames, with the cut reported | 0.069 |
| Camera cut after 24 frames, not reported | 0.090 |

The tests assert the comparisons, not these exact numbers:

- temporal error below 0.8 times the bilinear error;
- the contract's jitter sign below the opposite sign;
- genuine motion vectors below zero and reversed ones;
- a reported cut below an unreported one.

MetalFX output may differ on other GPUs and macOS releases, so the numbers are
a record for this Mac, not limits. No frame-rate or GPU-time benchmark is
claimed.

## Tests

`app/Tests/XenoraTests/TemporalScalingTests.swift`:

- **Contract checks:** every refusal listed above, the accepted cases and
  rounding of the render size.
- **History:** each reset reason, a reason reported once, a cut affecting only
  its own frame, and a mode change applying to the next frame.
- **Jitter sequence:** the first Halton values worked out by hand, the period
  and the range.
- **Scaling decision:**
  - temporal is chosen only when a renderer supplies real inputs;
  - it falls back to spatial with the reason;
  - color-only renderers never get it.
- **Fixture on the GPU:**
  - a quad moved 4 pixels right and 2 down carries (-4, -2) and its own depth;
  - a camera panning 3 pixels right gives the background (+3, 0);
  - the nearer quad wins where quads overlap.
- **Temporal stage on the GPU:**
  - the reconstruction, jitter, motion-vector and cut comparisons above;
  - resets on the first frame only;
  - recreation and reset when the size changes;
  - missing inputs refused before MetalFX is called;
  - ten cycles of creating and releasing a stage.

Two source mutations were checked by hand:

| Mutation | Tests that fail |
| --- | --- |
| History never reset | The camera-cut test. |
| Motion vector sign reversed in the shader | The quad motion test, the camera pan test and the motion-vector reconstruction test. |

The GPU suites are disabled, not passed, on a Mac without a GPU that supports
MetalFX temporal scaling at a ratio of 2. Run them with validation:

```sh
MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1 swift test --package-path app --arch arm64 \
    -Xlinker -L -Xlinker "$PWD/target/aarch64-apple-darwin/release" --filter Temporal
```

## Limitations

- Only one Apple GPU (M1 Max) has been tested.
- The Guest Presentation window cannot use temporal scaling. A guest renderer
  would have to supply depth and motion vectors through this contract first.
- No reactive masks, exposure textures or dynamic resolution.
- Nobody has watched the fixture window during a manual session yet. The tests
  drive the same renderer and stage headlessly.
