
/// Whether the graphics stages accept a VOP1 unary form. The half and
/// binary32/integer conversions, the bit operations and the binary32 rounding
/// forms are accepted; other unary forms are left to the compute path.
fn graphics_unary(op: VectorUnaryOp) -> bool {
    matches!(
        op,
        VectorUnaryOp::NotB32
            | VectorUnaryOp::BfrevB32
            | VectorUnaryOp::FfbhU32
            | VectorUnaryOp::FfblB32
            | VectorUnaryOp::FfbhI32
            | VectorUnaryOp::TruncF32
            | VectorUnaryOp::CeilF32
            | VectorUnaryOp::RndneF32
            | VectorUnaryOp::FloorF32
            | VectorUnaryOp::CvtF32I32
            | VectorUnaryOp::CvtF32U32
            | VectorUnaryOp::CvtF32Ubyte0
            | VectorUnaryOp::CvtF32Ubyte1
            | VectorUnaryOp::CvtF32Ubyte2
            | VectorUnaryOp::CvtF32Ubyte3
            | VectorUnaryOp::ConvertF16ToF32
            | VectorUnaryOp::ConvertF32ToF16
            | VectorUnaryOp::ConvertU16ToF16
            | VectorUnaryOp::ConvertI16ToF16
            | VectorUnaryOp::ConvertF16ToU16
            | VectorUnaryOp::ConvertF16ToI16
            | VectorUnaryOp::ConvertF32ToU32
            | VectorUnaryOp::ConvertF32ToI32
            | VectorUnaryOp::ConvertRpiF32ToI32
            | VectorUnaryOp::ConvertFlrF32ToI32
            | VectorUnaryOp::ConvertI4ToF32
            | VectorUnaryOp::TruncateF16
            | VectorUnaryOp::FloorF16
            | VectorUnaryOp::CeilingF16
            | VectorUnaryOp::RoundNearestEvenF16
            | VectorUnaryOp::SatPackU8I16
            | VectorUnaryOp::FractF16
            | VectorUnaryOp::FrexpMantF16
            | VectorUnaryOp::FrexpExpI16F16
            | VectorUnaryOp::FractF32
            | VectorUnaryOp::FrexpMantF32
            | VectorUnaryOp::FrexpExpI32F32
    )
}

/// Whether any emitted value needs the packed binary16 helper blocks.
fn uses_packed_f16(stage: &StageIr) -> bool {
    stage
        .values
        .iter()
        .any(|(_, op)| matches!(op, Op::PackedF16 { .. }))
}

/// Whether any emitted value widens or narrows binary16.
fn uses_half_conversion(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Unary(
                VectorUnary::ConvertF16ToF32
                    | VectorUnary::ConvertF32ToF16
                    | VectorUnary::ConvertF16ToU16
                    | VectorUnary::ConvertF16ToI16,
                _
            )
        )
    })
}

/// Whether any emitted value converts a 16-bit integer to binary16.
fn uses_integer_to_half(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Unary(
                VectorUnary::ConvertU16ToF16 | VectorUnary::ConvertI16ToF16,
                _
            )
        )
    })
}

/// Whether any emitted value needs the integer dot-product helper block.
fn uses_dots(stage: &StageIr) -> bool {
    stage
        .values
        .iter()
        .any(|(_, op)| matches!(op, Op::PackedDot(..)))
}

/// Whether any emitted value needs the binary16 median helper.
fn uses_half_med3(stage: &StageIr) -> bool {
    stage
        .values
        .iter()
        .any(|(_, op)| matches!(op, Op::F16Med3(..)))
}

/// Whether any emitted value needs the binary16 power-of-two scaling helper.
fn uses_half_ldexp(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Binary(Binary::Vector(operation), _, _) if operation.is_ldexp_f16()
        )
    })
}

/// Whether any emitted value needs the binary16 arithmetic helpers.
fn uses_half_binary(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| match op {
        Op::Binary(Binary::Vector(operation), _, _) => operation.is_f16(),
        Op::F16Fma(..) | Op::F16Min3(..) | Op::F16Max3(..) | Op::F16Med3(..) => true,
        _ => false,
    })
}

/// Whether any emitted value needs the binary16 integral-rounding helpers.
fn uses_half_rounding(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Unary(
                VectorUnary::TruncateF16
                    | VectorUnary::FloorF16
                    | VectorUnary::CeilingF16
                    | VectorUnary::RoundNearestEvenF16,
                _
            )
        )
    })
}

