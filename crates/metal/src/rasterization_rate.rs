// SPDX-License-Identifier: GPL-3.0-or-later

//! CPU model of `MTLRasterizationRateMap` descriptors.
//!
//! A rasterization rate map lets a render pass rasterize different regions of
//! a render target at different densities. Screen space keeps its full size,
//! but the framebuffer only stores the fragments the rate map allocates, so
//! peripheral or otherwise less important regions cost fewer fragment
//! invocations and less bandwidth. The quality never exceeds 1:1, so the
//! physical target is always smaller than or equal to the screen size.
//!
//! Apple documentation:
//! - <https://developer.apple.com/documentation/metal/mtlrasterizationratemap>
//! - `MTLRasterizationRate.h` in the macOS SDK: `MTLRasterizationRateLayerDescriptor`
//!   stores one piecewise-linear quality function per axis, with samples in
//!   `0...1`; the first sample is the left/top edge, the last the right/bottom
//!   edge, and the remaining samples are equidistant in screen space.
//! - `MTLRenderPass.h` (`rasterizationRateMap`, line 392) and
//!   `MTL4RenderPass.h` (line 94) attach a compiled map to a render pass.
//!
//! This module models the *requested* descriptor: sizes, sample vectors,
//! validation, the physical extent implied by the samples, screen-to-physical
//! and physical-to-screen coordinate mapping, and a foveated-style sample
//! policy. It does not touch Metal and is fully testable on the CPU.
//!
//! What is deliberately not modeled: hardware may round sample quality up to
//! its supported granularity during compilation (the SDK header says it never
//! rounds down), and `physicalGranularity` is device-defined. Those values are
//! only known from a real `MTLDevice`, so this model keeps continuous fragment
//! space and represents the unrounded request instead. A device-compiled
//! `MTLRasterizationRateMap` remains the authority.
//!
//! Integration plan for a future GPU path, if Xenora ever needs it:
//! - Attach a compiled map to the present quad pass created at
//!   `crates/metal/src/presentation.rs:2206` (property
//!   `rasterizationRateMap`, `MTLRenderPass.h:396`).
//! - Size the drawable and viewport from `physicalSizeForLayer:` instead of
//!   the screen extent; the viewport is only set when it differs from the full
//!   target at `crates/metal/src/presentation.rs:3337`.
//! - Offscreen render paths create their passes at
//!   `crates/metal/src/render.rs:597` and set the viewport at
//!   `crates/metal/src/render.rs:676`.
//! - The maximum modeled screen extent matches
//!   [`crate::presentation::MAX_PRESENT_DIMENSION`] (4096) so a rate map can
//!   never describe a larger target than the present contract accepts.
//!
//! Verdict for Xenora today: variable rate rasterization is not applicable to
//! the present chain. The present quad shades every output pixel of the
//! already-rendered guest image, so lowering the rate there would drop image
//! content rather than save meaningful work; it would only make sense for a
//! foveated display or a shadow-cascade-style offscreen pass. The model below
//! is provided so descriptor validation and coordinate mapping can be tested
//! without a GPU, not as a claim that the feature is wired in.

use crate::MetalError;

/// Maximum width or height of a modeled screen-space region.
///
/// Matches the presentation contract's [`crate::presentation::MAX_PRESENT_DIMENSION`].
pub const MAX_RATE_MAP_DIMENSION: usize = 4096;

/// Maximum number of quality samples per axis in a modeled layer.
///
/// This is Xenora's own bound for validation; the device maximum is
/// `MTLRasterizationRateLayerDescriptor.maxSampleCount`, which is hardware
/// dependent.
pub const MAX_RATE_MAP_SAMPLES: usize = 64;

/// Maximum number of layers in a modeled rate map descriptor.
pub const MAX_RATE_MAP_LAYERS: usize = 8;

/// Width and height, in pixels (screen space) or fragments (physical space).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RateMapSize {
    pub width: usize,
    pub height: usize,
}

impl RateMapSize {
    pub const fn new(width: usize, height: usize) -> Self {
        Self { width, height }
    }

    /// True when either dimension is zero.
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// A position in screen space (pixels) or physical space (fragments).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RateMapCoord {
    pub x: f64,
    pub y: f64,
}

