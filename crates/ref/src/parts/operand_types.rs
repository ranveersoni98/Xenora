/// Operand width of a VOPC integer compare (guide 6.2: the data size is the
/// one named by the instruction).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompareWidth {
    /// `_I16`/`_U16`: bits 15:0 of each 32-bit source (6.2.5 and 6.8: VOPC
    /// selects another half only through SDWA, which is not accepted).
    Half,
    /// `_I32`/`_U32`.
    Word,
    /// `_I64`/`_U64`: register pairs with the low dword in the lower register
    /// (3.6.3 for SGPRs; for VGPRs the guide states it for 64-bit addresses,
    /// 9.1: "ADDR has the LSBs, and ADDR+1 has the MSBs").
    Double,
    /// `_F32` (#786): one 32-bit register read as a binary32 value; the
    /// relation offset is 0-15 and `signed` is unused.
    Binary32,
}

impl CompareWidth {
    /// Guide 12.9 Tables 59-61: the base opcode of each accepted group plus
    /// the relation offset; 16-bit groups have no F (offset 0) or T (7).
    fn from_opcode(opcode: u16) -> Option<(Comparison, Self)> {
        let (base, signed, width) = match opcode {
            128..=135 => (128, true, Self::Word),
            192..=199 => (192, false, Self::Word),
            137..=142 => (136, true, Self::Half),
            169..=174 => (168, false, Self::Half),
            160..=167 => (160, true, Self::Double),
            224..=231 => (224, false, Self::Double),
            0..=15 => (0, false, Self::Binary32),
            _ => return None,
        };
        let offset = (opcode - base) as u8;
        Some((Comparison { offset, signed }, width))
    }
}

/// First source of a VOPC compare or a VOP2 integer form.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompareSource {
    /// VGPR index.
    Vector(u8),
    /// SGPR index s0-s105, or 106 for `vcc_lo`.
    Scalar(u8),
    /// Inline integer or literal bits.
    Immediate(u32),
}

/// Scalar condition tested by a forward branch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BranchCondition {
    /// Take the branch unconditionally.
    Always,
    /// Take the branch when SCC is clear.
    SccZero,
    /// Take the branch when the low half of VCC is clear.
    VccZero,
    /// Take the branch when the low half of VCC is nonzero.
    VccNonzero,
    /// Take the branch when the low half of EXEC is clear.
    ExecZero,
    /// Take the branch when the low half of EXEC is nonzero.
    ExecNonzero,
}

/// SOP2 operations decoded by the reference interpreter.
///
/// AMD RDNA 2 XML descriptions: additions store the carry-out in SCC,
/// subtractions the borrow; ADDC/SUBB add or subtract SCC; bitwise
/// operations and shifts set SCC iff the result is nonzero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalarAlu {
    Add,
    Subtract,
    AddWithCarry,
    SubtractWithBorrow,
    /// SCC = signed overflow (RDNA 2 ISA guide 12.1).
    AddSigned,
    SubtractSigned,
    And,
    Or,
    Xor,
    /// RDNA 2 ISA guide 12.1: D = S0 & ~S1, SCC = (D != 0).
    AndNot,
    /// D = S0 | ~S1, SCC = (D != 0).
    OrNot,
    /// D = ~(S0 & S1), SCC = (D != 0).
    Nand,
    /// D = ~(S0 | S1), SCC = (D != 0).
    Nor,
    /// D = ~(S0 ^ S1), SCC = (D != 0).
    Xnor,
    /// D = S0 << S1[4:0], SCC = (D != 0).
    ShiftLeft,
    /// D = S0 >> S1[4:0] (logical), SCC = (D != 0).
    ShiftRight,
    /// D = signext(S0) >> S1[4:0], SCC = (D != 0).
    ArithmeticShiftRight,
    /// Guide 12.1: D = (S0 < S1) ? S0 : S1, SCC = (S0 < S1); signed or not.
    Minimum {
        signed: bool,
    },
    /// D = (S0 > S1) ? S0 : S1, SCC = (S0 > S1).
    Maximum {
        signed: bool,
    },
    /// D = SCC ? S0 : S1; reads SCC and leaves it unchanged.
    Select,
    /// D = ((1 << S0[4:0]) - 1) << S1[4:0]; SCC unchanged.
    BitfieldMask,
    /// D = low 32 bits of S0 * S1; SCC unchanged.
    Multiply,
    /// D = (S0 >> S1[4:0]) & ((1 << S1[22:16]) - 1), sign-extended from the
    /// field's top bit when signed (S0 then shifts arithmetically);
    /// SCC = (D != 0).
    BitfieldExtract {
        signed: bool,
    },
    /// D = |S0 - S1| with the 32-bit difference (0x80000000 stays),
    /// SCC = (D != 0).
    AbsoluteDifference,
    /// D = (S0 << N) + S1, SCC = ((S0 << N) + S1 >= 2^32) with N = 1..4.
    ShiftLeftAdd(u8),
    /// D = high 32 bits of S0 * S1; SCC unchanged.
    MultiplyHigh {
        signed: bool,
    },
}

