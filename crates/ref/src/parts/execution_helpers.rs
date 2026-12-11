/// `V_MBCNT_LO/HI_U32_B32` for one lane (guide 12.12, printed page 184):
/// `ThreadMask = (1 << ThreadPosition) - 1`, the low (high) 32 bits of
/// that mask select which bits of `mask` (SRC0) are counted, and the
/// count is added to `base` (SRC1). Lane indices here are the 0-based
/// position inside the executed wave, so in this Wave32 interpreter the
/// high half of every 64-bit thread mask is zero and the HI form is a
/// move from SRC1, exactly as the guide notes. The formula is written
/// for the full 0..63 ThreadPosition range the guide defines, so a
/// future Wave64 lane numbering keeps the same per-lane rule.
fn mbcnt_value(hi: bool, lane: usize, mask: u32, base: u32) -> u32 {
    let thread_mask: u64 = if lane == 0 {
        0
    } else if lane >= 64 {
        u64::MAX
    } else {
        (1u64 << lane) - 1
    };
    let part = if hi {
        (thread_mask >> 32) as u32
    } else {
        thread_mask as u32
    };
    base.wrapping_add((mask & part).count_ones())
}

fn vector_alu(op: VectorAlu, a: u32, b: u32) -> u32 {
    match op {
        VectorAlu::ShiftLeft => b << (a & 31),
        VectorAlu::ShiftRight => b >> (a & 31),
        VectorAlu::ArithmeticShiftRight => ((b as i32) >> (a & 31)) as u32,
        VectorAlu::And => a & b,
        VectorAlu::Or => a | b,
        VectorAlu::Xor => a ^ b,
    }
}

const VCC_LO: usize = 106;
const VCC_HI: usize = 107;
const M0: usize = 124;
const EXEC_LO: usize = 126;

/// Translates a byte address in the bounded 1024-byte LDS allocation. Guide
/// 3.6.1: out-of-range writes are discarded and reads return zero. The bounded
/// Xenora contract rejects a non-dword-aligned b32 access because the guide's
/// trap behaviour for misaligned indexed DS access is outside this subset.
type PendingDsReturn = Vec<[Option<(u8, u32)>; 4]>;

struct Unaligned;

fn apply_lds_atomic(
    lds: &mut [u32; 256],
    addr: u32,
    offset: u16,
    update: impl FnOnce(u32) -> u32,
) -> Result<u32, Unaligned> {
    let address = u64::from(addr) + u64::from(offset);

    // Reject misalignment before bounds.
    if (address & 3) != 0 {
        return Err(Unaligned);
    }

    let word_idx = (address >> 2) as usize;

    // Checked array indexing without checking the same bound twice.
    let Some(slot) = lds.get_mut(word_idx) else {
        return Ok(0);
    };

    let prior = *slot;
    *slot = update(prior);
    Ok(prior)
}

fn select_minmax(op: DataShareMinMaxOp, prior: u32, operand: u32) -> u32 {
    match op {
        DataShareMinMaxOp::MinI32 => {
            let prior_s = prior as i32;
            let operand_s = operand as i32;
            if operand_s < prior_s { operand } else { prior }
        }
        DataShareMinMaxOp::MaxI32 => {
            let prior_s = prior as i32;
            let operand_s = operand as i32;
            if operand_s > prior_s { operand } else { prior }
        }
        DataShareMinMaxOp::MinU32 => {
            if operand < prior {
                operand
            } else {
                prior
            }
        }
        DataShareMinMaxOp::MaxU32 => {
            if operand > prior {
                operand
            } else {
                prior
            }
        }
    }
}

fn arithmetic_word(op: DataShareArithmeticOp, word: u32, operand: u32) -> u32 {
    match op {
        DataShareArithmeticOp::Sub => word.wrapping_sub(operand),
        DataShareArithmeticOp::Rsub => operand.wrapping_sub(word),
        DataShareArithmeticOp::Inc => {
            if word >= operand {
                0
            } else {
                word + 1
            }
        }
        DataShareArithmeticOp::Dec => {
            if word == 0 || word > operand {
                operand
            } else {
                word - 1
            }
        }
    }
}

