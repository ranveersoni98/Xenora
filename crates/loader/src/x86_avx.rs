// SPDX-License-Identifier: GPL-3.0-or-later

//! VEX-encoded vector instructions.
//!
//! A form shares its operation with a legacy SSE form where the lanes are the same,
//! and runs on both halves of a 256-bit vector. It differs in three ways (Intel SDM
//! Vol. 1, 14.1): the destination is cleared above the vector length, VEX.vvvv may
//! name a further source, and memory may have any alignment unless the form says
//! otherwise. Every instruction is all-or-nothing.

use crate::cpu::{CpuState, ExitReason, Mxcsr, RFlags};
use crate::memory::MemoryError;
use crate::x86_decode::{Encoding, Insn, RmOperand, Vex};
use crate::x86_exec::{
    ExecMemory, address, canonical_access, read_mem, read_reg, rm_operand, write_mem, write_reg,
};
use crate::x86_float;
use crate::x86_simd::{
    aes, carryless_multiply_selected, controlled, execute_legacy, insert_general, lane,
    lane_immediate, packed, select, shift_by, widen_pair,
};
use crate::x86_table::{FORMS, Op, lane_binary_rule};

/// The low and high halves of a 256-bit vector.
type Vector = [u128; 2];

const LOW: u128 = u64::MAX as u128;

/// Gathers can update the destination and mask before a later lane faults.
#[inline]
pub(crate) fn is_gather(op: Op) -> bool {
    matches!(
        op,
        Op::Gatherdd
            | Op::Gatherdq
            | Op::Gatherqd
            | Op::Gatherqq
            | Op::Gatherdps
            | Op::Gatherqps
            | Op::Gatherdpd
            | Op::Gatherqpd
    )
}

fn read_ymm(cpu: &CpuState, index: u8) -> Vector {
    let index = usize::from(index);
    [cpu.xmm[index], cpu.ymm_high[index]]
}

/// Write a register, clearing it above the vector length.
fn write_ymm(cpu: &mut CpuState, index: u8, value: Vector, length: u8) {
    let index = usize::from(index);
    cpu.xmm[index] = value[0];
    cpu.ymm_high[index] = if length == 32 { value[1] } else { 0 };
}

/// Address of a memory operand, checked for alignment where the form requires it.
fn vector_address(cpu: &CpuState, insn: &Insn) -> Result<Option<u64>, ExitReason> {
    let Some(operand) = insn.memory() else {
        return Ok(None);
    };
    let address = address(cpu, &operand);
    let unaligned = FORMS[usize::from(insn.form)].unaligned;
    if !unaligned && !address.is_multiple_of(u64::from(insn.rm_size)) {
        return Err(ExitReason::GeneralProtection);
    }
    Ok(Some(address))
}

/// `size` bytes of memory, zero-extended.
fn read_bytes<M: ExecMemory>(memory: &mut M, address: u64, size: u8) -> Result<Vector, ExitReason> {
    if !canonical_access(address, size) {
        return Err(ExitReason::GeneralProtection);
    }
    let mut bytes = [0; 32];
    memory
        .guest_read_bytes(address, &mut bytes[..usize::from(size)])
        .map_err(ExitReason::MemoryFault)?;
    let (halves, _) = bytes.as_chunks::<16>();
    Ok([halves[0], halves[1]].map(u128::from_le_bytes))
}

fn write_bytes<M: ExecMemory>(
    memory: &mut M,
    address: u64,
    size: u8,
    value: Vector,
) -> Result<(), ExitReason> {
    if !canonical_access(address, size) {
        return Err(ExitReason::GeneralProtection);
    }
    let mut bytes = [0; 32];
    bytes[..16].copy_from_slice(&value[0].to_le_bytes());
    bytes[16..].copy_from_slice(&value[1].to_le_bytes());
    memory
        .guest_write_bytes(address, &bytes[..usize::from(size)])
        .map_err(ExitReason::MemoryFault)
}

/// The register or memory named by ModRM `rm`.
fn read_source<M: ExecMemory>(
    cpu: &CpuState,
    memory: &mut M,
    insn: &Insn,
) -> Result<Vector, ExitReason> {
    match (vector_address(cpu, insn)?, rm_operand(insn)?) {
        (Some(address), _) => read_bytes(memory, address, insn.rm_size),
        (None, RmOperand::Reg(reg)) => Ok(read_ymm(cpu, reg.index)),
        (None, RmOperand::Mem(_)) => Err(ExitReason::IllegalInstruction(0)),
    }
}

/// Both halves of a vector from 32-bit lanes chosen per lane of the result.
fn singles(source: u128, select: impl Fn(u32) -> u32) -> u128 {
    (0..4).fold(0, |out, index| {
        out | u128::from(lane(source, 32, select(index))) << (32 * index)
    })
}

fn doubles(source: u128, select: impl Fn(u32) -> u32) -> u128 {
    (0..2).fold(0, |out, index| {
        out | u128::from(lane(source, 64, select(index))) << (64 * index)
    })
}

/// A lane of a 256-bit vector, counting across both halves.
fn element(value: Vector, bits: u32, index: u32) -> u64 {
    let per_half = 128 / bits;
    lane(value[(index / per_half) as usize], bits, index % per_half)
}

/// A 256-bit vector of `length` bytes built lane by lane.
fn elements(length: u8, bits: u32, f: impl Fn(u32) -> u64) -> Vector {
    let per_half = 128 / bits;
    let count = u32::from(length) * 8 / bits;
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1 << bits) - 1
    };
    let mut out = [0; 2];
    for index in 0..count {
        let half = (index / per_half) as usize;
        out[half] |= u128::from(f(index) & mask) << (bits * (index % per_half));
    }
    out
}

/// A 128-bit vector of the low `bits` of `value` repeated.
fn splat(value: u64, bits: u32) -> u128 {
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1 << bits) - 1
    };
    let value = u128::from(value & mask);
    (0..128 / bits).fold(0, |out, index| out | value << (bits * index))
}

/// A half for VPERM2F128: two selector bits and a bit that zeroes.
fn half(a: Vector, b: Vector, control: u64) -> u128 {
    match control & 11 {
        0 => a[0],
        1 => a[1],
        2 => b[0],
        3 => b[1],
        _ => 0,
    }
}