/// SOP1 unary operations decoded by the reference interpreter (RDNA 2 ISA
/// guide 12.3; SCC per Tables 12 and 14).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalarUnary {
    /// D = ~S0, SCC = (D != 0).
    Not,
    /// D[31:0] = S0[0:31].
    ReverseBits,
    /// D = number of zero bits, SCC = (D != 0).
    CountZeros,
    /// D = number of one bits, SCC = (D != 0).
    CountOnes,
    /// D = index of the lowest zero bit, or -1.
    FindFirstZero,
    /// D = index of the lowest one bit, or -1.
    FindFirstOne,
    /// D = number of zeros above the highest one bit, or -1 for 0.
    FindLastBit,
    /// D = number of leading bits equal to the sign bit, or -1 for 0 and -1.
    FindLastSignBit,
    /// D = signext(S0[7:0]).
    SignExtendByte,
    /// D = signext(S0[15:0]).
    SignExtendShort,
    /// D = |S0| (0x80000000 stays), SCC = (D != 0).
    Absolute,
    /// 60 `s_and_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = S0 & EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 120).
    AndSaveExec,
    /// 61 `s_or_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = S0 | EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    OrSaveExec,
    /// 62 `s_xor_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = S0 ^ EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    XorSaveExec,
    /// 63 `s_andn2_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = S0 & ~EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    Andn2SaveExec,
    /// 64 `s_orn2_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = S0 | ~EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    Orn2SaveExec,
    /// 65 `s_nand_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = ~(S0 & EXEC_LO), SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    NandSaveExec,
    /// 66 `s_nor_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = ~(S0 | EXEC_LO), SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    NorSaveExec,
    /// 67 `s_xnor_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = ~(S0 ^ EXEC_LO), SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 121).
    XnorSaveExec,
    /// 68 `s_andn1_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = ~S0 & EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 122).
    Andn1SaveExec,
    /// 69 `s_orn1_saveexec_b32`: D = the previous EXEC_LO, then
    /// EXEC_LO = ~S0 | EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 122).
    Orn1SaveExec,
    /// 70 `s_andn1_wrexec_b32`: EXEC_LO = ~S0 & EXEC_LO, then
    /// D = the new EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 122).
    Andn1Wrexec,
    /// 71 `s_andn2_wrexec_b32`: EXEC_LO = S0 & ~EXEC_LO, then
    /// D = the new EXEC_LO, SCC = (EXEC_LO != 0)
    /// (RDNA 2 ISA guide 12.3, printed page 122).
    Andn2Wrexec,
}

