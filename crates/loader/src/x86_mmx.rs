// SPDX-License-Identifier: GPL-3.0-or-later

//! MMX-register packed integer semantics (Intel SDM Vol. 1, §9.4,
//! Table 9-2 and the SSE–SSSE3 extension sections). Most lane-local
//! operations are the low 64-bit half of the existing SSE semantics.
//! MMX-width packing, horizontal operations, unpacking and byte shuffles
//! adapt the source layout explicitly.
//!
//! The register adapters use the existing physical x87/MMX alias model.
//! Pending exceptions, decoding, guest-memory permission checks and opcode
//! admission remain the responsibility of the eventual instruction caller.

use crate::cpu::xstate::{ExtendedState, XstateError};
use crate::x86_simd::{controlled, packed};
use crate::x86_table::Op;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Direct,
    PairInFirst,
    UnpackLow,
    UnpackHigh,
    ByteShuffle,
}

/// CPU feature family introducing an additional MMX-register operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmxExtension {
    Sse,
    Sse2,
    Ssse3,
}

/// A packed MMX register operation, validated independently of its encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MmxPackedOp {
    op: Op,
    layout: Layout,
}

impl MmxPackedOp {
    /// Admit only the original MMX compute instruction family. In particular,
    /// SSE/SSE2/SSSE3 MMX additions and XMM-only forms do not enter this set.
    pub const fn from_op(op: Op) -> Option<Self> {
        let layout = match op {
            Op::Packsswb | Op::Packssdw | Op::Packuswb => Layout::PairInFirst,
            Op::Punpcklbw | Op::Punpcklwd | Op::Punpckldq => Layout::UnpackLow,
            Op::Punpckhbw | Op::Punpckhwd | Op::Punpckhdq => Layout::UnpackHigh,
            Op::Paddb
            | Op::Paddw
            | Op::Paddd
            | Op::Paddsb
            | Op::Paddsw
            | Op::Paddusb
            | Op::Paddusw
            | Op::Psubb
            | Op::Psubw
            | Op::Psubd
            | Op::Psubsb
            | Op::Psubsw
            | Op::Psubusb
            | Op::Psubusw
            | Op::Pmullw
            | Op::Pmulhw
            | Op::Pmaddwd
            | Op::Pcmpeqb
            | Op::Pcmpeqw
            | Op::Pcmpeqd
            | Op::Pcmpgtb
            | Op::Pcmpgtw
            | Op::Pcmpgtd
            | Op::Pand
            | Op::Pandn
            | Op::Por
            | Op::Pxor
            | Op::Psllw
            | Op::Pslld
            | Op::Psllq
            | Op::Psrlw
            | Op::Psrld
            | Op::Psrlq
            | Op::Psraw
            | Op::Psrad => Layout::Direct,
            _ => return None,
        };
        Some(Self { op, layout })
    }

    /// Admit later packed MMX forms and identify the feature introducing
    /// each encoding. The original-only `from_op` contract is unchanged.
    /// Immediate-control forms use `MmxImmediateOp`.
    pub const fn from_extension_op(op: Op) -> Option<(Self, MmxExtension)> {
        let (layout, extension) = match op {
            Op::Pavgb
            | Op::Pavgw
            | Op::Pmaxub
            | Op::Pmaxsw
            | Op::Pminub
            | Op::Pminsw
            | Op::Pmulhuw
            | Op::Psadbw => (Layout::Direct, MmxExtension::Sse),
            Op::Paddq | Op::Psubq | Op::Pmuludq => (Layout::Direct, MmxExtension::Sse2),
            Op::Phaddw | Op::Phaddd | Op::Phaddsw | Op::Phsubw | Op::Phsubd | Op::Phsubsw => {
                (Layout::PairInFirst, MmxExtension::Ssse3)
            }
            Op::Pshufb => (Layout::ByteShuffle, MmxExtension::Ssse3),
            Op::Pabsb
            | Op::Pabsw
            | Op::Pabsd
            | Op::Pmaddubsw
            | Op::Pmulhrsw
            | Op::Psignb
            | Op::Psignw
            | Op::Psignd => (Layout::Direct, MmxExtension::Ssse3),
            _ => return None,
        };
        Some((Self { op, layout }, extension))
    }

