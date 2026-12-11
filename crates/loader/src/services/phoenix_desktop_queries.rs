// SPDX-License-Identifier: GPL-3.0-or-later
//! Device-family query for Xenora's explicitly synthetic desktop profile.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
fn wide(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}
pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_with_status(
        "ntdll.dll",
        "RtlConvertDeviceFamilyInfoToString",
        ServiceStatus::Partial,
        |a, _, m| {
            // NTSTATUS; the two lengths are byte capacities, including NUL.
            // This desktop model is not an Xbox device identity provider.
            let family = wide("Windows.Desktop");
            let form = wide("Unknown");
            if a.rcx == 0
                || a.rdx == 0
                || m.validate_access(a.rcx, 4, "write").is_err()
                || m.validate_access(a.rdx, 4, "write").is_err()
            {
                return Ok(0xc0000005);
            }
            let fc = m.read_u32(a.rcx).map_err(ExitReason::MemoryFault)? as usize;
            let dc = m.read_u32(a.rdx).map_err(ExitReason::MemoryFault)? as usize;
            if fc < family.len() || dc < form.len() {
                m.write_u32(a.rcx, family.len() as u32)
                    .map_err(ExitReason::MemoryFault)?;
                m.write_u32(a.rdx, form.len() as u32)
                    .map_err(ExitReason::MemoryFault)?;
                return Ok(0xc0000023);
            }
            if a.r8 == 0
                || a.r9 == 0
                || m.validate_access(a.r8, family.len(), "write").is_err()
                || m.validate_access(a.r9, form.len(), "write").is_err()
            {
                return Ok(0xc0000005);
            }
            m.write_bytes(a.r8, &family)
                .map_err(ExitReason::MemoryFault)?;
            m.write_bytes(a.r9, &form)
                .map_err(ExitReason::MemoryFault)?;
            Ok(0)
        },
    );
}
