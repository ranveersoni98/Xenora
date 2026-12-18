/// SOP2: SSRC0 in bits 0-7, SSRC1 in bits 8-15, SDST in bits 16-22.
/// Other SOP2 opcodes stay unsupported.
fn scalar_alu(
    op: ScalarAluOp,
    first: u32,
    bytes: &[u8],
) -> Result<(Instruction, u8), DecodeErrorKind> {
    let mnemonic = op.mnemonic();
    let dst = ((first >> 16) & 0x7f) as u8;
    if dst > 105 {
        return Err(unsupported(mnemonic, "expected a normal SGPR destination"));
    }
    let src0_bits = first as u8;
    let src1_bits = (first >> 8) as u8;
    if src0_bits == 255 && src1_bits == 255 {
        return Err(unsupported(
            mnemonic,
            "only one source may select a literal",
        ));
    }
    let (src0, len0) = scalar_source(src0_bits, bytes, mnemonic)?;
    let (src1, len1) = scalar_source(src1_bits, bytes, mnemonic)?;
    Ok((
        Instruction::ScalarAlu {
            op,
            dst,
            src0,
            src1,
        },
        len0.max(len1),
    ))
}

fn scalar_source(
    bits: u8,
    bytes: &[u8],
    mnemonic: &'static str,
) -> Result<(ScalarSource, u8), DecodeErrorKind> {
    let value = u32::from(bits);
    match bits {
        0..=107 => Ok((ScalarSource::Register(bits), 4)),
        128..=192 => Ok((ScalarSource::Immediate(value - 128), 4)),
        193..=208 => Ok((ScalarSource::Immediate(192u32.wrapping_sub(value)), 4)),
        255 => Ok((ScalarSource::Immediate(word(bytes, 8)?), 8)),
        _ => Err(unsupported(
            mnemonic,
            "expected a normal SGPR, inline integer or literal",
        )),
    }
}

fn branch_target(
    immediate: u16,
    offset: usize,
    mnemonic: &'static str,
) -> Result<usize, DecodeErrorKind> {
    let displacement = immediate as i16;
    let target = offset as i64 + 4 + i64::from(displacement) * 4;
    usize::try_from(target).map_err(|_| unsupported(mnemonic, "target byte offset underflowed"))
}

fn vop2_registers(first: u32, mnemonic: &'static str) -> Result<(u8, u8, u8), DecodeErrorKind> {
    if first & 0x100 == 0 {
        return Err(unsupported(
            mnemonic,
            "expected two unmodified VGPR sources",
        ));
    }
    Ok(((first >> 17) as u8, first as u8, (first >> 9) as u8))
}

/// Destination, coordinate, resource and sampler register bases, the data
/// mask, whether the address tuple is 2D-array, and whether TFE is set.
type ImageSampleOperands = (u8, u8, u8, u8, u8, bool, bool);

