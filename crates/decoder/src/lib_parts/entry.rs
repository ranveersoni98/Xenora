/// Decoded forms not yet described by the semantic registry.
/// A successfully decoded instruction and its location in the input stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodedInstruction {
    /// Byte offset from the start of the stream.
    pub offset: usize,
    /// Total size in bytes, including any literal word.
    pub byte_len: u8,
    /// The decoded instruction and operand fields.
    pub instruction: Instruction,
}

impl DecodedInstruction {
    /// Destination byte offset of a branch, from the start of the stream.
    #[must_use]
    pub fn branch_target(&self) -> Option<usize> {
        match self.instruction {
            Instruction::Branch { target }
            | Instruction::BranchSccZero { target }
            | Instruction::BranchSccNonzero { target }
            | Instruction::BranchExecZero { target }
            | Instruction::BranchExecNonzero { target }
            | Instruction::BranchVccZero { target }
            | Instruction::BranchVccNonzero { target } => Some(target),
            _ => None,
        }
    }
}

impl fmt::Display for DecodedInstruction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:04x}: {}", self.offset, self.instruction)
    }
}

/// Decoder failures classified for callers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeErrorKind {
    /// An instruction, second word or literal extends past the available input.
    Truncated {
        /// Number of bytes required at the instruction start.
        needed: u8,
        /// Number of bytes available at the instruction start.
        available: usize,
    },
    /// No supported opcode pattern matches the first word.
    UnsupportedOpcode {
        /// First instruction word in host integer order.
        word: u32,
    },
    /// A supported opcode uses an operand or modifier outside the subset.
    UnsupportedForm {
        /// Opcode mnemonic.
        mnemonic: &'static str,
        /// Details of the unsupported or reserved fields.
        detail: &'static str,
    },
    /// A forward branch leaves the stream or lands inside an instruction.
    InvalidBranchTarget {
        /// Destination byte offset from the start of the stream.
        target: usize,
    },
}

/// A decoder error and the offset of the offending instruction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodeError {
    /// Byte offset from the start of the stream.
    pub offset: usize,
    /// Decoder-specific failure.
    pub kind: DecodeErrorKind,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "gfx1030 decode at byte 0x{:x}: ", self.offset)?;
        match self.kind {
            DecodeErrorKind::Truncated { needed, available } => {
                write!(
                    formatter,
                    "instruction requires {needed} bytes, found {available}"
                )
            }
            DecodeErrorKind::UnsupportedOpcode { word } => {
                write!(formatter, "unsupported opcode in 0x{word:08x}")
            }
            DecodeErrorKind::UnsupportedForm { mnemonic, detail } => {
                write!(formatter, "unsupported {mnemonic} form: {detail}")
            }
            DecodeErrorKind::InvalidBranchTarget { target } => {
                write!(
                    formatter,
                    "branch target 0x{target:x} is outside instruction boundaries"
                )
            }
        }
    }
}

impl std::error::Error for DecodeError {}

/// Decodes a stream of instructions. Program termination, memory hazards and
/// register initialization are checked by later stages.
///
/// # Errors
/// Returns the failing byte offset for a truncated instruction, unsupported
/// opcode, unsupported form or invalid branch target. An empty stream
/// decodes to an empty list.
pub fn decode(
    architecture: Architecture,
    bytes: &[u8],
) -> Result<Vec<DecodedInstruction>, DecodeError> {
    // Most instructions are 8 bytes; sizing for 8-byte forms (capped)
    // avoids repeated growth without allocating the 4-byte upper bound.
    let mut result = Vec::with_capacity((bytes.len() / 8).min(4096));
    let mut offset = 0;
    while offset < bytes.len() {
        let decoded = decode_at(architecture, bytes, offset)?;
        offset += usize::from(decoded.byte_len);
        result.push(decoded);
    }
    for decoded in &result {
        if let Some(target) = decoded.branch_target()
            && result
                .binary_search_by_key(&target, |item| item.offset)
                .is_err()
        {
            return Err(DecodeError {
                offset: decoded.offset,
                kind: DecodeErrorKind::InvalidBranchTarget { target },
            });
        }
    }
    Ok(result)
}

/// Decodes the one instruction that starts at `offset` in `bytes`. Branch
/// targets are stream offsets, but whether they land on an instruction
/// boundary is left to the caller, which knows the rest of the stream.
/// Returns `offset` with a truncated instruction, unsupported opcode or
/// unsupported form. An `offset` at or past the end is truncated.
#[inline]
pub fn decode_at(
    architecture: Architecture,
    bytes: &[u8],
    offset: usize,
) -> Result<DecodedInstruction, DecodeError> {
    let decode_instruction = match architecture {
        Architecture::Gfx1030 => decode_gfx1030,
    };
    let rest = bytes.get(offset..).unwrap_or_default();
    let (instruction, byte_len) =
        decode_instruction(rest, offset).map_err(|kind| DecodeError { offset, kind })?;
    Ok(DecodedInstruction {
        offset,
        byte_len,
        instruction,
    })
}

#[inline]
fn word(bytes: &[u8], end: u8) -> Result<u32, DecodeErrorKind> {
    let end = usize::from(end);
    if end < 4 || bytes.len() < end {
        return Err(DecodeErrorKind::Truncated {
            needed: end as u8,
            available: bytes.len(),
        });
    }
    let start = end - 4;
    Ok(u32::from_le_bytes([
        bytes[start],
        bytes[start + 1],
        bytes[start + 2],
        bytes[start + 3],
    ]))
}

#[inline(always)]
fn unsupported(mnemonic: &'static str, detail: &'static str) -> DecodeErrorKind {
    DecodeErrorKind::UnsupportedForm { mnemonic, detail }
}

/// Runs `lookup` only when the cheap inline encoding-mask test `cond`
/// passes. The `from_word`/`matches` helpers in `xenora-isa` are not
/// inlined across the crate boundary (no LTO in every profile), so
/// gating the call on the same mask the helper would test first saves
/// a call for every instruction outside the helper's encoding family.
/// `cond` must be implied by the helper returning `Some`/`true`.
#[inline(always)]
fn masked<T>(cond: bool, lookup: impl FnOnce() -> Option<T>) -> Option<T> {
    if cond {
        lookup()
    } else {
        None
    }
}