    /// Width of a ModRM memory source, in bytes. Low unpack alone has an
    /// m32 source in the MMX encoding. An immediate shift uses an imm8
    /// instead of this memory form.
    pub const fn memory_bytes(self) -> u8 {
        match self.layout {
            Layout::UnpackLow => 4,
            _ => 8,
        }
    }

    /// Compute the 64-bit packed destination from the old destination and
    /// source. For shifts the source is the unsigned uniform count.
    pub fn result(self, destination: u64, source: u64) -> u64 {
        let (first, second) = match self.layout {
            Layout::Direct | Layout::UnpackLow => (u128::from(destination), u128::from(source)),
            // The SSE pack and horizontal primitives put the pair results
            // of their first vector in the low half. Concatenate the MMX
            // operands in their architectural destination/source order.
            Layout::PairInFirst => (u128::from(destination) | (u128::from(source) << 64), 0),
            // The SSE high unpack starts at bit 64 of each vector. Move the
            // relevant MMX high 32 bits there to obtain its low 64 output.
            Layout::UnpackHigh => (
                u128::from(destination >> 32) << 64,
                u128::from(source >> 32) << 64,
            ),
            // MMX PSHUFB ignores control bits 3–6 and uses only eight
            // source bytes. Preserve the high zeroing bit and low index.
            Layout::ByteShuffle => (
                u128::from(destination),
                u128::from(source & 0x8787_8787_8787_8787),
            ),
        };
        packed(self.op, first, second) as u64
    }

    /// Apply a validated register value or an already-read memory/immediate
    /// source, using the shared physical MMX register and tag transitions.
    pub fn apply_value(
        self,
        state: &mut ExtendedState,
        destination: usize,
        source: u64,
    ) -> Result<(), XstateError> {
        let old = state.mmx_read(destination)?;
        state.mmx_write(destination, self.result(old, source))
    }

    /// Read the entire original register source before writing the
    /// destination, including when both operands refer to one register.
    pub fn apply_register(
        self,
        state: &mut ExtendedState,
        destination: usize,
        source: usize,
    ) -> Result<(), XstateError> {
        let source = state.mmx_read(source)?;
        self.apply_value(state, destination, source)
    }
}

/// Later MMX operations with an immediate control byte and register/m64
/// source. PSHUFW is source-only; PALIGNR also reads the old destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmxImmediateOp {
    Pshufw,
    Palignr,
}

impl MmxImmediateOp {
    pub const fn extension(self) -> MmxExtension {
        match self {
            Self::Pshufw => MmxExtension::Sse,
            Self::Palignr => MmxExtension::Ssse3,
        }
    }

    pub const fn memory_bytes(self) -> u8 {
        8
    }

    pub fn result(self, destination: u64, source: u64, control: u8) -> u64 {
        match self {
            // PSHUFLW's four low word selectors are the MMX PSHUFW layout.
            Self::Pshufw => {
                controlled(Op::Pshuflw, 0, u128::from(source), u64::from(control)) as u64
            }
            Self::Palignr if control < 16 => {
                let pair = (u128::from(destination) << 64) | u128::from(source);
                (pair >> (8 * u32::from(control))) as u64
            }
            Self::Palignr => 0,
        }
    }

    pub fn apply_value(
        self,
        state: &mut ExtendedState,
        destination: usize,
        source: u64,
        control: u8,
    ) -> Result<(), XstateError> {
        let old = state.mmx_read(destination)?;
        state.mmx_write(destination, self.result(old, source, control))
    }

    pub fn apply_register(
        self,
        state: &mut ExtendedState,
        destination: usize,
        source: usize,
        control: u8,
    ) -> Result<(), XstateError> {
        let source = state.mmx_read(source)?;
        self.apply_value(state, destination, source, control)
    }
}
