// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Arguments, mesh_ring_bytes};
use crate::compute::{MetalError, NativeCompute};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLComputeCommandEncoder,
    MTLComputePipelineState, MTLDevice, MTLResource, MTLResourceOptions, MTLSize,
};
use std::ptr::NonNull;

type Buffer = ProtocolObject<dyn MTLBuffer>;

fn error(detail: &'static str) -> MetalError {
    MetalError::new("clamp_batch", detail)
}

/// Encode before the consuming render/compute pass, on a retaining command
/// buffer with tracked resources. Keep one session across all its batches.
/// A mesh ring belongs to this command buffer only, so its cursor never
/// wraps into outstanding GPU work.
pub struct IndirectSession<'a> {
    compute: &'a NativeCompute,
    command: &'a ProtocolObject<dyn MTLCommandBuffer>,
    state: Retained<Buffer>,
    ring: Option<Retained<Buffer>>,
    first: bool,
}

impl<'a> IndirectSession<'a> {
    pub fn new(
        compute: &'a NativeCompute,
        command: &'a ProtocolObject<dyn MTLCommandBuffer>,
    ) -> Result<Self, MetalError> {
        if !command.retainedReferences() || !std::ptr::eq(&*command.device(), compute.device()) {
            return Err(error(
                "expected a retaining command buffer on the compute device",
            ));
        }
        let state = compute
            .device()
            .newBufferWithLength_options(128, MTLResourceOptions::StorageModePrivate)
            .ok_or_else(|| error("budget allocation failed"))?;
        Ok(Self {
            compute,
            command,
            state,
            ring: None,
            first: true,
        })
    }

    pub fn allocate_mesh_ring(&mut self, physical_memory: u64) -> Result<&Buffer, MetalError> {
        if self.ring.is_none() {
            self.ring = self.compute.device().newBufferWithLength_options(
                mesh_ring_bytes(physical_memory),
                MTLResourceOptions::StorageModePrivate,
            );
        }
        self.ring
            .as_deref()
            .ok_or_else(|| error("mesh ring allocation failed"))
    }

    /// Two u32 counters at byte offset 64: changed records and mesh ring
    /// capacity failures. Read by blit after the last successful encode.
    pub fn statistics_buffer(&self) -> Option<&Buffer> {
        (!self.first).then_some(&self.state)
    }

    /// Returns private, tracked argument storage. Mesh pull records contain
    /// compute group counts at byte 0, draw arguments at 16, and the byte
    /// offset into the ring at 32. The caller encodes the vertex producer.
    pub fn encode(
        &mut self,
        input: &Buffer,
        args: Arguments,
        count: usize,
    ) -> Result<Retained<Buffer>, MetalError> {
        let (required, bytes, kind, limit) = args
            .layout(count)
            .ok_or_else(|| error("invalid argument layout"))?;
        if input.length() < required
            || !std::ptr::eq(&*input.device(), self.compute.device())
            || std::ptr::eq(input, &*self.state)
        {
            return Err(error("invalid argument buffer"));
        }
        let capacity = self.ring.as_ref().map_or(0, |ring| ring.length() as u32);
        if matches!(args, Arguments::MeshPull { .. }) && capacity == 0 {
            return Err(error("mesh pull requires an allocated ring"));
        }
        let (pipeline, _, _) = self
            .compute
            .prepare_compute_pipeline(include_str!("clamp.metal"), "clamp_batch")?;
        let width = if matches!(args, Arguments::ActivePrefix) {
            pipeline.threadExecutionWidth()
        } else {
            1
        };
        if width == 0 || width > pipeline.maxTotalThreadsPerThreadgroup() {
            return Err(error("unsupported SIMD width"));
        }
        let output = self
            .compute
            .device()
            .newBufferWithLength_options(bytes, MTLResourceOptions::StorageModePrivate)
            .ok_or_else(|| error("argument allocation failed"))?;
        let encoder = self
            .command
            .computeCommandEncoder()
            .ok_or_else(|| error("compute encoder unavailable"))?;
        encoder.setComputePipelineState(&pipeline);
        let params = [count as u32, kind, limit, capacity, u32::from(self.first)];
        // SAFETY: layout checks cover every kernel read/write. Parameters
        // are copied immediately and the command retains all three buffers.
        unsafe {
            encoder.setBuffer_offset_atIndex(Some(input), 0, 0);
            encoder.setBuffer_offset_atIndex(Some(&output), 0, 1);
            encoder.setBuffer_offset_atIndex(Some(&self.state), 0, 2);
            encoder.setBytes_length_atIndex(NonNull::from(&params).cast(), size_of_val(&params), 3);
        }
        let size = MTLSize {
            width,
            height: 1,
            depth: 1,
        };
        encoder.dispatchThreads_threadsPerThreadgroup(size, size);
        encoder.endEncoding();
        self.first = false;
        Ok(output)
    }
}
