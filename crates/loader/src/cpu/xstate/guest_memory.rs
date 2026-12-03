// SPDX-License-Identifier: GPL-3.0-or-later

//! Checked guest memory transfers for the existing extended-state codec.
//!
//! The synthetic access policy touches the modeled legacy fields, the
//! standard XRSTOR header and only the payloads it restores. Intel SDM
//! Vol. 1, sections 13.4.1, 13.8.1 and 13.13 allow a processor to access
//! more bytes of a selected component, including one it initializes. No
//! hardware fault-precedence or partial-effect guarantee is assumed here.

use super::{
    AVX, ExtendedState, HEADER_OFFSET, PointerFormat, SSE, X87, XMM_OFFSET, YMM_HIGH_OFFSET,
    check_alignment, selected_features, validate_standard_header,
};
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError};
use crate::x86_exec::is_canonical;

const LEGACY_MODELED_END: usize = XMM_OFFSET + 16 * 16;
const STANDARD_HEADER_END: usize = HEADER_OFFSET + 24;
const AVX_END: usize = YMM_HIGH_OFFSET + 16 * 16;

impl ExtendedState {
    /// Write the modeled FXSAVE fields without reading the destination.
    /// The trailing reserved and software-owned bytes are untouched.
    /// Instruction availability is checked by the eventual dispatcher.
    pub fn fxsave_guest(
        &self,
        memory: &mut GuestMemory,
        address: u64,
        format: PointerFormat,
    ) -> Result<(), ExitReason> {
        check_base(address, 16)?;
        let mut image = [0; 512];
        self.fxsave(address, &mut image, format)
            .map_err(|_| ExitReason::GeneralProtection)?;
        let bytes = &image[..LEGACY_MODELED_END];
        let start = checked_span(address, 0, bytes.len())?;
        memory
            .write_bytes(start, bytes)
            .map_err(ExitReason::MemoryFault)
    }

    /// Read only the modeled legacy fields and restore the state after a
    /// successful access and MXCSR validation. YMM upper halves stay intact.
    pub fn fxrstor_guest(
        &mut self,
        memory: &GuestMemory,
        address: u64,
        format: PointerFormat,
    ) -> Result<(), ExitReason> {
        check_base(address, 16)?;
        let mut image = [0; 512];
        read_span(memory, address, 0, &mut image[..LEGACY_MODELED_END])?;
        self.fxrstor(address, &image, format)
            .map_err(|_| ExitReason::GeneralProtection)
    }

    /// Restore the standard extended-state image using its requested mask.
    /// Validate the header even if no component is selected. Missing selected
    /// components initialize without reading their payload, under the local
    /// minimal-access policy. MXCSR is read whenever SSE or AVX is selected.
    pub fn xrstor_guest(
        &mut self,
        memory: &GuestMemory,
        address: u64,
        format: PointerFormat,
        xcr0: u64,
        requested: u64,
    ) -> Result<(), ExitReason> {
        check_base(address, 64)?;
        let selected =
            selected_features(xcr0, requested).map_err(|_| ExitReason::GeneralProtection)?;
        let mut image = [0; AVX_END];
        read_span(
            memory,
            address,
            HEADER_OFFSET,
            &mut image[HEADER_OFFSET..STANDARD_HEADER_END],
        )?;
        let present =
            validate_standard_header(&image, xcr0).map_err(|_| ExitReason::GeneralProtection)?;
        let restore = selected & present;
        if restore & X87 != 0 {
            read_span(memory, address, 0, &mut image[..24])?;
            read_span(memory, address, 32, &mut image[32..XMM_OFFSET])?;
        }
        if selected & (SSE | AVX) != 0 {
            read_span(memory, address, 24, &mut image[24..28])?;
        }
        if restore & SSE != 0 {
            read_span(
                memory,
                address,
                XMM_OFFSET,
                &mut image[XMM_OFFSET..LEGACY_MODELED_END],
            )?;
        }
        if restore & AVX != 0 {
            read_span(
                memory,
                address,
                YMM_HIGH_OFFSET,
                &mut image[YMM_HIGH_OFFSET..AVX_END],
            )?;
        }
        self.xrstor(address, &image, format, xcr0, requested)
            .map_err(|_| ExitReason::GeneralProtection)
    }
}

fn check_base(address: u64, alignment: u64) -> Result<(), ExitReason> {
    if !is_canonical(address) {
        return Err(ExitReason::GeneralProtection);
    }
    check_alignment(address, alignment).map_err(|_| ExitReason::GeneralProtection)
}

/// Check the full range rather than reducing its length to the scalar
/// instruction-width limit. Arithmetic overflow uses GuestMemory's fault
/// taxonomy, just as other checked guest transfers do.
fn checked_span(address: u64, offset: usize, len: usize) -> Result<u64, ExitReason> {
    let start = address
        .checked_add(offset as u64)
        .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
    if !is_canonical(start)
        || start
            .checked_add(len.saturating_sub(1) as u64)
            .is_some_and(|end| !is_canonical(end))
    {
        return Err(ExitReason::GeneralProtection);
    }
    Ok(start)
}

fn read_span(
    memory: &GuestMemory,
    address: u64,
    offset: usize,
    bytes: &mut [u8],
) -> Result<(), ExitReason> {
    let start = checked_span(address, offset, bytes.len())?;
    memory
        .read_bytes(start, bytes)
        .map_err(ExitReason::MemoryFault)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::Mxcsr;

    #[test]
    fn legacy_transfer_crosses_demand_backed_guest_pages() {
        let mut memory = GuestMemory::new();
        memory.wave48_configure_gpu_va(4).unwrap();
        let base = memory.wave49_commit_gpu_va(0x1_0000).unwrap();
        let address = base + 4096 - 256;
        let mut source = ExtendedState {
            mxcsr: Mxcsr(0x3f80),
            ..ExtendedState::default()
        };
        source.xmm[15] = 0xfedc_ba98_7654_3210_0123_4567_89ab_cdef;
        memory
            .write_u64(address + 464, 0x1122_3344_5566_7788)
            .unwrap();
        source
            .fxsave_guest(&mut memory, address, PointerFormat::Pointer64)
            .unwrap();
        assert_eq!(
            memory.read_u64(address + 24).unwrap(),
            0x0000_ffff_0000_3f80
        );
        assert_eq!(
            memory.read_u64(address + 400).unwrap(),
            0x0123_4567_89ab_cdef
        );
        assert_eq!(
            memory.read_u64(address + 408).unwrap(),
            0xfedc_ba98_7654_3210
        );
        assert_eq!(
            memory.read_u64(address + 464).unwrap(),
            0x1122_3344_5566_7788
        );
        let mut restored = ExtendedState::default();
        restored
            .fxrstor_guest(&memory, address, PointerFormat::Pointer64)
            .unwrap();
        assert_eq!(restored, source);
    }
}
