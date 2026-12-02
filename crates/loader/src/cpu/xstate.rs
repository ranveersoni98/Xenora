// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic long-mode x87/MMX, SSE and AVX extended-state layout.
//!
//! Based on Intel SDM Vol. 1, sections 8.1, 9.6, 13.4–13.8, Vol. 2A,
//! FXSAVE, FXRSTOR and FINIT/FNINIT, and Vol. 3A, table 14-2 (2024 edition).
//! No host floating-point operations occur.
//! Only the standard save area for components 0–2 is represented. Control
//! register permissions, memory faults, exception delivery and instruction
//! decoding belong to the caller. This model checks alignment and image
//! validity before changing state; it does not model partial hardware writes.
//! The synthetic policy writes zero to reserved padding within saved x87
//! fields, preserves other unused area bytes, and models legacy selectors as
//! supported. Intel SDM Vol. 1, section 8.1.8 specifies that restoration from
//! a 64-bit pointer image clears the absent selectors.
//! XINUSE uses the conservative always-in-use implementation allowed by
//! SDM Vol. 1, sections 13.6 and 13.8.3. Every selected component is saved
//! and reported in XSTATE_BV, including when its bytes are in initial state.

use super::{Mxcsr, X87State};

mod guest_memory;

const X87: u64 = 1;
const SSE: u64 = 2;
const AVX: u64 = 4;
const SUPPORTED: u64 = X87 | SSE | AVX;
const TOP_MASK: u16 = 7 << 11;
const FOP_MASK: u16 = 0x07ff;
const XMM_OFFSET: usize = 160;
const HEADER_OFFSET: usize = 512;
const YMM_HIGH_OFFSET: usize = 576;

/// Pointer width in a save image from a 64-bit-mode instruction.
/// Both layouts contain all 16 XMM registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerFormat {
    Legacy32,
    Pointer64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XstateError {
    Misaligned,
    InvalidXcr0,
    InvalidMxcsr,
    InvalidHeader,
    InvalidRegister,
}

/// Extended state represented using little-endian 80-bit register payloads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtendedState {
    pub x87: X87State,
    /// Physical register order R0–R7 (also the MM0–MM7 register file).
    pub st: [[u8; 10]; 8],
    pub fip: u64,
    pub fdp: u64,
    pub fop: u16,
    pub fcs: u16,
    pub fds: u16,
    pub xmm: [u128; 16],
    pub ymm_high: [u128; 16],
    pub mxcsr: Mxcsr,
}

impl ExtendedState {
    /// FNINIT resets the x87 environment and empties the stack. The register
    /// payloads themselves are retained (unlike XRSTOR's initial state).
    pub fn fninit(&mut self) {
        self.x87 = X87State::INIT;
        self.fip = 0;
        self.fdp = 0;
        self.fop = 0;
        self.fcs = 0;
        self.fds = 0;
    }

    /// EMMS marks the x87 register stack empty and resets TOP. This model
    /// follows Intel Vol. 3A, table 14-2 and AMD APM Vol. 1, section 5.5
    /// for TOP, where other Intel descriptions differ or omit the effect.
    pub fn emms(&mut self) {
        self.x87.tag = 0xffff;
        self.x87.status &= !TOP_MASK;
    }

    /// Applies the common tag and TOP effects of an MMX instruction other
    /// than EMMS, including instructions that only read MMX registers.
    pub fn enter_mmx(&mut self) {
        self.x87.tag = 0;
        self.x87.status &= !TOP_MASK;
    }

    /// Reads the aliased MMX payload, without instruction side effects.
    /// A source-only MMX instruction must separately call `enter_mmx`.
    pub fn mmx_read(&self, index: usize) -> Result<u64, XstateError> {
        let register = self.st.get(index).ok_or(XstateError::InvalidRegister)?;
        Ok(read_u64(register, 0))
    }

    /// Writes an MMX destination and applies the MMX tag and TOP effects.
    pub fn mmx_write(&mut self, index: usize, value: u64) -> Result<(), XstateError> {
        let register = self.st.get_mut(index).ok_or(XstateError::InvalidRegister)?;
        register[..8].copy_from_slice(&value.to_le_bytes());
        register[8..].fill(0xff);
        self.enter_mmx();
        Ok(())
    }