/// SOPK operations decoded by the reference interpreter (RDNA 2 ISA guide
/// 12.2; SCC per Tables 11, 12, 13 and 14).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalarImmediate {
    /// 0 `s_movk_i32`: D = signext(SIMM16).
    Move,
    /// 2 `s_cmovk_i32`: if SCC, D = signext(SIMM16); SCC unchanged.
    ConditionalMove,
    /// 3-14 `s_cmpk_*`: SCC = (D <relation> K), K = signext(SIMM16) for the
    /// signed forms 3-8 and SIMM16 zero-extended for the unsigned 9-14.
    Compare(Comparison),
    /// 15 `s_addk_i32`: D = D + signext(SIMM16), SCC = signed overflow.
    Add,
    /// 16 `s_mulk_i32`: D = low 32 bits of D * signext(SIMM16); SCC unchanged.
    Multiply,
}

/// Native VOP3 three-input integer forms (guide 12.12). Arithmetic is modulo
/// 2^32 and none of the forms writes SCC or VCC.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorIntegerTernary {
    /// 328: unsigned bit-field extract.
    BfeU32,
    /// 329: signed bit-field extract.
    BfeI32,
    /// 330: bit-field insert.
    BfiB32,
    /// 838: `(S0 << S1[4:0]) + S2`.
    LshlAddU32,
    /// 839: `(S0 + S1) << S2[4:0]`.
    AddLshlU32,
    /// 877: `S0 + S1 + S2`.
    Add3U32,
    /// 879: `(S0 << S1[4:0]) | S2`.
    LshlOrB32,
    /// 881: `(S0 & S1) | S2`.
    AndOrB32,
    /// 882: `S0 | S1 | S2`.
    Or3B32,
    /// 334: low 32 bits of `{S0, S1} >> S2[4:0]`.
    AlignBitB32,
    /// 335: low 32 bits of `{S0, S1} >> (8 * S2[4:0])`.
    AlignByteB32,
    /// 338: signed three-input minimum.
    Min3I32,
    /// 339: unsigned three-input minimum.
    Min3U32,
    /// 341: signed three-input maximum.
    Max3I32,
    /// 342: unsigned three-input maximum.
    Max3U32,
    /// 344: signed three-input median.
    Med3I32,
    /// 345: unsigned three-input median.
    Med3U32,
}

impl VectorIntegerTernary {
    fn from_opcode(opcode: u16) -> Option<Self> {
        Some(match opcode {
            328 => Self::BfeU32,
            329 => Self::BfeI32,
            330 => Self::BfiB32,
            838 => Self::LshlAddU32,
            839 => Self::AddLshlU32,
            877 => Self::Add3U32,
            879 => Self::LshlOrB32,
            881 => Self::AndOrB32,
            882 => Self::Or3B32,
            334 => Self::AlignBitB32,
            335 => Self::AlignByteB32,
            338 => Self::Min3I32,
            339 => Self::Min3U32,
            341 => Self::Max3I32,
            342 => Self::Max3U32,
            344 => Self::Med3I32,
            345 => Self::Med3U32,
            _ => return None,
        })
    }

    fn apply(self, a: u32, b: u32, c: u32) -> u32 {
        match self {
            Self::BfeU32 => (a >> (b & 31)) & ((1_u32 << (c & 31)) - 1),
            Self::BfeI32 => {
                let width = c & 31;
                let field = (((a as i32) >> (b & 31)) as u32) & ((1_u32 << width) - 1);
                let sign = 1_u32 << ((width + 31) & 31);
                (field ^ sign).wrapping_sub(sign)
            }
            Self::BfiB32 => (a & b) | (!a & c),
            Self::LshlAddU32 => (a << (b & 31)).wrapping_add(c),
            Self::AddLshlU32 => a.wrapping_add(b) << (c & 31),
            Self::Add3U32 => a.wrapping_add(b).wrapping_add(c),
            Self::LshlOrB32 => (a << (b & 31)) | c,
            Self::AndOrB32 => (a & b) | c,
            Self::Or3B32 => a | b | c,
            Self::AlignBitB32 => ((((a as u64) << 32) | u64::from(b)) >> (c & 31)) as u32,
            Self::AlignByteB32 => {
                let shift = 8 * (c & 31);
                if shift >= 64 {
                    0
                } else {
                    ((((a as u64) << 32) | u64::from(b)) >> shift) as u32
                }
            }
            Self::Min3I32 => (a as i32).min(b as i32).min(c as i32) as u32,
            Self::Min3U32 => a.min(b).min(c),
            Self::Max3I32 => (a as i32).max(b as i32).max(c as i32) as u32,
            Self::Max3U32 => a.max(b).max(c),
            Self::Med3I32 => {
                let (x, y) = ((a as i32).min(b as i32), (a as i32).max(b as i32));
                x.max(y.min(c as i32)) as u32
            }
            Self::Med3U32 => {
                let (x, y) = (a.min(b), a.max(b));
                x.max(y.min(c))
            }
        }
    }
}

