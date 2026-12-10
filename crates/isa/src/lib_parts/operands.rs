/// SGPR index of `vcc_lo`, the Wave32 vector condition code.
pub const VCC_LO: u8 = 106;

/// Selects the instruction encoding independently of the container and execution ABI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Architecture {
    /// LLVM's gfx1030 target for AMD RDNA 2.
    Gfx1030,
}

/// A generated first-word opcode pattern and its base length, before literal extensions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Opcode {
    mask: u32,
    bits: u32,
    bytes: u8,
}

impl Opcode {
    /// Checks the format and opcode bits. The decoder must still validate operands.
    pub fn matches(self, word: u32) -> bool {
        word & self.mask == self.bits
    }

    /// Returns the base instruction size in bytes.
    pub fn byte_len(self) -> u8 {
        self.bytes
    }
}

/// A `DPP_CTRL [48:40]` value decoded into the operation it selects.
///
/// Table 91 of the AMD RDNA 2 ISA guide describes the quad, shift, rotate and
/// mirror controls. LLVM's public AMDGPU modifier syntax documentation and
/// gfx1030 assembler establish the row-share and row-xmask controls. Other
/// values are outside this decoder's supported subset, including the wave
/// controls at `130-13F` and earlier-target row broadcasts at `142-143`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dpp16Control {
    /// `DPP_QUAD_PERM`, `000-0FF`: lane `n` of a four-lane group reads the lane
    /// its two-bit selector names, so each entry is `0..=3`.
    QuadPerm([u8; 4]),
    /// `DPP_ROW_SL`, `101-10F`: the row shifts left by 1-15 lanes, so lane `n`
    /// reads lane `n + amount`.
    RowShiftLeft(u8),
    /// `DPP_ROW_SR`, `111-11F`: the row shifts right by 1-15 lanes, so lane `n`
    /// reads lane `n - amount`.
    RowShiftRight(u8),
    /// `DPP_ROW_RR`, `121-12F`: the row rotates right by 1-15 lanes, wrapping
    /// the source lane within the same 16-lane row.
    RowRotateRight(u8),
    /// `DPP_ROW_MIRROR`, `140`: lane `n` reads lane `15 - (n & 0xf)`.
    RowMirror,
    /// `DPP_ROW_HALF_MIRROR`, `141`: lane `n` reads lane `7 - (n & 7)`.
    RowHalfMirror,
    /// `row_share`, `150-15F`: every lane of the row reads the named lane
    /// (LLVM AMDGPU modifier syntax and gfx1030 assembler).
    RowShare(u8),
    /// `row_xmask`, `160-16F`: lane `n` reads lane `n ^ amount` within its row
    /// (LLVM AMDGPU modifier syntax and gfx1030 assembler).
    RowXMask(u8),
}

impl Dpp16Control {
    /// Decodes a 9-bit `DPP_CTRL` field, returning `None` for the values
    /// outside this supported gfx1030 subset: `100`, `110`, `120`, `130-13F`,
    /// `142-14F` and `170-1FF`.
    pub fn decode(control: u16) -> Option<Self> {
        match control {
            0x000..=0x0ff => Some(Self::QuadPerm([
                (control & 0x3) as u8,
                ((control >> 2) & 0x3) as u8,
                ((control >> 4) & 0x3) as u8,
                ((control >> 6) & 0x3) as u8,
            ])),
            0x101..=0x10f => Some(Self::RowShiftLeft((control & 0xf) as u8)),
            0x111..=0x11f => Some(Self::RowShiftRight((control - 0x110) as u8)),
            0x121..=0x12f => Some(Self::RowRotateRight((control - 0x120) as u8)),
            0x140 => Some(Self::RowMirror),
            0x141 => Some(Self::RowHalfMirror),
            0x150..=0x15f => Some(Self::RowShare((control - 0x150) as u8)),
            0x160..=0x16f => Some(Self::RowXMask((control - 0x160) as u8)),
            _ => None,
        }
    }
}

impl fmt::Display for Dpp16Control {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QuadPerm(selectors) => write!(
                formatter,
                "quad_perm:[{},{},{},{}]",
                selectors[0], selectors[1], selectors[2], selectors[3]
            ),
            Self::RowShiftLeft(amount) => write!(formatter, "row_shl:{amount}"),
            Self::RowShiftRight(amount) => write!(formatter, "row_shr:{amount}"),
            Self::RowRotateRight(amount) => write!(formatter, "row_rrc:{amount}"),
            Self::RowMirror => formatter.write_str("row_mirror"),
            Self::RowHalfMirror => formatter.write_str("row_half_mirror"),
            Self::RowShare(amount) => write!(formatter, "row_share:{amount}"),
            Self::RowXMask(amount) => write!(formatter, "row_xmask:{amount}"),
        }
    }
}