    pub fn fxsave(
        &self,
        address: u64,
        area: &mut [u8; 512],
        format: PointerFormat,
    ) -> Result<(), XstateError> {
        check_alignment(address, 16)?;
        self.save_x87(area, format);
        self.save_mxcsr(area);
        save_vectors(area, XMM_OFFSET, &self.xmm);
        Ok(())
    }

    pub fn fxrstor(
        &mut self,
        address: u64,
        area: &[u8; 512],
        format: PointerFormat,
    ) -> Result<(), XstateError> {
        check_alignment(address, 16)?;
        let mxcsr = load_mxcsr(area)?;
        self.load_x87(area, format);
        self.mxcsr = mxcsr;
        self.xmm = load_vectors(area, XMM_OFFSET);
        Ok(())
    }

    pub fn xsave(
        &self,
        address: u64,
        area: &mut [u8; 832],
        format: PointerFormat,
        xcr0: u64,
        requested: u64,
    ) -> Result<(), XstateError> {
        check_alignment(address, 64)?;
        let selected = selected_features(xcr0, requested)?;
        if selected & X87 != 0 {
            self.save_x87(area, format);
        }
        if selected & (SSE | AVX) != 0 {
            self.save_mxcsr(area);
        }
        if selected & SSE != 0 {
            save_vectors(area, XMM_OFFSET, &self.xmm);
        }
        if selected & AVX != 0 {
            save_vectors(area, YMM_HIGH_OFFSET, &self.ymm_high);
        }

        // Conservative XINUSE is always one for supported components. This
        // avoids false zero bits after XRSTOR of present but initial-valued
        // registers. Unrequested header bits are preserved.
        let old = read_u64(area, HEADER_OFFSET);
        let present = old | selected;
        area[HEADER_OFFSET..HEADER_OFFSET + 8].copy_from_slice(&present.to_le_bytes());
        Ok(())
    }

    pub fn xrstor(
        &mut self,
        address: u64,
        area: &[u8; 832],
        format: PointerFormat,
        xcr0: u64,
        requested: u64,
    ) -> Result<(), XstateError> {
        check_alignment(address, 64)?;
        let selected = selected_features(xcr0, requested)?;
        let present = validate_standard_header(area, xcr0)?;

        // Standard XRSTOR restores MXCSR regardless of XSTATE_BV when SSE
        // or AVX is requested, including when XMM/YMM registers initialize.
        if selected & (SSE | AVX) != 0 {
            self.mxcsr = load_mxcsr(area)?;
        }
        if selected & X87 != 0 {
            if present & X87 == 0 {
                self.fninit();
                self.st = [[0; 10]; 8];
            } else {
                self.load_x87(area, format);
            }
        }
        if selected & SSE != 0 {
            self.xmm = if present & SSE == 0 {
                [0; 16]
            } else {
                load_vectors(area, XMM_OFFSET)
            };
        }
        if selected & AVX != 0 {
            self.ymm_high = if present & AVX == 0 {
                [0; 16]
            } else {
                load_vectors(area, YMM_HIGH_OFFSET)
            };
        }
        Ok(())
    }

    fn save_x87(&self, area: &mut [u8], format: PointerFormat) {
        area[0..24].fill(0);
        area[0..2].copy_from_slice(&self.x87.control.to_le_bytes());
        area[2..4].copy_from_slice(&self.x87.status.to_le_bytes());
        for physical in 0..8 {
            if (self.x87.tag >> (2 * physical)) & 3 != 3 {
                area[4] |= 1 << physical;
            }
        }
        area[6..8].copy_from_slice(&(self.fop & FOP_MASK).to_le_bytes());
        match format {
            PointerFormat::Legacy32 => {
                area[8..12].copy_from_slice(&(self.fip as u32).to_le_bytes());
                area[12..14].copy_from_slice(&self.fcs.to_le_bytes());
                area[16..20].copy_from_slice(&(self.fdp as u32).to_le_bytes());
                area[20..22].copy_from_slice(&self.fds.to_le_bytes());
            }
            PointerFormat::Pointer64 => {
                area[8..16].copy_from_slice(&self.fip.to_le_bytes());
                area[16..24].copy_from_slice(&self.fdp.to_le_bytes());
            }
        }

        // FTW bits use physical order, but the payload slots use ST(i) order.
        let top = stack_top(self.x87.status);
        for logical in 0..8 {
            let slot = 32 + logical * 16;
            area[slot..slot + 10].copy_from_slice(&self.st[(top + logical) % 8]);
            area[slot + 10..slot + 16].fill(0);
        }
    }