impl RateMapCoord {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Foveated-style quality policy: high quality near a center, falling off to
/// an edge quality.
///
/// The quality is constant at `center_quality` within `inner_radius` of
/// `center` and reaches `edge_quality` at `outer_radius`, interpolating with
/// `t^falloff_exponent` in between (clamped outside). Distances and radii are
/// in normalized axis coordinates (`0...1`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FoveatedPolicy {
    /// Normalized center of the high-quality region, `0...1`.
    pub center: f64,
    /// Radius of the constant-quality region, in normalized units, `>= 0`.
    pub inner_radius: f64,
    /// Distance from the center where the edge quality is reached.
    pub outer_radius: f64,
    /// Quality at the center, `0...1`.
    pub center_quality: f32,
    /// Quality at the outer radius and beyond, `0...1`.
    pub edge_quality: f32,
    /// Falloff shape; `1` is linear, `2` quadratic, and so on.
    pub falloff_exponent: u32,
}

impl Default for FoveatedPolicy {
    fn default() -> Self {
        Self {
            center: 0.5,
            inner_radius: 0.2,
            outer_radius: 0.5,
            center_quality: 1.0,
            edge_quality: 0.25,
            falloff_exponent: 2,
        }
    }
}

impl FoveatedPolicy {
    /// Check the policy is finite and describes a non-increasing falloff.
    pub fn validate(&self) -> Result<(), MetalError> {
        if !self.center.is_finite() || !(0.0..=1.0).contains(&self.center) {
            return Err(rate_error(
                "foveated center",
                format!("expected 0..=1, got {}", self.center),
            ));
        }
        if !self.inner_radius.is_finite() || self.inner_radius < 0.0 {
            return Err(rate_error(
                "foveated inner radius",
                format!("expected a finite value >= 0, got {}", self.inner_radius),
            ));
        }
        if !self.outer_radius.is_finite() || self.outer_radius <= self.inner_radius {
            return Err(rate_error(
                "foveated outer radius",
                format!(
                    "expected a finite value > inner radius {}, got {}",
                    self.inner_radius, self.outer_radius
                ),
            ));
        }
        if !self.center_quality.is_finite()
            || !(0.0..=1.0).contains(&self.center_quality)
            || !self.edge_quality.is_finite()
            || !(0.0..=1.0).contains(&self.edge_quality)
        {
            return Err(rate_error(
                "foveated quality",
                format!(
                    "expected both qualities in 0..=1, got center {} edge {}",
                    self.center_quality, self.edge_quality
                ),
            ));
        }
        if self.center_quality < self.edge_quality {
            return Err(rate_error(
                "foveated quality",
                format!(
                    "center quality {} is below edge quality {}; the falloff must not increase outward",
                    self.center_quality, self.edge_quality
                ),
            ));
        }
        if self.falloff_exponent == 0 {
            return Err(rate_error(
                "foveated falloff exponent",
                "expected >= 1, got 0",
            ));
        }
        Ok(())
    }

    /// Quality at one normalized axis position.
    ///
    /// The policy is assumed to be validated; an unvalidated policy still
    /// returns a clamped value in `0...1`.
    pub fn quality_at(&self, position: f64) -> f64 {
        let distance = (position - self.center).abs();
        let span = self.outer_radius - self.inner_radius;
        let t = if span > 0.0 {
            ((distance - self.inner_radius) / span).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let blend = t.powf(f64::from(self.falloff_exponent));
        let center = f64::from(self.center_quality);
        let edge = f64::from(self.edge_quality);
        (center + (edge - center) * blend).clamp(0.0, 1.0)
    }

    /// `count` equidistant samples across one axis, as a layer descriptor
    /// expects them.
    ///
    /// One sample describes a constant rate, so it takes the center quality.
    pub fn samples(&self, count: usize) -> Vec<f32> {
        if count <= 1 {
            return vec![self.center_quality];
        }
        (0..count)
            .map(|index| {
                let position = index as f64 / (count - 1) as f64;
                self.quality_at(position) as f32
            })
            .collect()
    }
}

/// One layer of a rate map: a piecewise-linear quality function per axis.
///
/// `horizontal` has one sample per screen column group and `vertical` one per
/// row group; their lengths are the layer's sample counts, matching
/// `MTLRasterizationRateLayerDescriptor.sampleCount`.
#[derive(Clone, Debug, PartialEq)]
pub struct RateMapLayerDescriptor {
    horizontal: Vec<f32>,
    vertical: Vec<f32>,
}

impl RateMapLayerDescriptor {
    /// Build a layer from per-axis quality samples.
    ///
    /// Every sample must be finite and in `0...1`, and each axis must have at
    /// least one sample with a nonzero total quality.
    pub fn new(horizontal: &[f32], vertical: &[f32]) -> Result<Self, MetalError> {
        validate_samples("horizontal", horizontal)?;
        validate_samples("vertical", vertical)?;
        Ok(Self {
            horizontal: horizontal.to_vec(),
            vertical: vertical.to_vec(),
        })
    }

