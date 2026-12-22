/// An operation and its span in the original byte stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodedInstruction {
    pub offset: usize,
    pub byte_len: usize,
    pub op: Op,
}

/// Decode the supported gfx1030 subset without applying the execution ABI.
///
/// AMD RDNA 2 ISA guide, Instruction Encoding. Identify the forms by bytes
/// and independently extract their variable fields.
///
/// # Errors
///
/// Returns the failing byte offset for an unsupported, truncated
/// or invalid instruction stream.
pub fn decode(code: &[u8]) -> Result<Vec<DecodedInstruction>, ReferenceError> {
    let mut program = Vec::new();
    let mut offset = 0;
    while let Some(bytes) = code.get(offset..).filter(|bytes| !bytes.is_empty()) {
        if bytes.len() < 8
            && bytes.len() >= 4
            && (((u32::from_le_bytes(bytes[..4].try_into().unwrap()) & 0xfc00_0000) == 0xe800_0000)
                || matches!(
                    u32::from_le_bytes(bytes[..4].try_into().unwrap()) & 0xfffc_0000,
                    0xe020_0000
                        | 0xe024_0000
                        | 0xe028_0000
                        | 0xe02c_0000
                        | 0xe030_0000
                        | 0xe060_0000
                        | 0xe068_0000
                        | 0xe070_0000
                ))
        {
            return Err(error(offset, "truncated buffer instruction"));
        }
        if bytes.len() >= 8 {
            let first = u32::from_le_bytes(bytes[..4].try_into().unwrap());
            if first & 0xfc00_0000 == 0xe800_0000 {
                let second = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
                let opcode = ((first >> 16) & 7) | (((second >> 21) & 1) << 3);
                let format = (first >> 19) & 0x7f;
                let components = match opcode & 3 {
                    0 => 1,
                    1 => 2,
                    3 => 4,
                    _ => 0,
                };
                let supported_format = matches!(
                    (components, format),
                    (1, 20..=22) | (2, 62..=64) | (4, 75..=77)
                );
                if opcode >= 8
                    || matches!(opcode, 2 | 6)
                    || first & 0xffff != 1 << 13
                    || second & 0xffe0_0000 != 0x8000_0000
                    || !supported_format
                {
                    return Err(error(offset, "unsupported MTBUF typed-buffer form"));
                }
                let index = bytes[4];
                let data = bytes[5];
                let resource = bytes[6] * 4;
                if resource > 102
                    || !data.is_multiple_of(components)
                    || data.checked_add(components - 1).is_none()
                {
                    return Err(error(offset, "unsupported MTBUF register operands"));
                }
                let op = if opcode < 4 {
                    Op::TypedLoad {
                        data,
                        index,
                        resource,
                        components,
                    }
                } else {
                    Op::TypedStore {
                        data,
                        index,
                        resource,
                        components,
                    }
                };
                program.push(DecodedInstruction {
                    offset,
                    byte_len: 8,
                    op,
                });
                offset += 8;
                continue;
            }
        }
        let (op, length) = match bytes {
            [
                0,
                flags @ (0x20 | 0x60),
                opcode @ (0x20 | 0x24 | 0x28 | 0x2c | 0x30 | 0x34 | 0x38 | 0x60 | 0x68 | 0x70
                | 0x74 | 0x78 | 0xc4 | 0xc8),
                0xe0,
                index,
                data,
                group @ 0..=25,
                0x80,
                ..,
            ] => {
                let (data, index, resource) = (*data, *index, *group * 4);
                let glc = *flags == 0x60;
                let op = match *opcode {
                    0x20 if !glc => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::U8,
                    },
                    0x24 if !glc => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::S8,
                    },
                    0x28 if !glc => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::U16,
                    },
                    0x2c if !glc => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::S16,
                    },
                    0x30 if !glc => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::Dword,
                    },
                    // ISA §§3.6.1/3.6.4: no VGPR alignment restriction on
                    // multiword loads; the destination span must be in range.
                    0x34 if !glc && data.checked_add(1).is_some() => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::Dwordx2,
                    },
                    0x38 if !glc && data.checked_add(3).is_some() => Op::Load {
                        data,
                        index,
                        resource,
                        width: BufferLoadWidth::Dwordx4,
                    },
                    0x60 if !glc => Op::Store {
                        data,
                        index,
                        resource,
                        width: BufferStoreWidth::Byte,
                    },
                    0x68 if !glc => Op::Store {
                        data,
                        index,
                        resource,
                        width: BufferStoreWidth::Short,
                    },
                    0x70 if !glc => Op::Store {
                        data,
                        index,
                        resource,
                        width: BufferStoreWidth::Dword,
                    },
                    0x74 if !glc && data.is_multiple_of(2) => Op::Store {
                        data,
                        index,
                        resource,
                        width: BufferStoreWidth::Dwordx2,
                    },
                    0x78 if !glc && data.is_multiple_of(4) => Op::Store {
                        data,
                        index,
                        resource,
                        width: BufferStoreWidth::Dwordx4,
                    },
                    0xc4 if data.is_multiple_of(2) => Op::AtomicCmpSwap {
                        data,
                        index,
                        resource,
                        returning: glc,
                    },
                    0xc8 => Op::AtomicAdd {
                        data,
                        index,
                        resource,
                        returning: glc,
                    },
                    _ => {
                        return Err(error(
                            offset,
                            "unsupported MUBUF operand alignment or cache bits",
                        ));
                    }
                };
                (op, 8)
            }
            // SCRATCH loads and stores (guide 9.5 and 12.18.2): signed
            // immediate offset, null SADDR 0x7d, no cache-control or LDS bits.
            [
                offset_lo,
                offset_seg,
                opcode @ (0x20 | 0x24 | 0x28 | 0x2c | 0x30 | 0x34 | 0x38 | 0x3c | 0x60 | 0x68
                | 0x70 | 0x74 | 0x78 | 0x7c),
                0xdc,
                addr,
                data,
                0x7d,
                vdst,
                ..,
            ] if offset_seg & 0xf0 == 0x40 => {
                let load = matches!(
                    opcode,
                    0x20 | 0x24 | 0x28 | 0x2c | 0x30 | 0x34 | 0x38 | 0x3c
                );
                let span = match opcode {
                    0x34 | 0x74 => 2,
                    0x3c | 0x7c => 3,
                    0x38 | 0x78 => 4,
                    _ => 1,
                };
                let load_kind = match opcode {
                    0x20 => ScratchLoadKind::U8,
                    0x24 => ScratchLoadKind::S8,
                    0x28 => ScratchLoadKind::U16,
                    0x2c => ScratchLoadKind::S16,
                    0x30 => ScratchLoadKind::Dword,
                    0x34 => ScratchLoadKind::Dwordx2,
                    0x3c => ScratchLoadKind::Dwordx3,
                    _ => ScratchLoadKind::Dwordx4,
                };
                let store_kind = match opcode {
                    0x60 => ScratchStoreKind::Byte,
                    0x68 => ScratchStoreKind::Short,
                    0x70 => ScratchStoreKind::Dword,
                    0x74 => ScratchStoreKind::Dwordx2,
                    0x7c => ScratchStoreKind::Dwordx3,
                    _ => ScratchStoreKind::Dwordx4,
                };
                if load && *data != 0 || !load && *vdst != 0 {
                    return Err(error(offset, "malformed scratch memory operands"));
                }
                let data = if load { *vdst } else { *data };
                if usize::from(data) + usize::from(span as u8) > 256 {
                    return Err(error(offset, "scratch register range exceeds the file"));
                }
                let raw = u16::from(*offset_lo) | (u16::from(*offset_seg & 0x0f) << 8);
                let imm = if raw & 0x800 != 0 {
                    (raw | 0xf000) as i16
                } else {
                    raw as i16
                };
                let op = if load {
                    Op::ScratchLoad {
                        data,
                        addr: *addr,
                        kind: load_kind,
                        imm,
                    }
                } else {
                    Op::ScratchStore {
                        data,
                        addr: *addr,
                        kind: store_kind,
                        imm,
                    }
                };
                (op, 8)
            }
            // FLAT/GLOBAL loads and stores (guide 13.1.x): zero immediate
            // offset, null SADDR 0x7d, no cache-control or LDS bits. SEG=0 is
            // flat and SEG=2 global; both share the synthetic flat space.
            [
                0,
                0x00 | 0x80,
                opcode @ (0x30 | 0x38 | 0x70 | 0x78),
                0xdc,
                addr,
                data,
                0x7d,
                vdst,
                ..,
            ] => {
                let load = matches!(opcode, 0x30 | 0x38);
                let dwords = if matches!(opcode, 0x38 | 0x78) { 4 } else { 1 };
                if load && *data != 0 || !load && *vdst != 0 {
                    return Err(error(offset, "malformed flat memory operands"));
                }
                let data = if load { *vdst } else { *data };
                if usize::from(data) + dwords > 256 || *addr == u8::MAX {
                    return Err(error(offset, "flat register range exceeds the file"));
                }
                let op = if load {
                    Op::FlatLoad {
                        data,
                        addr: *addr,
                        dwords: dwords as u8,
                    }
                } else {
                    Op::FlatStore {
                        data,
                        addr: *addr,
                        dwords: dwords as u8,
                    }
                };
                (op, 8)
            }
            [0x70, 0x3f, 0x8c, 0xbf, ..] => (Op::WaitRead, 4),
            [0x7f, 0xc0, 0x8c, 0xbf, ..] => (Op::WaitScalar, 4),
            [_, _, 0x20 | 0x24 | 0x28, 0xf4] => {
                return Err(error(offset, "truncated scalar load"));
            }
            // SMEM (guide 13.2.1): byte 3 is the encoding and opcode bits 6-7,
            // byte 2 the other opcode bits with GLC clear, SBASE and SDATA
            // across bytes 0 and 1. An even SBASE is an aligned quad.
            [
                low,
                middle @ 0..=0x1f,
                opcode @ (0x20 | 0x24 | 0x28),
                0xf4,
                first,
                second,
                third @ 0..=0x0f,
                selector,
                ..,
            ] if low & 1 == 0 && selector & 1 == 0 => {
                let dwords = 1 << ((opcode >> 2) & 3);
                let data = (middle << 2) | (low >> 6);
                let resource = (low & 0x3f) * 2;
                if data % dwords != 0 || data + dwords > 106 || resource > 100 {
                    return Err(error(offset, "unsupported scalar load registers"));
                }
                let register = match selector >> 1 {
                    125 => None,
                    register @ 0..=105 => Some(register),
                    _ => return Err(error(offset, "unsupported scalar load offset")),
                };
                let immediate = u32::from_le_bytes([*first, *second, *third, 0]);
                (
                    Op::ScalarLoad {
                        data,
                        resource,
                        offset: immediate,
                        register,
                        dwords,
                    },
                    8,
                )
            }
            [0x00, 0x00, 0xfd, 0xbb, ..] => (Op::WaitWrite, 4),
            [0x00, 0x00, 0x81, 0xbf, ..] => (Op::End, 4),
            [
                source,
                3,
                destination @ (0x80..=0xeb | 0xfc | 0xfe..=0xff),
                0xbe,
                tail @ ..,
            ] => {
                let (source, length) = decode_scalar(*source, tail, offset)?;
                (Op::ScalarMove(destination & 0x7f, source), length)
            }
            // SOP1: ENCODING 0b10_1111101 in bits 23-31, SDST in 16-22 (s0-s105
            // only), OP in 8-15.
            [
                source,
                op @ (7 | 11 | 13 | 15 | 17 | 19 | 21 | 23 | 25 | 26 | 52 | 60..=71),
                destination @ 0x80..=0xe9,
                0xbe,
                tail @ ..,
            ] => {
                let kind = match op {
                    7 => ScalarUnary::Not,
                    11 => ScalarUnary::ReverseBits,
                    13 => ScalarUnary::CountZeros,
                    15 => ScalarUnary::CountOnes,
                    17 => ScalarUnary::FindFirstZero,
                    19 => ScalarUnary::FindFirstOne,
                    21 => ScalarUnary::FindLastBit,
                    23 => ScalarUnary::FindLastSignBit,
                    25 => ScalarUnary::SignExtendByte,
                    26 => ScalarUnary::SignExtendShort,
                    // The twelve EXEC-writing forms of guide 12.3, printed
                    // pages 120-122.
                    60 => ScalarUnary::AndSaveExec,
                    61 => ScalarUnary::OrSaveExec,
                    62 => ScalarUnary::XorSaveExec,
                    63 => ScalarUnary::Andn2SaveExec,
                    64 => ScalarUnary::Orn2SaveExec,
                    65 => ScalarUnary::NandSaveExec,
                    66 => ScalarUnary::NorSaveExec,
                    67 => ScalarUnary::XnorSaveExec,
                    68 => ScalarUnary::Andn1SaveExec,
                    69 => ScalarUnary::Orn1SaveExec,
                    70 => ScalarUnary::Andn1Wrexec,
                    71 => ScalarUnary::Andn2Wrexec,
                    _ => ScalarUnary::Absolute,
                };
                // SAVEEXEC / WREXEC have their own operand domain. The eleven
                // integer unary forms in this subset cannot source VCC.
                if *op < 60 && matches!(source, 106 | 107) {
                    return Err(error(offset, "unsupported scalar unary VCC source"));
                }
                let (source, length) = decode_scalar(*source, tail, offset)?;
                (Op::ScalarUnary(kind, destination & 0x7f, source), length)
            }
            // SOPC: ENCODING 0b10_1111110 in bits 23-31, OP in 16-22 (guide
            // 13.1.4); 0-5 signed and 6-11 unsigned EQ, LG, GT, GE, LT, LE.
            [left, right, op @ 0..=11, 0xbf, tail @ ..] if (*left, *right) != (255, 255) => {
                let (left, left_length) = decode_scalar(*left, tail, offset)?;
                let (right, right_length) = decode_scalar(*right, tail, offset)?;
                // VOPC relation offsets: LT 1, EQ 2, LE 3, GT 4, NE 5, GE 6.
                let relation = [2, 5, 4, 6, 1, 3][usize::from(op % 6)];
                let comparison = Comparison {
                    offset: relation,
                    signed: *op < 6,
                };
                let op = if relation == 2 {
                    Op::CompareEqual(left, right)
                } else {
                    Op::ScalarCompare(comparison, left, right)
                };
                (op, left_length.max(right_length))
            }
            // SOPC bit tests (guide §12.4): opcodes 12-13 B32, 14-15 B64.
            [left, right, op @ 12..=15, 0xbf, ..]
                if (*op < 14 && *left <= 105
                    || *op >= 14 && *left <= 104 && left.is_multiple_of(2))
                    && *right <= 105 =>
            {
                (
                    Op::ScalarBitTest {
                        expected_bit: !op.is_multiple_of(2),
                        wide: *op >= 14,
                        src0: *left,
                        src1: *right,
                    },
                    4,
                )
            }
            // SOPC 64-bit unsigned equality compares (guide §12.4): opcodes 18-19.
            [left, right, op @ 18..=19, 0xbf, ..]
                if *left <= 104
                    && left.is_multiple_of(2)
                    && *right <= 104
                    && right.is_multiple_of(2) =>
            {
                (
                    Op::ScalarCompare64 {
                        not_equal: *op == 19,
                        src0: *left,
                        src1: *right,
                    },
                    4,
                )
            }
            // SOPK (guide 13.1.2): ENCODING 0b1011 in bits 28-31, OP 23-27,
            // SDST 16-22 (s0-s105 only), SIMM16 0-15. The format never takes
            // a literal dword (guide 12.2), so the word is always 4 bytes.
            [lo, hi, low, high @ 0xb0..=0xb8, ..]
                if low & 0x7f <= 105 && matches!((high & 0xf) << 1 | low >> 7, 0 | 2..=16) =>
            {
                let kind = match (high & 0xf) << 1 | low >> 7 {
                    0 => ScalarImmediate::Move,
                    2 => ScalarImmediate::ConditionalMove,
                    // EQ, LG, GT, GE, LT, LE as VOPC relation offsets (see SOPC).
                    op @ 3..=14 => ScalarImmediate::Compare(Comparison {
                        offset: [2, 5, 4, 6, 1, 3][usize::from((op - 3) % 6)],
                        signed: op <= 8,
                    }),
                    15 => ScalarImmediate::Add,
                    _ => ScalarImmediate::Multiply,
                };
                let simm16 = u16::from_le_bytes([*lo, *hi]);
                (Op::ScalarImmediate(kind, low & 0x7f, simm16), 4)
            }
            // SOP2: OP in bits 23-29, SDST in bits 16-22, SSRC1, SSRC0.
            [left, right, low, high @ 0x80..=0xbf, tail @ ..]
                if (*left, *right) != (255, 255)
                    && low & 0x7f <= 105
                    && matches!(
                        (high & 0x3f) << 1 | low >> 7,
                        0..=10 | 14 | 16 | 18 | 20 | 22 | 24 | 26 | 28 | 30 | 32 | 34
                            | 36 | 38..=40 | 44 | 46..=49 | 53 | 54
                    ) =>
            {
                let kind = match (high & 0x3f) << 1 | low >> 7 {
                    0 => ScalarAlu::Add,
                    1 => ScalarAlu::Subtract,
                    2 => ScalarAlu::AddSigned,
                    3 => ScalarAlu::SubtractSigned,
                    4 => ScalarAlu::AddWithCarry,
                    5 => ScalarAlu::SubtractWithBorrow,
                    6 => ScalarAlu::Minimum { signed: true },
                    7 => ScalarAlu::Minimum { signed: false },
                    8 => ScalarAlu::Maximum { signed: true },
                    9 => ScalarAlu::Maximum { signed: false },
                    10 => ScalarAlu::Select,
                    14 => ScalarAlu::And,
                    16 => ScalarAlu::Or,
                    18 => ScalarAlu::Xor,
                    20 => ScalarAlu::AndNot,
                    22 => ScalarAlu::OrNot,
                    24 => ScalarAlu::Nand,
                    26 => ScalarAlu::Nor,
                    28 => ScalarAlu::Xnor,
                    30 => ScalarAlu::ShiftLeft,
                    32 => ScalarAlu::ShiftRight,
                    34 => ScalarAlu::ArithmeticShiftRight,
                    36 => ScalarAlu::BitfieldMask,
                    38 => ScalarAlu::Multiply,
                    39 => ScalarAlu::BitfieldExtract { signed: false },
                    40 => ScalarAlu::BitfieldExtract { signed: true },
                    44 => ScalarAlu::AbsoluteDifference,
                    op @ 46..=49 => ScalarAlu::ShiftLeftAdd(op - 45),
                    53 => ScalarAlu::MultiplyHigh { signed: false },
                    _ => ScalarAlu::MultiplyHigh { signed: true },
                };
                let (left, left_length) = decode_scalar(*left, tail, offset)?;
                let (right, right_length) = decode_scalar(*right, tail, offset)?;
                (
                    Op::Scalar(kind, low & 0x7f, left, right),
                    left_length.max(right_length),
                )
            }
            [
                lo,
                hi,
                opcode @ (0x82 | 0x84 | 0x86 | 0x87 | 0x88 | 0x89),
                0xbf,
                ..,
            ] => {
                let words = i16::from_le_bytes([*lo, *hi]);
                let target = usize::try_from(offset as i64 + 4 + i64::from(words) * 4)
                    .map_err(|_| error(offset, "branch target is outside the stream"))?;
                (
                    Op::Branch {
                        target,
                        condition: match opcode {
                            0x84 => BranchCondition::SccZero,
                            0x86 => BranchCondition::VccZero,
                            0x87 => BranchCondition::VccNonzero,
                            0x88 => BranchCondition::ExecZero,
                            0x89 => BranchCondition::ExecNonzero,
                            _ => BranchCondition::Always,
                        },
                    },
                    4,
                )
            }
            [first, second, third, opcode, ..]
                if matches!(opcode & 0xfe, 0x2c | 0x30 | 0x34 | 0x36 | 0x38 | 0x3a)
                    && second & 1 != 0 =>
            {
                let kind = match opcode & 0xfe {
                    0x34 => VectorAlu::ShiftLeft,
                    0x2c => VectorAlu::ShiftRight,
                    0x30 => VectorAlu::ArithmeticShiftRight,
                    0x36 => VectorAlu::And,
                    0x38 => VectorAlu::Or,
                    _ => VectorAlu::Xor,
                };
                let dst = (third >> 1) | ((opcode & 1) << 7);
                let src1 = (second >> 1) | ((third & 1) << 7);
                (Op::Vector(kind, dst, *first, src1), 4)
            }
            // VOP3 masked bit count (opcodes 869/870; op bytes 0x65/0x66,
            // tag 0xd7): guide 12.12, printed page 184. The count reads
            // ThreadPosition, never an implicit EXEC operand; SRC0/SRC1
            // take the integer domain (VGPR, normal SGPR, vcc_lo, the EXEC
            // halves, inline integers -16..64 or one literal), unused
            // SRC2 is zero or inline zero, and every modifier is refused.
            [
                dst,
                modifier_byte,
                op_low @ (0x65 | 0x66),
                0xd7,
                lo,
                middle,
                hi,
                flags,
                tail @ ..,
            ] => {
                if *modifier_byte != 0 || flags >> 3 != 0 {
                    return Err(error(offset, "unsupported VOP3 mbcnt modifiers"));
                }
                if !matches!(
                    u16::from(hi >> 2) | (u16::from(flags & 7) << 6),
                    0 | 128
                ) {
                    return Err(error(offset, "unsupported VOP3 mbcnt SRC2 source"));
                }
                let selectors = [
                    u16::from(*lo) | (u16::from(middle & 1) << 8),
                    u16::from(middle >> 1) | (u16::from(hi & 3) << 7),
                ];
                let mut sources = [None, None];
                let mut literals = 0;
                for (index, selector) in selectors.into_iter().enumerate() {
                    sources[index] = match selector {
                        0..=106 | 126 | 127 => Some(CompareSource::Scalar(selector as u8)),
                        128..=192 => Some(CompareSource::Immediate(u32::from(selector - 128))),
                        193..=208 => Some(CompareSource::Immediate(
                            0u32.wrapping_sub(u32::from(selector - 192)),
                        )),
                        256..=511 => Some(CompareSource::Vector(selector as u8)),
                        255 => {
                            literals += 1;
                            let Some(bits) = tail
                                .get(..4)
                                .and_then(|word| <[u8; 4]>::try_from(word).ok())
                            else {
                                return Err(error(offset, "truncated VOP3 literal"));
                            };
                            Some(CompareSource::Immediate(u32::from_le_bytes(bits)))
                        }
                        _ => None,
                    };
                }
                if literals > 1 || sources.iter().any(Option::is_none) {
                    return Err(error(offset, "unsupported VOP3 mbcnt source"));
                }
                (
                    Op::VectorMbcnt {
                        dst: *dst,
                        hi: *op_low == 0x66,
                        src0: sources[0].unwrap(),
                        src1: sources[1].unwrap(),
                    },
                    if literals == 0 { 8 } else { 12 },
                )
            }
            // VOP3 V_MED3_F32 (opcode 343): three narrowed float sources with
            // per-source ABS/NEG; OP_SEL, CLAMP and OMOD are refused.
            [
                dst,
                modifier_byte,
                0x57,
                0xd5,
                lo,
                middle,
                hi,
                flags,
                tail @ ..,
            ] => {
                let abs = modifier_byte & 7;
                let neg = flags >> 5;
                if modifier_byte & 0xf8 != 0 || flags & 0x18 != 0 {
                    return Err(error(offset, "unsupported VOP3 output modifiers"));
                }
                let selectors = [
                    u16::from(*lo) | (u16::from(middle & 1) << 8),
                    u16::from(middle >> 1) | (u16::from(hi & 3) << 7),
                    u16::from(hi >> 2) | (u16::from(flags & 7) << 6),
                ];
                let mut sources = [None, None, None];
                let mut literals = 0;
                for (index, selector) in selectors.into_iter().enumerate() {
                    sources[index] = match selector {
                        0..=106 => Some(CompareSource::Scalar(selector as u8)),
                        256..=511 => Some(CompareSource::Vector(selector as u8)),
                        255 => {
                            literals += 1;
                            let Some(bits) = tail
                                .get(..4)
                                .and_then(|word| <[u8; 4]>::try_from(word).ok())
                            else {
                                return Err(error(offset, "truncated VOP3 literal"));
                            };
                            Some(CompareSource::Immediate(u32::from_le_bytes(bits)))
                        }
                        _ => None,
                    };
                }
                if literals > 1 || sources.iter().any(Option::is_none) {
                    return Err(error(offset, "unsupported VOP3 float source"));
                }
                (
                    Op::VectorTernaryVop3(
                        *dst,
                        sources[0].unwrap(),
                        sources[1].unwrap(),
                        sources[2].unwrap(),
                        abs,
                        neg,
                    ),
                    if literals == 0 { 8 } else { 12 },
                )
            }
            // VOP3 V_MUL_LEGACY_F32 (opcode 263 = VOP2 opcode 7 + 0x100):
            // the scoped form accepts VGPR, normal SGPR/vcc_lo and one literal
            // source, transports per-source ABS/NEG and refuses OP_SEL, CLAMP,
            // OMOD, inline constants, two literals and a nonzero SRC2 field.
            [
                dst,
                modifier_byte,
                7,
                0xd5,
                lo,
                middle,
                hi,
                flags,
                tail @ ..,
            ] => {
                let abs = modifier_byte & 7;
                let neg = flags >> 5;
                if modifier_byte & 0xf8 != 0 || flags & 0x18 != 0 {
                    return Err(error(offset, "unsupported VOP3 output modifiers"));
                }
                if abs & 4 != 0 || neg & 4 != 0 {
                    return Err(error(offset, "unsupported VOP3 SRC2 modifier"));
                }
                // SRC2 is unused by this two-source form; as in the decoder,
                // the zero selector (0) is admitted beside inline zero (128).
                if !matches!(u16::from(hi >> 2) | (u16::from(flags & 7) << 6), 0 | 128) {
                    return Err(error(offset, "unsupported VOP3 SRC2 source"));
                }
                let selectors = [
                    u16::from(*lo) | (u16::from(middle & 1) << 8),
                    u16::from(middle >> 1) | (u16::from(hi & 3) << 7),
                ];
                let mut sources = [None, None];
                let mut literals = 0;
                for (index, selector) in selectors.into_iter().enumerate() {
                    sources[index] = match selector {
                        0..=106 => Some(CompareSource::Scalar(selector as u8)),
                        256..=511 => Some(CompareSource::Vector(selector as u8)),
                        255 => {
                            literals += 1;
                            let Some(bits) = tail
                                .get(..4)
                                .and_then(|word| <[u8; 4]>::try_from(word).ok())
                            else {
                                return Err(error(offset, "truncated VOP3 literal"));
                            };
                            Some(CompareSource::Immediate(u32::from_le_bytes(bits)))
                        }
                        _ => None,
                    };
                }
                if literals > 1 || sources.iter().any(Option::is_none) {
                    return Err(error(offset, "unsupported VOP3 float source"));
                }
                (
                    Op::VectorFloatVop3(
                        VectorFloat::MultiplyLegacy,
                        *dst,
                        sources[0].unwrap(),
                        sources[1].unwrap(),
                        abs,
                        neg,
                    ),
                    if literals == 0 { 8 } else { 12 },
                )
            }
            // VOP3 binary16 arithmetic (opcodes 306-309): default modifier
            // fields only, narrowed float sources and SRC2 zero or inline zero.
            [
                dst,
                modifier_byte,
                op_low @ (0x32..=0x3a),
                0xd5,
                lo,
                middle,
                hi,
                flags,
                tail @ ..,
            ] => {
                if *modifier_byte != 0
                    || flags & 0xf8 != 0
                    || hi & 0xfc != 0
                    || !matches!(flags & 7, 0 | 2)
                {
                    return Err(error(offset, "unsupported VOP3 binary16 modifiers"));
                }
                let kind = match op_low {
                    0x32 => VectorF16::Add,
                    0x33 => VectorF16::Subtract,
                    0x34 => VectorF16::SubtractReverse,
                    0x35 => VectorF16::Multiply,
                    0x36 => VectorF16::MultiplyAdd,
                    0x39 => VectorF16::Maximum,
                    0x3a => VectorF16::Minimum,
                    _ => return Err(error(offset, "unsupported VOP3 binary16 opcode")),
                };
                let selectors = [
                    u16::from(*lo) | (u16::from(middle & 1) << 8),
                    u16::from(middle >> 1) | (u16::from(hi & 3) << 7),
                ];
                let mut sources = [None, None];
                let mut literals = 0;
                for (index, selector) in selectors.into_iter().enumerate() {
                    sources[index] = match selector {
                        0..=106 => Some(CompareSource::Scalar(selector as u8)),
                        256..=511 => Some(CompareSource::Vector(selector as u8)),
                        255 => {
                            literals += 1;
                            let Some(bits) = tail
                                .get(..4)
                                .and_then(|word| <[u8; 4]>::try_from(word).ok())
                            else {
                                return Err(error(offset, "truncated VOP3 literal"));
                            };
                            Some(CompareSource::Immediate(u32::from_le_bytes(bits)))
                        }
                        _ => None,
                    };
                }
                if literals > 1 || sources.iter().any(Option::is_none) {
                    return Err(error(offset, "unsupported VOP3 binary16 source"));
                }
                (
                    Op::VectorF16Vop3(kind, *dst, sources[0].unwrap(), sources[1].unwrap()),
                    if literals == 0 { 8 } else { 12 },
                )
            }
            // VOP3 three-source binary16 fused multiply-add (opcode 843):
            // default modifier fields and the narrowed float source domain.
            [
                dst,
                modifier_byte,
                op_low @ (0x4b | 0x51 | 0x54 | 0x57),
                0xd7,
                lo,
                middle,
                hi,
                flags,
                tail @ ..,
            ] => {
                if *modifier_byte != 0 || flags & 0xf8 != 0 {
                    return Err(error(offset, "unsupported VOP3 binary16 modifiers"));
                }
                let kind = match op_low {
                    0x4b => VectorF16Triple::Fma,
                    0x51 => VectorF16Triple::Min3,
                    0x54 => VectorF16Triple::Max3,
                    _ => VectorF16Triple::Med3,
                };
                let selectors = [
                    u16::from(*lo) | (u16::from(middle & 1) << 8),
                    u16::from(middle >> 1) | (u16::from(hi & 3) << 7),
                    u16::from(hi >> 2) | (u16::from(flags & 7) << 6),
                ];
                let mut sources = [None, None, None];
                let mut literals = 0;
                for (index, selector) in selectors.into_iter().enumerate() {
                    sources[index] = match selector {
                        0..=106 => Some(CompareSource::Scalar(selector as u8)),
                        256..=511 => Some(CompareSource::Vector(selector as u8)),
                        255 => {
                            literals += 1;
                            let Some(bits) = tail
                                .get(..4)
                                .and_then(|word| <[u8; 4]>::try_from(word).ok())
                            else {
                                return Err(error(offset, "truncated VOP3 literal"));
                            };
                            Some(CompareSource::Immediate(u32::from_le_bytes(bits)))
                        }
                        _ => None,
                    };
                }
                if literals > 1 || sources.iter().any(Option::is_none) {
                    return Err(error(offset, "unsupported VOP3 binary16 source"));
                }
                (
                    Op::VectorF16TernaryVop3(
                        kind,
                        *dst,
                        sources[0].unwrap(),
                        sources[1].unwrap(),
                        sources[2].unwrap(),
                    ),
                    if literals == 0 { 8 } else { 12 },
                )
            }
            // VOP3 binary16 bitwise pack (opcode 785): default modifier fields,
            // narrowed float sources and SRC2 zero or inline zero.
            [
                dst,
                modifier_byte,
                0x11,
                0xd7,
                lo,
                middle,
                hi,
                flags,
                tail @ ..,
            ] => {
                if *modifier_byte != 0
                    || flags & 0xf8 != 0
                    || hi & 0xfc != 0
                    || !matches!(flags & 7, 0 | 2)
                {
                    return Err(error(offset, "unsupported VOP3 binary16 modifiers"));
                }
                let mut sources = [None, None];
                let mut literals = 0;
                for (index, selector) in [
                    u16::from(*lo) | (u16::from(middle & 1) << 8),
                    u16::from(middle >> 1) | (u16::from(hi & 3) << 7),
                ]
                .into_iter()
                .enumerate()
                {
                    sources[index] = match selector {
                        0..=106 => Some(CompareSource::Scalar(selector as u8)),
                        256..=511 => Some(CompareSource::Vector(selector as u8)),
                        255 => {
                            literals += 1;
                            let Some(bits) = tail
                                .get(..4)
                                .and_then(|word| <[u8; 4]>::try_from(word).ok())
                            else {
                                return Err(error(offset, "truncated VOP3 literal"));
                            };
                            Some(CompareSource::Immediate(u32::from_le_bytes(bits)))
                        }
                        _ => None,
                    };
                }
                if literals > 1 || sources.iter().any(Option::is_none) {
                    return Err(error(offset, "unsupported VOP3 binary16 source"));
                }
                (
                    Op::VectorPackF16Vop3(*dst, sources[0].unwrap(), sources[1].unwrap()),
                    if literals == 0 { 8 } else { 12 },
                )
            }
            // VOP3 binary16 multiply by a power of two (opcode 315): default
            // modifier fields and the narrowed float source domain.
            [
                dst,
                modifier_byte,
                0x3b,
                0xd5,
                lo,
                middle,
                hi,
                flags,
                tail @ ..,
            ] => {
                if *modifier_byte != 0
                    || flags & 0xf8 != 0
                    || hi & 0xfc != 0
                    || !matches!(flags & 7, 0 | 2)
                {
                    return Err(error(offset, "unsupported VOP3 binary16 modifiers"));
                }
                let mut sources = [None, None];
                let mut literals = 0;
                for (index, selector) in [
                    u16::from(*lo) | (u16::from(middle & 1) << 8),
                    u16::from(middle >> 1) | (u16::from(hi & 3) << 7),
                ]
                .into_iter()
                .enumerate()
                {
                    sources[index] = match selector {
                        0..=106 => Some(CompareSource::Scalar(selector as u8)),
                        256..=511 => Some(CompareSource::Vector(selector as u8)),
                        255 => {
                            literals += 1;
                            let Some(bits) = tail
                                .get(..4)
                                .and_then(|word| <[u8; 4]>::try_from(word).ok())
                            else {
                                return Err(error(offset, "truncated VOP3 literal"));
                            };
                            Some(CompareSource::Immediate(u32::from_le_bytes(bits)))
                        }
                        _ => None,
                    };
                }
                if literals > 1 || sources.iter().any(Option::is_none) {
                    return Err(error(offset, "unsupported VOP3 binary16 source"));
                }
                (
                    Op::VectorLdexpF16Vop3(*dst, sources[0].unwrap(), sources[1].unwrap()),
                    if literals == 0 { 8 } else { 12 },
                )
            }
            // Guide §§12.7.1, 12.9.1, 12.12 and 13.3.4: VOP3A extends
            // VOP2 by 0x100 and preserves the VOPC opcode. This subset
            // fixes unused SRC2 to zero or inline 0 and excludes FP ABS/NEG/OMOD,
            // halfword OP_SEL, and CLAMP (integer saturation or FP compare
            // exceptions, §6.5).
            [
                dst,
                modifier_byte,
                op,
                tag @ 0xd4..=0xd7,
                lo,
                middle,
                hi,
                flags,
                ..,
            ] if middle & 1 != 0 => {
                let src0 = CompareSource::Vector(*lo);
                let src1 = (middle >> 1) | ((hi & 1) << 7);
                let abs = modifier_byte & 7;
                let neg = flags >> 5;
                let float = matches!(op, 0..=15);
                let opcode = u16::from(*op) | (u16::from(*tag & 3) << 8);
                let src2 = (hi >> 2) | ((flags & 3) << 6);
                let int3_valid =
                    *modifier_byte == 0 && flags >> 3 == 0 && hi & 2 != 0 && flags & 4 != 0;
                // SRC2 is the zero selector or inline zero (the decoder's
                // vop3_vgpr2_sources and vop3_cmp_vgpr2_sources admit 0 | 128;
                // with hi & 0xfc == 0 below, flags & 0x9f == 0x00 gives SRC2 0
                // and == 0x02 gives SRC2 128), OMOD/CLAMP/OP_SEL are clear, and
                // the unused third input has neither ABS nor NEG. For integer
                // compares every input modifier is clear as well.
                let modifiers_valid = matches!(flags & 0x9f, 0x00 | 0x02)
                    && hi & 0xfc == 0
                    && modifier_byte & 0xf8 == 0
                    && abs & 4 == 0
                    && neg & 4 == 0
                    && (float || (abs == 0 && neg == 0));
                // FP arithmetic ops tolerate CLAMP (modifier_byte bit 7):
                // per §6.5 clamp is integer saturation / FP-compare
                // exception behaviour, a no-op on FP ALU results — the
                // decoder's vop3_vgpr2_sources admits it there for guest
                // LLPC output. Compares and integer ops stay strict.
                let modifiers_valid_float_clamp = matches!(flags & 0x9f, 0x00 | 0x02)
                    && hi & 0xfc == 0
                    && modifier_byte & 0x78 == 0
                    && abs & 4 == 0
                    && neg & 4 == 0
                    && (float || (abs == 0 && neg == 0));
                match tag {
                    0xd5 if opcode == 257
                        && *modifier_byte == 0
                        && flags >> 3 == 0
                        && hi & 2 != 0
                        && src2 == 106 =>
                    {
                        (
                            Op::VectorInteger(VectorInteger::Select, *dst, src0, src1),
                            8,
                        )
                    }
                    0xd5 if matches!(opcode, 296..=298)
                        && *modifier_byte == 106
                        && flags >> 3 == 0
                        && hi & 2 != 0
                        && src2 == 106 =>
                    {
                        (
                            Op::VectorInteger(
                                VectorInteger::from_opcode(*op)
                                    .ok_or_else(|| error(offset, "unsupported VOP3SDST opcode"))?,
                                *dst,
                                src0,
                                src1,
                            ),
                            8,
                        )
                    }
                    0xd4 if modifiers_valid
                        && hi & 2 != 0
                        && src2 == 128
                        && matches!(
                            op,
                            128..=135 | 137..=142 | 160..=167 | 169..=174 | 192..=199 | 224..=231
                        )
                        && *dst <= 106
                        && (!matches!(op, 160..=167 | 224..=231)
                            || (*lo != 255 && src1 != 255)) =>
                    {
                        let (width, signed) = match op {
                            128..=135 => (CompareWidth::Word, true),
                            137..=142 => (CompareWidth::Half, true),
                            160..=167 => (CompareWidth::Double, true),
                            169..=174 => (CompareWidth::Half, false),
                            224..=231 => (CompareWidth::Double, false),
                            _ => (CompareWidth::Word, false),
                        };
                        (
                            Op::CompareVop3 {
                                dst: *dst,
                                comparison: Comparison {
                                    offset: op & 7,
                                    signed,
                                },
                                width,
                                src0,
                                src1,
                                abs,
                                neg,
                            },
                            8,
                        )
                    }
                    0xd4 if modifiers_valid
                        && hi & 2 != 0
                        && src2 == 128
                        && float
                        && *dst <= 106 =>
                    {
                        (
                            Op::CompareVop3 {
                                dst: *dst,
                                comparison: Comparison {
                                    offset: *op,
                                    signed: false,
                                },
                                width: CompareWidth::Binary32,
                                src0,
                                src1,
                                abs,
                                neg,
                            },
                            8,
                        )
                    }
                    0xd5..=0xd7
                        if int3_valid && VectorIntegerTernary::from_opcode(opcode).is_some() =>
                    {
                        (
                            Op::VectorIntegerTernary(
                                VectorIntegerTernary::from_opcode(opcode).unwrap(),
                                *dst,
                                *lo,
                                src1,
                                src2,
                            ),
                            8,
                        )
                    }
                    0xd5 if modifiers_valid_float_clamp
                        && hi & 2 != 0
                        && abs == 0
                        && neg == 0
                        && matches!(op, 3..=5 | 8 | 15 | 16) =>
                    {
                        let kind = VectorFloat::from_opcode(*op)
                            .ok_or_else(|| error(offset, "unsupported VOP3 opcode"))?;
                        (
                            Op::VectorFloatVop3(
                                kind,
                                *dst,
                                CompareSource::Vector(*lo),
                                CompareSource::Vector(src1),
                                0,
                                0,
                            ),
                            8,
                        )
                    }
                    // Unary VOP3: SRC1 (middle >> 1 == 0, hi & 3) and SRC2
                    // (via modifiers_valid) may each be 0 or 128, as in the
                    // decoder's vop3_unary_vgpr; only SRC0 is executed.
                    0xd5 if modifiers_valid
                        && abs == 0
                        && neg == 0
                        && matches!(
                            op,
                            133 | 134 | 138..=141 | 145..=148 | 161..=164 | 183..=187
                                | 208..=211 | 217..=223
                        )
                        && middle >> 1 == 0
                        && matches!(hi & 3, 0 | 1) =>
                    {
                        let kind = VectorUnary::from_opcode(*op - 128)
                            .ok_or_else(|| error(offset, "unsupported VOP3 opcode"))?;
                        (Op::VectorUnary(kind, *dst, src0), 8)
                    }
                    0xd5 if modifiers_valid
                        && hi & 2 != 0
                        && abs == 0
                        && neg == 0
                        && matches!(op, 22 | 24 | 26..=29) =>
                    {
                        let operator = match op {
                            22 => VectorAlu::ShiftRight,
                            24 => VectorAlu::ArithmeticShiftRight,
                            26 => VectorAlu::ShiftLeft,
                            27 => VectorAlu::And,
                            28 => VectorAlu::Or,
                            _ => VectorAlu::Xor,
                        };
                        (Op::Vector(operator, *dst, *lo, src1), 8)
                    }
                    0xd5 if modifiers_valid && hi & 2 != 0 && abs == 0 && neg == 0 && *op == 37 => {
                        (Op::Add(*dst, *lo, src1), 8)
                    }
                    0xd5 if modifiers_valid
                        && hi & 2 != 0
                        && abs == 0
                        && neg == 0
                        && !matches!(opcode, 257 | 296..=298) =>
                    {
                        (
                            Op::VectorInteger(
                                VectorInteger::from_opcode(*op)
                                    .ok_or_else(|| error(offset, "unsupported VOP3 opcode"))?,
                                *dst,
                                src0,
                                src1,
                            ),
                            8,
                        )
                    }
                    _ => return Err(error(offset, "unsupported VOP3 opcode or destination")),
                }
            }
            // VOPC (bits 31-25 = 0b0111110): SRC0 bits 0-8, VSRC1 bits 9-16, OP bits 17-24.
            [lo, packed, upper, tag @ 0x7c..=0x7d, tail @ ..]
                if CompareWidth::from_opcode(
                    (u16::from(*tag & 1) << 7) | u16::from(*upper >> 1),
                )
                .is_some() =>
            {
                let opcode = (u16::from(*tag & 1) << 7) | u16::from(*upper >> 1);
                let (comparison, width) = CompareWidth::from_opcode(opcode).unwrap();
                let vsrc1 = (packed >> 1) | ((upper & 1) << 7);
                let selector = u16::from(*lo) | (u16::from(packed & 1) << 8);
                // docs/shaders/vector-compare.md subset: no literal for 16-bit;
                // 64-bit takes v[n:n+1] (n <= 254), s[2k:2k+1] (k <= 52) or
                // an inline integer, with VSRC1 v[m:m+1] (m <= 254).
                let accepted = match width {
                    CompareWidth::Half => selector != 255,
                    CompareWidth::Word => true,
                    // No integer inline constant for a float compare (#786).
                    CompareWidth::Binary32 => !(128..=208).contains(&selector),
                    CompareWidth::Double => {
                        vsrc1 != 255
                            && matches!(selector, 0..=104 | 128..=208 | 256..=510)
                            && (selector >= 128 || selector % 2 == 0)
                    }
                };
                if !accepted {
                    return Err(error(offset, "unsupported VOPC source"));
                }
                let (src0, length) =
                    decode_vector_source(*lo, *packed, tail, offset, "unsupported VOPC source")?;
                let op = if width == CompareWidth::Word {
                    Op::Compare(comparison, src0, vsrc1)
                } else {
                    Op::WideCompare(comparison, width, src0, vsrc1)
                };
                (op, length)
            }
            // VOP2 binary32 forms (bit 31 = 0), same fields as the integer forms.
            [lo, packed, upper, tag @ 0x00..=0x7b, tail @ ..]
                if VectorFloat::from_opcode(tag >> 1).is_some() =>
            {
                let kind = VectorFloat::from_opcode(tag >> 1).unwrap();
                let dst = (upper >> 1) | ((tag & 1) << 7);
                let vsrc1 = (packed >> 1) | ((upper & 1) << 7);
                let selector = u16::from(*lo) | (u16::from(packed & 1) << 8);
                if (128..=208).contains(&selector) {
                    return Err(error(offset, "integer inline constant as binary32 source"));
                }
                let (src0, length) =
                    decode_vector_source(*lo, *packed, tail, offset, "unsupported VOP2 source")?;
                (Op::VectorFloat(kind, dst, src0, vsrc1), length)
            }
            // VOP2 binary16 forms: same fields; inline integer constants are
            // refused for the float source.
            [lo, packed, upper, tag @ 0x00..=0x7b, tail @ ..]
                if VectorF16::from_opcode(tag >> 1).is_some() =>
            {
                let kind = VectorF16::from_opcode(tag >> 1).unwrap();
                let dst = (upper >> 1) | ((tag & 1) << 7);
                let vsrc1 = (packed >> 1) | ((upper & 1) << 7);
                let selector = u16::from(*lo) | (u16::from(packed & 1) << 8);
                if (128..=208).contains(&selector) {
                    return Err(error(offset, "integer inline constant as binary16 source"));
                }
                let (src0, length) =
                    decode_vector_source(*lo, *packed, tail, offset, "unsupported VOP2 source")?;
                (Op::VectorF16(kind, dst, src0, vsrc1), length)
            }
            // VOP2 integer forms (bit 31 = 0): OP bits 25-30, VDST 17-24,
            // VSRC1 9-16, SRC0 0-8.
            [lo, packed, upper, tag @ 0x00..=0x7b, tail @ ..]
                if VectorInteger::from_opcode(tag >> 1).is_some() =>
            {
                let kind = VectorInteger::from_opcode(tag >> 1).unwrap();
                let dst = (upper >> 1) | ((tag & 1) << 7);
                let vsrc1 = (packed >> 1) | ((upper & 1) << 7);
                let (src0, length) =
                    decode_vector_source(*lo, *packed, tail, offset, "unsupported VOP2 source")?;
                (Op::VectorInteger(kind, dst, src0, vsrc1), length)
            }
            // PHOENIX_V70_READFIRSTLANE: VOP1 opcode 2 (bits 9-16), SDST in
            // bits 17-24 (s0-s105 only, as for the SOP1 forms).
            [lo, packed, upper, tag @ 0x7e..=0x7f, tail @ ..]
                if (packed >> 1) | ((upper & 1) << 7) == 2
                    && ((upper >> 1) | ((tag & 1) << 7)) <= 105 =>
            {
                let dst = (upper >> 1) | ((tag & 1) << 7);
                let (src0, length) =
                    decode_vector_source(*lo, *packed, tail, offset, "unsupported VOP1 source")?;
                (Op::ReadFirstLane(dst, src0), length)
            }
            // VOP1 integer forms (bits 31-25 = 0b0111111): VDST bits 17-24,
            // OP 9-16, SRC0 0-8.
            [lo, packed, upper, tag @ 0x7e..=0x7f, tail @ ..]
                if VectorUnary::from_opcode((packed >> 1) | ((upper & 1) << 7)).is_some() =>
            {
                let kind = VectorUnary::from_opcode((packed >> 1) | ((upper & 1) << 7)).unwrap();
                let dst = (upper >> 1) | ((tag & 1) << 7);
                let selector = u16::from(*lo) | (u16::from(packed & 1) << 8);
                if kind.is_float() && (128..=208).contains(&selector) {
                    return Err(error(offset, "integer inline constant as binary32 source"));
                }
                let (src0, length) =
                    decode_vector_source(*lo, *packed, tail, offset, "unsupported VOP1 source")?;
                (Op::VectorUnary(kind, dst, src0), length)
            }
            // v_swap_b32: SRC0 must be a VGPR (256-511), since it is written.
            [lo, packed, upper, tag @ 0x7e..=0x7f, ..]
                if (packed >> 1) | ((upper & 1) << 7) == 101 =>
            {
                if packed & 1 == 0 {
                    return Err(error(offset, "v_swap_b32 SRC0 is not a VGPR"));
                }
                (Op::Swap((upper >> 1) | ((tag & 1) << 7), *lo), 4)
            }
            [lo, packed, upper, tag @ 0x7e..=0x7f, tail @ ..]
                if packed & 0xfe == 2 && upper & 1 == 0 =>
            {
                let dst = (upper >> 1) | ((tag & 1) << 7);
                let selector = u16::from(*lo) | (u16::from(packed & 1) << 8);
                if selector <= 106 {
                    // VOP1 SRC0 0-105 selects a normal SGPR, 106 vcc_lo.
                    program.push(DecodedInstruction {
                        offset,
                        byte_len: 4,
                        op: Op::MoveScalar(dst, *lo),
                    });
                    offset += 4;
                    continue;
                }
                let (src, length) = match selector {
                    128..=192 => (Source::Immediate(u32::from(selector - 128)), 4),
                    193..=208 => (
                        Source::Immediate(0_u32.wrapping_sub(u32::from(selector - 192))),
                        4,
                    ),
                    242 => (Source::Immediate(1.0f32.to_bits()), 4),
                    255 => {
                        let literal = tail
                            .first_chunk::<4>()
                            .ok_or_else(|| error(offset, "truncated literal"))?;
                        (Source::Immediate(u32::from_le_bytes(*literal)), 8)
                    }
                    256..=511 => (Source::Register(*lo), 4),
                    _ => return Err(error(offset, "unsupported VOP1 source")),
                };
                (Op::Move(dst, src), length)
            }
            // VOP3P (guide 13.3.6, printed pages 263-265): ENCODING 0b110011
            // in byte 3, VDST in byte 0, the modifier byte 1 (OP_SEL_HI2
            // default 1, NEG_HI/OP_SEL/CLAMP clear), OP[6:0] in byte 2 and the
            // three 9-bit selectors, OP_SEL_HI and NEG in the second dword.
            [dst, mods, op, 0xcc..=0xcf, lo, middle, high, flags, ..] => {
                let f16 = matches!(op, 14..=18);
                let dot = matches!(op, 20..=25);
                // Byte 1 of the first word is bits 15:8: NEG_HI in 10:8,
                // OP_SEL in 13:11 (bit 3-5), OP_SEL_HI2 in 14 (bit 6) and
                // CLAMP in 15 (bit 7). The second word's flags byte carries
                // OP_SEL_HI for SRC1 (bit 4) and SRC2 (bit 3) and NEG in 5-7.
                let select_low = (*mods >> 3) & 7;
                let select_high =
                    ((*flags >> 3) & 1) | (((*flags >> 4) & 1) << 1) | (((*mods >> 6) & 1) << 2);
                let clamp = *mods & 0x80 != 0;
                let low_neg = (*flags >> 5) & 7;
                let high_neg = *mods & 7;
                if dot {
                    if *mods != 0x40 || *flags >> 3 != 3 {
                        return Err(error(offset, "unsupported VOP3P selection or clamp fields"));
                    }
                } else {
                    if !f16 && (low_neg != 0 || high_neg != 0) {
                        return Err(error(offset, "unsupported VOP3P negate modifiers"));
                    }
                    if clamp && !matches!(op, 0 | 2 | 3 | 9 | 10 | 11 | 14..=18) {
                        return Err(error(offset, "unsupported VOP3P clamp"));
                    }
                }
                let (select_low, select_high) = if !dot && !matches!(op, 0 | 9 | 14) {
                    (select_low & 0b011, (select_high & 0b011) | 0b100)
                } else {
                    (select_low, select_high)
                };
                let select = PackedSelect {
                    low: select_low,
                    high: select_high,
                    clamp,
                };
                let src0 = u16::from(*lo) | (u16::from(*middle & 1) << 8);
                let src1 = u16::from(*middle >> 1) | (u16::from(*high & 3) << 7);
                let src2 = u16::from(*high >> 2) | (u16::from(*flags & 7) << 6);
                // The batches read VGPRs only; the two-source forms keep the
                // unused SRC2 selector fields and source at their defaults.
                if src0 < 256 || src1 < 256 {
                    return Err(error(offset, "unsupported VOP3P source"));
                }
                if !dot && !matches!(op, 0 | 9 | 14) && !matches!(src2, 0 | 128) {
                    return Err(error(offset, "unsupported VOP3P SRC2 source"));
                }
                if f16 {
                    let kind = match op {
                        14 => None,
                        15 => Some(PackedF16::Add),
                        16 => Some(PackedF16::Mul),
                        17 => Some(PackedF16::Min),
                        18 => Some(PackedF16::Max),
                        _ => unreachable!("the VOP3P FP16 opcodes are 14-18"),
                    };
                    if let Some(kind) = kind {
                        (
                            Op::PackedF16(
                                kind, *dst, src0 as u8, src1 as u8, low_neg, high_neg, select,
                            ),
                            8,
                        )
                    } else {
                        if src2 < 256 {
                            return Err(error(offset, "unsupported VOP3P source"));
                        }
                        (
                            Op::PackedF16Fma(
                                *dst, src0 as u8, src1 as u8, src2 as u8, low_neg, high_neg, select,
                            ),
                            8,
                        )
                    }
                } else {
                    let dot = match op {
                        20 => Some(PackedDot::Dot2I16),
                        21 => Some(PackedDot::Dot2U16),
                        22 => Some(PackedDot::Dot4I8),
                        23 => Some(PackedDot::Dot4U8),
                        24 => Some(PackedDot::Dot8I4),
                        25 => Some(PackedDot::Dot8U4),
                        _ => None,
                    };
                    if let Some(dot) = dot {
                        if src2 < 256 {
                            return Err(error(offset, "unsupported VOP3P source"));
                        }
                        (
                            Op::PackedDot(dot, *dst, src0 as u8, src1 as u8, src2 as u8),
                            8,
                        )
                    } else {
                        let mad = matches!(op, 0 | 9);
                        let kind = match op {
                            0 => PackedAlu::MultiplyAddI16,
                            1 => PackedAlu::MultiplyLowU16,
                            2 => PackedAlu::AddI16,
                            3 => PackedAlu::SubI16,
                            4 => PackedAlu::ShiftLeftB16,
                            5 => PackedAlu::ShiftRightB16,
                            6 => PackedAlu::ArithmeticShiftRightI16,
                            7 => PackedAlu::MaxI16,
                            8 => PackedAlu::MinI16,
                            9 => PackedAlu::MultiplyAddU16,
                            10 => PackedAlu::AddU16,
                            11 => PackedAlu::SubU16,
                            12 => PackedAlu::MaxU16,
                            13 => PackedAlu::MinU16,
                            _ => return Err(error(offset, "unsupported VOP3P opcode")),
                        };
                        if mad {
                            if src2 < 256 {
                                return Err(error(offset, "unsupported VOP3P source"));
                            }
                            (
                                Op::PackedMad(
                                    kind, *dst, src0 as u8, src1 as u8, src2 as u8, select,
                                ),
                                8,
                            )
                        } else {
                            (Op::Packed(kind, *dst, src0 as u8, src1 as u8, select), 8)
                        }
                    }
                }
            }
            // DS indexed forms (guide 13.5): bit 16 is reserved clear and bit
            // 17 GDS is outside the LDS subset. The second word is byte-wise
            // ADDR, DATA0, DATA1, VDST.
            [offset0, offset1, op_lo, op_hi, addr, data0, data1, vdst, ..]
                if op_hi & 0xfc == 0xd8 && op_lo & 3 == 0 =>
            {
                let opcode = ((op_hi & 3) << 6) | (op_lo >> 2);
                let combined = u16::from_le_bytes([*offset0, *offset1]);
                let op = match opcode {
                    53 if *data0 == 0 && *data1 == 0 => {
                        if combined >> 13 == 6 && combined % 32 != 0 {
                            return Err(error(offset, "unsupported masked DS_SWIZZLE rotate"));
                        }
                        Op::DataShareSwizzle {
                            dst: *vdst,
                            data: *addr,
                            pattern: combined,
                        }
                    }
                    178 | 179 if *data1 == 0 => Op::DataSharePermute {
                        dst: *vdst,
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                        scatter: opcode == 178,
                    },
                    176 if *addr == 0 && *data1 == 0 && *vdst == 0 => Op::DataShareWriteAddTid {
                        data0: *data0,
                        offset: combined,
                    },
                    177 if *addr == 0 && *data0 == 0 && *data1 == 0 => Op::DataShareReadAddTid {
                        dst: *vdst,
                        offset: combined,
                    },
                    12 | 16 | 17 | 44 | 45 | 48 | 49
                        if (opcode != 45 || *data1 == 0) && (opcode >= 44 || *vdst == 0) =>
                    {
                        let op = match opcode {
                            12 | 44 => DataShareExchangeOp::MaskedOr,
                            16 | 48 => DataShareExchangeOp::CompareStore,
                            17 | 49 => DataShareExchangeOp::CompareStoreF32,
                            _ => DataShareExchangeOp::Exchange,
                        };
                        Op::DataShareAtomicExchange {
                            op,
                            dst: (opcode >= 44).then_some(*vdst),
                            addr: *addr,
                            data0: *data0,
                            data1: (opcode != 45).then_some(*data1),
                            offset: combined,
                        }
                    }
                    1..=4 | 33..=36 if *data1 == 0 && (opcode >= 33 || *vdst == 0) => {
                        let op = match opcode {
                            1 | 33 => DataShareArithmeticOp::Sub,
                            2 | 34 => DataShareArithmeticOp::Rsub,
                            3 | 35 => DataShareArithmeticOp::Inc,
                            _ => DataShareArithmeticOp::Dec,
                        };
                        Op::DataShareAtomicArithmetic {
                            op,
                            dst: (opcode >= 33).then_some(*vdst),
                            addr: *addr,
                            data0: *data0,
                            offset: combined,
                        }
                    }
                    5..=8 | 37..=40 if *data1 == 0 && (opcode >= 37 || *vdst == 0) => {
                        let op = match opcode {
                            5 | 37 => DataShareMinMaxOp::MinI32,
                            6 | 38 => DataShareMinMaxOp::MaxI32,
                            7 | 39 => DataShareMinMaxOp::MinU32,
                            _ => DataShareMinMaxOp::MaxU32,
                        };
                        Op::DataShareAtomicMinMax {
                            op,
                            dst: (opcode >= 37).then_some(*vdst),
                            addr: *addr,
                            data0: *data0,
                            offset: combined,
                        }
                    }
                    9..=11 | 41..=43 if *data1 == 0 && (opcode >= 41 || *vdst == 0) => {
                        let op = match opcode {
                            9 | 41 => DataShareBitwiseOp::And,
                            10 | 42 => DataShareBitwiseOp::Or,
                            _ => DataShareBitwiseOp::Xor,
                        };
                        Op::DataShareAtomicBitwise {
                            op,
                            dst: (opcode >= 41).then_some(*vdst),
                            addr: *addr,
                            data0: *data0,
                            offset: combined,
                        }
                    }
                    0 => Op::DataShareAtomicAdd {
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                    },
                    21 | 85 if *data1 == 0 && (opcode == 85 || *vdst == 0) => {
                        Op::DataShareAtomicAddF32 {
                            dst: (opcode == 85).then_some(*vdst),
                            addr: *addr,
                            data0: *data0,
                            offset: combined,
                        }
                    }
                    13 => Op::DataShareWrite {
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                    },
                    30 if *data1 == 0 && *vdst == 0 => Op::DataShareWriteNarrow {
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                        width: DataShareWriteWidth::Byte,
                    },
                    31 if *data1 == 0 && *vdst == 0 => Op::DataShareWriteNarrow {
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                        width: DataShareWriteWidth::Halfword,
                    },
                    160 | 161 if *data1 == 0 && *vdst == 0 => Op::DataShareWriteD16High {
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                        width: if opcode == 160 {
                            DataShareWriteWidth::Byte
                        } else {
                            DataShareWriteWidth::Halfword
                        },
                    },
                    14 | 15 if opcode == 14 || *vdst == 0 => Op::DataShareWrite2 {
                        addr: *addr,
                        data0: *data0,
                        data1: *data1,
                        offset0: *offset0,
                        offset1: *offset1,
                        stride_bytes: if opcode == 15 { 256 } else { 4 },
                    },
                    32 => Op::DataShareAtomicAddReturn {
                        dst: *vdst,
                        addr: *addr,
                        data0: *data0,
                        offset: combined,
                    },
                    54 => Op::DataShareRead {
                        dst: *vdst,
                        addr: *addr,
                        offset: combined,
                    },
                    57..=60 => {
                        if *data0 != 0 || *data1 != 0 {
                            return Err(error(
                                offset,
                                "DS narrow read opcode requires DATA0 == 0 && DATA1 == 0",
                            ));
                        }
                        Op::DataShareReadNarrow {
                            dst: *vdst,
                            addr: *addr,
                            offset: combined,
                            width: match opcode {
                                57 => DataShareReadWidth::I8,
                                58 => DataShareReadWidth::U8,
                                59 => DataShareReadWidth::I16,
                                60 => DataShareReadWidth::U16,
                                _ => unreachable!(),
                            },
                        }
                    }
                    162..=167 if *data0 == 0 && *data1 == 0 => Op::DataShareReadD16 {
                        dst: *vdst,
                        addr: *addr,
                        offset: combined,
                        width: match opcode {
                            162 | 163 => DataShareReadWidth::U8,
                            164 | 165 => DataShareReadWidth::I8,
                            166 | 167 => DataShareReadWidth::U16,
                            _ => unreachable!(),
                        },
                        high: opcode & 1 != 0,
                    },
                    46 | 47 if *vdst != u8::MAX => Op::DataShareAtomicExchange2 {
                        dst: *vdst,
                        addr: *addr,
                        data0: *data0,
                        data1: *data1,
                        offset0: *offset0,
                        offset1: *offset1,
                        stride_bytes: if opcode == 47 { 256 } else { 4 },
                    },
                    77 | 222 | 223 if *data1 == 0 && *vdst == 0 => {
                        let dwords = match opcode {
                            77 => 2,
                            222 => 3,
                            _ => 4,
                        };
                        if u16::from(*data0) + u16::from(dwords) > 256 {
                            return Err(error(offset, "wide DS store source exceeds v255"));
                        }
                        Op::DataShareWriteWide {
                            addr: *addr,
                            data0: *data0,
                            offset: combined,
                            dwords,
                        }
                    }
                    118 | 254 | 255 if *data0 == 0 && *data1 == 0 => {
                        let dwords = match opcode {
                            118 => 2,
                            254 => 3,
                            _ => 4,
                        };
                        if u16::from(*vdst) + u16::from(dwords) > 256 {
                            return Err(error(offset, "wide DS load destination exceeds v255"));
                        }
                        Op::DataShareReadWide {
                            dst: *vdst,
                            addr: *addr,
                            offset: combined,
                            dwords,
                        }
                    }
                    78 | 79 if *vdst == 0 => {
                        if *data0 == u8::MAX || (*offset0 != *offset1 && *data1 == u8::MAX) {
                            return Err(error(offset, "qword DS source pair exceeds v255"));
                        }
                        Op::DataShareWrite2Wide {
                            addr: *addr,
                            data0: *data0,
                            data1: *data1,
                            offset0: *offset0,
                            offset1: *offset1,
                            stride_bytes: if opcode == 79 { 512 } else { 8 },
                        }
                    }
                    119 | 120 if *data0 == 0 && *data1 == 0 && *vdst <= 252 => {
                        Op::DataShareRead2Wide {
                            dst: *vdst,
                            addr: *addr,
                            offset0: *offset0,
                            offset1: *offset1,
                            stride_bytes: if opcode == 120 { 512 } else { 8 },
                        }
                    }
                    55 | 56 if *vdst != u8::MAX && (opcode == 55 || *data0 == 0 && *data1 == 0) => {
                        Op::DataShareRead2 {
                            dst: *vdst,
                            addr: *addr,
                            offset0: *offset0,
                            offset1: *offset1,
                            stride_bytes: if opcode == 56 { 256 } else { 4 },
                        }
                    }
                    _ => return Err(error(offset, "unsupported DS opcode or destination")),
                };
                (op, 8)
            }
            [_, _, _, tag, ..] if tag & 0xfc == 0xd8 => {
                return Err(error(offset, "unsupported DS encoding"));
            }
            [0, 0, 0x8a, 0xbf, ..] => (Op::Barrier, 4),
            // MIMG (guide 8.2 and 13.9 Table 100, printed page 277): byte 3
            // carries the ENCODING 0b111100 and opcode bit 6; byte 2 the low
            // six bits and byte 0 its high bit. Non-NSA is two dwords.
            [low, flags, op_lo, encoding, vaddr, vdata, srsrc, ssamp, ..]
                if encoding & 0xfe == 0xf0 =>
            {
                let opcode = u16::from(*low & 1) << 7
                    | u16::from(encoding & 1) << 6
                    | u16::from(*op_lo >> 2);
                enum MimgKind {
                    Load { explicit_mip: bool },
                    Store { explicit_mip: bool },
                    ResInfo,
                    Sample { explicit_lod: bool, biased: bool },
                    SampleD,
                    Gather4,
                }
                let kind = match opcode {
                    0 => MimgKind::Load {
                        explicit_mip: false,
                    },
                    1 => MimgKind::Load { explicit_mip: true },
                    8 => MimgKind::Store {
                        explicit_mip: false,
                    },
                    9 => MimgKind::Store { explicit_mip: true },
                    14 => MimgKind::ResInfo,
                    36 => MimgKind::Sample {
                        explicit_lod: true,
                        biased: false,
                    },
                    34 => MimgKind::SampleD,
                    37 => MimgKind::Sample {
                        explicit_lod: true,
                        biased: true,
                    },
                    39 => MimgKind::Sample {
                        explicit_lod: false,
                        biased: false,
                    },
                    64 => MimgKind::Gather4,
                    _ => return Err(error(offset, "unsupported MIMG opcode")),
                };
                let typed = matches!(
                    kind,
                    MimgKind::Load { .. } | MimgKind::Store { .. } | MimgKind::ResInfo
                );
                // Bounded scope (guide Table 41, printed page 69): non-NSA, DIM
                // 2D, DLC/GLC/DA/R128/TFE/LWE clear, a nonzero DMASK, and clear
                // reserved/A16/D16 bits. Samples require normalized addressing
                // (UNORM clear); integer texel loads require UNORM set.
                let dmask = *flags & 0xf;
                let expected_flags = if typed { 0x10 } else { 0 };
                if *low & 0xfe != 0x08
                    || *flags & 0xf0 != expected_flags
                    || dmask == 0
                    || (matches!(kind, MimgKind::ResInfo) && dmask != 0xf)
                    || (matches!(kind, MimgKind::Gather4) && !dmask.is_power_of_two())
                    || *op_lo & 0x3 != 0
                    || *ssamp & 0xfc != 0
                {
                    return Err(error(offset, "unsupported MIMG encoding or data mask"));
                }
                let resource = (*srsrc & 0x1f) * 4;
                let sampler = ((*srsrc >> 5) | ((*ssamp & 0x3) << 3)) * 4;
                if resource > 98 || (!typed && sampler > 102) || (typed && sampler != 0) {
                    return Err(error(offset, "unsupported MIMG descriptor registers"));
                }
                let address_dwords = match kind {
                    MimgKind::Load { explicit_mip } if explicit_mip => 3,
                    MimgKind::Load { .. } => 2,
                    MimgKind::Store { explicit_mip } if explicit_mip => 3,
                    MimgKind::Store { .. } => 2,
                    MimgKind::ResInfo => 1,
                    MimgKind::Gather4 => 2,
                    MimgKind::SampleD => 6,
                    MimgKind::Sample { explicit_lod, .. } if explicit_lod => 3,
                    MimgKind::Sample { .. } => 2,
                };
                let data_dwords = if matches!(kind, MimgKind::Gather4) {
                    4
                } else {
                    dmask.count_ones()
                };
                let data_end = u32::from(*vdata) + data_dwords;
                let address_end = u32::from(*vaddr) + address_dwords;
                if data_end > 256 || address_end > 256 {
                    return Err(error(offset, "unsupported MIMG register span"));
                }
                (
                    match kind {
                        MimgKind::Load { explicit_mip } => Op::ImageLoad {
                            dst: *vdata,
                            coord: *vaddr,
                            resource,
                            dmask,
                            explicit_mip,
                        },
                        MimgKind::Store { explicit_mip } => Op::ImageStore {
                            data: *vdata,
                            coord: *vaddr,
                            resource,
                            dmask,
                            explicit_mip,
                        },
                        MimgKind::ResInfo => Op::ImageGetResInfo {
                            dst: *vdata,
                            coord: *vaddr,
                            resource,
                            dmask,
                        },
                        MimgKind::SampleD => Op::ImageSampleD {
                            dst: *vdata,
                            coord: *vaddr,
                            resource,
                            sampler,
                            dmask,
                        },
                        MimgKind::Gather4 => Op::ImageGather4 {
                            dst: *vdata,
                            coord: *vaddr,
                            resource,
                            sampler,
                            dmask,
                        },
                        MimgKind::Sample {
                            explicit_lod,
                            biased,
                        } => Op::ImageSample {
                            dst: *vdata,
                            coord: *vaddr,
                            resource,
                            sampler,
                            dmask,
                            explicit_lod,
                            biased,
                        },
                    },
                    8,
                )
            }
            _ => {
                return Err(error(
                    offset,
                    "unsupported or truncated gfx1030 instruction",
                ));
            }
        };
        program.push(DecodedInstruction {
            offset,
            byte_len: length,
            op,
        });
        offset += length;
    }
    for instruction in &program {
        if let Op::Branch { target, .. } = instruction.op
            && program
                .binary_search_by_key(&target, |item| item.offset)
                .is_err()
        {
            return Err(error(
                instruction.offset,
                "branch target is not an instruction boundary",
            ));
        }
    }
    Ok(program)
}

