# MetalFX frame interpolation

Frame interpolation builds an extra frame between two rendered frames, so a
display can show more frames than the renderer draws. MetalFX's frame
interpolator (`MTLFXFrameInterpolator`, macOS 26 or later) makes the
in-between frame from the two frames' color, the newer frame's depth and
motion vectors, and a few camera values.

A generated frame is presentation only. It never advances the scene, and it
would never advance a guest's simulation. Xenora counts rendered, generated and
presented frames separately and never reports generated frames as rendered.

Only the MetalFX Temporal Fixture window uses interpolation, on Xenora's own
test scene (see [MetalFX temporal upscaling](metalfx-temporal.md)). Guest
frames carry color only, so the Guest Presentation window cannot use it, and no
guest renderer supplies its inputs yet.

## Requirements

Interpolation needs macOS 26 or later and a GPU for which
`MTLFXFrameInterpolatorDescriptor.supportsDevice` returns true. Otherwise the
Frame interpolation switch is disabled and the window says why.

## In the fixture window

Choose File > Open MetalFX Temporal Fixture and turn on Frame interpolation.
It works with each scaling choice (bilinear, MetalFX spatial and MetalFX
temporal).

The view asks for 60 refreshes per second. With interpolation on, refreshes
alternate:

1. Render a new frame, enlarge it to the window, and show the frame generated
   between it and the previous rendered frame. The new frame is held back.
2. Show the held frame. Nothing is rendered and the scene does not advance.

The scene therefore advances on rendered frames only, at half the refresh
rate, and frames stay in order. Each rendered frame reaches the screen one
refresh later than it would without interpolation, so interpolation adds at
least one refresh of latency.

The status bar adds:

- presented, rendered and generated frames per second over the last second,
  and the totals since interpolation was last switched;