/// The DPP form that selected the control dword, and the fields that form
/// carries. Field positions are AMD RDNA 2 ISA guide Tables 90 and 92, which
/// the pinned `rdna2.jsonl` records as the `VOP1_VOP_DPP16`, `VOP1_VOP_DPP8`,
/// `VOP2_VOP_DPP16` and `VOP2_VOP_DPP8` encodings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DppKind {
    /// Data parallel primitives over 16 lanes, guide 13.3.9.
    Dpp16 {
        /// `DPP_CTRL [48:40]`, checked against the supported controls.
        control: Dpp16Control,
        /// `FI [50]`: read VGPRs for inactive lanes instead of reading zero.
        fetch_inactive: bool,
        /// `BC [51]`: write a destination whose source lane is out of range.
        bound_control: bool,
        /// `ROW_MASK [63:60]`, one bit per 16-lane row of the destination.
        row_mask: u8,
        /// `BANK_MASK [59:56]`, one bit per four-lane bank of the destination.
        bank_mask: u8,
    },
    /// Data parallel primitives over groups of 8 lanes, guide 13.3.10.
    Dpp8 {
        /// `LANE_SEL0` to `LANE_SEL7`, each `0..=7` and indexed by destination
        /// lane within the eight-lane group.
        lane_select: [u8; 8],
        /// Selector 234 fetches inactive lanes; selector 233 reads zero for them.
        fetch_inactive: bool,
    },
}

/// A VGPR source read from a lane selected by its DPP control.
///
/// The instruction still reads `register`; `kind` says which lane supplies it
/// and which destination lanes are written back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DppSource {
    /// The VGPR every source lane reads, `SRC0 [39:32]` of the control dword.
    pub register: u8,
    /// The DPP form and its control fields.
    pub kind: DppKind,
}

impl DppSource {
    fn fmt_modifiers(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            DppKind::Dpp16 {
                control,
                fetch_inactive,
                bound_control,
                row_mask,
                bank_mask,
            } => {
                write!(
                    formatter,
                    " {control} row_mask:{row_mask:#x} bank_mask:{bank_mask:#x}"
                )?;
                if bound_control {
                    formatter.write_str(" bound_ctrl:1")?;
                }
                if fetch_inactive {
                    formatter.write_str(" fi:1")?;
                }
                Ok(())
            }
            DppKind::Dpp8 {
                lane_select,
                fetch_inactive,
            } => {
                write!(
                    formatter,
                    " dpp8:[{},{},{},{},{},{},{},{}]",
                    lane_select[0],
                    lane_select[1],
                    lane_select[2],
                    lane_select[3],
                    lane_select[4],
                    lane_select[5],
                    lane_select[6],
                    lane_select[7]
                )?;
                if fetch_inactive {
                    formatter.write_str(" fi:1")?;
                }
                Ok(())
            }
        }
    }
}

impl fmt::Display for DppSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "v{}", self.register)?;
        self.fmt_modifiers(formatter)
    }
}

/// A 32-bit source for an unmodified vector move.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorSource {
    /// VGPR index.
    Register(u8),
    /// Normal SGPR index (s0-s105) or `vcc_lo` (106), read as a wave-uniform value.
    Scalar(u8),
    /// Inline integer or literal word, represented by its bits.
    Immediate(u32),
    /// VGPR read through a DPP control dword that follows the instruction.
    Dpp(DppSource),
}

impl fmt::Display for VectorSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Register(register) => write!(formatter, "v{register}"),
            Self::Scalar(VCC_LO) => formatter.write_str("vcc_lo"),
            Self::Scalar(register) => write!(formatter, "s{register}"),
            Self::Immediate(value) => write!(formatter, "0x{value:x}"),
            Self::Dpp(source) => write!(formatter, "{source}"),
        }
    }
}

/// Condition operand of a VOP3 conditional select.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CndmaskCondition {
    /// Per-lane `vcc_lo` mask (SRC2 encoding 0 or selector 106).
    VccLo,
    /// Even SGPR pair holding a uniform 64-bit condition mask
    /// (nonzero selects src1 on every lane). EXEC (126) is the full mask.
    ScalarPair(u8),
}

