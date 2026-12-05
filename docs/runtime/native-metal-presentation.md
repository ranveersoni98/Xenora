# Native Metal presentation resolution

Xenora's Rust CLI can present authored guest frames through a native
`CAMetalLayer` window or through a bounded headless Metal texture ring. This
page describes the implemented resolution contract. It is synthetic-fixture
evidence, not commercial-game compatibility evidence.

## Presets and CLI input

`2160p` is the canonical name for 3840 × 2160. `4k` is accepted as an input
alias and normalizes to the same preset.

| Input | Canonical preset | Dimensions |
| --- | --- | --- |
| `720p` | `720p` | 1280 × 720 |
| `1080p` | `1080p` | 1920 × 1080 |
| `1440p` | `1440p` | 2560 × 1440 |
| `1800p` | `1800p` | 3200 × 1800 |
| `2160p` or `4k` | `2160p` | 3840 × 2160 |

Examples:

```bash
xenora run --pe "$PE" --experimental \
  --graphics-backend metal --present-window --resolution 4k

xenora run --pe "$PE" --experimental \
  --graphics-backend metal --resolution 2160p

xenora run --pe "$PE" --experimental \
  --graphics-backend metal --width 3840 --height 2160
```

The default remains 1080p. Custom dimensions must be supplied as a pair and are
bounded to `1..=4096` on each axis. Zero-sized headless targets, oversized axes,
mismatched pixel buffers and arithmetic overflow are rejected before allocation
or encoding. `--upscaler bilinear` is the default built-in scaler;
`--upscaler nearest` selects nearest-neighbour sampling. These names describe
Xenora's own scaler only; they do not claim MetalFX execution.

## Resolution chain

A frame now carries distinct extents through the presentation encode:

1. guest render-target extent;
2. internal rendering extent;
3. upscaler output extent;
4. physical drawable extent in pixels;
5. logical window extent in points, when a window exists.

The current guest graphics contract supplies already rendered guest pixels, so
the guest render-target extent and internal rendering extent are the same.
Presentation scaling never rewrites a guest-controlled resource. A 64 × 64 or
1440p guest image scaled into a 2160p output is still reported as its original
guest extent plus a 2160p output extent; it is not called native 4K rendering.
Likewise, a 3840 × 2160 output texture in a Retina window or on a smaller
display is not evidence that the physical display is in a native 4K mode.

If the configured output extent equals the physical target, presentation uses
one direct GPU scaling pass. If they differ, Xenora first renders into a bounded
RGBA8 output-texture ring and then composites that texture into the drawable.
The frame's `PresentationExtentChain` records which path was used. When aspect
preservation is requested, the guest source aspect is fitted inside the output
plane rather than being inferred from the output preset; black regions are part
of the output plane and remain opaque black.

## Runtime switching and lifecycle

The native window keyboard shortcuts are:

- `1`: 1080p output;
- `2`: 1440p output;
- `3`: 2160p output;
- `F`: toggle fullscreen.

Switching resolution does not restart guest execution. The presenter uses at
most three frames in flight, waits for the frame three sequence numbers earlier
before reusing a ring slot, serializes every submission through one shared Metal
event, and retires command buffers before replacing incompatible texture rings.
Interactive resize events are coalesced for 50 ms and applied when all
submitted presentation frames have completed, so drag-generated resize streams
do not repeatedly block the AppKit input loop or recreate texture rings for
every intermediate extent. If continuous submission prevents a fully idle
point, the coalesced resize is applied after at most 500 ms of stable window
geometry; `MetalPresenter::resize` still performs the required bounded wait
before exchanging incompatible resources. A zero-sized layer represents a minimized or
invisible window as an explicit temporary drawable loss; it is not treated as
a successful presentation.

Shutdown closes the native presentation target and drops the bounded frame
receiver before joining the guest worker. Any frames still queued in that
channel are intentionally discarded, and a worker blocked on a full channel
receives a send error instead of deadlocking shutdown. This is lifecycle
correctness for synthetic frames; it does not force arbitrary guest code to
terminate cooperatively.

## Memory accounting

The presenter reports tightly packed RGBA8 texture-memory estimates and their
high-water mark separately from allocation and reuse counts. At 3840 × 2160 one
RGBA8 plane is 33,177,600 bytes (about 31.64 MiB), so a three-texture ring uses
99,532,800 bytes (about 94.92 MiB) before driver alignment and other resource
overhead. These statistics are arithmetic estimates, not a driver allocation
query, and they exclude layer-owned drawables.

Headless validation still performs explicit readback when a test or fixture
requests it. Ordinary windowed presentation does not require a CPU readback.
No frame-rate claim follows from these resolution tests: they measure synthetic
presentation throughput only, not guest rendering performance.
