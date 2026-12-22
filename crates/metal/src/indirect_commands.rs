// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure planning for `MTLIndirectCommandBuffer` (ICB) render batching.
//!
//! Xenora's draw submission path (`frame.rs::encode_pass` /
//! `frame.rs::encode_draw`) sets every piece of state and issues every draw
//! directly on one `MTLRenderCommandEncoder`. For long runs of draws that
//! share a pipeline and buffer bindings, the CPU cost is dominated by those
//! per-draw encoder calls. `MTLIndirectCommandBuffer` records such a run once
//! and replays it with one `executeCommandsInBuffer:withRange:` call:
//!
//! * <https://developer.apple.com/documentation/metal/mtlindirectcommandbuffer>
//! * <https://developer.apple.com/documentation/metal/mtlindirectcommandbufferdescriptor>
//! * <https://developer.apple.com/documentation/metal/mtlindirectrendercommand>
//! * <https://developer.apple.com/documentation/metal/mtlindirectcommandbufferexecutionrange>
//!
//! This module is intentionally **pure**: it contains no Metal objects and can
//! be unit-tested without a GPU. It provides three pieces:
//!
//! * [`IcbDescriptorBuilder`] / [`IcbDescriptorPlan`] mirror the fields of
//!   `MTLIndirectCommandBufferDescriptor` (command types, inherited pipeline
//!   and buffers, maximum buffer bind slots) with validation.
//! * [`IndirectCommand`] models the records an `MTLIndirectRenderCommand`
//!   accepts: draw, draw-indexed, set pipeline and set vertex buffer.
//! * [`decide_indirect_batch`] decides whether a run of draws is worth
//!   batching: enough draws, one pipeline, and no CPU-side state change
//!   between them.
//!
//! # What a real ICB encode still needs from the GPU path
//!
//! Nothing in this module touches Metal. Turning a [`IndirectBatch`] into
//! actual GPU work would require:
//!
//! 1. **Crate features.** `crates/metal/Cargo.toml` does not enable
//!    `objc2-metal`'s indirect-command-buffer bindings. The header types are
//!    `MTLIndirectCommandBufferDescriptor`, `MTLIndirectCommandBuffer` and
//!    `MTLIndirectRenderCommand` in `MTLIndirectCommandBuffer.h` and
//!    `MTLIndirectCommandEncoder.h`.
//! 2. **Allocation.** Build the descriptor from [`IcbDescriptorPlan`], then
//!    call `newIndirectCommandBufferWithDescriptor:maxCommandCount:options:`
//!    (`MTLDevice.h`, macOS 10.14+). The returned buffer is backed by
//!    `MTLResourceOptions` storage; its size is `size` bytes and it is a
//!    normal `MTLResource` for residency and hazard tracking.
//! 3. **Recording.** For each record, obtain
//!    `indirectRenderCommandAtIndex:` and call
//!    `setRenderPipelineState:`, `setVertexBuffer:offset:atIndex:`,
//!    `drawPrimitives:...` or `drawIndexedPrimitives:...`. Records can be
//!    reset in bulk with `resetWithRange:`. When the descriptor inherits the
//!    pipeline or buffers, those setters must not be recorded (this module's
//!    [`validate_command_stream`] enforces that split).
//! 4. **Execution.** On the parent render encoder call
//!    `executeCommandsInBuffer:withRange:` (`MTLRenderCommandEncoder.h`,
//!    macOS 10.14+) with an `NSRange` (the C `MTLIndirectCommandBufferExecutionRange`
//!    is just `location`/`length`). The range selects a contiguous slice, so a
//!    future implementation needs one ICB per batch or stable command offsets.
//! 5. **Synchronisation.** The parent encoder still owns the render pass
//!    (attachments, load/store actions, viewport, scissor, depth/stencil when
//!    not inherited). The ICB must be resident and its contents visible before
//!    execution; CPU writes need the usual command-buffer ordering.
//! 6. **Integration point.** `frame.rs::encode_pass` is where a qualifying
//!    run would be recorded instead of calling `encode_draw` per draw. That
//!    wiring is deliberately out of scope here: this module only plans.