/// VOP2 operations decoded by the reference interpreter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorAlu {
    ShiftLeft,
    ShiftRight,
    ArithmeticShiftRight,
    And,
    Or,
    Xor,
}

/// VOP2 32-bit integer forms with a general SRC0 (AMD RDNA 2 ISA guide
/// section 12.7). None has a carry-in or carry-out.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorInteger {
    MixedBitwise(VectorAlu),
    /// 1: select S1 when the lane's VCC bit is set.
    Select,
    /// 40: unsigned add with carry input and output.
    AddCarry,
    /// 41 / 42: unsigned subtract with borrow input and output.
    SubtractBorrow { reversed: bool },
    /// 9 / 11: D = low 32 bits of S0[23:0] * S1[23:0], sign-extended from
    /// bit 23 when `signed`.
    Multiply24 { signed: bool },
    /// 10 / 12: D = bits 63:32 of the same 48-bit product.
    MultiplyHigh24 { signed: bool },
    /// VOP3 361: D = low 32 bits of S0 * S1.
    Multiply,
    /// VOP3 362 / 364: D = bits 63:32 of S0 * S1 (signed when `signed`).
    MultiplyHigh { signed: bool },
    /// 17 / 19: D = S0 < S1 ? S0 : S1.
    Minimum { signed: bool },
    /// 18 / 20: D = S0 >= S1 ? S0 : S1.
    Maximum { signed: bool },
    /// 30: D = ~(S0 ^ S1).
    Xnor,
    /// 37: D = S0 + S1.
    Add,
    /// 38: D = S0 - S1.
    Subtract,
    /// 39: D = S1 - S0.
    SubtractReverse,
}

impl VectorInteger {
    /// Opcode bits 30-25 of the VOP2 word.
    fn from_opcode(opcode: u8) -> Option<Self> {
        Some(match opcode {
            1 => Self::Select,
            40 => Self::AddCarry,
            41 | 42 => Self::SubtractBorrow {
                reversed: opcode == 42,
            },
            9 => Self::Multiply24 { signed: true },
            10 => Self::MultiplyHigh24 { signed: true },
            11 => Self::Multiply24 { signed: false },
            12 => Self::MultiplyHigh24 { signed: false },
            // VOP3 361..=364 mapped to `op - 256` (105..=108).
            105 => Self::Multiply,
            106 => Self::MultiplyHigh { signed: false },
            108 => Self::MultiplyHigh { signed: true },
            17 => Self::Minimum { signed: true },
            18 => Self::Maximum { signed: true },
            19 => Self::Minimum { signed: false },
            20 => Self::Maximum { signed: false },
            22 => Self::MixedBitwise(VectorAlu::ShiftRight),
            24 => Self::MixedBitwise(VectorAlu::ArithmeticShiftRight),
            26 => Self::MixedBitwise(VectorAlu::ShiftLeft),
            27 => Self::MixedBitwise(VectorAlu::And),
            28 => Self::MixedBitwise(VectorAlu::Or),
            29 => Self::MixedBitwise(VectorAlu::Xor),
            30 => Self::Xnor,
            37 => Self::Add,
            38 => Self::Subtract,
            39 => Self::SubtractReverse,
            _ => return None,
        })
    }

