/// SOPP `s_waitcnt lgkmcnt(0)` alone: the other counters at their maximum.
const S_WAITCNT_LGKMCNT_0: u32 = 0xbf8c_c07f;

/// Words loaded by an SMEM `s_buffer_load_dword`, `_x2` or `_x4` (guide Tables
/// 73 and 74: encoding in bits 26-31, opcode in bits 18-25).
fn scalar_buffer_load_dwords(first: u32) -> Option<u8> {
    match first >> 18 {
        0x3d08 => Some(1),
        0x3d09 => Some(2),
        0x3d0a => Some(4),
        0x3d0b => Some(8),
        0x3d0c => Some(16),
        _ => None,
    }
}

/// Guide 7.1 and 7.5: SBASE names an SGPR pair and must be even, SDATA is
/// aligned to the number of words, and the offset must be positive.
fn scalar_buffer_load(first: u32, second: u32, dwords: u8) -> Result<Instruction, DecodeErrorKind> {
    const NULL: u8 = 125;
    let mnemonic = match dwords {
        1 => "s_buffer_load_dword",
        2 => "s_buffer_load_dwordx2",
        4 => "s_buffer_load_dwordx4",
        8 => "s_buffer_load_dwordx8",
        16 => "s_buffer_load_dwordx16",
        _ => return Err(unsupported("s_buffer_load","invalid width")),
    };
    // Bits 13-17 hold DLC, GLC and reserved bits; 21-24 of the second word are
    // reserved.
    if first & 0x0003_e000 != 0 || second & 0x01e0_0000 != 0 {
        return Err(unsupported(
            mnemonic,
            "expected cache policy and reserved bits to be zero",
        ));
    }
    let base = (first & 0x3f) as u8;
    let resource = base * 2;
    if !base.is_multiple_of(2) || resource > 102 {
        return Err(unsupported(
            mnemonic,
            "resource descriptor must be four aligned normal SGPRs",
        ));
    }
    let dst = ((first >> 6) & 0x7f) as u8;
    if !dst.is_multiple_of(dwords.min(4)) || dst + dwords > 106 {
        return Err(unsupported(
            mnemonic,
            "expected an aligned destination in normal SGPRs",
        ));
    }
    let offset = second & 0x001f_ffff;
    if offset >> 20 != 0 {
        return Err(unsupported(
            mnemonic,
            "a buffer load needs a positive offset",
        ));
    }
    let soffset = match (second >> 25) as u8 {
        NULL => None,
        register @ 0..=105 => Some(register),
        _ => {
            return Err(unsupported(
                mnemonic,
                "expected a normal SGPR offset or null",
            ));
        }
    };
    Ok(Instruction::ScalarBufferLoad {
        dst,
        resource,
        offset,
        soffset,
        dwords,
    })
}

fn typed_buffer_operands(first: u32, second: u32) -> Result<(Instruction, u8), DecodeErrorKind> {
    // MTBUF encoding 111010. The bounded form has a zero immediate offset,
    // IDXEN alone, OFFEN/GLC/DLC clear, no SLC/TFE, inline-zero SOFFSET and a
    // four-SGPR resource. OP bit 3 is bit 53 (bit 21 of the second word), so
    // D16 opcodes 8-15 are distinguished here rather than from the first word.
    if first & 0xfc00_0000 != 0xe800_0000 {
        return Err(unsupported("mtbuf", "not a typed-buffer encoding"));
    }
    let op = ((first >> 16) & 7) | (((second >> 21) & 1) << 3);
    let mnemonic = match op {
        0 => "tbuffer_load_format_x",
        1 => "tbuffer_load_format_xy",
        2 => "tbuffer_load_format_xyz",
        3 => "tbuffer_load_format_xyzw",
        4 => "tbuffer_store_format_x",
        5 => "tbuffer_store_format_xy",
        6 => "tbuffer_store_format_xyz",
        7 => "tbuffer_store_format_xyzw",
        _ => "tbuffer_format_d16",
    };
    if op >= 8 {
        return Err(unsupported(
            mnemonic,
            "D16 typed-buffer forms are outside this batch",
        ));
    }
    if first & 0xffff != 1 << 13 || second & 0xffe0_0000 != 0x8000_0000 {
        return Err(unsupported(
            mnemonic,
            "expected idxen alone with zero offsets and cache/control bits clear",
        ));
    }
    if matches!(op, 2 | 6) {
        return Err(unsupported(
            mnemonic,
            "the three-component XYZ form is outside this batch",
        ));
    }
    let width = match op & 3 {
        0 => TypedBufferWidth::X,
        1 => TypedBufferWidth::XY,
        _ => TypedBufferWidth::XYZW,
    };
    let format_field = ((first >> 19) & 0x7f) as u8;
    let Some(format) = TypedBufferFormat::from_field(format_field) else {
        return Err(unsupported(
            mnemonic,
            "expected a supported 32-bit UINT, SINT or FLOAT buffer format",
        ));
    };
    if format.components() != width.components() {
        return Err(unsupported(
            mnemonic,
            "format component count must match the instruction component count",
        ));
    }
    let index = second as u8;
    let data = (second >> 8) as u8;
    let resource = ((second >> 16) & 0x1f) as u8 * 4;
    if resource > 102 {
        return Err(unsupported(
            mnemonic,
            "resource descriptor must fit in normal SGPRs",
        ));
    }
    let components = width.components();
    if !data.is_multiple_of(components) || data.checked_add(components - 1).is_none() {
        return Err(unsupported(
            mnemonic,
            "expected an aligned consecutive VGPR range",
        ));
    }
    let instruction = if op < 4 {
        Instruction::TypedBufferLoad {
            data,
            index,
            resource,
            width,
            format,
        }
    } else {
        Instruction::TypedBufferStore {
            data,
            index,
            resource,
            width,
            format,
        }
    };
    Ok((instruction, 8))
}

