// SPDX-License-Identifier: GPL-3.0-or-later

//! Binding-slot model and layout planner for `MTL4ArgumentTable`.
//!
//! Apple's [`MTL4ArgumentTable`](https://developer.apple.com/documentation/metal/mtl4argumenttable)
//! (macOS 26+) is the Metal 4 mechanism that supplies resource bindings to
//! pipeline states. One table holds three independent index spaces, sized by
//! its [`MTL4ArgumentTableDescriptor`](https://developer.apple.com/documentation/metal/mtl4argumenttabledescriptor):
//!
//! | Index space | Descriptor property | SDK maximum | Encoder method |
//! |---|---|---|---|
//! | Buffer | `maxBufferBindCount` | 31 | `setAddress:atIndex:`, `setResource:atBufferIndex:` |
//! | Texture | `maxTextureBindCount` | 128 | `setTexture:atIndex:` |
//! | Sampler state | `maxSamplerStateBindCount` | 16 | `setSamplerState:atIndex:` |
//!
//! The maxima are documented in the installed SDK header
//! `Metal.framework/Headers/MTL4ArgumentTable.h` (`MTL4ArgumentTableDescriptor`).
//! The header also states that passing an index equal to or greater than the
//! descriptor's count for that space "is an error", which is exactly the
//! bound [`ArgumentTableLimits`] enforces. `initializeBindings` (default
//! `false`) and `supportAttributeStrides` (default `false`) shape creation but
//! not slot addressing; `setAddress:attributeStride:atIndex:` is only valid
//! when attribute strides were enabled.
//!
//! # Verdict: adopt as an optional Metal 4 path, do not migrate the current path
//!
//! The current binding path is the Metal 3 encoder model, not Metal 4:
//! `graphics_pass.rs:292-320` binds constant buffers directly with
//! `setVertexBuffer:offset:atIndex:`/`setFragmentBuffer:offset:atIndex:`, and
//! `graphics_pass.rs:528-569` validates those slots against pipeline
//! reflection. `MTL4ArgumentTable` belongs to the `MTL4CommandEncoder`
//! family; `MTL4ComputeCommandEncoder` only accepts it through
//! `setArgumentTable` (`objc2-metal-0.3.2` generated
//! `MTL4ComputeCommandEncoder.rs`). Nothing in this repository creates an
//! `MTL4ArgumentTable` today, and `crates/metal/Cargo.toml:59-91` enables
//! `MTL4Compiler` (line 61) but not `MTL4ArgumentTable`.
//!
//! Adopt it only behind a runtime-gated Metal 4 path that keeps the existing
//! Metal 3 path intact, matching the precedent documented at
//! `parallel_encode.rs:36-49` and the optional-feature policy in
//! `docs/research/aurora-apple-performance.md:13,19`. This is an
//! API-documentation verdict (Apple SDK header), not GPU evidence: no
//! argument-table path has been executed on a device here.
//!
//! # Adoption plan
//!
//! 1. Enable the `MTL4ArgumentTable` feature for `objc2-metal` at
//!    `crates/metal/Cargo.toml:59-91` next to `MTL4Compiler` (line 61).
//! 2. Gate on the Metal 4 family the device already reports
//!    (`device_memory.rs:529`, `supportsFamily(MTLGPUFamily::Metal4)`), and
//!    reuse the `MTL4Compiler` availability check at `compute.rs:851`.
//! 3. Build the table's limits from the descriptor counts, then plan slots
//!    with [`ArgumentTablePlan::plan`]. The current graphics pass needs at
//!    most `MAX_GRAPHICS_CONSTANT_BUFFERS` (4) buffer slots per stage
//!    (`graphics_pass.rs:40,45-46,292-320`), well inside the 31-slot maximum.
//! 4. Replace the direct binds at `graphics_pass.rs:292-320` with table
//!    updates only on the Metal 4 path, keeping the reflection validation at
//!    `graphics_pass.rs:528-569` as the independent slot check.
//! 5. Retain the table and its backing buffers for the lifetime of the
//!    encoder's use, like the residency set at `resources.rs:885`.
//!
//! Steps 1-5 are planned, not implemented. This module contributes the
//! CPU-testable part only: the slot model, the frequency-grouped layout and
//! its validation.

use crate::MetalError;

/// Maximum buffer-binding slots: `maxBufferBindCount` in `MTL4ArgumentTable.h`.
pub const MAX_BUFFER_BIND_COUNT: usize = 31;
/// Maximum texture-binding slots: `maxTextureBindCount` in `MTL4ArgumentTable.h`.
pub const MAX_TEXTURE_BIND_COUNT: usize = 128;
/// Maximum sampler-state-binding slots: `maxSamplerStateBindCount` in
/// `MTL4ArgumentTable.h`.
pub const MAX_SAMPLER_STATE_BIND_COUNT: usize = 16;