    fn reads_vcc(self) -> bool {
        matches!(
            self,
            Self::Select | Self::AddCarry | Self::SubtractBorrow { .. }
        )
    }

    fn writes_vcc(self) -> bool {
        matches!(self, Self::AddCarry | Self::SubtractBorrow { .. })
    }

    // Guide 12.7: carry/borrow is determined from the exact mathematical result.
    fn apply_vcc(self, a: u32, b: u32, bit: u32) -> (u32, bool) {
        match self {
            Self::Select => (if bit == 0 { a } else { b }, false),
            Self::AddCarry => {
                let exact = u64::from(a) + u64::from(b) + u64::from(bit);
                (exact as u32, exact > u64::from(u32::MAX))
            }
            Self::SubtractBorrow { reversed } => {
                let (minuend, subtrahend) = if reversed { (b, a) } else { (a, b) };
                let exact = i64::from(minuend) - i64::from(subtrahend) - i64::from(bit);
                (exact as u32, exact < 0)
            }
            _ => unreachable!("VOP2 operation does not read VCC"),
        }
    }

    /// D for S0 = `a`, S1 = `b`, from exact i64 arithmetic reduced modulo 2^32.
    fn apply(self, a: u32, b: u32) -> u32 {
        let field = |bits: u32, signed: bool| {
            if signed {
                i64::from(((bits << 8) as i32) >> 8)
            } else {
                i64::from(bits & 0x00ff_ffff)
            }
        };
        let widen = |bits: u32, signed: bool| {
            if signed {
                i64::from(bits as i32)
            } else {
                i64::from(bits)
            }
        };
        match self {
            Self::Multiply24 { signed } => (field(a, signed) * field(b, signed)) as u32,
            Self::MultiplyHigh24 { signed } => ((field(a, signed) * field(b, signed)) >> 32) as u32,
            Self::Multiply => a.wrapping_mul(b),
            Self::MultiplyHigh { signed: false } => ((u64::from(a) * u64::from(b)) >> 32) as u32,
            Self::MultiplyHigh { signed: true } => {
                ((i64::from(a as i32) * i64::from(b as i32)) >> 32) as u32
            }
            Self::Minimum { signed } => {
                if widen(a, signed) < widen(b, signed) {
                    a
                } else {
                    b
                }
            }
            Self::Maximum { signed } => {
                if widen(a, signed) >= widen(b, signed) {
                    a
                } else {
                    b
                }
            }
            Self::MixedBitwise(op) => vector_alu(op, a, b),
            Self::Xnor => !(a ^ b),
            Self::Add => a.wrapping_add(b),
            Self::Subtract => a.wrapping_sub(b),
            Self::SubtractReverse => b.wrapping_sub(a),
            Self::Select | Self::AddCarry | Self::SubtractBorrow { .. } => {
                unreachable!("VOP2 operation requires VCC")
            }
        }
    }
}

/// Three-source binary16 reduction selected by a VOP3 form.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorF16Triple {
    /// 843: fused multiply-add `a * b + c`.
    Fma,
    /// 849: minimum of three values.
    Min3,
    /// 852: maximum of three values.
    Max3,
    /// 855: median of three values.
    Med3,
}

/// VOP2 binary16 arithmetic forms (guide 12.7, printed page 135).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorF16 {
    /// 50: D = S0 + S1 on the low halves.
    Add,
    /// 51: D = S0 - S1 on the low halves.
    Subtract,
    /// 52: D = S1 - S0 on the low halves.
    SubtractReverse,
    /// 53: D = S0 * S1 on the low halves.
    Multiply,
    /// 58: binary16 minimum.
    Minimum,
    /// 57: binary16 maximum.
    Maximum,
    /// 54: fused multiply-add accumulating into the old destination.
    MultiplyAdd,
}