/// Upper bound on commands in one planned ICB.
///
/// The Metal headers expose no fixed entry limit (`MTLIndirectCommandBuffer`
/// reports `size` in bytes). This is a Xenora planning bound, not an
/// Apple-published hardware limit.
pub const MAX_INDIRECT_COMMANDS: usize = 16_384;

/// Upper bound on buffer bind slots a plan may describe.
///
/// This is a Xenora planning bound, not an Apple-published hardware limit;
/// a real implementation must query the device (`argumentBuffersSupport`,
/// pipeline reflection) before committing to a value.
pub const MAX_INDIRECT_BUFFER_BINDS: usize = 31;

/// Minimum number of draws in one uniform run before batching is considered.
///
/// A handful of draws costs less to encode directly than to record into an
/// ICB and replay; this threshold keeps small passes on the direct path.
pub const DEFAULT_INDIRECT_DRAW_THRESHOLD: usize = 32;

/// Render command families an ICB may contain.
///
/// Mirrors the render subset of `MTLIndirectCommandType`
/// (`MTLIndirectCommandTypeDraw`, `MTLIndirectCommandTypeDrawIndexed`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IndirectCommandTypes {
    /// `MTLIndirectCommandTypeDraw`.
    pub draw: bool,
    /// `MTLIndirectCommandTypeDrawIndexed`.
    pub draw_indexed: bool,
}

impl IndirectCommandTypes {
    /// No command family.
    pub const NONE: Self = Self {
        draw: false,
        draw_indexed: false,
    };
    /// Non-indexed draws only.
    pub const DRAW: Self = Self {
        draw: true,
        draw_indexed: false,
    };
    /// Indexed draws only.
    pub const DRAW_INDEXED: Self = Self {
        draw: false,
        draw_indexed: true,
    };
    /// Both render draw families.
    pub const ALL_RENDER: Self = Self {
        draw: true,
        draw_indexed: true,
    };

    /// True when no command family is selected.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.draw && !self.draw_indexed
    }

    /// True when every family in `other` is also selected here.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (!other.draw || self.draw) && (!other.draw_indexed || self.draw_indexed)
    }

    /// The union of two selections.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self {
            draw: self.draw || other.draw,
            draw_indexed: self.draw_indexed || other.draw_indexed,
        }
    }
}

/// Validated descriptor fields for one planned ICB.
///
/// Field-for-field equivalent to the parts of
/// `MTLIndirectCommandBufferDescriptor` this planner uses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IcbDescriptorPlan {
    /// `maxCommandCount` passed to
    /// `newIndirectCommandBufferWithDescriptor:maxCommandCount:options:`.
    pub max_commands: usize,
    /// `commandTypes`.
    pub command_types: IndirectCommandTypes,
    /// `inheritPipelineState`.
    pub inherit_pipeline_state: bool,
    /// `inheritBuffers`.
    pub inherit_buffers: bool,
    /// `maxVertexBufferBindCount`.
    pub max_vertex_buffer_binds: usize,
    /// `maxFragmentBufferBindCount`.
    pub max_fragment_buffer_binds: usize,
}

/// Which shader stage a buffer bind slot belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindStage {
    /// Vertex stage.
    Vertex,
    /// Fragment stage.
    Fragment,
}

/// Why a descriptor or command stream cannot be planned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IcbPlanError {
    /// An ICB needs at least one command slot.
    NoCommands,
    /// The requested command count exceeds [`MAX_INDIRECT_COMMANDS`].
    TooManyCommands { requested: usize, max: usize },
    /// No command family was selected.
    NoCommandTypes,
    /// A bind count exceeds [`MAX_INDIRECT_BUFFER_BINDS`].
    TooManyBindings {
        stage: BindStage,
        requested: usize,
        max: usize,
    },
    /// A record uses a command family the descriptor does not declare.
    UndeclaredCommandType {
        index: usize,
        needed: IndirectCommandTypes,
    },
    /// A `SetPipeline` record appears although the descriptor inherits it.
    InheritedPipelineSet { index: usize },
    /// A draw appears before any `SetPipeline` although none is inherited.
    MissingPipeline { index: usize },
    /// A `SetVertexBuffer` record appears although buffers are inherited.
    InheritedBufferSet { index: usize },
    /// A `SetVertexBuffer` slot is outside the descriptor's bind count.
    VertexBufferOutOfRange { index: usize, slot: u16, max: usize },
}