/// Whether any emitted value needs the binary16 fract/frexp helper block.
fn uses_half_fract(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Unary(
                VectorUnary::FractF16 | VectorUnary::FrexpMantF16 | VectorUnary::FrexpExpI16F16,
                _
            )
        )
    })
}

/// Whether any emitted value needs the binary32 fract/frexp helper block.
fn uses_f32_fract(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Unary(
                VectorUnary::FractF32 | VectorUnary::FrexpMantF32 | VectorUnary::FrexpExpI32F32,
                _
            )
        )
    })
}

/// Whether any emitted value needs the binary32/integer conversion helpers.
fn uses_float_int(stage: &StageIr) -> bool {
    stage.values.iter().any(|(_, op)| {
        matches!(
            op,
            Op::Unary(
                VectorUnary::ConvertF32ToU32
                    | VectorUnary::ConvertF32ToI32
                    | VectorUnary::ConvertRpiF32ToI32
                    | VectorUnary::ConvertFlrF32ToI32
                    | VectorUnary::ConvertI4ToF32,
                _
            )
        )
    })
}


// PHOENIX_V70_VGPR_EFFECTS: conservative VGPR read/write spans for the
// straight-line lifter. Used by interpolation phase lifetimes (a pending
// first phase must not be clobbered) and pixel VGPR0/VGPR1 liveness (the
// barycentric inputs may be overwritten only after their last read).
// An unrecognized shape reports reads as incomplete and writes as the full
// register file, so callers stay conservative.
fn phoenix_v70_source_reads(source: VectorSource, out: &mut Vec<u8>) {
    if let VectorSource::Register(r) = source { out.push(r); }
}