fn ds_index(address: u64, offset: usize) -> Result<Option<usize>, ReferenceError> {
    if address & 3 != 0 {
        return Err(error(offset, "misaligned data-share address"));
    }
    if address >= 1024 {
        return Ok(None);
    }
    Ok(Some((address / 4) as usize))
}

fn ds_wide_index(address: u64, dwords: u8, offset: usize) -> Result<Option<usize>, ReferenceError> {
    let index = ds_index(address, offset)?;
    if index.is_some_and(|first| first + usize::from(dwords) > 256) {
        return Err(error(
            offset,
            "wide data-share access crosses the LDS allocation",
        ));
    }
    Ok(index)
}

fn ds_addtid_base(
    m0: Option<u32>,
    dynamic_m0: bool,
    immediate: u16,
    offset: usize,
) -> Result<u64, ReferenceError> {
    let m0 = m0
        .filter(|_| !dynamic_m0)
        .ok_or_else(|| error(offset, "LDS ADDTID requires a statically known M0"))?;
    let m0_base = u64::from(m0 as u16);
    if m0_base & 3 != 0 {
        return Err(error(offset, "LDS ADDTID requires aligned M0"));
    }
    let base = m0_base + u64::from(immediate);
    if base & 3 != 0 || base + 127 >= 1024 {
        return Err(error(
            offset,
            "unaligned or out-of-range LDS ADDTID address",
        ));
    }
    Ok(base)
}

fn swizzle_source_lane(lane: usize, pattern: u16) -> usize {
    let pattern = usize::from(pattern);
    match pattern {
        0..=0x7fff => {
            let and_mask = pattern & 31;
            let or_mask = (pattern >> 5) & 31;
            let xor_mask = (pattern >> 10) & 31;
            ((lane & and_mask) | or_mask) ^ xor_mask
        }
        0x8000..=0xbfff => (lane & 28) + ((pattern >> ((lane % 4) * 2)) & 3),
        0xc000..=0xdfff => {
            let count = (pattern >> 5) & 31;
            let rotated = if pattern & 0x400 == 0 {
                lane + count
            } else {
                lane + 32 - count
            };
            rotated % 32
        }
        _ => {
            let mask = pattern & 31;
            let reverse_five = ((lane as u8).reverse_bits() >> 3) as usize;
            (reverse_five >> mask.count_ones()) | (lane & mask)
        }
    }
}

fn ds_write(
    lds: &mut [u32; 256],
    writes: &mut [bool; 256],
    address: u64,
    value: u32,
    offset: usize,
) -> Result<(), ReferenceError> {
    if let Some(index) = ds_index(address, offset)? {
        if std::mem::replace(&mut writes[index], true) {
            return Err(error(offset, "overlapping ordinary data-share writes"));
        }
        lds[index] = value;
    }
    Ok(())
}

fn ds_read(lds: &[u32; 256], address: u64, offset: usize) -> Result<u32, ReferenceError> {
    Ok(ds_index(address, offset)?
        .map(|index| lds[index])
        .unwrap_or(0))
}

/// Runs one Wave32 wave in lockstep. Scalar state is shared by the lanes;
/// VGPRs, transfers and outputs are per lane.
/// `input` is the wave's words and `buffer` those of the whole dispatch, which a
/// scalar load addresses.
/// Values of one outstanding vector-memory read or returning atomic, completed
/// by `s_waitcnt vmcnt(0)`. Values are captured when the instruction issues;
/// the input buffer is immutable and atomically read memory cannot be changed
/// by the same bounded program before the wait.
struct PendingVmem {
    writes: Vec<(usize, u8, u32)>,
}

fn pending_vmem_contains(pending: &Option<PendingVmem>, register: u8) -> bool {
    pending
        .as_ref()
        .is_some_and(|pending| pending.writes.iter().any(|(_, dst, _)| *dst == register))
}

fn uses_indexed_buffer_memory(program: &[DecodedInstruction]) -> bool {
    program.iter().any(|instruction| match instruction.op {
        Op::Load { index, width, .. } if index != 0 || load_dword_span(width) != 1 => true,
        Op::Store { index, width, .. } if index != 0 || store_dword_span(width) != 1 => true,
        Op::TypedLoad { .. } | Op::TypedStore { .. } => true,
        Op::AtomicAdd { .. } | Op::AtomicCmpSwap { .. } => true,
        _ => false,
    })
}