fn buffer_operands(
    first: u32,
    second: u32,
    mnemonic: &'static str,
    atomic: bool,
) -> Result<(u8, u8, u8, bool), DecodeErrorKind> {
    // OFFSET, OFFEN, IDXEN, GLC, DLC, LDS and the reserved bit before OP.
    const ADDRESS_MODE_MASK: u32 = 0x0003_ffff;
    const IDXEN: u32 = 1 << 13;
    const GLC: u32 = 1 << 14;

    // SOFFSET is inline zero. TFE, SLC and the reserved high operand bit are zero.
    let mode = first & ADDRESS_MODE_MASK;
    let returning = atomic && mode & GLC != 0;
    if mode != IDXEN && (!atomic || mode != (IDXEN | GLC)) || second & 0xffe0_0000 != 0x8000_0000 {
        return Err(unsupported(
            mnemonic,
            if atomic {
                "expected idxen alone with zero offsets; GLC only selects an atomic return"
            } else {
                "expected idxen alone with zero offsets"
            },
        ));
    }

    let index = second as u8;
    let data = (second >> 8) as u8;
    let resource = ((second >> 16) & 0x1f) as u8 * 4;
    // AMD RDNA 2 ISA §3.6.2. A resource descriptor requires four normal SGPRs.
    if resource > 102 {
        return Err(unsupported(
            mnemonic,
            "resource descriptor must fit in normal SGPRs",
        ));
    }
    Ok((data, index, resource, returning))
}

/// FLAT/GLOBAL operand validation for the bounded synthetic subset: zero
/// immediate offset, null SADDR, no cache-control bits and no LDS aperture.
fn flat_operands(
    first: u32,
    second: u32,
    mnemonic: &'static str,
    load: bool,
    dwords: u8,
) -> Result<(u8, u8), DecodeErrorKind> {
    // OFFSET bits 0-11, DLC bit 12, LDS bit 13, GLC bit 16 and SLC bit 17 are
    // all clear; SEG and OP are covered by the opcode match itself.
    if first & 0x0003_3fff != 0 {
        return Err(unsupported(
            mnemonic,
            "expected zero offset with cache-control and LDS bits clear",
        ));
    }
    let bytes = second.to_le_bytes();
    let addr = bytes[0];
    let data_field = bytes[1];
    let saddr = bytes[2];
    let vdst = bytes[3];
    // SADDR is the null scalar register and its high bit is clear.
    if saddr != 0x7d {
        return Err(unsupported(mnemonic, "expected a null scalar address"));
    }
    let data = if load {
        if data_field != 0 {
            return Err(unsupported(mnemonic, "load encodes a nonzero data field"));
        }
        vdst
    } else {
        if vdst != 0 {
            return Err(unsupported(
                mnemonic,
                "store encodes a nonzero destination field",
            ));
        }
        data_field
    };
    if usize::from(data) + usize::from(dwords) > 256 {
        return Err(unsupported(
            mnemonic,
            "consecutive VGPR range exceeds the register file",
        ));
    }
    if usize::from(addr) + 1 > 255 {
        return Err(unsupported(
            mnemonic,
            "address pair exceeds the register file",
        ));
    }
    Ok((data, addr))
}

/// SCRATCH operand validation for the bounded synthetic subset: signed immediate
/// offset, null SADDR (so the VGPR supplies the private-memory offset), no
/// cache-control bits and no LDS aperture.
fn scratch_operands(
    first: u32,
    second: u32,
    mnemonic: &'static str,
    load: bool,
    dwords: u8,
) -> Result<(u8, u8, i16), DecodeErrorKind> {
    if first & 0x0003_3000 != 0 {
        return Err(unsupported(
            mnemonic,
            "expected cache-control and LDS bits clear",
        ));
    }
    let bytes = second.to_le_bytes();
    let addr = bytes[0];
    let data_field = bytes[1];
    let saddr = bytes[2];
    let vdst = bytes[3];
    if saddr != 0x7d {
        return Err(unsupported(mnemonic, "expected a null scalar address"));
    }
    let data = if load {
        if data_field != 0 {
            return Err(unsupported(mnemonic, "load encodes a nonzero data field"));
        }
        vdst
    } else {
        if vdst != 0 {
            return Err(unsupported(
                mnemonic,
                "store encodes a nonzero destination field",
            ));
        }
        data_field
    };
    if usize::from(data) + usize::from(dwords) > 256 {
        return Err(unsupported(
            mnemonic,
            "consecutive VGPR range exceeds the register file",
        ));
    }
    let raw = first & 0xfff;
    let imm = if raw & 0x800 != 0 {
        (raw | 0xf000) as u16 as i16
    } else {
        raw as i16
    };
    Ok((data, addr, imm))
}