/// Builder for [`IcbDescriptorPlan`].
///
/// Defaults: no command types, nothing inherited, no buffer slots.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IcbDescriptorBuilder {
    max_commands: usize,
    command_types: IndirectCommandTypes,
    inherit_pipeline_state: bool,
    inherit_buffers: bool,
    max_vertex_buffer_binds: usize,
    max_fragment_buffer_binds: usize,
}

impl IcbDescriptorBuilder {
    /// Start a descriptor for at most `max_commands` recorded commands.
    #[must_use]
    pub const fn new(max_commands: usize) -> Self {
        Self {
            max_commands,
            command_types: IndirectCommandTypes::NONE,
            inherit_pipeline_state: false,
            inherit_buffers: false,
            max_vertex_buffer_binds: 0,
            max_fragment_buffer_binds: 0,
        }
    }

    /// Set `commandTypes`.
    #[must_use]
    pub const fn command_types(mut self, types: IndirectCommandTypes) -> Self {
        self.command_types = types;
        self
    }

    /// Set `inheritPipelineState`.
    #[must_use]
    pub const fn inherit_pipeline_state(mut self, inherit: bool) -> Self {
        self.inherit_pipeline_state = inherit;
        self
    }

    /// Set `inheritBuffers`.
    #[must_use]
    pub const fn inherit_buffers(mut self, inherit: bool) -> Self {
        self.inherit_buffers = inherit;
        self
    }

    /// Set `maxVertexBufferBindCount`.
    #[must_use]
    pub const fn max_vertex_buffer_binds(mut self, count: usize) -> Self {
        self.max_vertex_buffer_binds = count;
        self
    }

    /// Set `maxFragmentBufferBindCount`.
    #[must_use]
    pub const fn max_fragment_buffer_binds(mut self, count: usize) -> Self {
        self.max_fragment_buffer_binds = count;
        self
    }

    /// Validate and produce the plan.
    ///
    /// # Errors
    ///
    /// Returns [`IcbPlanError`] for a zero or oversized command count, no
    /// command types, or a bind count above [`MAX_INDIRECT_BUFFER_BINDS`].
    pub fn build(self) -> Result<IcbDescriptorPlan, IcbPlanError> {
        if self.max_commands == 0 {
            return Err(IcbPlanError::NoCommands);
        }
        if self.max_commands > MAX_INDIRECT_COMMANDS {
            return Err(IcbPlanError::TooManyCommands {
                requested: self.max_commands,
                max: MAX_INDIRECT_COMMANDS,
            });
        }
        if self.command_types.is_empty() {
            return Err(IcbPlanError::NoCommandTypes);
        }
        for (stage, requested) in [
            (BindStage::Vertex, self.max_vertex_buffer_binds),
            (BindStage::Fragment, self.max_fragment_buffer_binds),
        ] {
            if requested > MAX_INDIRECT_BUFFER_BINDS {
                return Err(IcbPlanError::TooManyBindings {
                    stage,
                    requested,
                    max: MAX_INDIRECT_BUFFER_BINDS,
                });
            }
        }
        Ok(IcbDescriptorPlan {
            max_commands: self.max_commands,
            command_types: self.command_types,
            inherit_pipeline_state: self.inherit_pipeline_state,
            inherit_buffers: self.inherit_buffers,
            max_vertex_buffer_binds: self.max_vertex_buffer_binds,
            max_fragment_buffer_binds: self.max_fragment_buffer_binds,
        })
    }
}

/// Index element width for an indexed draw (`MTLIndexType`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexType {
    /// `MTLIndexTypeUInt16`.
    UInt16,
    /// `MTLIndexTypeUInt32`.
    UInt32,
}

impl IndexType {
    /// Width of one index in bytes.
    #[must_use]
    pub const fn bytes(self) -> usize {
        match self {
            Self::UInt16 => 2,
            Self::UInt32 => 4,
        }
    }
}

