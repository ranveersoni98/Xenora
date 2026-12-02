// SPDX-License-Identifier: GPL-3.0-or-later

//! Baseline MMX packed integer semantics (Intel SDM Vol. 1, §9.4 and
//! Table 9-2). Most lane-local operations are the low 64-bit half of
//! the existing SSE semantics. The 64-bit packing and high-half unpacking
//! layouts are adapted explicitly.
//!
//! The register adapters use the existing physical x87/MMX alias model.
//! Pending exceptions, decoding, guest-memory permission checks and opcode
//! admission remain the responsibility of the eventual instruction caller.

use crate::cpu::xstate::{ExtendedState, XstateError};
use crate::x86_simd::packed;
use crate::x86_table::Op;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Direct,
    Pack,
    UnpackLow,
    UnpackHigh,
}

/// A baseline MMX packed operation, validated independently of its encoding.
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
            Op::Packsswb | Op::Packssdw | Op::Packuswb => Layout::Pack,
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
            // The SSE packing primitive packs the lanes of its first vector
            // into the low half. Place the complete MMX pair in that vector.
            Layout::Pack => (u128::from(destination) | (u128::from(source) << 64), 0),
            // The SSE high unpack starts at bit 64 of each vector. Move the
            // relevant MMX high 32 bits there to obtain its low 64 output.
            Layout::UnpackHigh => (
                u128::from(destination >> 32) << 64,
                u128::from(source >> 32) << 64,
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