/// Execute a VEX-encoded instruction. RIP is advanced by the caller.
pub(crate) fn execute<M: ExecMemory>(
    cpu: &mut CpuState,
    memory: &mut M,
    insn: &Insn,
    vex: Vex,
) -> Result<(), ExitReason> {
    let reg = insn.reg.index;
    let length = vex.length;
    let in_memory = insn.memory().is_some();
    // The first source: VEX.vvvv, or nothing for a form without one.
    let first = vex.source.map_or([0; 2], |index| read_ymm(cpu, index));
    let halves = usize::from(length / 16);
    if let Some(kind) = vex.dot_product {
        let source = read_source(cpu, memory, insn)?;
        let mut result = read_ymm(cpu, reg);
        for half in 0..halves {
            result[half] =
                crate::x86_simd::dot_product(kind, result[half], first[half], source[half]);
        }
        write_ymm(cpu, reg, result, length);
        return Ok(());
    }
    match (insn.op, insn.encoding) {
        (Op::Vzeroupper, _) => cpu.ymm_high = [0; 16],
        (Op::Vzeroall, _) => {
            cpu.xmm = [0; 16];
            cpu.ymm_high = [0; 16];
        }
        (Op::Ldmxcsr, _) => {
            let value = read_source(cpu, memory, insn)?[0] as u32;
            if value & !Mxcsr::WRITABLE != 0 {
                return Err(ExitReason::GeneralProtection);
            }
            cpu.mxcsr = Mxcsr(value);
        }
        (Op::Stmxcsr, _) => {
            if let Some(address) = vector_address(cpu, insn)? {
                write_mem(memory, address, 4, u64::from(cpu.mxcsr.0))?;
            }
        }
        (Op::Movd, Encoding::XmmGpr) => {
            let value = match rm_operand(insn)? {
                RmOperand::Reg(source) => read_reg(cpu, source, insn.size),
                RmOperand::Mem(operand) => read_mem(memory, address(cpu, &operand), insn.size)?,
            };
            write_ymm(cpu, reg, [u128::from(value), 0], length);
        }
        (Op::Movd, _) => {
            let value = cpu.xmm[usize::from(reg)] as u64;
            match rm_operand(insn)? {
                RmOperand::Reg(target) => write_reg(cpu, target, insn.size, value),
                RmOperand::Mem(operand) => {
                    write_mem(memory, address(cpu, &operand), insn.size, value)?;
                }
            }
        }
        (Op::Movmskps | Op::Movmskpd | Op::Pmovmskb, _) => {
            let bits = match insn.op {
                Op::Movmskps => 32,
                Op::Movmskpd => 64,
                _ => 8,
            };
            let value = read_source(cpu, memory, insn)?;
            let lanes = 128 / bits;
            let signs = (0..u32::from(length) / 16 * lanes).fold(0, |out, index| {
                let sign = lane(value[(index / lanes) as usize], bits, index % lanes) >> (bits - 1);
                out | sign << index
            });
            write_reg(cpu, insn.reg, insn.size, signs);
        }
        // VPMASKMOVD and VPMASKMOVQ: a lane is loaded or stored only when the
        // sign bit of its mask lane is set. Masked lanes are never accessed,
        // which is exactly the fault suppression the manuals specify: an
        // enabled lane that faults still raises.
        (Op::Pmaskmov, Encoding::XmmRm) => {
            let bits = if vex.wide { 64 } else { 32 };
            let width = (bits / 8) as u8;
            let Some(base) = vector_address(cpu, insn)? else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let count = u32::from(length) * 8 / bits;
            let per_half = 128 / bits;
            let mut value = [0; 2];
            for index in 0..count {
                if element(first, bits, index) >> (bits - 1) & 1 == 0 {
                    continue;
                }
                let addr = base
                    .checked_add(u64::from(index) * u64::from(width))
                    .ok_or(ExitReason::MemoryFault(
                        crate::memory::MemoryError::Overflow,
                    ))?;
                let lane_value = read_mem(memory, addr, width)?;
                let half = (index / per_half) as usize;
                value[half] |= u128::from(lane_value) << (bits * (index % per_half));
            }
            write_ymm(cpu, reg, value, length);
        }
        (Op::Pmaskmov, Encoding::RmXmm) => {
            let bits = if vex.wide { 64 } else { 32 };
            let width = (bits / 8) as u8;
            let Some(base) = vector_address(cpu, insn)? else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let count = u32::from(length) * 8 / bits;
            let value = read_ymm(cpu, reg);
            for index in 0..count {
                if element(first, bits, index) >> (bits - 1) & 1 == 0 {
                    continue;
                }
                let addr = base
                    .checked_add(u64::from(index) * u64::from(width))
                    .ok_or(ExitReason::MemoryFault(
                        crate::memory::MemoryError::Overflow,
                    ))?;
                write_mem(memory, addr, width, element(value, bits, index))?;
            }
        }

        // VMASKMOVPS and VMASKMOVPD: a lane is loaded or stored only when
        // the sign bit of its mask lane is set. Masked lanes are never
        // accessed, which is exactly the fault suppression the manuals
        // specify: an enabled lane that faults still raises.
        (Op::Maskmovps | Op::Maskmovpd, Encoding::XmmRm) => {
            let bits = if insn.op == Op::Maskmovps { 32 } else { 64 };
            let width = (bits / 8) as u8;
            let Some(base) = vector_address(cpu, insn)? else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let count = u32::from(length) * 8 / bits;
            let per_half = 128 / bits;
            let mut value = [0; 2];
            for index in 0..count {
                if element(first, bits, index) >> (bits - 1) & 1 == 0 {
                    continue;
                }
                let addr = base
                    .checked_add(u64::from(index) * u64::from(width))
                    .ok_or(ExitReason::MemoryFault(
                        crate::memory::MemoryError::Overflow,
                    ))?;
                let lane_value = read_mem(memory, addr, width)?;
                let half = (index / per_half) as usize;
                value[half] |= u128::from(lane_value) << (bits * (index % per_half));
            }
            write_ymm(cpu, reg, value, length);
        }
        (Op::Maskmovps | Op::Maskmovpd, Encoding::RmXmm) => {
            let bits = if insn.op == Op::Maskmovps { 32 } else { 64 };
            let width = (bits / 8) as u8;
            let Some(base) = vector_address(cpu, insn)? else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let count = u32::from(length) * 8 / bits;
            let value = read_ymm(cpu, reg);
            for index in 0..count {
                if element(first, bits, index) >> (bits - 1) & 1 == 0 {
                    continue;
                }
                let addr = base
                    .checked_add(u64::from(index) * u64::from(width))
                    .ok_or(ExitReason::MemoryFault(
                        crate::memory::MemoryError::Overflow,
                    ))?;
                write_mem(memory, addr, width, element(value, bits, index))?;
            }
        }
        // The gathers load each lane from its own address: base register,
        // sign-extended index lane times the SIB scale, plus the displacement.
        // The mask lane of the data width decides by its sign bit; a lane is
        // written and its mask lane cleared as it completes, so a fault in a
        // later lane leaves exactly the partial state the manuals specify for
        // a restart. Masked lanes are never accessed.
        (op, _) if is_gather(op) => {
            let bits = if vex.wide { 64 } else { 32 };
            let ibits = if matches!(
                insn.op,
                Op::Gatherdd | Op::Gatherdq | Op::Gatherdps | Op::Gatherdpd
            ) {
                32
            } else {
                64
            };
            let width = (bits / 8) as u8;
            let RmOperand::Mem(operand) = rm_operand(insn)? else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            if !operand.vsib {
                return Err(ExitReason::IllegalInstruction(0));
            }
            let Some((vector, scale)) = operand.index else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let indices = read_ymm(cpu, vector);
            let lanes = u32::from(length) * 8 / bits.max(ibits);
            let base = operand.base.map_or(0, |index| cpu.gpr[usize::from(index)]);
            let mask_target = vex.source.ok_or(ExitReason::IllegalInstruction(0))?;
            let mut mask = first;
            let mut result = read_ymm(cpu, reg);
            for lane_index in 0..lanes {
                if element(mask, bits, lane_index) >> (bits - 1) & 1 == 0 {
                    continue;
                }
                let raw = element(indices, ibits, lane_index);
                let index = if ibits == 32 {
                    i64::from(raw as u32 as i32) as u64
                } else {
                    raw
                };
                let address = base
                    .wrapping_add(index.wrapping_mul(1u64 << scale))
                    .wrapping_add(operand.disp as u64);
                let value = read_mem(memory, address, width)?;
                let per_half = 128 / bits;
                let half = (lane_index / per_half) as usize;
                let lane_mask = ((1u128 << bits) - 1) << (bits * (lane_index % per_half));
                result[half] = result[half] & !lane_mask
                    | u128::from(value) << (bits * (lane_index % per_half));
                // The lane is complete: it is written and its mask lane
                // cleared before the next lane is read, so a fault leaves
                // exactly the partial state the restart model specifies.
                mask[half] &= !lane_mask;
                write_ymm(cpu, mask_target, mask, length);
                write_ymm(cpu, reg, result, (lanes * bits / 8) as u8);
            }
            write_ymm(cpu, reg, result, (lanes * bits / 8) as u8);
            write_ymm(cpu, mask_target, [0, 0], length);
        }
        // The result is a general register, memory or flags, as in the legacy form.
        (_, Encoding::RegXmm | Encoding::GprXmmImm | Encoding::RegXmmImm)
        | (
            Op::Comiss
            | Op::Comisd
            | Op::Ucomiss
            | Op::Ucomisd
            | Op::Pcmpestri
            | Op::Pcmpistri
            | Op::Maskmovdqu,
            _,
        ) => execute_legacy(cpu, memory, insn)?,
        (Op::Pcmpestrm | Op::Pcmpistrm, _) => {
            execute_legacy(cpu, memory, insn)?;
            cpu.ymm_high[0] = 0;
        }
        (Op::Ptest, _) => {
            let source = read_source(cpu, memory, insn)?;
            let value = read_ymm(cpu, reg);
            cpu.flags = RFlags {
                zf: (0..halves).all(|half| value[half] & source[half] == 0),
                cf: (0..halves).all(|half| !value[half] & source[half] == 0),
                ..RFlags::default()
            };
        }
        // VTESTPS and VTESTPD: like PTEST, but only the sign bit of each
        // 32- or 64-bit lane participates in the AND and ANDN reductions.
        (Op::Testps | Op::Testpd, _) => {
            let bits = if insn.op == Op::Testps { 32 } else { 64 };
            let lanes = 128 / bits;
            let source = read_source(cpu, memory, insn)?;
            let value = read_ymm(cpu, reg);
            let sign = |half: usize, index: u32| lane(value[half], bits, index) >> (bits - 1) & 1;
            let sign_source =
                |half: usize, index: u32| lane(source[half], bits, index) >> (bits - 1) & 1;
            cpu.flags = RFlags {
                zf: (0..halves).all(|half| {
                    (0..lanes).all(|index| sign(half, index) & sign_source(half, index) == 0)
                }),
                cf: (0..halves).all(|half| {
                    (0..lanes).all(|index| (1 - sign(half, index)) & sign_source(half, index) == 0)
                }),
                ..RFlags::default()
            };
        }
        (Op::Cvtsi2ss | Op::Cvtsi2sd, _) => {
            let result = x86_float::from_general(cpu, memory, insn, first[0])?;
            write_ymm(cpu, reg, [result, 0], 16);
        }
        (_, Encoding::XmmGprImm) => {
            let result = insert_general(cpu, memory, insn, first[0])?;
            write_ymm(cpu, reg, [result, 0], 16);
        }
        // VEX.vvvv names the destination.
        (op, Encoding::RmImmXmm) => {
            let target = vex.source.ok_or(ExitReason::IllegalInstruction(0))?;
            let source = read_source(cpu, memory, insn)?;
            let result = source.map(|half| shift_by(op, half, insn.imm));
            write_ymm(cpu, target, result, length);
        }
        // Loads and stores of part of a vector. VMOVHLPS and VMOVLHPS are the
        // register forms of VMOVLPS and VMOVHPS.
        (Op::Movlps, Encoding::XmmRm) => {
            let source = read_source(cpu, memory, insn)?[0];
            let low = if in_memory { source } else { source >> 64 };
            write_ymm(cpu, reg, [first[0] & !LOW | low, 0], length);
        }
        (Op::Movhps, Encoding::XmmRm) => {
            let source = read_source(cpu, memory, insn)?[0];
            write_ymm(cpu, reg, [first[0] & LOW | source << 64, 0], length);
        }
        (Op::Movhps, _) => {
            if let Some(address) = vector_address(cpu, insn)? {
                write_mem(memory, address, 8, (cpu.xmm[usize::from(reg)] >> 64) as u64)?;
            }
        }
        // Between registers VMOVSS and VMOVSD keep the rest of the first source.
        (Op::Movss | Op::Movsd, encoding) if !in_memory => {
            let mask = if insn.op == Op::Movss {
                u128::from(u32::MAX)
            } else {
                LOW
            };
            let RmOperand::Reg(rm) = rm_operand(insn)? else {
                return Err(ExitReason::IllegalInstruction(0));
            };
            let (target, source) = if encoding == Encoding::XmmRm {
                (reg, rm.index)
            } else {
                (rm.index, reg)
            };
            let low = cpu.xmm[usize::from(source)] & mask;
            write_ymm(cpu, target, [first[0] & !mask | low, 0], 16);
        }
        (Op::Movss | Op::Movsd | Op::Movq, Encoding::XmmRm) => {
            let mask = if insn.op == Op::Movss {
                u128::from(u32::MAX)
            } else {
                LOW
            };
            let source = read_source(cpu, memory, insn)?[0] & mask;
            write_ymm(cpu, reg, [source, 0], 16);
        }
        (_, Encoding::RmXmm) => {
            let value = read_ymm(cpu, reg);
            match (vector_address(cpu, insn)?, rm_operand(insn)?) {
                (Some(address), _) => write_bytes(memory, address, insn.rm_size, value)?,
                (None, RmOperand::Reg(target)) => {
                    let mask = if insn.op == Op::Movq { LOW } else { u128::MAX };
                    write_ymm(cpu, target.index, [value[0] & mask, value[1]], length);
                }
                (None, RmOperand::Mem(_)) => return Err(ExitReason::IllegalInstruction(0)),
            }
        }
        (Op::Movaps | Op::Movups | Op::Movdqa | Op::Movdqu | Op::Movntdqa | Op::Lddqu, _) => {
            let source = read_source(cpu, memory, insn)?;
            write_ymm(cpu, reg, source, length);
        }
        (Op::Vextractf128 | Op::Vextracti128, _) => {
            let value = read_ymm(cpu, reg)[(insn.imm & 1) as usize];
            match (vector_address(cpu, insn)?, rm_operand(insn)?) {
                (Some(address), _) => write_bytes(memory, address, 16, [value, 0])?,
                (None, RmOperand::Reg(target)) => write_ymm(cpu, target.index, [value, 0], 16),
                (None, RmOperand::Mem(_)) => return Err(ExitReason::IllegalInstruction(0)),
            }
        }
        // These integer rules operate independently on each active half.
        // Read the entire operand before committing either half.
        (op, Encoding::XmmRm) if lane_binary_rule(op).is_some() => {
            let source = read_source(cpu, memory, insn)?;
            let mut result = [0; 2];
            for half in 0..halves {
                result[half] = packed(op, first[half], source[half]);
            }
            write_ymm(cpu, reg, result, length);
        }
        (op, encoding) => {
            // F16C: VCVTPH2PS reads the ModRM operand; VCVTPS2PH writes it and
            // reads the register named by ModRM.reg. Both VEX.W and a nonzero
            // VEX.vvvv are rejected by the decoder. A store's address and
            // permissions are checked before the conversion, so a fault raises
            // no MXCSR flags.
            if matches!(op, Op::Vcvtph2ps | Op::Vcvtps2ph) {
                let destination = if op == Op::Vcvtps2ph {
                    match vector_address(cpu, insn)? {
                        Some(address) => {
                            if !canonical_access(address, insn.rm_size) {
                                return Err(ExitReason::GeneralProtection);
                            }
                            if !memory.can_write(address, usize::from(insn.rm_size)) {
                                return Err(ExitReason::MemoryFault(
                                    MemoryError::PermissionViolation {
                                        address,
                                        required: "write",
                                    },
                                ));
                            }
                            Some(address)
                        }
                        None => None,
                    }
                } else {
                    None
                };
                let source = if op == Op::Vcvtph2ps {
                    read_source(cpu, memory, insn)?
                } else {
                    read_ymm(cpu, reg)
                };
                let result =
                    x86_float::half_precision(cpu, op, source, length, lane_immediate(insn))?
                        .ok_or(ExitReason::IllegalInstruction(0))?;
                if op == Op::Vcvtph2ps {
                    write_ymm(cpu, reg, result, length);
                } else if let Some(address) = destination {
                    write_bytes(memory, address, insn.rm_size, result)?;
                } else {
                    let RmOperand::Reg(target) = rm_operand(insn)? else {
                        return Err(ExitReason::IllegalInstruction(0));
                    };
                    write_ymm(cpu, target.index, result, 16);
                }
                return Ok(());
            }
            let source = read_source(cpu, memory, insn)?;
            let imm = lane_immediate(insn);
            if let Some(shape) = x86_float::fused_shape(op) {
                let destination = read_ymm(cpu, reg);
                let result =
                    x86_float::fused(cpu, shape, destination, first, source, length, vex.wide)?;
                let write = if shape.scalar { 16 } else { length };
                write_ymm(cpu, reg, result, write);
                return Ok(());
            }
            if let Some(result) = x86_float::vector(cpu, op, first, source, length, imm)? {
                write_ymm(cpu, reg, result, length);
                return Ok(());
            }
            let result = match (op, encoding) {
                (Op::Movddup, _) => source.map(|half| doubles(half, |_| 0)),
                (Op::Movsldup, _) => source.map(|half| singles(half, |index| index & !1)),
                (Op::Movshdup, _) => source.map(|half| singles(half, |index| index | 1)),
                (Op::Vbroadcastss, _) => [singles(source[0], |_| 0); 2],
                (Op::Vbroadcastsd, _) => [doubles(source[0], |_| 0); 2],
                (Op::Vbroadcastf128, _) => [source[0]; 2],
                (Op::Vinsertf128, _) => {
                    let mut result = first;
                    result[(imm & 1) as usize] = source[0];
                    result
                }
                (Op::Vperm2f128 | Op::Vperm2i128, _) => {
                    [half(first, source, imm), half(first, source, imm >> 4)]
                }
                (Op::Vinserti128, _) => {
                    let mut result = first;
                    result[(imm & 1) as usize] = source[0];
                    result
                }
                // AVX2: the source selects a lane of the second source by the
                // index of the same lane in the first, for VPERMD and VPERMPS,
                // or by two immediate bits for VPERMQ and VPERMPD.
                (Op::Vpermd | Op::Vpermps, _) => elements(length, 32, |index| {
                    element(source, 32, (element(first, 32, index) & 7) as u32)
                }),
                (Op::Vpermq | Op::Vpermpd, _) => elements(length, 64, |index| {
                    element(source, 64, (imm >> (2 * index)) as u32 & 3)
                }),
                (Op::Vpbroadcastb, _) => [splat(source[0] as u64, 8); 2],
                (Op::Vpbroadcastw, _) => [splat(source[0] as u64, 16); 2],
                (Op::Vpbroadcastd, _) => [splat(source[0] as u64, 32); 2],
                (Op::Vpbroadcastq, _) => [splat(source[0] as u64, 64); 2],
                (Op::Vbroadcasti128, _) => [source[0]; 2],
                // AVX2 PMOVSX and PMOVZX widen consecutive source lanes from
                // one XMM register or a width-specific memory operand. The
                // second output half consumes the following source lanes.
                (
                    Op::Pmovsxbw
                    | Op::Pmovsxbd
                    | Op::Pmovsxbq
                    | Op::Pmovsxwd
                    | Op::Pmovsxwq
                    | Op::Pmovsxdq
                    | Op::Pmovzxbw
                    | Op::Pmovzxbd
                    | Op::Pmovzxbq
                    | Op::Pmovzxwd
                    | Op::Pmovzxwq
                    | Op::Pmovzxdq,
                    Encoding::XmmRm,
                ) if length == 32 => {
                    let (from, to, sign) = match insn.op {
                        Op::Pmovsxbw | Op::Pmovzxbw => (8, 16, insn.op == Op::Pmovsxbw),
                        Op::Pmovsxbd | Op::Pmovzxbd => (8, 32, insn.op == Op::Pmovsxbd),
                        Op::Pmovsxbq | Op::Pmovzxbq => (8, 64, insn.op == Op::Pmovsxbq),
                        Op::Pmovsxwd | Op::Pmovzxwd => (16, 32, insn.op == Op::Pmovsxwd),
                        Op::Pmovsxwq | Op::Pmovzxwq => (16, 64, insn.op == Op::Pmovsxwq),
                        _ => (32, 64, matches!(insn.op, Op::Pmovsxdq)),
                    };
                    widen_pair(source[0], from, to, sign)
                }
                (Op::Vpblendd, _) => [0, 1].map(|half| {
                    (0..4).fold(0, |out, index| {
                        // One immediate bit for each 32-bit lane of the whole
                        // vector, so the high half reads bits 4 to 7.
                        let chosen = if imm >> (4 * half as u64 + index) & 1 == 1 {
                            source[half]
                        } else {
                            first[half]
                        };
                        out | chosen & (u128::from(u32::MAX) << (32 * index))
                    })
                }),
                // AVX2 per-lane shifts: VEX.vvvv holds the data and the ModRM
                // operand the counts, as the operation sections of the manual
                // name SRC1 and SRC2. A count wider than the element zeroes a
                // logical shift and sign-fills an arithmetic one.
                (Op::Vpsllv | Op::Vpsrlv | Op::Vpsravd, _) => {
                    let bits = if vex.wide { 64 } else { 32 };
                    elements(length, bits, |index| {
                        let value = element(first, bits, index);
                        let count = element(source, bits, index);
                        if count >= u64::from(bits) {
                            let negative = value >> (bits - 1) & 1 == 1;
                            if insn.op == Op::Vpsravd && negative {
                                if bits == 64 {
                                    u64::MAX
                                } else {
                                    u64::from(u32::MAX)
                                }
                            } else {
                                0
                            }
                        } else {
                            let shift = count as u32;
                            match insn.op {
                                Op::Vpsllv => value << shift,
                                Op::Vpsrlv => value >> shift,
                                _ => ((value << (64 - bits)) as i64 >> (64 - bits) >> shift) as u64,
                            }
                        }
                    })
                }
                // The same selectors serve both halves.
                (Op::Vpermilps, Encoding::XmmRmImm) => {
                    source.map(|half| singles(half, |index| (imm >> (2 * index) & 3) as u32))
                }
                // One selector bit for each of the four results.
                (Op::Vpermilpd, Encoding::XmmRmImm) => [0, 1].map(|half| {
                    doubles(source[half], |index| {
                        (imm >> (2 * half as u32 + index) & 1) as u32
                    })
                }),
                // The source selects from the first source, lane by lane.
                (Op::Vpermilps, _) => [0, 1].map(|half| {
                    singles(first[half], |index| {
                        (lane(source[half], 32, index) & 3) as u32
                    })
                }),
                (Op::Vpermilpd, _) => [0, 1].map(|half| {
                    doubles(first[half], |index| {
                        (lane(source[half], 64, index) >> 1 & 1) as u32
                    })
                }),
                // The sign bits of a fourth register select the source.
                (Op::Pblendvb | Op::Blendvps | Op::Blendvpd, _) => {
                    let control = read_ymm(cpu, (imm >> 4) as u8);
                    [0, 1].map(|half| select(op, first[half], source[half], control[half]))
                }
                // The VEX AES forms are the non-destructive encodings of the
                // legacy round operations: the state comes from VEX.vvvv, and
                // the round key or the source from the ModRM operand. AESIMC
                // and AESKEYGENASSIST have no VEX.vvvv source.
                (Op::Aesenc | Op::Aesenclast | Op::Aesdec | Op::Aesdeclast, _) => {
                    [0, 1].map(|half| aes(op, first[half], source[half], 0))
                }
                (Op::Aesimc, _) => [0, 1].map(|half| aes(op, 0, source[half], 0)),
                (Op::Aeskeygenassist, _) => [0, 1].map(|half| aes(op, 0, source[half], imm)),
                // The carry-less multiply selects its qwords by the immediate,
                // with the first source in VEX.vvvv rather than the destination.
                (Op::Pclmulqdq, _) => {
                    [0, 1].map(|half| carryless_multiply_selected(first[half], source[half], imm))
                }
                (_, Encoding::XmmRmImm) => {
                    // Immediate bits for the low half only; others serve both.
                    let used = match op {
                        Op::Blendps => 4,
                        Op::Blendpd | Op::Shufpd => 2,
                        Op::Mpsadbw => 3,
                        _ => 0,
                    };
                    [0, 1].map(|half| {
                        let imm = imm >> (used * half);
                        controlled(op, first[half], source[half], imm)
                    })
                }
                // Uniform-count shifts: the count is the low 64 bits of the
                // second source, an xmm operand even in the 256-bit forms, so
                // both halves shift by the same count.
                (
                    Op::Psllw
                    | Op::Pslld
                    | Op::Psllq
                    | Op::Psrlw
                    | Op::Psrld
                    | Op::Psrlq
                    | Op::Psraw
                    | Op::Psrad,
                    Encoding::XmmRm,
                ) => {
                    let count = source[0] as u64;
                    [0, 1].map(|half| shift_by(op, first[half], count))
                }
                (_, Encoding::XmmRm) => [0, 1].map(|half| packed(op, first[half], source[half])),
                _ => return Err(ExitReason::IllegalInstruction(0)),
            };
            write_ymm(cpu, reg, result, length);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn vex_integer_subtract_alias_preserves_flags_and_clears_inactive_half() {
        for (prefix, high) in [(0xe1, 0), (0xe5, 5)] {
            // vpsubd xmm2, xmm3, xmm2 (and its YMM form)
            let code = [0xc5, prefix, 0xfa, 0xd2];
            let insn =
                crate::x86_decode::decode(0, |addr| code.get(addr as usize).copied().ok_or(()))
                    .unwrap();
            let mut cpu = CpuState::new(0, 0);
            cpu.flags.cf = true;
            cpu.mxcsr.0 |= 0x21;
            cpu.xmm[2] = 1;
            cpu.xmm[3] = 2 << 32;
            cpu.ymm_high[2] = 4;
            cpu.ymm_high[3] = 9;
            let old = cpu.clone();
            execute(&mut cpu, &mut GuestMemory::new(), &insn).unwrap();
            assert_eq!(cpu.xmm[2], 0x2_ffff_ffff);
            assert_eq!(cpu.ymm_high[2], high);
            assert_eq!(cpu.flags, old.flags);
            assert_eq!(cpu.mxcsr.0, old.mxcsr.0);
        }
    }

    #[test]
    fn vex_integer_add_fault_in_upper_half_is_atomic() {
        // vpaddd ymm2, ymm3, [rax]
        let code = [0xc5, 0xe5, 0xfe, 0x10];
        let insn = crate::x86_decode::decode(0, |addr| code.get(addr as usize).copied().ok_or(()))
            .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x2000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut cpu = CpuState::new(0, 0);
        cpu.set(Register::Rax, 0x2ff0);
        cpu.xmm[2] = 11;
        cpu.ymm_high[2] = 22;
        let old = cpu.clone();
        assert!(matches!(
            execute(&mut cpu, &mut memory, &insn),
            Err(ExitReason::MemoryFault(_))
        ));
        assert_eq!(cpu, old);
    }

    const WAVE56_SHAPES: [(u8, u32, u32); 6] = [
        (0, 8, 16),
        (1, 8, 32),
        (2, 8, 64),
        (3, 16, 32),
        (4, 16, 64),
        (5, 32, 64),
    ];

    fn wave54_pack(values: [f32; 4]) -> u128 {
        values
            .into_iter()
            .enumerate()
            .fold(0u128, |out, (i, value)| {
                out | (u128::from(value.to_bits()) << (32 * i))
            })
    }

    fn wave54_lane(value: u128, index: usize) -> f32 {
        f32::from_bits((value >> (32 * index)) as u32)
    }

    fn wave54_near(actual: f32, expected: f32) {
        assert!(actual.is_finite());
        assert!(
            (actual - expected).abs() / expected.abs() <= 1.5 / 4096.0,
            "{actual} outside estimate bound for {expected}"
        );
    }

    #[test]
    fn wave54_packed_estimates_and_upper_zeroing() {
        for (opcode, rsqrt) in [(0x52, true), (0x53, false)] {
            for (prefix, wide) in [(0xf8, false), (0xfc, true)] {
                // vrsqrtps/vrcpps xmm/ymm2, xmm/ymm3
                let code = [0xc5, prefix, opcode, 0xd3];
                let insn =
                    crate::x86_decode::decode(0, |addr| code.get(addr as usize).copied().ok_or(()))
                        .unwrap();
                let mut cpu = CpuState::new(0, 0);
                let mut memory = GuestMemory::new();
                cpu.xmm[3] = wave54_pack([1.0, 4.0, 16.0, 25.0]);
                cpu.ymm_high[3] = wave54_pack([0.25, 9.0, 64.0, 100.0]);
                cpu.ymm_high[2] = u128::MAX;
                let mxcsr = cpu.mxcsr.0;
                let flags = cpu.flags;
                execute(&mut cpu, &mut memory, &insn).unwrap();
                for (i, input) in [1.0f32, 4.0, 16.0, 25.0].into_iter().enumerate() {
                    wave54_near(
                        wave54_lane(cpu.xmm[2], i),
                        if rsqrt {
                            1.0 / input.sqrt()
                        } else {
                            1.0 / input
                        },
                    );
                }
                if wide {
                    for (i, input) in [0.25f32, 9.0, 64.0, 100.0].into_iter().enumerate() {
                        wave54_near(
                            wave54_lane(cpu.ymm_high[2], i),
                            if rsqrt {
                                1.0 / input.sqrt()
                            } else {
                                1.0 / input
                            },
                        );
                    }
                } else {
                    assert_eq!(cpu.ymm_high[2], 0);
                }
                assert_eq!(cpu.mxcsr.0, mxcsr);
                assert_eq!(cpu.flags, flags);
            }
        }
        // Packed forms reserve the encoded vvvv field (must be all ones).
        let bad = [0xc5, 0xf0, 0x52, 0xd3];
        assert!(
            crate::x86_decode::decode(0, |addr| bad.get(addr as usize).copied().ok_or(())).is_err()
        );
    }

    #[test]
    fn wave54_scalar_merge_and_memory_fault_atomicity() {
        for (opcode, expected) in [(0x52, 0.25f32), (0x53, 0.0625f32)] {
            // vrsqrtss/vrcpss xmm2, xmm3, dword ptr [rax]
            let code = [0xc5, 0xe2, opcode, 0x10];
            let insn =
                crate::x86_decode::decode(0, |addr| code.get(addr as usize).copied().ok_or(()))
                    .unwrap();
            let mut memory = GuestMemory::new();
            let mut cpu = CpuState::new(0, 0);
            cpu.xmm[3] = wave54_pack([99.0, 7.0, 8.0, 9.0]);
            cpu.xmm[2] = u128::MAX;
            cpu.ymm_high[2] = u128::MAX;
            cpu.set(Register::Rax, 0x2001);
            let old = cpu.clone();
            assert!(execute(&mut cpu, &mut memory, &insn).is_err());
            assert_eq!(cpu, old);
            memory
                .map_region(0x2000, 8, MemoryPermissions::READ_WRITE)
                .unwrap();
            memory.write_u32(0x2001, 16.0f32.to_bits()).unwrap();
            execute(&mut cpu, &mut memory, &insn).unwrap();
            wave54_near(wave54_lane(cpu.xmm[2], 0), expected);
            assert_eq!(cpu.xmm[2] >> 32, cpu.xmm[3] >> 32);
            assert_eq!(cpu.ymm_high[2], 0);
            assert_eq!(cpu.mxcsr.0, old.mxcsr.0);
        }
    }

    #[test]
    fn wave54_rsqrt_special_values() {
        let code = [0xc5, 0xf8, 0x52, 0xd3];
        let insn = crate::x86_decode::decode(0, |addr| code.get(addr as usize).copied().ok_or(()))
            .unwrap();
        let mut memory = GuestMemory::new();
        let mut cpu = CpuState::new(0, 0);
        cpu.xmm[3] = wave54_pack([0.0, -0.0, f32::INFINITY, -4.0]);
        let mxcsr = cpu.mxcsr.0;
        execute(&mut cpu, &mut memory, &insn).unwrap();
        assert_eq!(
            wave54_lane(cpu.xmm[2], 0).to_bits(),
            f32::INFINITY.to_bits()
        );
        assert_eq!(
            wave54_lane(cpu.xmm[2], 1).to_bits(),
            f32::NEG_INFINITY.to_bits()
        );
        assert_eq!(wave54_lane(cpu.xmm[2], 2).to_bits(), 0);
        assert!(wave54_lane(cpu.xmm[2], 3).is_nan());
        assert_eq!(cpu.mxcsr.0, mxcsr);
        cpu.xmm[3] = wave54_pack([f32::from_bits(1), f32::from_bits(0x80000001), f32::NAN, 1.0]);
        execute(&mut cpu, &mut memory, &insn).unwrap();
        assert_eq!(wave54_lane(cpu.xmm[2], 0), f32::INFINITY);
        assert_eq!(wave54_lane(cpu.xmm[2], 1), f32::NEG_INFINITY);
        assert!(wave54_lane(cpu.xmm[2], 2).is_nan());
        assert_eq!(cpu.mxcsr.0, mxcsr);
    }

    #[test]
    fn wave54_dbt_packed_memory_estimate() {
        const ENTRY: u64 = 0x400000;
        // vrsqrtps ymm2, ymmword ptr [rax]; hlt
        let code = [0xc5, 0xfc, 0x52, 0x10, 0xf4];
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();
        memory
            .map_region(0x2000, 64, MemoryPermissions::READ_WRITE)
            .unwrap();
        let values = [1.0f32, 4.0, 9.0, 16.0, 25.0, 36.0, 49.0, 64.0];
        for (i, value) in values.into_iter().enumerate() {
            memory
                .write_u32(0x2001 + 4 * i as u64, value.to_bits())
                .unwrap();
        }
        let mut cpu = CpuState::new(ENTRY, 0);
        cpu.set(Register::Rax, 0x2001);
        let mut dbt = DbtEngine::new(64 * 1024).unwrap();
        let result = dbt.run(&mut cpu, &mut memory, 16);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        for (i, value) in values.into_iter().enumerate() {
            let half = if i < 4 { cpu.xmm[2] } else { cpu.ymm_high[2] };
            wave54_near(wave54_lane(half, i % 4), 1.0 / value.sqrt());
        }
    }

    fn wave56_source(from: u32) -> u128 {
        let sign = 1u128 << (from - 1);
        let max = (1u128 << from) - 1;
        let values = [1, sign, max, sign - 1, 0, sign + 1, 2, max - 1];
        (0..128 / from).fold(0, |bits, i| {
            bits | (values[i as usize % values.len()] << (i * from))
        })
    }

    fn wave56_expected(source: u128, from: u32, to: u32, signed: bool, wide: bool) -> [u128; 2] {
        let mut result = [0u128; 2];
        let count = (if wide { 256 } else { 128 }) / to;
        let in_mask = (1u128 << from) - 1;
        let out_mask = (1u128 << to) - 1;
        for i in 0..count {
            let raw = (source >> (i * from)) & in_mask;
            let value = if signed && raw & (1u128 << (from - 1)) != 0 {
                (raw | (out_mask ^ in_mask)) & out_mask
            } else {
                raw
            };
            let offset = i * to;
            result[(offset / 128) as usize] |= value << (offset % 128);
        }
        result
    }

    #[test]
    fn wave56_all_register_widenings_and_aliases() {
        for (base, signed) in [(0x20, true), (0x30, false)] {
            for (delta, from, to) in WAVE56_SHAPES {
                for (prefix, wide) in [(0x79, false), (0x7d, true)] {
                    for (modrm, dst) in [(0xd3, 2usize), (0xdb, 3usize)] {
                        // Distinct destination, and destination aliases source.
                        let code = [0xc4, 0xe2, prefix, base + delta, modrm];
                        let insn = crate::x86_decode::decode(0, |addr| {
                            code.get(addr as usize).copied().ok_or(())
                        })
                        .unwrap();
                        let source = wave56_source(from);
                        let mut cpu = CpuState::new(0, 0);
                        let mut memory = GuestMemory::new();
                        cpu.xmm[3] = source;
                        cpu.ymm_high[3] = u128::MAX; // must not be read as source
                        cpu.ymm_high[2] = u128::MAX;
                        let flags = cpu.flags;
                        let mxcsr = cpu.mxcsr.0;
                        execute(&mut cpu, &mut memory, &insn).unwrap();
                        assert_eq!(
                            [cpu.xmm[dst], cpu.ymm_high[dst]],
                            wave56_expected(source, from, to, signed, wide)
                        );
                        assert_eq!(cpu.flags, flags);
                        assert_eq!(cpu.mxcsr.0, mxcsr);
                        if dst != 3 {
                            assert_eq!(cpu.xmm[3], source);
                            assert_eq!(cpu.ymm_high[3], u128::MAX);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn wave56_exact_unaligned_memory_width_and_atomic_fault() {
        const DATA: u64 = 0x4001;
        for (base, signed) in [(0x20, true), (0x30, false)] {
            for (delta, from, to) in WAVE56_SHAPES {
                for (prefix, wide) in [(0x79, false), (0x7d, true)] {
                    let code = [0xc4, 0xe2, prefix, base + delta, 0x10];
                    let insn = crate::x86_decode::decode(0, |addr| {
                        code.get(addr as usize).copied().ok_or(())
                    })
                    .unwrap();
                    let size = ((if wide { 32 } else { 16 }) * from / to) as usize;
                    assert_eq!(usize::from(insn.rm_size), size);
                    let source = wave56_source(from);
                    let bytes = source.to_le_bytes();
                    let mut memory = GuestMemory::new();
                    memory
                        .map_region_with_data(
                            DATA,
                            size,
                            MemoryPermissions::READ_WRITE,
                            &bytes[..size],
                        )
                        .unwrap();
                    let mut cpu = CpuState::new(0, 0);
                    cpu.set(Register::Rax, DATA);
                    cpu.ymm_high[2] = u128::MAX;
                    execute(&mut cpu, &mut memory, &insn).unwrap();
                    assert_eq!(
                        [cpu.xmm[2], cpu.ymm_high[2]],
                        wave56_expected(source, from, to, signed, wide)
                    );
                    let mut short = GuestMemory::new();
                    short
                        .map_region_with_data(
                            DATA,
                            size - 1,
                            MemoryPermissions::READ_WRITE,
                            &bytes[..size - 1],
                        )
                        .unwrap();
                    let before = cpu.clone();
                    assert!(matches!(
                        execute(&mut cpu, &mut short, &insn),
                        Err(ExitReason::MemoryFault(_))
                    ));
                    assert_eq!(cpu, before);
                }
            }
        }
    }

    #[test]
    fn wave56_reserved_vvvv_rejected() {
        for (base, _) in [(0x20, true), (0x30, false)] {
            for (delta, _, _) in WAVE56_SHAPES {
                for prefix in [0x71, 0x75] {
                    let code = [0xc4, 0xe2, prefix, base + delta, 0xd3];
                    assert!(
                        crate::x86_decode::decode(0, |addr| {
                            code.get(addr as usize).copied().ok_or(())
                        })
                        .is_err()
                    );
                }
            }
        }
    }

    #[test]
    fn wave56_dbt_widenings() {
        const ENTRY: u64 = 0x400000;
        const DATA: u64 = 0x4001;
        for (base, signed) in [(0x20, true), (0x30, false)] {
            for (delta, from, to) in WAVE56_SHAPES {
                for (prefix, wide) in [(0x79, false), (0x7d, true)] {
                    let code = [0xc4, 0xe2, prefix, base + delta, 0x10, 0xf4];
                    let source = wave56_source(from);
                    let size = ((if wide { 32 } else { 16 }) * from / to) as usize;
                    let mut memory = GuestMemory::new();
                    memory
                        .map_region_with_data(
                            ENTRY,
                            code.len(),
                            MemoryPermissions::READ_EXECUTE,
                            &code,
                        )
                        .unwrap();
                    memory
                        .map_region_with_data(
                            DATA,
                            size,
                            MemoryPermissions::READ_WRITE,
                            &source.to_le_bytes()[..size],
                        )
                        .unwrap();
                    let mut cpu = CpuState::new(ENTRY, 0);
                    cpu.set(Register::Rax, DATA);
                    cpu.ymm_high[2] = u128::MAX;
                    let mut dbt = DbtEngine::new(64 * 1024).unwrap();
                    let result = dbt.run(&mut cpu, &mut memory, 16);
                    assert_eq!(result.exit_reason, ExitReason::Halt);
                    assert_eq!(
                        [cpu.xmm[2], cpu.ymm_high[2]],
                        wave56_expected(source, from, to, signed, wide)
                    );
                }
            }
        }
    }

    fn wave57_inputs() -> ([u128; 2], [u128; 2]) {
        let a = std::array::from_fn(|h| {
            u128::from_le_bytes(std::array::from_fn(|i| (3 * i + 53 * h + 1) as u8))
        });
        let b = std::array::from_fn(|h| {
            u128::from_le_bytes(std::array::from_fn(|i| (7 * i + 31 * h + 9) as u8))
        });
        (a, b)
    }

    fn wave57_expected(opcode: u8, a: [u128; 2], b: [u128; 2], imm: u8, wide: bool) -> [u128; 2] {
        let mut out = [0u128; 2];
        for h in 0..if wide { 2 } else { 1 } {
            out[h] = match opcode {
                0xdb => a[h] & b[h],
                0xdf => !a[h] & b[h],
                0xeb => a[h] | b[h],
                0xef => a[h] ^ b[h],
                0x0e => {
                    let aa = a[h].to_le_bytes();
                    let bb = b[h].to_le_bytes();
                    u128::from_le_bytes(std::array::from_fn(|i| {
                        if imm & (1 << (i / 2)) != 0 {
                            bb[i]
                        } else {
                            aa[i]
                        }
                    }))
                }
                0x0f => {
                    let aa = a[h].to_le_bytes();
                    let bb = b[h].to_le_bytes();
                    u128::from_le_bytes(std::array::from_fn(|i| match i + usize::from(imm) {
                        j @ 0..=15 => bb[j],
                        j @ 16..=31 => aa[j - 16],
                        _ => 0,
                    }))
                }
                0x42 => {
                    let aa = a[h].to_le_bytes();
                    let bb = b[h].to_le_bytes();
                    let control = imm >> (3 * h);
                    let start_a = usize::from((control >> 2) & 1) * 4;
                    let start_b = usize::from(control & 3) * 4;
                    (0..8).fold(0u128, |out, i| {
                        let sum: u128 = (0..4)
                            .map(|j| u128::from(aa[start_a + i + j].abs_diff(bb[start_b + j])))
                            .sum();
                        out | sum << (16 * i)
                    })
                }
                _ => unreachable!(),
            };
        }
        out
    }

    fn wave57_code(opcode: u8, wide: bool, memory: bool, imm: u8) -> Vec<u8> {
        // destination 2, first source 1, second source 3 or [rax].
        let prefix = if wide { 0x75 } else { 0x71 };
        let modrm = if memory { 0x10 } else { 0xd3 };
        if matches!(opcode, 0xdb | 0xdf | 0xeb | 0xef) {
            vec![0xc5, prefix | 0x80, opcode, modrm]
        } else {
            vec![0xc4, 0xe3, prefix, opcode, modrm, imm]
        }
    }

    #[test]
    fn wave57_register_forms_and_controls() {
        let (a, b) = wave57_inputs();
        for opcode in [0xdb, 0xdf, 0xeb, 0xef, 0x0e, 0x0f, 0x42] {
            for wide in [false, true] {
                for imm in [0, 1, 7, 15, 16, 31, 32, 0xa5, 0xff] {
                    let code = wave57_code(opcode, wide, false, imm);
                    let insn = crate::x86_decode::decode(0, |addr| {
                        code.get(addr as usize).copied().ok_or(())
                    })
                    .unwrap();
                    let mut cpu = CpuState::new(0, 0);
                    let mut mem = GuestMemory::new();
                    cpu.xmm[1] = a[0];
                    cpu.ymm_high[1] = a[1];
                    cpu.xmm[3] = b[0];
                    cpu.ymm_high[3] = b[1];
                    cpu.ymm_high[2] = u128::MAX;
                    let flags = cpu.flags;
                    let mxcsr = cpu.mxcsr.0;
                    execute(&mut cpu, &mut mem, &insn).unwrap();
                    assert_eq!(
                        [cpu.xmm[2], cpu.ymm_high[2]],
                        wave57_expected(opcode, a, b, imm, wide),
                        "opcode {opcode:x}, imm {imm:x}, wide {wide}"
                    );
                    assert_eq!(cpu.flags, flags);
                    assert_eq!(cpu.mxcsr.0, mxcsr);
                    assert_eq!([cpu.xmm[1], cpu.ymm_high[1]], a);
                    assert_eq!([cpu.xmm[3], cpu.ymm_high[3]], b);
                }
            }
        }
    }

    #[test]
    fn wave57_memory_width_and_fault_atomicity() {
        let (a, b) = wave57_inputs();
        let bytes = [b[0].to_le_bytes(), b[1].to_le_bytes()].concat();
        for opcode in [0xdb, 0xdf, 0xeb, 0xef, 0x0e, 0x0f, 0x42] {
            for wide in [false, true] {
                let code = wave57_code(opcode, wide, true, 0x2c);
                let insn =
                    crate::x86_decode::decode(0, |addr| code.get(addr as usize).copied().ok_or(()))
                        .unwrap();
                let size = if wide { 32 } else { 16 };
                assert_eq!(usize::from(insn.rm_size), size);
                for available in [size - 1, size] {
                    let mut cpu = CpuState::new(0, 0);
                    let mut mem = GuestMemory::new();
                    cpu.set(Register::Rax, 0x4001);
                    cpu.xmm[1] = a[0];
                    cpu.ymm_high[1] = a[1];
                    cpu.xmm[2] = 123;
                    cpu.ymm_high[2] = 456;
                    mem.map_region_with_data(
                        0x4001,
                        available,
                        MemoryPermissions::READ_WRITE,
                        &bytes[..available],
                    )
                    .unwrap();
                    let flags = cpu.flags;
                    let mxcsr = cpu.mxcsr.0;
                    let result = execute(&mut cpu, &mut mem, &insn);
                    if available < size {
                        assert!(matches!(result, Err(ExitReason::MemoryFault(_))));
                        assert_eq!([cpu.xmm[2], cpu.ymm_high[2]], [123, 456]);
                    } else {
                        result.unwrap();
                        assert_eq!(
                            [cpu.xmm[2], cpu.ymm_high[2]],
                            wave57_expected(opcode, a, b, 0x2c, wide)
                        );
                    }
                    assert_eq!(cpu.flags, flags);
                    assert_eq!(cpu.mxcsr.0, mxcsr);
                }
            }
        }
    }

    #[test]
    fn wave57_extended_register_aliasing() {
        // Independently authored VPXOR ymm10, ymm10, ymm12 (VEX3).
        let code = [0xc4, 0x41, 0x2d, 0xef, 0xd4];
        let insn = crate::x86_decode::decode(0, |addr| code.get(addr as usize).copied().ok_or(()))
            .unwrap();
        let (a, b) = wave57_inputs();
        let mut cpu = CpuState::new(0, 0);
        let mut mem = GuestMemory::new();
        cpu.xmm[10] = a[0];
        cpu.ymm_high[10] = a[1];
        cpu.xmm[12] = b[0];
        cpu.ymm_high[12] = b[1];
        execute(&mut cpu, &mut mem, &insn).unwrap();
        assert_eq!(
            [cpu.xmm[10], cpu.ymm_high[10]],
            wave57_expected(0xef, a, b, 0, true)
        );
        assert_eq!([cpu.xmm[12], cpu.ymm_high[12]], b);
    }

    #[test]
    fn wave57_dbt_all_wide_forms() {
        const ENTRY: u64 = 0x400000;
        let (a, b) = wave57_inputs();
        let bytes = [b[0].to_le_bytes(), b[1].to_le_bytes()].concat();
        for opcode in [0xdb, 0xdf, 0xeb, 0xef, 0x0e, 0x0f, 0x42] {
            let mut code = wave57_code(opcode, true, true, 0x2c);
            code.push(0xf4);
            let mut cpu = CpuState::new(ENTRY, 0);
            let mut mem = GuestMemory::new();
            mem.map_region_with_data(ENTRY, code.len(), MemoryPermissions::READ_EXECUTE, &code)
                .unwrap();
            mem.map_region_with_data(0x4001, 32, MemoryPermissions::READ_WRITE, &bytes)
                .unwrap();
            cpu.set(Register::Rax, 0x4001);
            cpu.xmm[1] = a[0];
            cpu.ymm_high[1] = a[1];
            let mut dbt = DbtEngine::new(64 * 1024).unwrap();
            let result = dbt.run(&mut cpu, &mut mem, 16);
            assert_eq!(result.exit_reason, ExitReason::Halt);
            assert_eq!(
                [cpu.xmm[2], cpu.ymm_high[2]],
                wave57_expected(opcode, a, b, 0x2c, true)
            );
        }
    }

    use crate::cpu::{CpuState, ExitReason, Register};
    use crate::dbt::DbtEngine;
    use crate::memory::{GuestMemory, MemoryError, MemoryPermissions};
    use crate::x86_exec::execute;

    #[test]
    fn translated_packed_moves_count_only_completed_instructions() {
        let code = [
            0xc5, 0xfc, 0x10, 0xc1, // vmovups ymm0, ymm1
            0xc5, 0xfc, 0x11, 0x00, // vmovups [rax], ymm0
            0xc5, 0xfc, 0x10, 0x50, 0x20, // vmovups ymm2, [rax+32] (unmapped)
            0xf4,
        ];
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(0x1000, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();
        memory
            .map_region_with_data(0x2000, 32, MemoryPermissions::READ_WRITE, &[0; 32])
            .unwrap();
        let mut cpu = CpuState::new(0x1000, 0);
        cpu.set(Register::Rax, 0x2000);
        cpu.xmm[1] = u128::from_le_bytes([3; 16]);
        cpu.ymm_high[1] = u128::from_le_bytes([7; 16]);
        cpu.xmm[2] = 11;
        cpu.ymm_high[2] = 12;
        let mut expected = cpu.clone();
        expected.xmm[0] = cpu.xmm[1];
        expected.ymm_high[0] = cpu.ymm_high[1];
        expected.rip += 8;
        let mut engine = DbtEngine::new(64 * 1024).unwrap();
        let result = engine.run(&mut cpu, &mut memory, 16);
        assert!(matches!(result.exit_reason, ExitReason::MemoryFault(_)));
        assert_eq!(result.instructions_executed, 2);
        assert_eq!(cpu, expected);
        let mut stored = [0; 32];
        memory.read_bytes(0x2000, &mut stored).unwrap();
        assert_eq!(stored[..16], [3; 16]);
        assert_eq!(stored[16..], [7; 16]);
    }

    #[test]
    fn vex_masked_moves_reject_element_address_overflow() {
        const ENTRY: u64 = 0x40_0000;
        let forms: &[&[u8]] = &[
            &[0xC4, 0xE2, 0x7D, 0x2C, 0x08, 0xF4], // vmaskmovps ymm1, ymm0, [rax]; hlt
            &[0xC4, 0xE2, 0x7D, 0x2E, 0x08, 0xF4], // vmaskmovps [rax], ymm0, ymm1; hlt
            &[0xC4, 0xE2, 0x7D, 0x8C, 0x08, 0xF4], // vpmaskmovd ymm1, ymm0, [rax]; hlt
            &[0xC4, 0xE2, 0x7D, 0x8E, 0x08, 0xF4], // vpmaskmovd [rax], ymm0, ymm1; hlt
        ];

        for bytes in forms {
            let mut interp_mem = GuestMemory::new();
            interp_mem
                .map_region_with_data(ENTRY, bytes.len(), MemoryPermissions::READ_EXECUTE, bytes)
                .expect("map code");
            let mut interp_cpu = CpuState::new(ENTRY, 0);
            interp_cpu.set(Register::Rax, u64::MAX);
            interp_cpu.xmm[0] = 0x8000_0000_0000_0000;
            let insn = crate::x86_decode::decode(ENTRY, |addr| {
                bytes.get((addr - ENTRY) as usize).copied().ok_or(())
            })
            .expect("decode");
            let interp_res = execute(&mut interp_cpu, &mut interp_mem, &insn);
            assert_eq!(
                interp_res,
                Err(ExitReason::MemoryFault(MemoryError::Overflow))
            );

            let mut dbt_mem = GuestMemory::new();
            dbt_mem
                .map_region_with_data(ENTRY, bytes.len(), MemoryPermissions::READ_EXECUTE, bytes)
                .expect("map code");
            let mut dbt_cpu = CpuState::new(ENTRY, 0);
            dbt_cpu.set(Register::Rax, u64::MAX);
            dbt_cpu.xmm[0] = 0x8000_0000_0000_0000;
            let mut engine = DbtEngine::new(64 * 1024).expect("create dbt");
            let dbt_res = engine.run(&mut dbt_cpu, &mut dbt_mem, 16);
            assert_eq!(
                dbt_res.exit_reason,
                ExitReason::MemoryFault(MemoryError::Overflow)
            );
        }
    }
}