fn image_sample_operands(
    first: u32,
    second: u32,
    op: ImageSampleOp,
) -> Result<ImageSampleOperands, DecodeErrorKind> {
    let mnemonic = op.mnemonic();
    // The generated `from_word` dispatch matches the encoding and opcode; the
    // bounded 2D scope is enforced here. Fixed bits: NSA 0 (1-2), DIM 1 = 2D
    // (3-5), reserved bit 6 and DLC (7) clear, UNORM/GLC/DA/R128/TFE/LWE clear
    // (12-17) and SLC clear (25). The data mask (8-11) and opcode stay variable.
    const MIMG_FIXED_MASK: u32 = 0x0203_f0fe;
    const MIMG_FIXED_2D: u32 = 0x0000_0008;
    let typed = matches!(
        op,
        ImageSampleOp::ImageLoad
            | ImageSampleOp::ImageLoadMip
            | ImageSampleOp::ImageStore
            | ImageSampleOp::ImageStoreMip
            | ImageSampleOp::ImageGetResInfo
    );
    // PHOENIX_V70_DIM5_ARRAY: GFX10 MIMG DIM field (bits 3-5) value 5 is
    // SQ_RSRC_IMG_2D_ARRAY (public LLVM gfx1010 encodings: low byte 0x28
    // for dim:SQ_RSRC_IMG_2D_ARRAY vs 0x08 for 2D). Only image_load is
    // admitted in array form, with TFE (bit 16) permitted alongside; TFE
    // appends one fail-flag VGPR after the data destinations (AMD ISA).
    let array2d = op == ImageSampleOp::ImageLoad && (first >> 3) & 0x7 == 5;
    let tfe = array2d && (first >> 16) & 1 == 1;
    // PHOENIX_V47_3D_LZ: DIM (bits 3-5) value 2 is SQ_RSRC_IMG_3D (LLVM
    // gfx1030 encodings: image_sample_lz dim:SQ_RSRC_IMG_3D assembles to
    // low byte 0x10 vs 0x08 for 2D). Only image_sample_lz is admitted in
    // volume form, with every modifier flag clear; its address tuple is
    // (u, v, w), so `coord` starts three VGPRs (see address_components).
    let volume3d = op == ImageSampleOp::ImageSampleLz && (first >> 3) & 0x7 == 2;
    let (fixed_mask, fixed_value) = if array2d {
        // DIM (bits 3-5) and TFE (bit 16) are variable in array form.
        let mask = MIMG_FIXED_MASK & !(0x38 | 0x1_0000);
        (mask, (MIMG_FIXED_2D | 0x1000) & mask)
    } else if volume3d {
        // DIM (bits 3-5) is variable in volume form; all other fixed
        // bits stay at their 2D zero-modifier values.
        let mask = MIMG_FIXED_MASK & !0x38;
        (mask, MIMG_FIXED_2D & mask)
    } else if typed {
        (MIMG_FIXED_MASK, MIMG_FIXED_2D | 0x1000)
    } else {
        (MIMG_FIXED_MASK, MIMG_FIXED_2D)
    };
    if first & fixed_mask != fixed_value {
        return Err(unsupported(
            mnemonic,
            if typed {
                "expected dim:SQ_RSRC_IMG_2D unorm with other modifier flags clear"
            } else if op == ImageSampleOp::ImageSampleLz {
                "expected dim:SQ_RSRC_IMG_2D or dim:SQ_RSRC_IMG_3D with zero modifier flags"
            } else {
                "expected dim:SQ_RSRC_IMG_2D with zero modifier flags"
            },
        ));
    }
    let dmask = ((first >> 8) & 0xf) as u8;
    if dmask == 0 {
        return Err(unsupported(mnemonic, "expected a nonzero data mask"));
    }
    if op == ImageSampleOp::ImageGetResInfo && dmask != 0xf {
        return Err(unsupported(
            mnemonic,
            "resource-information queries require dmask:0xf in the bounded contract",
        ));
    }
    if op == ImageSampleOp::ImageGather4 && !dmask.is_power_of_two() {
        return Err(unsupported(
            mnemonic,
            "gather4 requires exactly one DMASK component bit",
        ));
    }
    // In word 1: bits 0..7 are VADDR, 8..15 VDATA, 16..20 SRSRC (>> 2) and
    // 21..25 SSAMP (>> 2). The reserved bits 26..29 and the A16/D16 flags must
    // be clear.
    if second & 0xfc00_0000 != 0 {
        return Err(unsupported(
            mnemonic,
            "expected 32-bit coordinates and data without A16/D16",
        ));
    }

    let coord = (second & 0xff) as u8;
    let dst = ((second >> 8) & 0xff) as u8;
    let resource = (((second >> 16) & 0x1f) * 4) as u8;
    let sampler = (((second >> 21) & 0x1f) * 4) as u8;
    if typed && sampler != 0 {
        return Err(unsupported(
            mnemonic,
            "typed image operations have no sampler operand and require a zero sampler field",
        ));
    }

    // One destination VGPR per DMASK-selected component, except gather4 which
    // always returns the four texels of its 2x2 footprint.
    let components = if op == ImageSampleOp::ImageGather4 {
        4
    } else {
        u16::from(dmask.count_ones() as u8) + u16::from(tfe)
    };
    if u16::from(dst) + components - 1 > 255 {
        return Err(unsupported(mnemonic, "destination span exceeds v255"));
    }
    // The address tuple is (u, v) for LZ and GATHER4, (u, v, w) for the
    // DIM=2 volume LZ, (u, v, lod) for L, (bias, u, v) for B and six
    // derivative/coordinate words for D.
    let address_components: u16 = match op {
        ImageSampleOp::ImageGetResInfo => 1,
        ImageSampleOp::ImageLoad if array2d => 3,
        ImageSampleOp::ImageSampleLz if volume3d => 3,
        ImageSampleOp::ImageSampleLz
        | ImageSampleOp::ImageGather4
        | ImageSampleOp::ImageLoad
        | ImageSampleOp::ImageStore => 2,
        ImageSampleOp::ImageSampleL
        | ImageSampleOp::ImageSampleB
        | ImageSampleOp::ImageLoadMip
        | ImageSampleOp::ImageStoreMip => 3,
        ImageSampleOp::ImageSampleD => 6,
    };
    if u16::from(coord) + address_components - 1 > 255 {
        return Err(unsupported(mnemonic, "coordinate tuple exceeds v255"));
    }

    // The RDNA 2 resource descriptor (T#) spans eight SGPRs and the sampler
    // (S#) four, both four-aligned (guide 8.2, printed page 69); the range is
    // s[0:105] for normal allocatable SGPRs.
    if resource > 98 {
        return Err(unsupported(
            mnemonic,
            "resource descriptor must fit in normal SGPRs s[0:105]",
        ));
    }
    if !typed && sampler > 102 {
        return Err(unsupported(
            mnemonic,
            "sampler descriptor must fit in normal SGPRs s[0:105]",
        ));
    }

    Ok((dst, coord, resource, sampler, dmask, array2d, tfe))
}

