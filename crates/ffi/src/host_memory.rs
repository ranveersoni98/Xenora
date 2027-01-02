// SPDX-License-Identifier: GPL-3.0-or-later

//! Host-memory counters for the Swift telemetry panel.
//!
//! The values come from the loader's existing `TASK_VM_INFO` capture. A
//! counter the running kernel did not report is zero with its bit in
//! [`HostMemory::available`] clear; a genuine zero keeps its bit set.

use xenora_loader::HostMemorySnapshot;

/// `resident_bytes` was reported.
pub const XENORA_HOST_MEMORY_RESIDENT: u64 = 1 << 0;
/// `physical_footprint_bytes` was reported.
pub const XENORA_HOST_MEMORY_PHYSICAL_FOOTPRINT: u64 = 1 << 1;
/// `compressed_bytes` was reported.
pub const XENORA_HOST_MEMORY_COMPRESSED: u64 = 1 << 2;
/// `purgeable_volatile_resident_bytes` was reported.
pub const XENORA_HOST_MEMORY_PURGEABLE_VOLATILE: u64 = 1 << 3;
/// `peak_footprint_bytes` was reported.
pub const XENORA_HOST_MEMORY_PEAK_FOOTPRINT: u64 = 1 << 4;

/// Native process memory counters. `available` is a bitmask of
/// `XENORA_HOST_MEMORY_*`; a clear bit means the matching field is zero
/// because the host did not report it, not because it was measured as zero.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostMemory {
    pub available: u64,
    pub resident_bytes: u64,
    pub physical_footprint_bytes: u64,
    pub compressed_bytes: u64,
    pub purgeable_volatile_resident_bytes: u64,
    pub peak_footprint_bytes: u64,
}

impl HostMemory {
    fn from_snapshot(snapshot: &HostMemorySnapshot) -> Self {
        let mut memory = Self::default();
        record(
            &mut memory.available,
            &mut memory.resident_bytes,
            XENORA_HOST_MEMORY_RESIDENT,
            snapshot.resident_bytes,
        );
        record(
            &mut memory.available,
            &mut memory.physical_footprint_bytes,
            XENORA_HOST_MEMORY_PHYSICAL_FOOTPRINT,
            snapshot.physical_footprint_bytes,
        );
        record(
            &mut memory.available,
            &mut memory.compressed_bytes,
            XENORA_HOST_MEMORY_COMPRESSED,
            snapshot.compressed_bytes,
        );
        record(
            &mut memory.available,
            &mut memory.purgeable_volatile_resident_bytes,
            XENORA_HOST_MEMORY_PURGEABLE_VOLATILE,
            snapshot.purgeable_volatile_resident_bytes,
        );
        record(
            &mut memory.available,
            &mut memory.peak_footprint_bytes,
            XENORA_HOST_MEMORY_PEAK_FOOTPRINT,
            snapshot.ledger_phys_footprint_peak_bytes,
        );
        memory
    }
}

fn record(available: &mut u64, field: &mut u64, bit: u64, value: Option<u64>) {
    if let Some(value) = value {
        *field = value;
        *available |= bit;
    }
}

/// Fill `out` with this process's host-memory counters.
///
/// # Safety
/// `out` must be null or valid for one [`HostMemory`] write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xenora_host_memory_query(out: *mut HostMemory) -> i32 {
    crate::guarded(|| {
        if out.is_null() {
            return crate::XENORA_INVALID_ARGUMENT;
        }
        let memory = HostMemory::from_snapshot(&HostMemorySnapshot::capture());
        // SAFETY: non-null, and the caller guarantees one writable HostMemory.
        unsafe { out.write(memory) };
        crate::XENORA_OK
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn availability_bits_match_the_snapshot() {
        let snapshot = HostMemorySnapshot {
            resident_bytes: Some(10),
            physical_footprint_bytes: None,
            compressed_bytes: Some(0),
            purgeable_volatile_resident_bytes: Some(30),
            ledger_phys_footprint_peak_bytes: Some(40),
            ..HostMemorySnapshot::default()
        };
        let memory = HostMemory::from_snapshot(&snapshot);

        assert_eq!(
            memory.available,
            XENORA_HOST_MEMORY_RESIDENT
                | XENORA_HOST_MEMORY_COMPRESSED
                | XENORA_HOST_MEMORY_PURGEABLE_VOLATILE
                | XENORA_HOST_MEMORY_PEAK_FOOTPRINT
        );
        assert_eq!(memory.resident_bytes, 10);
        // Unavailable is zero with the bit clear, and a measured zero keeps its bit.
        assert_eq!(memory.physical_footprint_bytes, 0);
        assert_eq!(memory.compressed_bytes, 0);
        assert_eq!(memory.purgeable_volatile_resident_bytes, 30);
        assert_eq!(memory.peak_footprint_bytes, 40);
    }

    #[test]
    fn layout_matches_the_c_header() {
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<HostMemory>(), 6 * size_of::<u64>());
        assert_eq!(offset_of!(HostMemory, available), 0);
        assert_eq!(offset_of!(HostMemory, resident_bytes), 8);
        assert_eq!(offset_of!(HostMemory, physical_footprint_bytes), 16);
        assert_eq!(offset_of!(HostMemory, compressed_bytes), 24);
        assert_eq!(
            offset_of!(HostMemory, purgeable_volatile_resident_bytes),
            32
        );
        assert_eq!(offset_of!(HostMemory, peak_footprint_bytes), 40);
    }

    #[test]
    fn null_out_is_invalid_argument() {
        // SAFETY: a null pointer is explicitly accepted by the contract.
        let status = unsafe { xenora_host_memory_query(std::ptr::null_mut()) };
        assert_eq!(status, crate::XENORA_INVALID_ARGUMENT);
    }
}