/// One record an `MTLIndirectRenderCommand` can hold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndirectCommand {
    /// `setRenderPipelineState:`.
    SetPipeline { pipeline: u64 },
    /// `setVertexBuffer:offset:atIndex:`.
    SetVertexBuffer { slot: u16, offset: u64, buffer: u64 },
    /// `drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:`.
    Draw {
        vertex_start: u32,
        vertex_count: u32,
        instance_count: u32,
        base_instance: u32,
    },
    /// `drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:instanceCount:baseVertex:baseInstance:`.
    DrawIndexed {
        index_count: u32,
        index_type: IndexType,
        index_buffer: u64,
        index_buffer_offset: u64,
        instance_count: u32,
        base_vertex: i32,
        base_instance: u32,
    },
}

impl IndirectCommand {
    /// The command family this record needs, or `None` for state records.
    #[must_use]
    pub const fn command_type(self) -> Option<IndirectCommandTypes> {
        match self {
            Self::SetPipeline { .. } | Self::SetVertexBuffer { .. } => None,
            Self::Draw { .. } => Some(IndirectCommandTypes::DRAW),
            Self::DrawIndexed { .. } => Some(IndirectCommandTypes::DRAW_INDEXED),
        }
    }

    /// True for records that change encoder state rather than draw.
    #[must_use]
    pub const fn is_state_change(self) -> bool {
        matches!(
            self,
            Self::SetPipeline { .. } | Self::SetVertexBuffer { .. }
        )
    }
}

/// Check a recorded command stream against a descriptor plan.
///
/// This is the contract a real encoder must satisfy before recording: the
/// stream fits the command count, every draw family is declared, inherited
/// state is not re-set, and buffer slots stay in range.
///
/// # Errors
///
/// Returns [`IcbPlanError`] naming the first offending record.
pub fn validate_command_stream(
    commands: &[IndirectCommand],
    plan: &IcbDescriptorPlan,
) -> Result<(), IcbPlanError> {
    if commands.len() > plan.max_commands {
        return Err(IcbPlanError::TooManyCommands {
            requested: commands.len(),
            max: plan.max_commands,
        });
    }
    let mut pipeline_set = false;
    for (index, command) in commands.iter().copied().enumerate() {
        if let Some(needed) = command.command_type() {
            if !plan.command_types.contains(needed) {
                return Err(IcbPlanError::UndeclaredCommandType { index, needed });
            }
            if !pipeline_set && !plan.inherit_pipeline_state {
                return Err(IcbPlanError::MissingPipeline { index });
            }
        }
        match command {
            IndirectCommand::SetPipeline { .. } => {
                if plan.inherit_pipeline_state {
                    return Err(IcbPlanError::InheritedPipelineSet { index });
                }
                pipeline_set = true;
            }
            IndirectCommand::SetVertexBuffer { slot, .. } => {
                if plan.inherit_buffers {
                    return Err(IcbPlanError::InheritedBufferSet { index });
                }
                if usize::from(slot) >= plan.max_vertex_buffer_binds {
                    return Err(IcbPlanError::VertexBufferOutOfRange {
                        index,
                        slot,
                        max: plan.max_vertex_buffer_binds,
                    });
                }
            }
            IndirectCommand::Draw { .. } | IndirectCommand::DrawIndexed { .. } => {}
        }
    }
    Ok(())
}

/// One draw's state as seen by the planner.
///
/// Two consecutive draws are in the same batchable run only when every field
/// here is equal. The draw arguments live in [`DrawKind`], so changing them
/// never splits a run; changing the pipeline or a vertex binding does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DrawState {
    /// Opaque identity of the bound render pipeline.
    pub pipeline: u64,
    /// Opaque identity of the bound vertex buffer.
    pub vertex_buffer: u64,
    /// Byte offset of the bound vertex buffer.
    pub vertex_buffer_offset: u64,
    /// Draw arguments and command family.
    pub kind: DrawKind,
}

/// The draw-call part of a [`DrawState`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrawKind {
    /// Non-indexed draw.
    NonIndexed {
        vertex_start: u32,
        vertex_count: u32,
        instance_count: u32,
        base_instance: u32,
    },
    /// Indexed draw.
    Indexed {
        index_count: u32,
        index_type: IndexType,
        index_buffer: u64,
        index_buffer_offset: u64,
        instance_count: u32,
        base_vertex: i32,
        base_instance: u32,
    },
}