/// The three independent index spaces of one argument table.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum BindingKind {
    Buffer,
    Texture,
    Sampler,
}

impl BindingKind {
    /// Every kind, in descriptor property order.
    pub const ALL: [Self; 3] = [Self::Buffer, Self::Texture, Self::Sampler];

    /// The descriptor maximum for this kind.
    #[must_use]
    pub const fn max_count(self) -> usize {
        match self {
            Self::Buffer => MAX_BUFFER_BIND_COUNT,
            Self::Texture => MAX_TEXTURE_BIND_COUNT,
            Self::Sampler => MAX_SAMPLER_STATE_BIND_COUNT,
        }
    }

    /// Stable short name for error messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Buffer => "buffer",
            Self::Texture => "texture",
            Self::Sampler => "sampler",
        }
    }

    /// Index into fixed-size per-kind arrays.
    const fn index(self) -> usize {
        match self {
            Self::Buffer => 0,
            Self::Texture => 1,
            Self::Sampler => 2,
        }
    }
}

/// How often a binding changes, which decides where it is laid out.
///
/// Declaration order is layout order: least frequently updated first. Stable
/// per-frame bindings therefore occupy the low indices and the churning
/// per-draw bindings form one contiguous tail per index space, so the CPU can
/// rewrite exactly one range each draw instead of scattered slots.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum BindingFrequency {
    Frame,
    Pass,
    Draw,
}

impl BindingFrequency {
    /// Every frequency, least frequently updated first.
    pub const ALL: [Self; 3] = [Self::Frame, Self::Pass, Self::Draw];

    /// Stable short name for error messages and diagnostics.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Frame => "per-frame",
            Self::Pass => "per-pass",
            Self::Draw => "per-draw",
        }
    }
}

/// Slot counts for one table, mirroring `MTL4ArgumentTableDescriptor`.
///
/// `Default` is all zero, matching an untouched descriptor's
/// `NSUInteger` properties. Use [`Self::full`] for every SDK maximum.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ArgumentTableLimits {
    pub buffers: usize,
    pub textures: usize,
    pub samplers: usize,
}

impl ArgumentTableLimits {
    /// Every index space at its SDK maximum.
    #[must_use]
    pub const fn full() -> Self {
        Self {
            buffers: MAX_BUFFER_BIND_COUNT,
            textures: MAX_TEXTURE_BIND_COUNT,
            samplers: MAX_SAMPLER_STATE_BIND_COUNT,
        }
    }

    /// The count configured for `kind`.
    #[must_use]
    pub const fn count(self, kind: BindingKind) -> usize {
        match kind {
            BindingKind::Buffer => self.buffers,
            BindingKind::Texture => self.textures,
            BindingKind::Sampler => self.samplers,
        }
    }