- the GPU time of rendered frames (scene, scaling and the copy described
  below) and, separately, of generated frames (the interpolator's work alone).
  Presentation is not included in either. Without interpolation the window
  keeps reporting the GPU time of whole frames;
- the latency of rendered frames, from encoding a frame to the system
  reporting it on screen (median and 95th percentile over the last 120).
  Generated frames are not included. With interpolation it includes the
  refresh for which each rendered frame is held;
- interpolation history resets;
- the memory of the interpolator's output texture and the two history
  textures. MetalFX does not report its internal memory, so it is not
  included.

No frame rate, GPU time or latency has been measured or published for this page.

## Inspect raw and scaled frames

The Temporal Fixture window has an optional **Compare scaling** control. The
left panel shows the current authored color target at its input resolution
with nearest sampling. The right panel shows the actual applied output from
MetalFX Spatial, MetalFX Temporal or conventional bilinear filtering. Both
views use the same rendered frame and one Metal presentation pass. The panel
width determines the scaler output size, and the labels report the actual
input/output dimensions and applied path. Any fallback reason remains visible
in the status area.

Comparison and generated-frame interpolation are mutually exclusive. Selecting
one turns the other off so the two panels always represent the same rendered
frame. The two panels have equal whole-pixel areas and an odd drawable width
leaves a black center column. Each texture preserves its own aspect ratio, so
integer render-size rounding can introduce a one-pixel difference in its
letterbox. Default full-window presentation and interpolation remain available.
Guest color-only frames still cannot provide the depth and motion inputs needed
for temporal scaling. The comparison uses only the original fixture.

On Apple M1 Max, macOS 27.2.1, all 11 focused layout, model and native Metal
comparison tests passed with API and GPU validation. Actual spatial and temporal
scaler outputs were presented alongside their raw source in the offscreen
513 by 256 target. Independent controls verify orientation, nearest sampling,
bilinear weights, black margins, odd width, invalid inputs and temporal
history reuse. The full serial Swift suite reported 279 discovered tests
in 49 suites, six explicit skips and no failures. The optional environment
variables `XENORA_COMPARISON_READBACK_PATH` and
`XENORA_TEMPORAL_COMPARISON_READBACK_PATH` save the corresponding native Metal
readbacks as PNG after the assertions pass. These are offscreen GPU results.
Interactive window capture remains unverified. Independent maintainer
acceptance remains pending.

## Inputs

| Input | Resolution | Source in the fixture |
| --- | --- | --- |
| Color | Output | The newest enlarged frame. |
| Previous color | Output | The enlarged frame before it. |
| Depth | Render | The newer frame's `depth32Float` target. |
| Motion vectors | Render | The newer frame's `rg16Float` target. |
| Output | Output | A private `rgba16Float` texture the stage owns. |

The depth and motion-vector conventions are those of the
[temporal frame contract](metalfx-temporal.md#temporal-frame-contract-version-1),
and `FrameInterpolationContract.validate` refuses a frame before MetalFX is
called on the same grounds, plus:

- previous color missing;
- color or previous color not 2D or not at the output size, or the two in
  different formats;
- a delta time, near plane or aspect ratio that is not positive and finite, a
  far plane not beyond the near plane, or a field of view outside 0 to 180
  degrees.

Scalers overwrite their own output every frame, so the window copies each
enlarged frame into `OutputFrameHistory`, two `rgba16Float` textures that
Xenora owns. The copy is exact at equal sizes, and for the bilinear choice it
is also the enlargement.

Other values:

- **Jitter**: as with the temporal scaler, MetalFX takes the offset back to
  the unjittered frame, so the stage negates the contract's sampling offset.
  The header uses the same wording for both. With temporal scaling the window
  reports the render jitter of the newer frame, because its depth and motion
  were rendered with it; see [Measured results](#measured-results) for the
  comparison with reporting none.
- **Delta time**: the host time between the two rendered frames, limited to
  1/480 to 1/4 second.
- **Camera**: the fixture is a flat scene with depth from 0 to 1, not a
  perspective camera. The window passes nominal values: near plane 0.1, far
  plane 100, a 60° field of view and the output's aspect ratio.
- **Depth direction**: MetalFX's interpolator assumes reversed depth unless
  told otherwise, unlike its temporal scaler. The stage always sets it from
  the contract's `depthReversed`.

## History

The interpolator keeps its own history and uses the same reset reasons as the
temporal scaler (`TemporalHistoryTracker`): first frame, new session, render
or output size change, recreated render targets, camera cut, and a change of
scaling path. After a reset MetalFX returns the newer frame unchanged instead
of an in-between frame; the tests confirm this. Real interpolation therefore
starts with the second pair after a reset.

When interpolation fails, the window shows the error, clears the history,
releases the interpolator and shows the rendered frame. It starts again from a
fresh pair at the next frame.

Apple does not document whether a command buffer keeps the interpolator's
internal state alive, so each command buffer holds the interpolator until the
GPU finishes with it.

## Measured results

Class A local evidence: one Apple M1 Max, macOS 27.2.1, Xcode 27.2, with Metal
API and shader validation on. Each generated frame is compared with a
reference of the scene at the midpoint of the last step, rendered at the
output size and averaged over an 8 × 8 grid of sample positions per pixel. The
number is the mean absolute difference over the RGB channels (0 to 1 scale);
lower is closer. Each rendered frame on either side is compared with the same
reference.

| Case | Generated MAE | Previous-frame MAE | Current-frame MAE |
| --- | ---: | ---: | ---: |
| Moving quad, 256 × 256 render and output | 0.0021 | 0.0150 | 0.0149 |
| Panning camera, 256 × 256 render and output | 0.0020 | 0.1919 | 0.1959 |
| Bilinear 128 × 128 → 256 × 256 | 0.0062 | 0.0182 | 0.0176 |
| MetalFX temporal 128 × 128 → 256 × 256 | 0.0052 | 0.0133 | 0.0139 |

Additional comparisons on the same Mac: reversing the motion vectors raised
the moving-quad result from 0.0021 to 0.0077. Doubling the motion-vector scale
to output-pixel units in the bilinear 128 × 128 → 256 × 256 case raised the
result from 0.0062 to 0.0152, which is why the stage keeps the temporal
contract's render-pixel units: MetalFX already accounts for the declared input
and output sizes. Reporting the render jitter and reporting zero jitter both
gave 0.005246 in the temporal case; the scene did not distinguish them.

The tests assert the comparisons, not these exact numbers:

- a generated frame closer to the midpoint than both rendered frames, at full
  render size, at a reduced render size and after temporal scaling;
- genuine motion vectors closer than reversed ones;
- the contract's render-pixel motion units closer than double-applied
  output-pixel units.

MetalFX output may differ on other GPUs and macOS releases, so the numbers are
a record for this Mac, not limits.

## Tests

`app/Tests/XenoraTests/FrameInterpolationTests.swift`:

- **Contract checks**: each refusal listed above and an accepted frame.
- **Pacing**: every refresh rendered without interpolation; generated and
  held frames alternating with it; a held frame still shown when the pacer is
  told interpolation stopped; and rendered, generated and presented rates
  counted separately over a sliding window.
- **Output history on the GPU**: an exact copy at equal sizes, the newest two
  frames rotating, and a new size discarding both.
- **Interpolation on the GPU**:
  - the midpoint comparisons above, for a moving quad and a panning camera;
  - the window's two paths: 128 × 128 enlarged bilinearly to 256 × 256, and
    MetalFX temporal scaling from 128 × 128 to 256 × 256;
  - reversed motion vectors doing worse;
  - the first pair returning the newer frame unchanged;
  - a reported camera cut returning the newer frame instead of blending across
    the cut;
  - history resets following the tracker, with one interpolator;
  - missing previous color refused before MetalFX is called.

Two source mutations were checked by hand:

| Mutation | Tests that fail |
| --- | --- |
| Horizontal motion-vector sign reversed in the interpolation stage | `reversedMotionVectorsDoWorse()`. |
| Rendered frames never held for the refresh after a generated frame | `generatedFramesAlternateWithHeldRenderedFrames()` and `turningInterpolationOffStillShowsTheHeldFrame()`. |


The GPU interpolation suite is disabled, not passed, on a Mac without macOS 26
or a GPU that MetalFX frame interpolation supports. Run it with validation:

```sh
MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1 swift test --package-path app --arch arm64 \
    -Xlinker -L -Xlinker "$PWD/target/aarch64-apple-darwin/release" --filter 'Interpolation|Pacing|OutputFrameHistory'
```

## The MetalFX denoiser is not used

MetalFX also has a temporal denoised scaler (`MTLFXTemporalDenoisedScaler`,
macOS 26 or later). It removes noise from ray-traced or path-traced images
while upscaling them. Besides color, depth and motion vectors, it needs these
per-pixel inputs at render resolution (`MTLFXTemporalDenoisedScaler.h`, macOS
27.2 SDK):

- diffuse albedo;
- specular albedo;
- normals;
- roughness;
- specular hit distance;
- optionally a denoise-strength mask and a transparency overlay.

It also takes the camera's world-to-view and view-to-clip matrices.

Neither the fixture nor any Xenora renderer produces these inputs, and the
fixture's image has no noise to remove. Feeding the denoiser placeholder
inputs would show nothing true about it, so Xenora does not use it. A renderer
that path-traces and writes those inputs would be the place to start.

## Limitations

- Only one Apple GPU (M1 Max) has been tested.
- The Guest Presentation window cannot use interpolation.
- The window always asks for 60 refreshes per second. Variable refresh rates
  and displays above 60 Hz are not handled.
- The fixture's camera values are nominal. A perspective renderer would have
  to supply its own.
- MetalFX's UI texture, which keeps interface elements out of interpolation,
  is not used: the fixture draws no interface into the scene.
- Nobody has watched the fixture window with interpolation during a manual
  session yet. The tests drive the same stages headlessly.