/// A scalar 32-bit source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalarSource {
    /// A normal SGPR index.
    Register(u8),
    /// Inline integer or literal word, represented by its bits.
    Immediate(u32),
}

impl fmt::Display for ScalarSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Register(register) => write!(formatter, "s{register}"),
            Self::Immediate(value) => match value as i32 {
                integer @ -16..=64 => write!(formatter, "{integer}"),
                _ => write!(formatter, "0x{value:x}"),
            },
        }
    }
}

/// Relation tested by a SOPC or VOPC compare; S0 (SSRC0 or SRC0) is on
/// the left.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompareRelation {
    /// S0 < S1 (opcode offset 1).
    Less,
    /// S0 == S1 (offset 2).
    Equal,
    /// S0 <= S1 (offset 3).
    LessOrEqual,
    /// S0 > S1 (offset 4).
    Greater,
    /// S0 != S1 (offset 5).
    NotEqual,
    /// S0 >= S1 (offset 6).
    GreaterOrEqual,
    /// Never holds (VOPC F, offset 0).
    False,
    /// Always holds (VOPC T, offset 7; `V_CMP_TRU_F32`, offset 15).
    True,
    // ---- VOPC binary32 compares (#786): float-only relations (Table 61) ----
    // For float forms `Less`..`GreaterOrEqual` are false on unordered inputs;
    // `NotEqual` is the guide's LG, `S0 < S1 || S0 > S1`.
    /// Neither operand is a NaN (`V_CMP_O_F32`, offset 7).
    Ordered,
    /// Either operand is a NaN (`V_CMP_U_F32`, offset 8).
    Unordered,
    /// `!(S0 >= S1)` (offset 9).
    NotGreaterOrEqual,
    /// `!(S0 <> S1)` (offset 10).
    NotLessOrGreater,
    /// `!(S0 > S1)` (offset 11).
    NotGreater,
    /// `!(S0 <= S1)` (offset 12).
    NotLessOrEqual,
    /// `!(S0 == S1)`: true on unordered operands (offset 13).
    NotEqualOrUnordered,
    /// `!(S0 < S1)` (offset 14).
    NotLess,
}

/// Output targeted by a supported uncompressed four-component export.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportTarget {
    /// Vertex clip position.
    Position0,
    /// Vertex parameter slot 0-7 in Xenora's bounded multi-varying contract.
    Parameter(u8),
    /// Pixel color attachment 0-3 in Xenora's bounded multi-render-target
    /// contract. VM is required; `done` distinguishes the final pixel export.
    RenderTarget { index: u8, done: bool },
    /// Pixel depth output in Xenora's bounded export contract. VM is required;
    /// the X source component carries the depth value.
    Depth { done: bool },
}

/// Phase of a pixel parameter interpolation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterpolationPhase {
    /// Initialize the destination with the base and I-coordinate terms.
    First,
    /// Add the J-coordinate term to the destination.
    Second,
}

/// VOP3P per-half source selection and clamp fields (guide 13.3.6 Table 86).
///
/// The low-result-half selectors live in bits 11-13 and select the low or high
/// 16-bit operand bits of SRC0, SRC1 and SRC2 respectively. The high-result-half
/// selectors live in bit 14 (SRC0), bit 60 (SRC1) and bit 59 (SRC2). A set bit
/// selects the high 16 bits. `clamp` is bit 15.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PackedSelect {
    /// Low-half source selectors: bit 0 = SRC0, bit 1 = SRC1, bit 2 = SRC2.
    pub low: u8,
    /// High-half source selectors: bit 0 = SRC0, bit 1 = SRC1, bit 2 = SRC2.
    pub high: u8,
    /// Clamp the result: saturate integers, or clamp binary16 to [0.0, 1.0].
    pub clamp: bool,
}

impl PackedSelect {
    /// The default element-wise pairing: low result half reads low source bits,
    /// high result half reads high source bits, no clamp.
    pub const DEFAULT: Self = Self {
        low: 0,
        high: 0b111,
        clamp: false,
    };

    /// Whether `source` reads its high 16 bits for the low or high result half.
    pub const fn selects(self, source: usize, high_half: bool) -> bool {
        let mask = if high_half { self.high } else { self.low };
        mask & (1 << source) != 0
    }

    /// Whether this is the default element-wise pairing without clamp.
    pub const fn is_default(self) -> bool {
        self.low == 0 && self.high == 0b111 && !self.clamp
    }
}