impl VectorF16 {
    fn from_opcode(opcode: u8) -> Option<Self> {
        Some(match opcode {
            50 => Self::Add,
            51 => Self::Subtract,
            52 => Self::SubtractReverse,
            53 => Self::Multiply,
            58 => Self::Minimum,
            57 => Self::Maximum,
            54 => Self::MultiplyAdd,
            _ => return None,
        })
    }

    fn apply(self, first: u16, second: u16) -> Option<u16> {
        let (a, b) = match self {
            Self::Subtract => (first, second ^ 0x8000),
            Self::SubtractReverse => (second, first ^ 0x8000),
            _ => (first, second),
        };
        match self {
            Self::Add | Self::Subtract | Self::SubtractReverse => {
                f16_add_parts(Half::parse(a), Half::parse(b))
            }
            Self::Multiply => f16_mul_parts(Half::parse(a), Half::parse(b)),
            Self::Minimum => f16_min_parts(Half::parse(a), Half::parse(b)),
            Self::Maximum => f16_max_parts(Half::parse(a), Half::parse(b)),
            Self::MultiplyAdd => unreachable!("the accumulator is read by the caller"),
        }
    }
}

/// VOP2 binary32 arithmetic (AMD RDNA 2 ISA guide section 12.7: ADD, SUB,
/// SUBREV and MUL on page 131, MIN on page 132, MAX on page 133).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorFloat {
    /// 3: D = S0 + S1.
    Add,
    /// 4: D = S0 - S1.
    Subtract,
    /// 5: D = S1 - S0.
    SubtractReverse,
    /// 7: D = S0 * S1; the DX9 rule makes zero times anything zero.
    MultiplyLegacy,
    /// 8: D = S0 * S1.
    Multiply,
    /// 15: the page 132 minimum.
    Minimum,
    /// 16: the page 133 maximum.
    Maximum,
    /// 47: convert both sources to packed binary16 with round toward zero.
    PackedConvert,
}

impl VectorFloat {
    /// Opcode bits 30-25 of the VOP2 word.
    fn from_opcode(opcode: u8) -> Option<Self> {
        Some(match opcode {
            3 => Self::Add,
            4 => Self::Subtract,
            5 => Self::SubtractReverse,
            7 => Self::MultiplyLegacy,
            8 => Self::Multiply,
            15 => Self::Minimum,
            16 => Self::Maximum,
            47 => Self::PackedConvert,
            _ => return None,
        })
    }

    /// D for S0 = `a`, S1 = `b`, or `None` for an input or result outside the
    /// modeled domain (docs/shaders/vector-binary-f32.md): a subnormal input,
    /// a NaN input to ADD/SUB/SUBREV/MUL or a signalling NaN to MIN/MAX, and
    /// an arithmetic result that is NaN or whose exact value is nonzero and
    /// below 2^-126 in magnitude.
    fn apply(self, a: u32, b: u32) -> Option<u32> {
        if self == Self::PackedConvert {
            return Some(
                u32::from(f32_to_f16_rtz_bits(a)?) | (u32::from(f32_to_f16_rtz_bits(b)?) << 16),
            );
        }
        const SIGN: u32 = 0x8000_0000;
        // The DX9 zero rule is tested before the arithmetic denormal domain:
        // an exact zero operand wins even when the other input is subnormal.
        if self == Self::MultiplyLegacy {
            return f32_multiply_legacy(a, b);
        }
        if f32_subnormal(a) || f32_subnormal(b) {
            return None;
        }
        match self {
            Self::Minimum | Self::Maximum => f32_select(self == Self::Minimum, a, b),
            Self::MultiplyLegacy => {
                unreachable!("legacy multiply returned before the common domain")
            }
            _ if f32_nan(a) || f32_nan(b) => None,
            Self::Add => f32_add(a, b, false),
            Self::Subtract => f32_add(a, b ^ SIGN, false),
            Self::SubtractReverse => f32_add(b, a ^ SIGN, false),
            Self::Multiply => f32_multiply(a, b),
            Self::PackedConvert => unreachable!("packed conversion returned before the domain"),
        }
    }
}