fn phoenix_v70_vgpr_reads(instruction: Instruction) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    match instruction {
        Instruction::VectorUnaryVop3 { src, .. } => out.push(src),
        Instruction::VectorUnary { src, .. } => phoenix_v70_source_reads(src, &mut out),
        Instruction::VectorPackF16Vop3 { src0, src1, .. }
        | Instruction::VectorLdexpF16Vop3 { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out);
        }
        Instruction::VectorF16TernaryVop3 { src0, src1, src2, .. } => { phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out); phoenix_v70_source_reads(src2, &mut out); }
        Instruction::VectorF16AluVop3 { src0, src1, dst, .. } => { phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out); if matches!(instruction, Instruction::VectorF16AluVop3 { op: xenora_decoder::VectorF16Vop3Op::FmacF16, .. }) { out.push(dst); } }
        Instruction::VectorPackedFloatVop3 { src0, src1, .. }
        | Instruction::VectorPackedVop3 { src0, src1, .. } => out.extend([src0, src1]),
        Instruction::VectorPackedFloatTernaryVop3 { src0, src1, src2, .. }
        | Instruction::VectorPackedMadVop3 { src0, src1, src2, .. }
        | Instruction::VectorPackedDotVop3 { src0, src1, src2, .. } => out.extend([src0, src1, src2]),
        Instruction::MoveB32 { src, .. } => phoenix_v70_source_reads(src, &mut out),
        Instruction::VectorAlu { src0, src1, .. } => { phoenix_v70_source_reads(src0, &mut out); out.push(src1); }
        Instruction::VectorBinaryMixedVop3 { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out);
        }
        Instruction::VectorIntegerMixedVop3 { src0, src1, src2, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out); phoenix_v70_source_reads(src2, &mut out);
        }
        Instruction::VectorIntegerTernaryVop3 { src0, src1, src2, .. } => out.extend([src0, src1, src2]),
        Instruction::VectorFloatAluVop3 { src0, src1, .. }
        | Instruction::NativeBinaryF32Vop3 { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out);
        }
        Instruction::NativeFmaF32 { sources, .. } => {
            for source in sources { phoenix_v70_source_reads(source, &mut out); }
        }
        Instruction::NativeFmacF32 { dst, src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out); out.push(dst);
        }
        Instruction::NativeFloatTriple { sources, .. } => out.extend(sources),
        Instruction::NativeFloatTripleMixed { sources, .. } => {
            for source in sources { phoenix_v70_source_reads(source, &mut out); }
        }
        Instruction::NativeRcpF32 { src, .. } | Instruction::NativeSqrtF32 { src, .. }
        | Instruction::NativeCosF32 { src, .. } | Instruction::NativeSinF32 { src, .. }
        | Instruction::NativeReadFirstLane { src, .. } => phoenix_v70_source_reads(src, &mut out),
        Instruction::NativeCmpVop3Mixed { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out);
        }
        Instruction::VectorCompare { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); out.push(src1);
        }
        Instruction::BufferLoad { index, .. } => out.push(index),
        Instruction::ImageSampleLz { coord, .. } => out.extend([coord, coord.wrapping_add(1)]),
        Instruction::ImageLoad { coord, array_coord, .. } => {
            out.extend([coord, coord.wrapping_add(1)]);
            if let Some(z) = array_coord { out.push(z); }
        }
        Instruction::ImageSampleL { coord, .. } => out.extend([coord, coord.wrapping_add(1), coord.wrapping_add(2)]),
        Instruction::NativeImageSample2d { coords, .. } => out.extend(coords),
        Instruction::NativeImageSample2dArray { coords, .. } => out.extend(coords),
        Instruction::Export { sources, .. } => out.extend(sources),
        Instruction::NativeCompressedExport { sources, .. } => out.extend(sources),
        Instruction::Interpolate { coordinate, .. } => out.push(coordinate),
        Instruction::InterpolateMove { .. }
        | Instruction::ScalarUnary { .. } | Instruction::ScalarAlu { .. }
        | Instruction::ScalarPointerLoad { .. } | Instruction::ScalarBufferLoad { .. }
        | Instruction::NativeScalarPointerLoadReg { .. }
        | Instruction::NativeMaskLogic { .. } | Instruction::NativeMaskPair { .. }
        | Instruction::ScalarNop { .. } | Instruction::VectorNop
        | Instruction::InstructionPrefetch { .. }
        | Instruction::WaitLoad | Instruction::WaitStore | Instruction::WaitScalarLoad
        | Instruction::NativeWaitCounts { .. } | Instruction::EndProgram => {}
        // PHOENIX_V71_LIVENESS_COMPLETE: every remaining variant has a
        // modeled read set; the catch-all poison (pixel_last_read = MAX)
        // must never fire for decoded programs, or v0/v1 writes after
        // their last real read are refused wholesale.
        Instruction::NativeScalarAddF32 { .. } | Instruction::NativeCndmaskImmediate { .. }
        | Instruction::NativeNullMove | Instruction::ScalarCompare { .. } | Instruction::ScalarCselectB64 { .. }
        | Instruction::ScalarBitTest { .. } | Instruction::ScalarImmediate { .. }
        | Instruction::ScalarImmediateCompare { .. } | Instruction::Barrier
        | Instruction::Branch { .. } | Instruction::BranchSccZero { .. }
        | Instruction::BranchSccNonzero { .. } | Instruction::BranchExecZero { .. }
        | Instruction::BranchExecNonzero { .. } | Instruction::BranchVccZero { .. }
        | Instruction::BranchVccNonzero { .. } => {}
        Instruction::VectorAluVop3 { src0, src1, .. } => out.extend([src0, src1]),
        Instruction::VectorSwap { dst, src, .. } => out.extend([src, dst]),
        Instruction::NativeReadLane { src, .. } => out.push(src),
        Instruction::NativeCmpxEqU32 { src, .. } => out.push(src),
        Instruction::NativeCmpxEqU32Mixed { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); out.push(src1);
        }
        Instruction::NativeCmpxF32 { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); out.push(src1);
        }
        Instruction::NativeExpF32 { src, .. } | Instruction::NativeLogF32 { src, .. } => phoenix_v70_source_reads(src, &mut out),
        Instruction::VectorBinaryVop3 { src0, src1, .. }
        | Instruction::VectorCarryVop3 { src0, src1, .. } => out.extend([src0, src1]),
        Instruction::VectorCndmaskVop3 { src0, src1, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out);
        }
        Instruction::VectorTernaryVop3 { src0, src1, src2, .. } => {
            phoenix_v70_source_reads(src0, &mut out); phoenix_v70_source_reads(src1, &mut out); phoenix_v70_source_reads(src2, &mut out);
        }
        Instruction::VectorCompareVop3 { src0, src1, .. } | Instruction::VectorCompareVop3Pair { src0, src1, .. } => out.extend([src0, src1]),
        Instruction::BufferStore { index, .. } | Instruction::TypedBufferLoad { index, .. }
        | Instruction::TypedBufferStore { index, .. } | Instruction::BufferAtomicAdd { index, .. }
        | Instruction::BufferAtomicCmpSwap { index, .. } => out.push(index),
        Instruction::FlatLoadDword { addr, .. } | Instruction::FlatLoadDwordx4 { addr, .. }
        | Instruction::GlobalLoadDword { addr, .. } | Instruction::GlobalLoadDwordx4 { addr, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1));
        }
        Instruction::FlatStoreDword { addr, data, .. } | Instruction::GlobalStoreDword { addr, data, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1)); out.push(data);
        }
        Instruction::FlatStoreDwordx4 { addr, data, .. } | Instruction::GlobalStoreDwordx4 { addr, data, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1));
            out.extend_from_slice(&[data, data.wrapping_add(1), data.wrapping_add(2), data.wrapping_add(3)]);
        }
        Instruction::ScratchLoadUbyte { addr, .. } | Instruction::ScratchLoadSbyte { addr, .. }
        | Instruction::ScratchLoadUshort { addr, .. } | Instruction::ScratchLoadSshort { addr, .. }
        | Instruction::ScratchLoadDword { addr, .. } | Instruction::ScratchLoadDwordx2 { addr, .. }
        | Instruction::ScratchLoadDwordx3 { addr, .. } | Instruction::ScratchLoadDwordx4 { addr, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1));
        }
        Instruction::ScratchStoreByte { addr, data, .. } | Instruction::ScratchStoreShort { addr, data, .. }
        | Instruction::ScratchStoreDword { addr, data, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1)); out.push(data);
        }
        Instruction::ScratchStoreDwordx2 { addr, data, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1)); out.extend_from_slice(&[data, data.wrapping_add(1)]);
        }
        Instruction::ScratchStoreDwordx3 { addr, data, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1));
            out.extend_from_slice(&[data, data.wrapping_add(1), data.wrapping_add(2)]);
        }
        Instruction::ScratchStoreDwordx4 { addr, data, .. } => {
            out.push(addr); out.push(addr.wrapping_add(1));
            out.extend_from_slice(&[data, data.wrapping_add(1), data.wrapping_add(2), data.wrapping_add(3)]);
        }
        Instruction::NativeBufferLoad4Offset { address, .. } | Instruction::NativeBufferLoad3 { address, .. } => out.push(address),
        Instruction::NativeImageStore { data, coords, dmask, .. } => {
            out.extend(coords);
            for i in 0..dmask.count_ones() { out.push(data.wrapping_add(i as u8)); }
        }
        Instruction::NativeSampleArrayL { coord, .. } => out.extend([coord, coord.wrapping_add(1), coord.wrapping_add(2)]),
        Instruction::NativeGather4Lz { coord, .. } => out.extend([coord, coord.wrapping_add(1)]),
        Instruction::ImageLoadMip { coord, .. } => out.extend([coord, coord.wrapping_add(1), coord.wrapping_add(2)]),
        Instruction::ImageStore { data, coord, dmask, .. } => {
            out.extend([coord, coord.wrapping_add(1)]);
            for i in 0..dmask.count_ones() { out.push(data.wrapping_add(i as u8)); }
        }
        Instruction::ImageStoreMip { data, coord, dmask, .. } => {
            out.extend([coord, coord.wrapping_add(1), coord.wrapping_add(2)]);
            for i in 0..dmask.count_ones() { out.push(data.wrapping_add(i as u8)); }
        }
        Instruction::ImageGetResInfo { coord, .. } => out.push(coord),
        Instruction::ImageSampleB { coord, .. } => out.extend([coord, coord.wrapping_add(1), coord.wrapping_add(2)]),
        Instruction::ImageSampleD { coord, .. } => out.extend([coord, coord.wrapping_add(1), coord.wrapping_add(2), coord.wrapping_add(3), coord.wrapping_add(4), coord.wrapping_add(5)]),
        Instruction::ImageGather4 { coord, .. } => out.extend([coord, coord.wrapping_add(1)]),
        Instruction::DataShareSwizzle { data, .. } => out.push(data),
        Instruction::DataShareWriteAddTid { data0, .. } => out.push(data0),
        Instruction::DataShareReadAddTid { .. } => {}
        Instruction::DataShareWrite { addr, data0, .. } | Instruction::DataSharePermute { addr, data0, .. }
        | Instruction::DataShareWriteNarrow { addr, data0, .. } | Instruction::DataShareWriteD16High { addr, data0, .. }
        | Instruction::DataShareWriteWide { addr, data0, .. } | Instruction::DataShareAtomicAdd { addr, data0, .. }
        | Instruction::DataShareAtomicAddReturn { addr, data0, .. } | Instruction::DataShareAtomicAddF32 { addr, data0, .. }
        | Instruction::DataShareAtomicBitwise { addr, data0, .. } | Instruction::DataShareAtomicMinMax { addr, data0, .. }
        | Instruction::DataShareAtomicArithmetic { addr, data0, .. } => { out.push(addr); out.push(data0); }
        Instruction::DataShareWrite2 { addr, data0, data1, .. } | Instruction::DataShareWrite2Wide { addr, data0, data1, .. } => {
            out.extend([addr, data0, data1]);
        }
        Instruction::DataShareRead { addr, .. } | Instruction::DataShareReadNarrow { addr, .. }
        | Instruction::DataShareReadD16 { addr, .. } | Instruction::DataShareReadWide { addr, .. }
        | Instruction::DataShareRead2 { addr, .. } | Instruction::DataShareRead2Wide { addr, .. } => out.push(addr),
        Instruction::DataShareAtomicExchange { addr, data0, data1, .. } => {
            out.push(addr); out.push(data0);
            if let Some(d1) = data1 { out.push(d1); }
        }
        Instruction::DataShareAtomicExchange2 { addr, data0, data1, .. } => out.extend([addr, data0, data1]),
        _ => return (out, false),
    }
    (out, true)
}