    /// Refuse a count above the SDK maximum, which
    /// `MTL4ArgumentTableDescriptor` documents as invalid.
    pub fn validate(self) -> Result<(), MetalError> {
        for kind in BindingKind::ALL {
            let count = self.count(kind);
            if count > kind.max_count() {
                return Err(MetalError::new(
                    "argument table limits",
                    format!(
                        "{} bind count {count} exceeds the descriptor maximum of {}",
                        kind.name(),
                        kind.max_count()
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// One addressed entry: a kind plus a zero-based index within that kind.
///
/// Construction is unchecked so the type stays a plain value; use
/// [`Self::validate`] or [`ArgumentTablePlan`] to enforce the descriptor bound.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct BindingSlot {
    pub kind: BindingKind,
    pub index: usize,
}

impl BindingSlot {
    #[must_use]
    pub const fn new(kind: BindingKind, index: usize) -> Self {
        Self { kind, index }
    }

    /// Check this slot against the table's configured counts. The bound is
    /// strict: the SDK header calls an index equal to the count an error.
    pub fn validate(self, limits: ArgumentTableLimits) -> Result<(), MetalError> {
        let count = limits.count(self.kind);
        if self.index >= count {
            return Err(MetalError::new(
                "argument table binding",
                format!(
                    "{} index {} is outside the configured {count} slot(s)",
                    self.kind.name(),
                    self.index
                ),
            ));
        }
        Ok(())
    }
}

/// One binding the caller intends to place in the table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BindingRequest {
    pub kind: BindingKind,
    pub frequency: BindingFrequency,
}

impl BindingRequest {
    #[must_use]
    pub const fn new(kind: BindingKind, frequency: BindingFrequency) -> Self {
        Self { kind, frequency }
    }
}

/// A request with its assigned slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlannedBinding {
    pub slot: BindingSlot,
    pub frequency: BindingFrequency,
}

/// A contiguous run of one kind and frequency in a plan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BindingSegment {
    pub kind: BindingKind,
    pub frequency: BindingFrequency,
    pub start: usize,
    /// Always at least one for segments emitted by [`ArgumentTablePlan::plan`].
    pub count: usize,
}

impl BindingSegment {
    /// The half-open index range this segment covers.
    #[must_use]
    pub const fn range(&self) -> std::ops::Range<usize> {
        self.start..self.start + self.count
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }
}

/// A deterministic layout of requested bindings into one argument table.
///
/// Within each index space, segments are ordered by [`BindingFrequency`]
/// (`Frame`, `Pass`, `Draw`) and start at index zero, packed with no
/// gaps. Requests of the same kind and frequency keep their input order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ArgumentTablePlan {
    bindings: Vec<PlannedBinding>,
    segments: Vec<BindingSegment>,
}

impl ArgumentTablePlan {
    /// Group `requests` by kind and frequency and assign contiguous slots.
    ///
    /// # Errors
    ///
    /// Returns an error when `limits` exceed a descriptor maximum or when the
    /// requests need more slots of one kind than the table configures.
    pub fn plan(
        limits: ArgumentTableLimits,
        requests: &[BindingRequest],
    ) -> Result<Self, MetalError> {
        limits.validate()?;
        let mut requested = [0_usize; 3];
        for request in requests {
            requested[request.kind.index()] += 1;
        }
        for kind in BindingKind::ALL {
            let wanted = requested[kind.index()];
            let available = limits.count(kind);
            if wanted > available {
                return Err(MetalError::new(
                    "argument table plan",
                    format!(
                        "{wanted} {} binding(s) requested but the table configures {available}",
                        kind.name()
                    ),
                ));
            }
        }

        let mut next = [0_usize; 3];
        let mut bindings = Vec::with_capacity(requests.len());
        let mut segments = Vec::new();
        for frequency in BindingFrequency::ALL {
            for kind in BindingKind::ALL {
                let start = next[kind.index()];
                let mut count = 0;
                for request in requests {
                    if request.kind == kind && request.frequency == frequency {
                        bindings.push(PlannedBinding {
                            slot: BindingSlot::new(kind, start + count),
                            frequency,
                        });
                        count += 1;
                    }
                }
                if count > 0 {
                    segments.push(BindingSegment {
                        kind,
                        frequency,
                        start,
                        count,
                    });
                    next[kind.index()] = start + count;
                }
            }
        }

        Ok(Self { bindings, segments })
    }

    /// Every planned binding, in segment order.
    #[must_use]
    pub fn bindings(&self) -> &[PlannedBinding] {
        &self.bindings
    }

    /// Every non-empty segment, in layout order.
    #[must_use]
    pub fn segments(&self) -> &[BindingSegment] {
        &self.segments
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// Slots assigned to `kind`.
    #[must_use]
    pub fn count(&self, kind: BindingKind) -> usize {
        self.bindings
            .iter()
            .filter(|binding| binding.slot.kind == kind)
            .count()
    }

    /// The segment for one kind and frequency, if the plan has one.
    #[must_use]
    pub fn segment(
        &self,
        kind: BindingKind,
        frequency: BindingFrequency,
    ) -> Option<&BindingSegment> {
        self.segments
            .iter()
            .find(|segment| segment.kind == kind && segment.frequency == frequency)
    }

    /// Re-check the plan's own invariants against `limits`: every slot in
    /// range, no slot assigned twice, and segments packing each kind from zero.
    pub fn validate(&self, limits: ArgumentTableLimits) -> Result<(), MetalError> {
        limits.validate()?;
        validate_bindings(&self.bindings, limits)?;
        let mut next = [0_usize; 3];
        for segment in &self.segments {
            if segment.count == 0 || segment.start != next[segment.kind.index()] {
                return Err(MetalError::new(
                    "argument table layout",
                    format!(
                        "{} {} segment starts at {} with {} entries, expected a packed non-empty run at {}",
                        segment.frequency.name(),
                        segment.kind.name(),
                        segment.start,
                        segment.count,
                        next[segment.kind.index()]
                    ),
                ));
            }
            next[segment.kind.index()] += segment.count;
        }
        for kind in BindingKind::ALL {
            if next[kind.index()] != self.count(kind) {
                return Err(MetalError::new(
                    "argument table layout",
                    format!(
                        "{} segments cover {} slot(s) but {} binding(s) are planned",
                        kind.name(),
                        next[kind.index()],
                        self.count(kind)
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// Check that every slot is inside `limits` and that no slot is assigned twice.
///
/// One argument-table entry holds one binding, so two planned bindings sharing a
/// kind and index would silently overwrite each other at encode time.
pub fn validate_bindings(
    bindings: &[PlannedBinding],
    limits: ArgumentTableLimits,
) -> Result<(), MetalError> {
    limits.validate()?;
    let mut seen = Vec::with_capacity(bindings.len());
    for binding in bindings {
        binding.slot.validate(limits)?;
        if seen.contains(&binding.slot) {
            return Err(MetalError::new(
                "argument table binding",
                format!(
                    "{} index {} is assigned more than once",
                    binding.slot.kind.name(),
                    binding.slot.index
                ),
            ));
        }
        seen.push(binding.slot);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(kind: BindingKind, frequency: BindingFrequency) -> BindingRequest {
        BindingRequest::new(kind, frequency)
    }

    #[test]
    fn descriptor_maxima_match_the_sdk_header() {
        assert_eq!(BindingKind::Buffer.max_count(), 31);
        assert_eq!(BindingKind::Texture.max_count(), 128);
        assert_eq!(BindingKind::Sampler.max_count(), 16);
        assert_eq!(ArgumentTableLimits::full().count(BindingKind::Texture), 128);
        assert_eq!(ArgumentTableLimits::default().count(BindingKind::Buffer), 0);
    }

    #[test]
    fn limits_accept_the_maxima_and_reject_one_more() {
        ArgumentTableLimits::full().validate().unwrap();
        for (limits, kind) in [
            (
                ArgumentTableLimits {
                    buffers: MAX_BUFFER_BIND_COUNT + 1,
                    ..ArgumentTableLimits::full()
                },
                BindingKind::Buffer,
            ),
            (
                ArgumentTableLimits {
                    textures: MAX_TEXTURE_BIND_COUNT + 1,
                    ..ArgumentTableLimits::full()
                },
                BindingKind::Texture,
            ),
            (
                ArgumentTableLimits {
                    samplers: MAX_SAMPLER_STATE_BIND_COUNT + 1,
                    ..ArgumentTableLimits::full()
                },
                BindingKind::Sampler,
            ),
        ] {
            let error = limits.validate().unwrap_err();
            assert_eq!(error.operation, "argument table limits");
            assert!(error.detail.contains(kind.name()), "{}", error.detail);
        }
    }

    #[test]
    fn slot_bound_is_strict_at_the_configured_count() {
        let limits = ArgumentTableLimits {
            buffers: 2,
            ..ArgumentTableLimits::default()
        };
        BindingSlot::new(BindingKind::Buffer, 1)
            .validate(limits)
            .unwrap();
        let error = BindingSlot::new(BindingKind::Buffer, 2)
            .validate(limits)
            .unwrap_err();
        assert!(
            error.detail.contains("outside the configured 2"),
            "{}",
            error.detail
        );
        // A kind the table did not size accepts nothing.
        assert!(
            BindingSlot::new(BindingKind::Sampler, 0)
                .validate(limits)
                .is_err()
        );
    }

    #[test]
    fn plan_groups_by_frequency_and_packs_each_kind_from_zero() {
        let requests = [
            request(BindingKind::Buffer, BindingFrequency::Draw),
            request(BindingKind::Buffer, BindingFrequency::Frame),
            request(BindingKind::Texture, BindingFrequency::Pass),
            request(BindingKind::Buffer, BindingFrequency::Pass),
            request(BindingKind::Buffer, BindingFrequency::Frame),
        ];
        let plan = ArgumentTablePlan::plan(ArgumentTableLimits::full(), &requests).unwrap();
        plan.validate(ArgumentTableLimits::full()).unwrap();

        // Buffers: two per-frame, then one per-pass, then one per-draw.
        assert_eq!(
            plan.segment(BindingKind::Buffer, BindingFrequency::Frame),
            Some(&BindingSegment {
                kind: BindingKind::Buffer,
                frequency: BindingFrequency::Frame,
                start: 0,
                count: 2,
            })
        );
        assert_eq!(
            plan.segment(BindingKind::Buffer, BindingFrequency::Pass),
            Some(&BindingSegment {
                kind: BindingKind::Buffer,
                frequency: BindingFrequency::Pass,
                start: 2,
                count: 1,
            })
        );
        assert_eq!(
            plan.segment(BindingKind::Buffer, BindingFrequency::Draw),
            Some(&BindingSegment {
                kind: BindingKind::Buffer,
                frequency: BindingFrequency::Draw,
                start: 3,
                count: 1,
            })
        );
        // Textures have their own index space, starting at zero.
        assert_eq!(
            plan.segment(BindingKind::Texture, BindingFrequency::Pass),
            Some(&BindingSegment {
                kind: BindingKind::Texture,
                frequency: BindingFrequency::Pass,
                start: 0,
                count: 1,
            })
        );
        let per_frame = plan
            .segment(BindingKind::Buffer, BindingFrequency::Frame)
            .unwrap();
        assert_eq!(per_frame.range(), 0..2);
        assert!(!per_frame.is_empty());
        assert_eq!(plan.count(BindingKind::Buffer), 4);
        assert_eq!(
            plan.segment(BindingKind::Sampler, BindingFrequency::Frame),
            None
        );
    }

    #[test]
    fn plan_keeps_request_order_inside_one_group() {
        let requests = [
            request(BindingKind::Texture, BindingFrequency::Draw),
            request(BindingKind::Texture, BindingFrequency::Frame),
            request(BindingKind::Texture, BindingFrequency::Draw),
        ];
        let plan = ArgumentTablePlan::plan(ArgumentTableLimits::full(), &requests).unwrap();
        let per_draw: Vec<_> = plan
            .bindings()
            .iter()
            .filter(|binding| binding.frequency == BindingFrequency::Draw)
            .map(|binding| binding.slot.index)
            .collect();
        assert_eq!(
            per_draw,
            [1, 2],
            "per-frame took index 0, per-draw follows in input order"
        );
    }

    #[test]
    fn plan_rejects_more_bindings_than_the_table_configures() {
        let requests = [request(BindingKind::Buffer, BindingFrequency::Draw); 3];
        let limits = ArgumentTableLimits {
            buffers: 2,
            ..ArgumentTableLimits::default()
        };
        let error = ArgumentTablePlan::plan(limits, &requests).unwrap_err();
        assert_eq!(error.operation, "argument table plan");
        assert!(error.detail.contains("3 buffer"), "{}", error.detail);
        assert!(error.detail.contains("2"), "{}", error.detail);
        // Exactly filling the configured slots is allowed.
        assert!(ArgumentTablePlan::plan(limits, &requests[..2]).is_ok());
    }

    #[test]
    fn empty_plan_has_no_segments_and_validates() {
        let plan = ArgumentTablePlan::plan(ArgumentTableLimits::full(), &[]).unwrap();
        assert!(plan.is_empty());
        assert!(plan.segments().is_empty());
        plan.validate(ArgumentTableLimits::full()).unwrap();
    }

    #[test]
    fn validate_bindings_rejects_duplicates_and_out_of_range_slots() {
        let limits = ArgumentTableLimits {
            buffers: 2,
            ..ArgumentTableLimits::default()
        };
        let duplicate = [
            PlannedBinding {
                slot: BindingSlot::new(BindingKind::Buffer, 0),
                frequency: BindingFrequency::Frame,
            },
            PlannedBinding {
                slot: BindingSlot::new(BindingKind::Buffer, 0),
                frequency: BindingFrequency::Draw,
            },
        ];
        let error = validate_bindings(&duplicate, limits).unwrap_err();
        assert!(error.detail.contains("more than once"), "{}", error.detail);

        let out_of_range = [PlannedBinding {
            slot: BindingSlot::new(BindingKind::Buffer, 2),
            frequency: BindingFrequency::Frame,
        }];
        assert!(validate_bindings(&out_of_range, limits).is_err());

        let distinct = [
            PlannedBinding {
                slot: BindingSlot::new(BindingKind::Buffer, 0),
                frequency: BindingFrequency::Frame,
            },
            PlannedBinding {
                slot: BindingSlot::new(BindingKind::Buffer, 1),
                frequency: BindingFrequency::Draw,
            },
        ];
        validate_bindings(&distinct, limits).unwrap();
    }

    #[test]
    fn layout_validation_rejects_a_gapped_segment() {
        let plan = ArgumentTablePlan {
            bindings: Vec::new(),
            segments: vec![BindingSegment {
                kind: BindingKind::Buffer,
                frequency: BindingFrequency::Frame,
                start: 1,
                count: 1,
            }],
        };
        let error = plan.validate(ArgumentTableLimits::full()).unwrap_err();
        assert_eq!(error.operation, "argument table layout");
    }
}