    /// A layer with the same quality everywhere.
    pub fn uniform(sample_count: RateMapSize, quality: f32) -> Result<Self, MetalError> {
        if sample_count.is_empty() {
            return Err(rate_error(
                "layer sample count",
                format!(
                    "expected nonzero sample counts, got {}x{}",
                    sample_count.width, sample_count.height
                ),
            ));
        }
        Self::new(
            &vec![quality; sample_count.width],
            &vec![quality; sample_count.height],
        )
    }

    /// A layer whose quality follows a foveated policy on both axes.
    pub fn foveated(sample_count: RateMapSize, policy: FoveatedPolicy) -> Result<Self, MetalError> {
        if sample_count.is_empty() {
            return Err(rate_error(
                "layer sample count",
                format!(
                    "expected nonzero sample counts, got {}x{}",
                    sample_count.width, sample_count.height
                ),
            ));
        }
        policy.validate()?;
        Self::new(
            &policy.samples(sample_count.width),
            &policy.samples(sample_count.height),
        )
    }

    /// Number of quality samples per axis.
    pub fn sample_count(&self) -> RateMapSize {
        RateMapSize::new(self.horizontal.len(), self.vertical.len())
    }

    /// Horizontal quality samples, left edge first.
    pub fn horizontal(&self) -> &[f32] {
        &self.horizontal
    }

    /// Vertical quality samples, top edge first.
    pub fn vertical(&self) -> &[f32] {
        &self.vertical
    }

    /// Physical framebuffer extent this layer needs for `screen_size`.
    ///
    /// The continuous extent is the screen extent times the integral of the
    /// quality function, rounded up to whole fragments so the result never
    /// under-allocates. The exact integer rounding done by Metal is
    /// hardware-defined and not modeled.
    pub fn physical_size(&self, screen_size: RateMapSize) -> Result<RateMapSize, MetalError> {
        validate_screen_size(screen_size)?;
        Ok(RateMapSize {
            width: physical_extent(&self.horizontal, screen_size.width),
            height: physical_extent(&self.vertical, screen_size.height),
        })
    }

    /// Map a screen-space position (pixels, origin top-left) to physical
    /// fragments in the layer's framebuffer.
    pub fn map_screen_to_physical(
        &self,
        screen_size: RateMapSize,
        coordinate: RateMapCoord,
    ) -> Result<RateMapCoord, MetalError> {
        validate_screen_size(screen_size)?;
        Ok(RateMapCoord {
            x: axis_screen_to_physical(&self.horizontal, screen_size.width, coordinate.x)?,
            y: axis_screen_to_physical(&self.vertical, screen_size.height, coordinate.y)?,
        })
    }

    /// Map a physical fragment position back to screen space.
    ///
    /// This is the inverse of [`Self::map_screen_to_physical`] up to floating
    /// point precision, and the result is greater than or equal to the input
    /// because the quality never exceeds 1:1.
    pub fn map_physical_to_screen(
        &self,
        screen_size: RateMapSize,
        coordinate: RateMapCoord,
    ) -> Result<RateMapCoord, MetalError> {
        validate_screen_size(screen_size)?;
        Ok(RateMapCoord {
            x: axis_physical_to_screen(&self.horizontal, screen_size.width, coordinate.x)?,
            y: axis_physical_to_screen(&self.vertical, screen_size.height, coordinate.y)?,
        })
    }
}

/// A rate map descriptor: the screen region plus one layer per render-target
/// layer.
#[derive(Clone, Debug, PartialEq)]
pub struct RateMapDescriptor {
    screen_size: RateMapSize,
    layers: Vec<RateMapLayerDescriptor>,
}

impl RateMapDescriptor {
    /// Build a descriptor with at least one layer.
    pub fn new(
        screen_size: RateMapSize,
        layers: Vec<RateMapLayerDescriptor>,
    ) -> Result<Self, MetalError> {
        validate_screen_size(screen_size)?;
        if layers.is_empty() || layers.len() > MAX_RATE_MAP_LAYERS {
            return Err(rate_error(
                "rate map layers",
                format!(
                    "expected 1..={MAX_RATE_MAP_LAYERS} layers, got {}",
                    layers.len()
                ),
            ));
        }
        Ok(Self {
            screen_size,
            layers,
        })
    }

