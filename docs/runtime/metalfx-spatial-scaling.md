# MetalFX spatial scaling in the native Metal backend

`crates/metal/src/metalfx.rs` contains Xenora's first Rust-side MetalFX spatial
scaler wrapper. It is a bounded infrastructure primitive, not yet the default
presentation upscaler and not evidence that temporal reconstruction or frame
interpolation works.

The wrapper loads `MetalFX.framework` at runtime through `NSBundle` and invokes
`MTLFXSpatialScalerDescriptor` / `MTLFXSpatialScaler` through the Objective-C
runtime. Xenora does not add a MetalFX Cargo dependency and does not link the
framework unconditionally. If the framework, class or device capability is
absent, creation fails with the explicit `metalFxSpatialUnsupported`
capability error. Callers must not silently substitute bilinear scaling and
still report MetalFX output.

## Supported configuration

The initial wrapper accepts only spatial enlargement:

- nonzero input and output dimensions up to 16,384 pixels per axis;
- output strictly larger than input on both axes;
- `RGBA8Unorm`, `BGRA8Unorm`, or `RGBA16Float` input/output formats;
- perceptual, linear or HDR color-processing mode selection.

Apple does not publish a complete format list for the spatial scaler. Xenora
therefore refuses formats outside the fixture-covered set instead of probing
undefined combinations. `RGBA8Unorm` with perceptual processing is the initial
presentation-oriented configuration because authored guest frames are 8-bit
display-encoded color.

The scaler owns a private output texture whose usage includes the usage bits
reported by MetalFX plus `ShaderRead` for Xenora's later composite pass.
MetalFX's internal allocations are not exposed and are not included in Xenora's
texture memory estimates.

## Lifetime and synchronization

One `MetalFxSpatialScaler` owns one scaler object and one output texture. A
stable configuration is reused; `prepare` recreates both objects only when the
dimensions, formats or color-processing mode change. Before encoding, the
wrapper verifies that the input is a 2D texture with the configured extent,
pixel format and MetalFX-required usage bits. Reconfiguration and input/output
texture lifetime remain the caller's GPU-ordering responsibility.

`encode` appends MetalFX work to the caller's command buffer. It does not wait
for completion and does not open or close another encoder. Presentation
integration must encode MetalFX and the final composite in a defined order in
the same submission.

## Current limits

- This is spatial scaling only. No motion vectors, depth, exposure, jitter,
  history reset or temporal reconstruction input is invented.
- Frame interpolation is not implemented by this wrapper.
- Downscaling and same-size copies are rejected.
- The wrapper is not yet connected to the CLI `--upscaler` presentation path.
- A private output texture means the result normally requires one final GPU
  composite/copy before drawable presentation or CPU readback.
- MetalFX availability is device- and OS-dependent. Tests that require it fail
  with an explicit capability-unavailable diagnostic rather than counting as a
  pass when the capability is absent.

## Verification

The native test suite in `crates/metal/tests/native/metalfx_spatial.rs` checks:

1. creation and runtime support detection;
2. a 1920×1080 to 3840×2160 spatial upscale on the real Metal device;
3. exact output dimensions and private output storage;
4. uniform-color preservation within one 8-bit step after GPU completion;
5. stable-configuration reuse and explicit recreation after configuration
   changes;
6. rejection of mismatched input dimensions before command encoding;
7. preservation of black/white source regions at least eight output pixels
   away from a hard vertical edge.

Structural validation tests run without a GPU for invalid dimensions,
non-enlarging outputs and unsupported formats. Run the native tests with:

```sh
cargo test --locked -p xenora-metal --features gpu-tests \
  --test native_compute metalfx_spatial -- --nocapture
```

Class A local evidence on an Apple M1 Max running macOS 27.2.1: all three native
MetalFX spatial tests ran and passed with Metal API and GPU validation enabled;
none was skipped. This result describes
that machine only and is not a performance benchmark.
