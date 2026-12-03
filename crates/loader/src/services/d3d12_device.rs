// SPDX-License-Identifier: GPL-3.0-or-later
//! Public D3D12 device admission boundary.
//!
//! Xenora cannot advertise a D3D feature level until the full guest device
//! interface, shader ingestion, and capability checks exist. A bound import
//! returns a deliberate failure instead of an inert success object.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;

const DLL: &str = "d3d12.dll";
const E_INVALIDARG: u64 = 0x8007_0057;
const E_NOINTERFACE: u64 = 0x8000_4002;
const DXGI_ERROR_UNSUPPORTED: u64 = 0x887a_0004;
// IID_ID3D12Device, from the public DirectX headers, in Win64 GUID layout.
const IID_DEVICE: [u8; 16] = [
    0xf1, 0x19, 0x98, 0x18, 0xb6, 0x1d, 0x57, 0x4b, 0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7,
];

fn create_device(
    adapter: u64,
    feature_level: u32,
    iid_address: u64,
    output: u64,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    if iid_address == 0 {
        return Ok(E_INVALIDARG);
    }
    let mut iid = [0; 16];
    memory
        .read_bytes(iid_address, &mut iid)
        .map_err(ExitReason::MemoryFault)?;
    if output != 0 {
        memory
            .check_write(output, 8)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u64(output, 0)
            .map_err(ExitReason::MemoryFault)?;
    }
    if feature_level == 0 {
        return Ok(E_INVALIDARG);
    }
    if iid != IID_DEVICE {
        return Ok(E_NOINTERFACE);
    }
    if adapter != 0 {
        return Ok(DXGI_ERROR_UNSUPPORTED);
    }
    Ok(DXGI_ERROR_UNSUPPORTED)
}

pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_with_status(
        DLL,
        "D3D12CreateDevice",
        ServiceStatus::Partial,
        |args, _, memory| create_device(args.rcx, args.rdx as u32, args.r8, args.r9, memory),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn public_device_probe_does_not_advertise_unimplemented_feature_level() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x10000, &IID_DEVICE).unwrap();
        memory.write_u64(0x10020, u64::MAX).unwrap();
        assert_eq!(
            create_device(0, 0xb000, 0x10000, 0x10020, &mut memory).unwrap(),
            DXGI_ERROR_UNSUPPORTED
        );
        assert_eq!(memory.read_u64(0x10020).unwrap(), 0);
        assert_eq!(
            create_device(1, 0xb000, 0x10000, 0x10020, &mut memory).unwrap(),
            DXGI_ERROR_UNSUPPORTED
        );
        memory.write_bytes(0x10000, &[0; 16]).unwrap();
        assert_eq!(
            create_device(0, 0xb000, 0x10000, 0x10020, &mut memory).unwrap(),
            E_NOINTERFACE
        );
    }
}
