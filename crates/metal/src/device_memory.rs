// SPDX-License-Identifier: GPL-3.0-or-later

//! Native device capabilities and allocation readings for diagnostics.

use objc2_metal::{MTLArgumentBuffersTier, MTLDevice, MTLGPUFamily};

use crate::NativeCompute;

/// Separate device readings. Allocated bytes may also appear in process memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetalDeviceMemory {
    pub allocated_bytes: u64,
    pub recommended_working_set_bytes: u64,
    pub max_buffer_length_bytes: u64,
    pub unified_memory: bool,
    /// Highest Apple family the current bindings can query on this device.
    pub highest_known_apple_family: Option<u16>,
    pub metal4_family_supported: bool,
    pub argument_buffer_tier: Option<u8>,
    pub bc_texture_compression_supported: bool,
    /// Maximum threads along the x, y and z axes, respectively.
    pub max_threads_per_threadgroup: [u64; 3],
    pub max_threadgroup_memory_bytes: u64,
}

impl NativeCompute {
    /// Read the actual device owned by this backend. The working set is an
    /// advisory recommendation. No resource allocations or waits occur here.
    pub fn device_memory_snapshot(&self) -> MetalDeviceMemory {
        let device = self.device();
        let families = [
            (10, MTLGPUFamily::Apple10),
            (9, MTLGPUFamily::Apple9),
            (8, MTLGPUFamily::Apple8),
            (7, MTLGPUFamily::Apple7),
            (6, MTLGPUFamily::Apple6),
            (5, MTLGPUFamily::Apple5),
            (4, MTLGPUFamily::Apple4),
            (3, MTLGPUFamily::Apple3),
            (2, MTLGPUFamily::Apple2),
            (1, MTLGPUFamily::Apple1),
        ];
        let max_threads = device.maxThreadsPerThreadgroup();
        MetalDeviceMemory {
            allocated_bytes: device.currentAllocatedSize() as u64,
            recommended_working_set_bytes: device.recommendedMaxWorkingSetSize(),
            max_buffer_length_bytes: device.maxBufferLength() as u64,
            unified_memory: device.hasUnifiedMemory(),
            highest_known_apple_family: families
                .iter()
                .find_map(|&(number, family)| device.supportsFamily(family).then_some(number)),
            metal4_family_supported: device.supportsFamily(MTLGPUFamily::Metal4),
            argument_buffer_tier: match device.argumentBuffersSupport() {
                MTLArgumentBuffersTier::Tier1 => Some(1),
                MTLArgumentBuffersTier::Tier2 => Some(2),
                _ => None,
            },
            bc_texture_compression_supported: device.supportsBCTextureCompression(),
            max_threads_per_threadgroup: [
                max_threads.width as u64,
                max_threads.height as u64,
                max_threads.depth as u64,
            ],
            max_threadgroup_memory_bytes: device.maxThreadgroupMemoryLength() as u64,
        }
    }
}