fn decode_scalar(
    selector: u8,
    tail: &[u8],
    offset: usize,
) -> Result<(Source, usize), ReferenceError> {
    match selector {
        0..=107 => Ok((Source::Register(selector), 4)),
        128..=192 => Ok((Source::Immediate(u32::from(selector - 128)), 4)),
        193..=208 => Ok((
            Source::Immediate(0u32.wrapping_sub(u32::from(selector - 192))),
            4,
        )),
        255 => {
            let literal = tail
                .first_chunk::<4>()
                .ok_or_else(|| error(offset, "truncated scalar literal"))?;
            Ok((Source::Immediate(u32::from_le_bytes(*literal)), 8))
        }
        _ => Err(error(offset, "unsupported scalar source")),
    }
}

/// A vector SRC0 selector (bits 0-8: `lo` and bit 0 of `packed`): s0-s105 or
/// `vcc_lo` (106), an inline integer, a literal dword from `tail`, or a VGPR.
fn decode_vector_source(
    lo: u8,
    packed: u8,
    tail: &[u8],
    offset: usize,
    unsupported: &'static str,
) -> Result<(CompareSource, usize), ReferenceError> {
    let selector = u16::from(lo) | (u16::from(packed & 1) << 8);
    Ok(match selector {
        0..=106 => (CompareSource::Scalar(lo), 4),
        128..=192 => (CompareSource::Immediate(u32::from(selector - 128)), 4),
        193..=208 => (
            CompareSource::Immediate(0_u32.wrapping_sub(u32::from(selector - 192))),
            4,
        ),
        255 => {
            let literal = tail
                .first_chunk::<4>()
                .ok_or_else(|| error(offset, "truncated literal"))?;
            (CompareSource::Immediate(u32::from_le_bytes(*literal)), 8)
        }
        256..=511 => (CompareSource::Vector(lo), 4),
        _ => return Err(error(offset, unsupported)),
    })
}