    /// Build a descriptor with a single layer.
    pub fn single(
        screen_size: RateMapSize,
        layer: RateMapLayerDescriptor,
    ) -> Result<Self, MetalError> {
        Self::new(screen_size, vec![layer])
    }

    /// Screen-space region the map applies to; always anchored at the origin.
    pub fn screen_size(&self) -> RateMapSize {
        self.screen_size
    }

    /// Layers in render-target layer order.
    pub fn layers(&self) -> &[RateMapLayerDescriptor] {
        &self.layers
    }

    /// One layer by index.
    pub fn layer(&self, index: usize) -> Result<&RateMapLayerDescriptor, MetalError> {
        self.layers.get(index).ok_or_else(|| {
            rate_error(
                "rate map layer index",
                format!("expected 0..{}, got {index}", self.layers.len()),
            )
        })
    }

    /// Physical extent of one layer.
    pub fn physical_size(&self, layer_index: usize) -> Result<RateMapSize, MetalError> {
        self.layer(layer_index)?.physical_size(self.screen_size)
    }

    /// Screen-to-physical mapping for one layer.
    pub fn map_screen_to_physical(
        &self,
        layer_index: usize,
        coordinate: RateMapCoord,
    ) -> Result<RateMapCoord, MetalError> {
        self.layer(layer_index)?
            .map_screen_to_physical(self.screen_size, coordinate)
    }

