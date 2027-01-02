// SPDX-License-Identifier: GPL-3.0-or-later

//! User-facing MetalFX scaling mode for the presentation path.
//!
//! The Swift app and this CLI expose the same option values (`off`,
//! `spatial`, `temporal`, `interpolation`). `off` is the default and leaves
//! the present path byte-identical to conventional bilinear scaling.
//! Spatial scaling works with colour alone. The native stages in
//! [`crate::temporal`] require explicitly supplied depth and motion.
//! The presenter can encode an intermediate frame from consecutive
//! colours and camera parameters on supported macOS 26 devices. The
//! colour-only CLI cannot generate those inputs or schedule extra presents.
//!
//! ## Spatial encode integration
//!
//! `presentation.rs` owns the encode: after the source texture upload in
//! the scaled present path and before the quad render pass, with no
//! encoder open, [`MetalFxSpatialStage::encode`] encodes the scaler into
//! the frame's command buffer. The descriptor's output format is
//! `RGBA8Unorm` — the layer drawable is `BGRA8Unorm`, so the scaler writes
//! a private `RGBA8Unorm` intermediate and the existing quad pass samples
//! that intermediate into the drawable (or the headless ring texture).
//! Any failure logs once per reason and falls back to sampling the source
//! texture directly, leaving the conventional path byte-identical.
//!
//! Engagement notes (verified against `MTLFXSpatialScaler.h` in the macOS
//! SDK and by local GPU probes on an Apple M5, Class-A local evidence):
//!
//! - The header documents an *upscaling* scaler ("increases the size of
//!   your input texture to a larger output texture"). True downscaling
//!   (`output < input` on either axis) therefore stays refused here. The
//!   steady-30 lever is the documented shape: render at a lower internal
//!   resolution and let the scaler upscale to the present size (e.g.
//!   render 1080p, present at the 1440p preset).
//! - Equal input/output extents are refused (`not-an-upscale`), matching
//!   the Swift stage: an equal-size pass buys nothing over the
//!   conventional quad, so spatial requested with a same-size source
//!   (the default 1080p preset with a 1080p source) falls back to the
//!   quad instead of paying for a scaler encode. One axis enlarged
//!   still engages.
//! ## Lanczos downscale fallback
//!
//! True downscaling needs a different filter: when `spatial` is
//! requested and the destination is smaller than the source on either
//! axis, or the spatial scaler is unavailable (unsupported OS/device or
//! creation failure) for an upscale, [`MetalFxLanczosStage`] encodes one
//! `MPSImageLanczosScale` pass into a private RGBA8 intermediate the quad
//! then samples, exactly beside the spatial encode. The MPS kernel is
//! extent-independent (created once per device); only the intermediate
//! is recreated per output extent, and a same-extent private spatial
//! intermediate is reused where its usage allows. `off` never engages
//! it, `temporal` has its own stage instead (never this fallback),
//! `interpolation` is explicit per-call only, equal extents stay
//! conventional, and every failure logs once per reason and falls back
//! to the quad. Routing is the pure [`metalfx_route`] function.
//!
//! - The descriptor input format from `presentation.rs` is an initial
//!   guess (RGBA8Unorm). At encode time the stage adapts the scaler to the
//!   source texture's actual format when it is one of the supported 8-bit
//!   formats ([`spatial_supported_input_format`]: RGBA8Unorm, BGRA8Unorm),
//!   keeping the same private RGBA8 output texture; this is what lets
//!   BGRA8 texture-path sources engage instead of bypassing permanently.
//!   Adaptation never builds a scaler on the encode thread in the default
//!   configuration: it kicks the same utility-QoS prewarm worker (see the
//!   prewarm section below), falls back conventionally for the frames
//!   until the adapted scaler publishes, and adopts it on a later frame.
//!   Only the explicit `XENORA_METALFX_PREWARM=0` opt-out builds the
//!   adapted scaler synchronously at encode time, as before. Other
//!   formats (sRGB-tagged, 16-bit float) keep the conventional fallback.
//!   Local probes confirmed BGRA8-in/RGBA8-out encodes with correct
//!   channel order on the probe machine.
//!
//! ## Picture-in-buffer geometry (larp-amd #622/#664 lesson)
//!
//! Research note (iceboerg00/larp-amd, inspected 2026-12-13): PR #622
//! (<https://github.com/iceboerg00/larp-amd/pull/622>) fixed black
//! flicker where a 3840x2160 swap-chain back buffer fed an FSR frame
//! generation context made for the 2560x1440 picture (also issue #664,
//! <https://github.com/iceboerg00/larp-amd/issues/664>): the runtime
//! expects the colour input to match its `displaySize` and the
//! generation rectangle to describe the scene within that input.
//! Sizing the context from the composited back buffer and the
//! rectangle from the scene viewport took one RX 9070 XT capture from
//! 714 of 1432 black frames to 0. The Xenora analogue for the spatial
//! scaler: the descriptor input extent is the presented texture's
//! extent (the buffer), while
//! [`MetalFxSpatialConfig::input_content_width`] /
//! `input_content_height` is the picture region within it (the SDK's
//! `inputContentWidth/Height`, `MTLFXSpatialScaler.h`: "the region
//! within the color texture the scaler uses as its input").
//! [`metalfx_spatial_input_content`] validates that rectangle against
//! the live texture before every encode; a mismatch falls back to
//! the conventional quad (logged once) instead of encoding a
//! stale-size scaler into a black or stretched frame. Frame
//! generation is not part of this spatial route: `interpolation` is
//! only reachable through the explicit intermediate-frame API in
//! [`crate::temporal`]. No larp-amd measurement is claimed for Xenora.
//!
//! Research note (paveledits/ScarlettMac `d39973f`, inspected
//! 2026-12-13): ScarlettMac's December 12 report
//! (<https://github.com/paveledits/ScarlettMac/blob/d39973f/docs/measurements/2026-12-12-scarlettmac-prologue.md>)
//! averages 30.20 FPS (walks 5+6, frame generation off, M3 Max)
//! rendering at 853x480 upscaled to 1280x720 — an internal-resolution
//! ratio of 0.667 of the output, a 1.50x upscale. Its leanings here:
//! the one spatial-MetalFX walk (walk 3, 29.61 FPS) sits within noise
//! of the temporal walks (29.75/30.65), while the same-settings
//! warm-up walk-to-walk delta (27.24 cold-compiling to 29.13 warm)
//! is larger, so on this evidence temporal's premium over spatial at
//! equal internal resolution is small and Xenora's colour-only
//! fallback for `temporal` (no guest depth/motion/jitter in the
//! present stream) forfeits little measurable present-path time.
//! The transferable lever is therefore the internal resolution
//! itself, which Xenora already exposes as `XENORA_RENDER_SCALE`
//! (`[0.5, 1.0)`, default off, present-bound retained draws only in
//! `runner_graphics.rs`) paired with `spatial` here: scale 0.667 at a
//! 720p present reproduces ScarlettMac's 853x480 exactly. What does
//! not transfer: draw distance 0.7, crowd/traffic 0.5, dropping the
//! finest texture mip level, and skipping ray passes are guest-game
//! / the Wine reference launcher-renderer settings on a Wine+DirectMetal pinned renderer,
//! none of which a present-path scaler stage can enact; ScarlettMac's
//! macOS memory guard stopping native-sampling attempts is likewise
//! a guest-renderer memory outcome, while this stage's intermediates
//! are already single bounded private textures recreated only on
//! configuration change. No ScarlettMac measurement is claimed for
//! Xenora.
//!
//! ## Async scaler prewarm (first-present kick)
//!
//! `newSpatialScalerWithDevice:` can stall for hundreds of milliseconds
//! while Metal compiles the scaler's internal shaders — on the present
//! path that stall lands on the first scaled frame. The spatial stage
//! therefore kicks scaler creation onto a utility-QoS worker thread at
//! the first present for a configuration (`ensure` cache miss) and
//! falls back conventionally/Lanczos for the frames until the worker
//! publishes, instead of blocking the encode thread. The worker
//! persists the exact configuration key `{in, out, formats, flags}`
//! beside the shader/binary-archive cache
//! (`metal-binary-archives/metalfx-prewarm.key` under the same
//! `~/Library/Caches/local.xenora.Xenora` root, or
//! `XENORA_BINARY_ARCHIVE_DIR` when set); on a later run whose
//! persisted key matches exactly, Metal's own scaler shader cache is
//! warm, so `ensure` may wait — bounded, and only on that exact match —
//! for the in-flight creation. A missing or mismatched key never
//! waits. Temporal scaling is not wired on this colour-only stream
//! (above), so prewarm covers the spatial scaler; the key carries the
//! mode so a future temporal stage reuses the same shape.
//! Encode-time input-format adaptation (RGBA8 guess → BGRA8 source)
//! uses the same registry/worker, but builds only the adapted scaler
//! (its worker carries a clone of the already-prepared output texture
//! purely so an adopted payload is self-contained; adoption swaps just
//! the scaler and keeps the presenter's prepared output texture) and
//! never waits: `encode` falls back this frame while the adapted
//! scaler is pending, in-default-configuration, exactly like a
//! prewarm-pending `ensure`. The adaptation worker does not overwrite
//! the persisted key — the `ensure` key stays authoritative, so a
//! BGRA texture path does not evict the RGBA exact-match wait on the
//! next launch (and vice versa under the presenter wiring that passes
//! the real source format to `ensure`). A successful key store is the
//! only event that updates the in-process persisted-key copy; a failed
//! or unavailable store leaves the next run on the no-wait path.
//! `XENORA_METALFX_PREWARM=0` restores synchronous `ensure` creation
//! and synchronous encode-time adaptation.

mod descriptors;
mod lanczos;
mod options;
pub mod pacing;
pub mod thirds;
mod routing;
mod spatial;
#[cfg(test)]
mod tests;

pub use descriptors::*;
pub use lanczos::*;
pub use options::*;
pub use routing::*;
pub use spatial::*;