impl DrawKind {
    /// The command family this draw needs.
    #[must_use]
    pub const fn command_type(self) -> IndirectCommandTypes {
        match self {
            Self::NonIndexed { .. } => IndirectCommandTypes::DRAW,
            Self::Indexed { .. } => IndirectCommandTypes::DRAW_INDEXED,
        }
    }

    /// Convert to the ICB record.
    #[must_use]
    pub const fn command(self) -> IndirectCommand {
        match self {
            Self::NonIndexed {
                vertex_start,
                vertex_count,
                instance_count,
                base_instance,
            } => IndirectCommand::Draw {
                vertex_start,
                vertex_count,
                instance_count,
                base_instance,
            },
            Self::Indexed {
                index_count,
                index_type,
                index_buffer,
                index_buffer_offset,
                instance_count,
                base_vertex,
                base_instance,
            } => IndirectCommand::DrawIndexed {
                index_count,
                index_type,
                index_buffer,
                index_buffer_offset,
                instance_count,
                base_vertex,
                base_instance,
            },
        }
    }
}

/// Gate and thresholds for [`decide_indirect_batch`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndirectBatchConfig {
    /// Master opt-in at the integration site.
    pub enabled: bool,
    /// Minimum draws in the run.
    pub threshold: usize,
    /// Maximum commands the ICB may hold.
    pub max_commands: usize,
}

impl IndirectBatchConfig {
    /// Planner defaults: enabled, [`DEFAULT_INDIRECT_DRAW_THRESHOLD`] draws,
    /// [`MAX_INDIRECT_COMMANDS`] command capacity.
    ///
    /// The integration site still has to opt in; this module is not wired to
    /// the frame path yet.
    #[must_use]
    pub const fn planner_default() -> Self {
        Self {
            enabled: true,
            threshold: DEFAULT_INDIRECT_DRAW_THRESHOLD,
            max_commands: MAX_INDIRECT_COMMANDS,
        }
    }
}

impl Default for IndirectBatchConfig {
    fn default() -> Self {
        Self::planner_default()
    }
}

/// Why a run stays on the direct encoder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SerialReason {
    /// No draws were given.
    Empty,
    /// The integration gate is off.
    Disabled,
    /// Fewer draws than the configured threshold.
    BelowThreshold { draws: usize, threshold: usize },
    /// More draws than the ICB (or the Xenora bound) can hold.
    ExceedsCapacity { draws: usize, max_commands: usize },
    /// First draw whose pipeline differs from the run's first draw.
    PipelineChange { at: usize },
    /// First draw whose vertex binding differs from the run's first draw.
    CpuStateChange { at: usize },
    /// The descriptor for an otherwise batchable run was invalid.
    InvalidConfig(IcbPlanError),
}

/// A ready-to-encode batch: descriptor plus records.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndirectBatch {
    /// Descriptor fields for the ICB allocation.
    pub descriptor: IcbDescriptorPlan,
    /// Records in submission order.
    pub commands: Vec<IndirectCommand>,
    /// Number of draws the batch covers.
    pub draws: usize,
}

/// Outcome of [`decide_indirect_batch`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IndirectDecision {
    /// Record the run into an ICB and replay it once.
    Batch(IndirectBatch),
    /// Keep the run on the direct encoder.
    Serial(SerialReason),
}