    /// Physical-to-screen mapping for one layer.
    pub fn map_physical_to_screen(
        &self,
        layer_index: usize,
        coordinate: RateMapCoord,
    ) -> Result<RateMapCoord, MetalError> {
        self.layer(layer_index)?
            .map_physical_to_screen(self.screen_size, coordinate)
    }
}

fn rate_error(operation: &'static str, detail: impl Into<String>) -> MetalError {
    MetalError::new(operation, detail)
}

fn validate_screen_size(screen_size: RateMapSize) -> Result<(), MetalError> {
    if screen_size.is_empty()
        || screen_size.width > MAX_RATE_MAP_DIMENSION
        || screen_size.height > MAX_RATE_MAP_DIMENSION
    {
        return Err(rate_error(
            "rate map screen size",
            format!(
                "expected dimensions in 1..={MAX_RATE_MAP_DIMENSION}, got {}x{}",
                screen_size.width, screen_size.height
            ),
        ));
    }
    Ok(())
}

fn validate_samples(axis: &'static str, samples: &[f32]) -> Result<(), MetalError> {
    if samples.is_empty() || samples.len() > MAX_RATE_MAP_SAMPLES {
        return Err(rate_error(
            "rate map samples",
            format!(
                "{axis}: expected 1..={MAX_RATE_MAP_SAMPLES} samples, got {}",
                samples.len()
            ),
        ));
    }
    for (index, sample) in samples.iter().enumerate() {
        if !sample.is_finite() || !(0.0..=1.0).contains(sample) {
            return Err(rate_error(
                "rate map samples",
                format!("{axis}[{index}]: expected a finite value in 0..=1, got {sample}"),
            ));
        }
    }
    if axis_total_integral(samples) <= 0.0 {
        return Err(rate_error(
            "rate map samples",
            format!("{axis}: all samples are zero, so the layer has no physical extent"),
        ));
    }
    Ok(())
}

/// Integral of the piecewise-linear quality function over the normalized axis.
///
/// This is the fraction of the screen extent that survives into the physical
/// target: exactly `1` for a constant quality of `1`.
fn axis_total_integral(samples: &[f32]) -> f64 {
    match samples {
        [] => 0.0,
        [only] => f64::from(*only),
        _ => {
            let h = 1.0 / (samples.len() - 1) as f64;
            let mut sum = 0.0;
            for pair in samples.windows(2) {
                sum += (f64::from(pair[0]) + f64::from(pair[1])) * 0.5;
            }
            sum * h
        }
    }
}

fn physical_extent(samples: &[f32], screen: usize) -> usize {
    (screen as f64 * axis_total_integral(samples)).ceil() as usize
}

/// Integral of the quality function from `0` to normalized position `u`.
fn axis_integral_at(samples: &[f32], u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    if samples.len() <= 1 {
        return u * samples.first().map_or(0.0, |quality| f64::from(*quality));
    }
    let segments = samples.len() - 1;
    let scaled = u * segments as f64;
    let index = (scaled.floor() as usize).min(segments - 1);
    let t = scaled - index as f64;
    let q0 = f64::from(samples[index]);
    let q1 = f64::from(samples[index + 1]);
    let h = 1.0 / segments as f64;
    let mut prefix = 0.0;
    for pair in samples[..=index].windows(2) {
        prefix += (f64::from(pair[0]) + f64::from(pair[1])) * 0.5 * h;
    }
    prefix + h * (q0 * t + (q1 - q0) * t * t * 0.5)
}

fn axis_screen_to_physical(
    samples: &[f32],
    screen: usize,
    coordinate: f64,
) -> Result<f64, MetalError> {
    let limit = screen as f64;
    if !coordinate.is_finite() || !(0.0..=limit).contains(&coordinate) {
        return Err(rate_error(
            "screen to physical coordinate",
            format!("expected a finite value in 0..={limit}, got {coordinate}"),
        ));
    }
    Ok(limit * axis_integral_at(samples, coordinate / limit))
}

fn axis_physical_to_screen(
    samples: &[f32],
    screen: usize,
    coordinate: f64,
) -> Result<f64, MetalError> {
    let limit = screen as f64 * axis_total_integral(samples);
    if !coordinate.is_finite() || !(0.0..=limit).contains(&coordinate) {
        return Err(rate_error(
            "physical to screen coordinate",
            format!("expected a finite value in 0..={limit}, got {coordinate}"),
        ));
    }
    Ok(screen as f64 * axis_inverse_integral(samples, coordinate / screen as f64))
}

/// Normalized position `u` with `integral(0..u) == target`.
fn axis_inverse_integral(samples: &[f32], target: f64) -> f64 {
    let total = axis_total_integral(samples);
    if target <= 0.0 {
        return 0.0;
    }
    if target >= total {
        return 1.0;
    }
    if samples.len() <= 1 {
        let quality = samples.first().map_or(0.0, |sample| f64::from(*sample));
        return if quality > 0.0 {
            (target / quality).clamp(0.0, 1.0)
        } else {
            0.0
        };
    }
    let segments = samples.len() - 1;
    let h = 1.0 / segments as f64;
    let mut prefix = 0.0;
    for (index, pair) in samples.windows(2).enumerate() {
        let q0 = f64::from(pair[0]);
        let q1 = f64::from(pair[1]);
        let segment = (q0 + q1) * 0.5 * h;
        if target <= prefix + segment {
            let t = solve_segment(q0, q1, h, target - prefix);
            return ((index as f64) + t) * h;
        }
        prefix += segment;
    }
    1.0
}

/// Solve `h * (q0 * t + (q1 - q0) * t^2 / 2) == remaining` for `t` in `0...1`.
///
/// The left side is monotonically non-decreasing for non-negative qualities,
/// so a fixed-count bisection is exact to well below floating point noise and
/// avoids the cancellation of the quadratic formula when the slope is small.
fn solve_segment(q0: f64, q1: f64, h: f64, remaining: f64) -> f64 {
    let value = |t: f64| h * (q0 * t + (q1 - q0) * 0.5 * t * t);
    if remaining <= 0.0 {
        return 0.0;
    }
    if remaining >= value(1.0) {
        return 1.0;
    }
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..64 {
        let mid = 0.5 * (low + high);
        if value(mid) < remaining {
            low = mid;
        } else {
            high = mid;
        }
    }
    0.5 * (low + high)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(actual: f64, expected: f64, tolerance: f64) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "expected {expected} +/- {tolerance}, got {actual}"
        );
    }

    #[test]
    fn uniform_quality_scales_the_physical_extent_linearly() {
        let screen = RateMapSize::new(1920, 1080);
        let layer = RateMapLayerDescriptor::uniform(RateMapSize::new(2, 2), 0.5).unwrap();
        // Integral of a constant 0.5 is 0.5, so the physical target is half.
        assert_eq!(
            layer.physical_size(screen).unwrap(),
            RateMapSize::new(960, 540)
        );
        let physical = layer
            .map_screen_to_physical(screen, RateMapCoord::new(1920.0, 1080.0))
            .unwrap();
        assert_close(physical.x, 960.0, 1e-9);
        assert_close(physical.y, 540.0, 1e-9);
        let screen_again = layer.map_physical_to_screen(screen, physical).unwrap();
        assert_close(screen_again.x, 1920.0, 1e-9);
        assert_close(screen_again.y, 1080.0, 1e-9);

        // Full quality is the identity mapping.
        let full = RateMapLayerDescriptor::uniform(RateMapSize::new(2, 2), 1.0).unwrap();
        assert_eq!(full.physical_size(screen).unwrap(), screen);
        let identity = full
            .map_screen_to_physical(screen, RateMapCoord::new(640.0, 360.0))
            .unwrap();
        assert_close(identity.x, 640.0, 1e-9);
        assert_close(identity.y, 360.0, 1e-9);
    }

    #[test]
    fn foveated_policy_is_full_rate_at_the_center_and_reduced_at_the_edges() {
        let policy = FoveatedPolicy::default();
        policy.validate().unwrap();
        let samples = policy.samples(9);
        assert_eq!(samples[4], 1.0);
        assert_eq!(samples[0], 0.25);
        assert_eq!(samples[8], 0.25);
        // Monotonically non-increasing away from the center.
        for pair in samples[..=4].windows(2) {
            assert!(pair[0] <= pair[1]);
        }
        for pair in samples[4..].windows(2) {
            assert!(pair[0] >= pair[1]);
        }

        let screen = RateMapSize::new(800, 600);
        let layer = RateMapLayerDescriptor::foveated(RateMapSize::new(9, 9), policy).unwrap();
        let physical = layer.physical_size(screen).unwrap();
        assert!(physical.width < screen.width);
        assert!(physical.height < screen.height);

        // Mapping is monotonic and round-trips within the physical extent.
        let mut previous = RateMapCoord::new(0.0, 0.0);
        for step in 1..=10 {
            let x = 800.0 * f64::from(step) / 10.0;
            let y = 600.0 * f64::from(step) / 10.0;
            let mapped = layer
                .map_screen_to_physical(screen, RateMapCoord::new(x, y))
                .unwrap();
            assert!(mapped.x >= previous.x && mapped.y >= previous.y);
            assert!(mapped.x <= x && mapped.y <= y);
            let back = layer.map_physical_to_screen(screen, mapped).unwrap();
            assert_close(back.x, x, 1e-6);
            assert_close(back.y, y, 1e-6);
            previous = mapped;
        }
    }

    #[test]
    fn validation_rejects_out_of_contract_descriptors_and_coordinates() {
        assert!(RateMapLayerDescriptor::new(&[], &[1.0]).is_err());
        assert!(RateMapLayerDescriptor::new(&[f32::NAN], &[1.0]).is_err());
        assert!(RateMapLayerDescriptor::new(&[1.5], &[1.0]).is_err());
        assert!(RateMapLayerDescriptor::new(&[0.0], &[1.0]).is_err());
        let too_many = vec![1.0; MAX_RATE_MAP_SAMPLES + 1];
        assert!(RateMapLayerDescriptor::new(&too_many, &[1.0]).is_err());
        assert!(RateMapLayerDescriptor::uniform(RateMapSize::new(0, 1), 1.0).is_err());

        let layer = RateMapLayerDescriptor::uniform(RateMapSize::new(2, 2), 1.0).unwrap();
        assert!(RateMapDescriptor::new(RateMapSize::new(0, 1080), vec![layer.clone()]).is_err());
        assert!(
            RateMapDescriptor::new(
                RateMapSize::new(MAX_RATE_MAP_DIMENSION + 1, 1080),
                vec![layer.clone()]
            )
            .is_err()
        );
        assert!(RateMapDescriptor::new(RateMapSize::new(1920, 1080), Vec::new()).is_err());
        let descriptor =
            RateMapDescriptor::single(RateMapSize::new(1920, 1080), layer.clone()).unwrap();
        assert!(
            descriptor
                .map_screen_to_physical(0, RateMapCoord::new(1921.0, 0.0))
                .is_err()
        );
        assert!(
            descriptor
                .map_physical_to_screen(0, RateMapCoord::new(-1.0, 0.0))
                .is_err()
        );
        assert!(descriptor.layer(1).is_err());

        let bad_policy = FoveatedPolicy {
            center_quality: 0.5,
            edge_quality: 0.75,
            ..FoveatedPolicy::default()
        };
        assert!(bad_policy.validate().is_err());
        let bad_policy = FoveatedPolicy {
            outer_radius: FoveatedPolicy::default().inner_radius,
            ..FoveatedPolicy::default()
        };
        assert!(bad_policy.validate().is_err());
    }
}
