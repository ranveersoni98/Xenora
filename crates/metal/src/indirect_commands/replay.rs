// SPDX-License-Identifier: GPL-3.0-or-later

//! Runtime `MTLIndirectCommandBuffer` allocation, recording, and replay.
//!
//! Bridges the pure planning types in `crate::indirect_commands` to Apple
//! Metal's `MTLIndirectCommandBuffer` and `MTLIndirectRenderCommand` APIs.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSRange;
use objc2_metal::{
    MTLBuffer, MTLDevice, MTLIndexType, MTLIndirectCommandBuffer,
    MTLIndirectCommandBufferDescriptor, MTLIndirectCommandType, MTLIndirectRenderCommand,
    MTLPrimitiveType, MTLRenderCommandEncoder, MTLResourceOptions,
};

use super::{IcbDescriptorPlan, IndexType, IndirectBatch, IndirectCommand, IndirectCommandTypes};

/// Converts Xenora's [`IndirectCommandTypes`] bitmask into Metal's enum.
fn metal_command_types(types: IndirectCommandTypes) -> MTLIndirectCommandType {
    let mut out = MTLIndirectCommandType::empty();
    if types.contains(IndirectCommandTypes::DRAW) {
        out |= MTLIndirectCommandType::Draw;
    }
    if types.contains(IndirectCommandTypes::DRAW_INDEXED) {
        out |= MTLIndirectCommandType::DrawIndexed;
    }
    out
}

/// Converts Xenora's [`IndexType`] into Metal's [`MTLIndexType`].
const fn metal_index_type(index_type: IndexType) -> MTLIndexType {
    match index_type {
        IndexType::UInt16 => MTLIndexType::UInt16,
        IndexType::UInt32 => MTLIndexType::UInt32,
    }
}

/// Builds an `MTLIndirectCommandBufferDescriptor` from a validated plan.
pub fn build_descriptor(plan: &IcbDescriptorPlan) -> Retained<MTLIndirectCommandBufferDescriptor> {
    let desc = MTLIndirectCommandBufferDescriptor::new();
    desc.setCommandTypes(metal_command_types(plan.command_types));
    desc.setInheritPipelineState(plan.inherit_pipeline_state);
    desc.setInheritBuffers(plan.inherit_buffers);
    desc.setMaxVertexBufferBindCount(plan.max_vertex_buffer_binds as usize);
    desc.setMaxFragmentBufferBindCount(plan.max_fragment_buffer_binds as usize);
    desc
}

/// Allocates a new `MTLIndirectCommandBuffer` for the given plan.
pub fn allocate_icb(
    device: &ProtocolObject<dyn MTLDevice>,
    plan: &IcbDescriptorPlan,
    options: MTLResourceOptions,
) -> Option<Retained<ProtocolObject<dyn MTLIndirectCommandBuffer>>> {
    let desc = build_descriptor(plan);
    // SAFETY: `plan` has been validated by `IcbDescriptorBuilder::build`.
    unsafe {
        device.newIndirectCommandBufferWithDescriptor_maxCommandCount_options(
            &desc,
            plan.max_commands as usize,
            options,
        )
    }
}

/// Records draw commands from `batch` into `icb`, resolving any index buffer
/// IDs through `resolve_index_buffer`.
///
/// Returns the number of commands recorded, or `None` if an index buffer could
/// not be resolved or an unsupported command record was encountered.
pub fn record_batch<'a>(
    icb: &ProtocolObject<dyn MTLIndirectCommandBuffer>,
    batch: &IndirectBatch,
    primitive: MTLPrimitiveType,
    mut resolve_index_buffer: impl FnMut(u64) -> Option<&'a ProtocolObject<dyn MTLBuffer>>,
) -> Option<usize> {
    let count = batch.commands.len();
    if count > batch.descriptor.max_commands as usize {
        return None;
    }
    for (idx, cmd) in batch.commands.iter().enumerate() {
        // SAFETY: `idx < batch.descriptor.max_commands` is checked above.
        let slot: Retained<ProtocolObject<dyn MTLIndirectRenderCommand>> =
            unsafe { icb.indirectRenderCommandAtIndex(idx) };
        match *cmd {
            IndirectCommand::Draw {
                vertex_start,
                vertex_count,
                instance_count,
                base_instance,
            } => unsafe {
                slot.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                    primitive,
                    vertex_start as usize,
                    vertex_count as usize,
                    instance_count as usize,
                    base_instance as usize,
                );
            },
            IndirectCommand::DrawIndexed {
                index_count,
                index_type,
                index_buffer,
                index_buffer_offset,
                instance_count,
                base_vertex,
                base_instance,
            } => {
                let buffer = resolve_index_buffer(index_buffer)?;
                unsafe {
                    slot.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset_instanceCount_baseVertex_baseInstance(
                        primitive,
                        index_count as usize,
                        metal_index_type(index_type),
                        buffer,
                        index_buffer_offset as usize,
                        instance_count as usize,
                        base_vertex as isize,
                        base_instance as usize,
                    );
                }
            }
            _ => return None,
        }
    }
    Some(count)
}

/// Replays `[0, count)` recorded commands from `icb` on `encoder`.
pub fn execute_icb(
    encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    icb: &ProtocolObject<dyn MTLIndirectCommandBuffer>,
    count: usize,
) {
    if count == 0 {
        return;
    }
    // SAFETY: Caller ensures `icb` is resident and contains `count` valid records.
    unsafe {
        encoder.executeCommandsInBuffer_withRange(icb, NSRange::new(0, count));
    }
}