/// Decide whether one run of draws pays off as an indirect command buffer.
///
/// A run batches only when all of the following hold:
///
/// * the gate is enabled,
/// * the run has at least `threshold` draws and at most `max_commands`,
/// * every draw uses the same pipeline,
/// * every draw uses the same vertex buffer and offset (no CPU-side state
///   change between draws).
///
/// The resulting descriptor inherits the pipeline and buffers, so the ICB
/// holds one draw record per draw and no state records. Draw arguments may
/// differ freely, and non-indexed and indexed draws may be mixed as long as
/// the descriptor declares both command families.
#[must_use]
pub fn decide_indirect_batch(
    draws: &[DrawState],
    config: &IndirectBatchConfig,
) -> IndirectDecision {
    let Some(first) = draws.first().copied() else {
        return IndirectDecision::Serial(SerialReason::Empty);
    };
    if !config.enabled {
        return IndirectDecision::Serial(SerialReason::Disabled);
    }
    if draws.len() < config.threshold {
        return IndirectDecision::Serial(SerialReason::BelowThreshold {
            draws: draws.len(),
            threshold: config.threshold,
        });
    }
    let capacity = config.max_commands.min(MAX_INDIRECT_COMMANDS);
    if draws.len() > capacity {
        return IndirectDecision::Serial(SerialReason::ExceedsCapacity {
            draws: draws.len(),
            max_commands: capacity,
        });
    }
    for (at, draw) in draws.iter().copied().enumerate() {
        if draw.pipeline != first.pipeline {
            return IndirectDecision::Serial(SerialReason::PipelineChange { at });
        }
        if draw.vertex_buffer != first.vertex_buffer
            || draw.vertex_buffer_offset != first.vertex_buffer_offset
        {
            return IndirectDecision::Serial(SerialReason::CpuStateChange { at });
        }
    }
    let command_types = draws
        .iter()
        .fold(IndirectCommandTypes::NONE, |types, draw| {
            types.union(draw.kind.command_type())
        });
    let descriptor = match IcbDescriptorBuilder::new(draws.len())
        .command_types(command_types)
        .inherit_pipeline_state(true)
        .inherit_buffers(true)
        .build()
    {
        Ok(descriptor) => descriptor,
        Err(error) => return IndirectDecision::Serial(SerialReason::InvalidConfig(error)),
    };
    let commands = draws.iter().map(|draw| draw.kind.command()).collect();
    IndirectDecision::Batch(IndirectBatch {
        descriptor,
        commands,
        draws: draws.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(pipeline: u64, buffer: u64, offset: u64) -> DrawState {
        DrawState {
            pipeline,
            vertex_buffer: buffer,
            vertex_buffer_offset: offset,
            kind: DrawKind::NonIndexed {
                vertex_start: 0,
                vertex_count: 3,
                instance_count: 1,
                base_instance: 0,
            },
        }
    }

    fn indexed(pipeline: u64, buffer: u64, offset: u64) -> DrawState {
        DrawState {
            pipeline,
            vertex_buffer: buffer,
            vertex_buffer_offset: offset,
            kind: DrawKind::Indexed {
                index_count: 6,
                index_type: IndexType::UInt32,
                index_buffer: 9,
                index_buffer_offset: 0,
                instance_count: 1,
                base_vertex: 0,
                base_instance: 0,
            },
        }
    }

    fn config(threshold: usize, max_commands: usize) -> IndirectBatchConfig {
        IndirectBatchConfig {
            enabled: true,
            threshold,
            max_commands,
        }
    }

    #[test]
    fn descriptor_builder_records_icb_fields() {
        let plan = IcbDescriptorBuilder::new(64)
            .command_types(IndirectCommandTypes::ALL_RENDER)
            .inherit_pipeline_state(true)
            .inherit_buffers(true)
            .max_vertex_buffer_binds(4)
            .max_fragment_buffer_binds(2)
            .build()
            .expect("valid descriptor");
        assert_eq!(
            plan,
            IcbDescriptorPlan {
                max_commands: 64,
                command_types: IndirectCommandTypes::ALL_RENDER,
                inherit_pipeline_state: true,
                inherit_buffers: true,
                max_vertex_buffer_binds: 4,
                max_fragment_buffer_binds: 2,
            }
        );
    }

    #[test]
    fn descriptor_builder_rejects_invalid_sizes() {
        assert_eq!(
            IcbDescriptorBuilder::new(0)
                .command_types(IndirectCommandTypes::DRAW)
                .build(),
            Err(IcbPlanError::NoCommands)
        );
        assert_eq!(
            IcbDescriptorBuilder::new(MAX_INDIRECT_COMMANDS + 1)
                .command_types(IndirectCommandTypes::DRAW)
                .build(),
            Err(IcbPlanError::TooManyCommands {
                requested: MAX_INDIRECT_COMMANDS + 1,
                max: MAX_INDIRECT_COMMANDS,
            })
        );
    }

    #[test]
    fn descriptor_builder_rejects_empty_types_and_oversized_binds() {
        assert_eq!(
            IcbDescriptorBuilder::new(8).build(),
            Err(IcbPlanError::NoCommandTypes)
        );
        assert_eq!(
            IcbDescriptorBuilder::new(8)
                .command_types(IndirectCommandTypes::DRAW)
                .max_vertex_buffer_binds(MAX_INDIRECT_BUFFER_BINDS + 1)
                .build(),
            Err(IcbPlanError::TooManyBindings {
                stage: BindStage::Vertex,
                requested: MAX_INDIRECT_BUFFER_BINDS + 1,
                max: MAX_INDIRECT_BUFFER_BINDS,
            })
        );
    }

    #[test]
    fn command_stream_accepts_declared_records() {
        let plan = IcbDescriptorBuilder::new(4)
            .command_types(IndirectCommandTypes::ALL_RENDER)
            .max_vertex_buffer_binds(2)
            .build()
            .expect("valid descriptor");
        let commands = [
            IndirectCommand::SetPipeline { pipeline: 1 },
            IndirectCommand::SetVertexBuffer {
                slot: 1,
                offset: 0,
                buffer: 7,
            },
            IndirectCommand::Draw {
                vertex_start: 0,
                vertex_count: 3,
                instance_count: 1,
                base_instance: 0,
            },
            IndirectCommand::DrawIndexed {
                index_count: 6,
                index_type: IndexType::UInt16,
                index_buffer: 8,
                index_buffer_offset: 0,
                instance_count: 1,
                base_vertex: 0,
                base_instance: 0,
            },
        ];
        assert_eq!(validate_command_stream(&commands, &plan), Ok(()));
    }

    #[test]
    fn command_stream_rejects_undeclared_family() {
        let plan = IcbDescriptorBuilder::new(2)
            .command_types(IndirectCommandTypes::DRAW)
            .inherit_pipeline_state(true)
            .build()
            .expect("valid descriptor");
        let commands = [IndirectCommand::DrawIndexed {
            index_count: 3,
            index_type: IndexType::UInt32,
            index_buffer: 1,
            index_buffer_offset: 0,
            instance_count: 1,
            base_vertex: 0,
            base_instance: 0,
        }];
        assert_eq!(
            validate_command_stream(&commands, &plan),
            Err(IcbPlanError::UndeclaredCommandType {
                index: 0,
                needed: IndirectCommandTypes::DRAW_INDEXED,
            })
        );
    }

    #[test]
    fn command_stream_requires_pipeline_unless_inherited() {
        let draw = IndirectCommand::Draw {
            vertex_start: 0,
            vertex_count: 3,
            instance_count: 1,
            base_instance: 0,
        };
        let owned = IcbDescriptorBuilder::new(1)
            .command_types(IndirectCommandTypes::DRAW)
            .build()
            .expect("valid descriptor");
        assert_eq!(
            validate_command_stream(&[draw], &owned),
            Err(IcbPlanError::MissingPipeline { index: 0 })
        );
        let inherited = IcbDescriptorBuilder::new(1)
            .command_types(IndirectCommandTypes::DRAW)
            .inherit_pipeline_state(true)
            .build()
            .expect("valid descriptor");
        assert_eq!(validate_command_stream(&[draw], &inherited), Ok(()));
    }

    #[test]
    fn command_stream_rejects_state_when_inherited() {
        let plan = IcbDescriptorBuilder::new(2)
            .command_types(IndirectCommandTypes::DRAW)
            .inherit_pipeline_state(true)
            .inherit_buffers(true)
            .build()
            .expect("valid descriptor");
        assert_eq!(
            validate_command_stream(&[IndirectCommand::SetPipeline { pipeline: 1 }], &plan),
            Err(IcbPlanError::InheritedPipelineSet { index: 0 })
        );
        assert_eq!(
            validate_command_stream(
                &[IndirectCommand::SetVertexBuffer {
                    slot: 0,
                    offset: 0,
                    buffer: 1,
                }],
                &plan
            ),
            Err(IcbPlanError::InheritedBufferSet { index: 0 })
        );
    }

    #[test]
    fn command_stream_bounds_vertex_buffer_slots() {
        let plan = IcbDescriptorBuilder::new(2)
            .command_types(IndirectCommandTypes::DRAW)
            .inherit_pipeline_state(true)
            .max_vertex_buffer_binds(2)
            .build()
            .expect("valid descriptor");
        assert_eq!(
            validate_command_stream(
                &[IndirectCommand::SetVertexBuffer {
                    slot: 2,
                    offset: 0,
                    buffer: 1,
                }],
                &plan
            ),
            Err(IcbPlanError::VertexBufferOutOfRange {
                index: 0,
                slot: 2,
                max: 2,
            })
        );
    }

    #[test]
    fn decision_serial_when_empty_or_disabled() {
        assert_eq!(
            decide_indirect_batch(&[], &config(1, 8)),
            IndirectDecision::Serial(SerialReason::Empty)
        );
        let draws = [plain(1, 1, 0)];
        let disabled = IndirectBatchConfig {
            enabled: false,
            ..config(1, 8)
        };
        assert_eq!(
            decide_indirect_batch(&draws, &disabled),
            IndirectDecision::Serial(SerialReason::Disabled)
        );
    }

    #[test]
    fn decision_serial_below_threshold() {
        let draws = [plain(1, 1, 0), plain(1, 1, 0)];
        assert_eq!(
            decide_indirect_batch(&draws, &config(3, 8)),
            IndirectDecision::Serial(SerialReason::BelowThreshold {
                draws: 2,
                threshold: 3,
            })
        );
    }

    #[test]
    fn decision_serial_over_capacity() {
        let draws = [plain(1, 1, 0); 4];
        assert_eq!(
            decide_indirect_batch(&draws, &config(2, 3)),
            IndirectDecision::Serial(SerialReason::ExceedsCapacity {
                draws: 4,
                max_commands: 3,
            })
        );
    }

    #[test]
    fn decision_reports_first_pipeline_change() {
        let draws = [plain(1, 1, 0), plain(1, 1, 0), plain(2, 1, 0)];
        assert_eq!(
            decide_indirect_batch(&draws, &config(2, 8)),
            IndirectDecision::Serial(SerialReason::PipelineChange { at: 2 })
        );
    }

    #[test]
    fn decision_reports_first_cpu_state_change() {
        let draws = [plain(1, 1, 0), plain(1, 1, 0), plain(1, 2, 0)];
        assert_eq!(
            decide_indirect_batch(&draws, &config(2, 8)),
            IndirectDecision::Serial(SerialReason::CpuStateChange { at: 2 })
        );
    }

    #[test]
    fn decision_batches_uniform_run() {
        let draws = [plain(5, 7, 128); 4];
        let IndirectDecision::Batch(batch) = decide_indirect_batch(&draws, &config(4, 8)) else {
            panic!("uniform run should batch");
        };
        assert_eq!(batch.draws, 4);
        assert_eq!(batch.commands.len(), 4);
        assert_eq!(batch.descriptor.max_commands, 4);
        assert_eq!(batch.descriptor.command_types, IndirectCommandTypes::DRAW);
        assert!(batch.descriptor.inherit_pipeline_state);
        assert!(batch.descriptor.inherit_buffers);
        assert_eq!(
            batch.commands[0],
            IndirectCommand::Draw {
                vertex_start: 0,
                vertex_count: 3,
                instance_count: 1,
                base_instance: 0,
            }
        );
        assert!(
            batch
                .commands
                .iter()
                .all(|command| !command.is_state_change())
        );
    }

    #[test]
    fn decision_declares_both_types_for_mixed_run() {
        let draws = [
            plain(5, 7, 0),
            indexed(5, 7, 0),
            plain(5, 7, 0),
            indexed(5, 7, 0),
        ];
        let IndirectDecision::Batch(batch) = decide_indirect_batch(&draws, &config(2, 8)) else {
            panic!("mixed draw families should batch when both are declared");
        };
        assert_eq!(
            batch.descriptor.command_types,
            IndirectCommandTypes::ALL_RENDER
        );
        assert_eq!(batch.commands.len(), 4);
        assert_eq!(
            batch.commands[1],
            IndirectCommand::DrawIndexed {
                index_count: 6,
                index_type: IndexType::UInt32,
                index_buffer: 9,
                index_buffer_offset: 0,
                instance_count: 1,
                base_vertex: 0,
                base_instance: 0,
            }
        );
    }
}