fn phoenix_v70_vgpr_write_span(instruction: Instruction) -> Option<(u8, u16)> {
    use Instruction::*;
    Some(match instruction {
        VectorUnaryVop3 { dst, .. } | VectorUnary { dst, .. }
        | VectorPackF16Vop3 { dst, .. } | VectorLdexpF16Vop3 { dst, .. }
        | VectorF16TernaryVop3 { dst, .. } | VectorF16AluVop3 { dst, .. }
        | VectorPackedFloatVop3 { dst, .. } | VectorPackedFloatTernaryVop3 { dst, .. }
        | VectorPackedVop3 { dst, .. } | VectorPackedMadVop3 { dst, .. }
        | VectorPackedDotVop3 { dst, .. } | MoveB32 { dst, .. }
        | VectorAlu { dst, .. } | VectorBinaryMixedVop3 { dst, .. }
        | VectorIntegerMixedVop3 { dst, .. } | VectorIntegerTernaryVop3 { dst, .. }
        | VectorFloatAluVop3 { dst, .. } | NativeBinaryF32Vop3 { dst, .. }
        | NativeFmaF32 { dst, .. } | NativeFmacF32 { dst, .. }
        | NativeFloatTriple { dst, .. } | NativeFloatTripleMixed { dst, .. }
        | NativeRcpF32 { dst, .. } | NativeSqrtF32 { dst, .. } | NativeCosF32 { dst, .. } | NativeSinF32 { dst, .. } | NativeCndmaskImmediate { dst, .. }
        | Interpolate { dst, .. } | InterpolateMove { dst, .. } => (dst, 1),
        BufferLoad { data, .. } => (data, 4),
        ImageSampleLz { dst, dmask, .. } | ImageSampleL { dst, dmask, .. }
        | NativeImageSample2d { dst, dmask, .. } | NativeImageSample2dArray { dst, dmask, .. } => (dst, dmask.count_ones() as u16),
        ImageLoad { dst, dmask, tfe, .. } => (dst, dmask.count_ones() as u16 + u16::from(tfe)),
        Export { .. } | NativeCompressedExport { .. } | VectorCompare { .. } | NativeCmpVop3Mixed { .. }
        | NativeNullMove | NativeReadFirstLane { .. } | ScalarUnary { .. } | ScalarAlu { .. }
        | ScalarPointerLoad { .. } | ScalarBufferLoad { .. }
        | NativeScalarPointerLoadReg { .. }
        | NativeMaskLogic { .. } | NativeMaskPair { .. }
        | ScalarNop { .. } | VectorNop | InstructionPrefetch { .. }
        | WaitLoad | WaitStore | WaitScalarLoad | NativeWaitCounts { .. }
        | BranchVccZero { .. } | BranchVccNonzero { .. } | BranchExecZero { .. }
        | BranchExecNonzero { .. } | BranchSccZero { .. } | BranchSccNonzero { .. }
        | Branch { .. }
        | EndProgram => return None,
        _ => (0, 256),
    })
}

/// PHOENIX_V70_EXEC_REGION: one structured divergent block opened by
/// BranchExecZero after an EXEC-setting compare. Values written inside are
/// merged at the branch target with a per-lane select on the predicate.
struct ExecFrame {
    predicate: Value,
    /// PHOENIX_V70_CMP_MIXED: BranchVccNonzero executes its block when the
    /// predicate is zero, so the merge select operands swap.
    invert: bool,
    target: usize,
    saved: [Option<Value>; 256],
    written: [bool; 256],
}

/// V77-D loop support: state for one backward conditional branch lowered
/// to a structured do-while. Carried registers become mutable phi
/// variables declared before the loop; the body is lifted once.
struct LoopState {
    header: usize,
    vgpr_phis: Vec<(u8, Value)>,
    scalar_phis: Vec<(u8, Value)>,
    frame_depth: usize,
}