    fn load_x87(&mut self, area: &[u8], format: PointerFormat) {
        self.x87.control = read_u16(area, 0);
        self.x87.status = read_u16(area, 2);
        self.fop = read_u16(area, 6) & FOP_MASK;
        match format {
            PointerFormat::Legacy32 => {
                self.fip = u64::from(read_u32(area, 8));
                self.fcs = read_u16(area, 12);
                self.fdp = u64::from(read_u32(area, 16));
                self.fds = read_u16(area, 20);
            }
            PointerFormat::Pointer64 => {
                self.fip = read_u64(area, 8);
                self.fdp = read_u64(area, 16);
                self.fcs = 0;
                self.fds = 0;
            }
        }
        self.x87.tag = 0;
        let top = stack_top(self.x87.status);
        for logical in 0..8 {
            let physical = (top + logical) % 8;
            let slot = 32 + logical * 16;
            self.st[physical].copy_from_slice(&area[slot..slot + 10]);
            let tag = if area[4] & (1 << physical) == 0 {
                3
            } else {
                classify_x87(&self.st[physical])
            };
            self.x87.tag |= tag << (physical * 2);
        }
    }

    fn save_mxcsr(&self, area: &mut [u8]) {
        area[24..28].copy_from_slice(&self.mxcsr.0.to_le_bytes());
        area[28..32].copy_from_slice(&Mxcsr::WRITABLE.to_le_bytes());
    }
}

fn check_alignment(address: u64, alignment: u64) -> Result<(), XstateError> {
    if address & (alignment - 1) != 0 {
        return Err(XstateError::Misaligned);
    }
    Ok(())
}

fn selected_features(xcr0: u64, requested: u64) -> Result<u64, XstateError> {
    if xcr0 & !SUPPORTED != 0 || xcr0 & X87 == 0 || (xcr0 & AVX != 0 && xcr0 & SSE == 0) {
        return Err(XstateError::InvalidXcr0);
    }
    Ok(xcr0 & requested)
}

fn validate_standard_header(area: &[u8], xcr0: u64) -> Result<u64, XstateError> {
    let present = read_u64(area, HEADER_OFFSET);
    // Standard XRSTOR requires XCOMP_BV and the following eight bytes
    // to be zero. Later reserved header bytes are left uninterpreted.
    if present & !xcr0 != 0 || area[520..536].iter().any(|&byte| byte != 0) {
        return Err(XstateError::InvalidHeader);
    }
    Ok(present)
}

fn stack_top(status: u16) -> usize {
    usize::from((status & TOP_MASK) >> 11)
}

/// Full two-bit tag reconstructed from the 80-bit extended-precision value.
fn classify_x87(register: &[u8; 10]) -> u16 {
    let exponent = read_u16(register, 8) & 0x7fff;
    let significand = read_u64(register, 0);
    match exponent {
        0 if significand == 0 => 1,       // either signed zero
        0 | 0x7fff => 2,                  // denormals, infinities, NaNs and pseudo encodings
        _ if significand >> 63 == 0 => 2, // unnormal encoding
        _ => 0,                           // normalized finite value
    }
}

fn load_mxcsr(area: &[u8]) -> Result<Mxcsr, XstateError> {
    let value = read_u32(area, 24);
    if value & !Mxcsr::WRITABLE != 0 {
        return Err(XstateError::InvalidMxcsr);
    }
    Ok(Mxcsr(value))
}

fn save_vectors(area: &mut [u8], offset: usize, registers: &[u128; 16]) {
    for (index, register) in registers.iter().enumerate() {
        let slot = offset + 16 * index;
        area[slot..slot + 16].copy_from_slice(&register.to_le_bytes());
    }
}

fn load_vectors(area: &[u8], offset: usize) -> [u128; 16] {
    std::array::from_fn(|index| {
        let slot = offset + 16 * index;
        u128::from_le_bytes(area[slot..slot + 16].try_into().expect("128-bit slot"))
    })
}

fn read_u16(area: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(area[offset..offset + 2].try_into().expect("16-bit field"))
}

fn read_u32(area: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(area[offset..offset + 4].try_into().expect("32-bit field"))
}

fn read_u64(area: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(area[offset..offset + 8].try_into().expect("64-bit field"))
}
