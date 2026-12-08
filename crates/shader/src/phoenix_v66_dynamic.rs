// SPDX-License-Identifier: GPL-3.0-or-later
//! PHOENIX_V66_DYNAMIC_DESCRIPTORS: register-offset descriptor loads from a
//! descriptor-table root.
//!
//! `s_load_dwordx4 s[d:d+3], s[t:t+1], sN offset:imm` with `s[t:t+1]` an entry
//! descriptor-table root selects a buffer descriptor (V#) by a scalar index.
//! The index is uniform for the draw, so it is not evaluated on the GPU.
//! Instead this pass proves that `sN` is a pure function of the stage's entry
//! user-data SGPRs and immediates, and records that function as a small
//! postfix program. The host evaluates the program at draw time from the live
//! root constants and resolves the selected descriptor from the bound heap.
//!
//! Anything that cannot be proven this way is left untouched. It is then
//! rejected by the existing stages and never guessed: values loaded from
//! memory, SCC-dependent operations, control flow, or derived table pointers.

use crate::{phoenix_v47_graphics_extent, phoenix_v65_scalar_op};
use xenora_decoder::{Architecture, Instruction, ScalarAluOp, ScalarSource, ScalarUnaryOp};

/// Maximum number of postfix steps in one index program.
pub const PHOENIX_V66_MAX_STEPS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhoenixV66Step {
    /// The entry value of a user-data SGPR (before the host maps it).
    Entry(u8),
    /// Word `word` of host binding `slot` (after the host maps an entry SGPR).
    Uniform { slot: u8, word: u32 },
    Const(u32),
    /// Pops the right then the left operand.
    Alu(ScalarAluOp),
}

/// A bounded, copyable postfix program computing one 32-bit scalar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhoenixV66Index {
    steps: [PhoenixV66Step; PHOENIX_V66_MAX_STEPS],
    len: u8,
}

impl PhoenixV66Index {
    fn leaf(step: PhoenixV66Step) -> Self {
        let mut steps = [PhoenixV66Step::Const(0); PHOENIX_V66_MAX_STEPS];
        steps[0] = step;
        Self { steps, len: 1 }
    }

    fn combine(op: ScalarAluOp, left: &Self, right: &Self) -> Option<Self> {
        let total = usize::from(left.len) + usize::from(right.len) + 1;
        if total > PHOENIX_V66_MAX_STEPS {
            return None;
        }
        let mut out = *left;
        out.steps[usize::from(left.len)..usize::from(left.len) + usize::from(right.len)]
            .copy_from_slice(right.steps());
        out.steps[total - 1] = PhoenixV66Step::Alu(op);
        out.len = total as u8;
        Some(out)
    }

    pub fn steps(&self) -> &[PhoenixV66Step] {
        &self.steps[..usize::from(self.len)]
    }

    /// Replace every `Entry` with the host value source for that SGPR.
    /// Fails if any entry SGPR has no host source.
    pub fn bind_entries(&self, mut source: impl FnMut(u8) -> Option<(u8, u32)>) -> Result<Self, u8> {
        let mut out = *self;
        for step in &mut out.steps[..usize::from(self.len)] {
            if let PhoenixV66Step::Entry(r) = *step {
                let (slot, word) = source(r).ok_or(r)?;
                *step = PhoenixV66Step::Uniform { slot, word };
            }
        }
        Ok(out)
    }

    /// Evaluate with `uniform(slot, word)` supplying live host words.
    pub fn eval(&self, mut uniform: impl FnMut(u8, u32) -> Option<u32>) -> Result<u32, &'static str> {
        let mut stack = [0u32; PHOENIX_V66_MAX_STEPS];
        let mut depth = 0usize;
        for step in self.steps() {
            let value = match *step {
                PhoenixV66Step::Const(bits) => bits,
                PhoenixV66Step::Uniform { slot, word } => uniform(slot, word).ok_or("V66 index word unavailable")?,
                PhoenixV66Step::Entry(_) => return Err("V66 index has an unbound entry SGPR"),
                PhoenixV66Step::Alu(op) => {
                    if depth < 2 {
                        return Err("V66 malformed index program");
                    }
                    depth -= 2;
                    phoenix_v66_scalar_alu(op, stack[depth], stack[depth + 1]).ok_or("V66 index uses an unsupported scalar op")?
                }
            };
            stack[depth] = value;
            depth += 1;
        }
        if depth != 1 {
            return Err("V66 malformed index program");
        }
        Ok(stack[0])
    }
}

/// CPU semantics of the SCC-free SOP2 subset admitted by V65. These match the
/// MSL lowering in `graphics.rs` bit for bit (shift counts use the low 5 bits,
/// integer arithmetic wraps).
pub fn phoenix_v66_scalar_alu(op: ScalarAluOp, a: u32, b: u32) -> Option<u32> {
    use ScalarAluOp::*;
    Some(match op {
        LshlB32 => a << (b & 31),
        LshrB32 => a >> (b & 31),
        AshrI32 => ((a as i32) >> (b & 31)) as u32,
        AddU32 | AddI32 => a.wrapping_add(b),
        SubU32 | SubI32 => a.wrapping_sub(b),
        AndB32 => a & b,
        OrB32 => a | b,
        XorB32 => a ^ b,
        Andn2B32 => a & !b,
        MulI32 => a.wrapping_mul(b),
        MinU32 => a.min(b),
        MaxU32 => a.max(b),
        MinI32 => (a as i32).min(b as i32) as u32,
        MaxI32 => (a as i32).max(b as i32) as u32,
        Lshl1AddU32 => (a << 1).wrapping_add(b),
        Lshl2AddU32 => (a << 2).wrapping_add(b),
        Lshl3AddU32 => (a << 3).wrapping_add(b),
        Lshl4AddU32 => (a << 4).wrapping_add(b),
        _ => return None,
    })
}

/// One proven dynamic descriptor transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhoenixV66DynamicTransfer {
    /// Byte offset of the 8-byte SMEM instruction in the executable extent.
    pub at: usize,
    pub dst: u8,
    pub dwords: u8,
    /// Entry SGPR of the descriptor-table root.
    pub root: u8,
    /// Immediate byte displacement added to the index.
    pub offset: u32,
    /// Byte offset contributed by `soffset`.
    pub index: PhoenixV66Index,
    original: [u8; 8],
}

/// Find dynamic descriptor loads through `table_roots`.
///
/// `compact_roots` are one-dword table roots whose high word the shader sets
/// to zero itself; it is accepted only with a reaching `s_mov_b32 sX, 0`.
pub fn phoenix_v66_dynamic_table_loads(
    code: &[u8],
    table_roots: &[u8],
    compact_roots: &[u8],
) -> Result<Vec<PhoenixV66DynamicTransfer>, &'static str> {
    let code = phoenix_v47_graphics_extent(code)?;
    let decoded = xenora_decoder::decode(Architecture::Gfx1030, code).map_err(|_| "V66 decode")?;
    let mut out = Vec::new();
    // Relocation of control flow is rejected by V58; never record across it.
    if decoded.iter().any(|n| n.branch_target().is_some()) {
        return Ok(out);
    }
    let mut value: [Option<PhoenixV66Index>; 256] =
        std::array::from_fn(|r| (r <= 105).then(|| PhoenixV66Index::leaf(PhoenixV66Step::Entry(r as u8))));
    let mut origin: [Option<u8>; 256] = std::array::from_fn(|r| (r <= 105).then_some(r as u8));
    let mut zero = [false; 256];
    for item in &decoded {
        let read = |s: ScalarSource, value: &[Option<PhoenixV66Index>; 256]| match s {
            ScalarSource::Immediate(bits) => Some(PhoenixV66Index::leaf(PhoenixV66Step::Const(bits))),
            ScalarSource::Register(r) if r <= 105 => value[usize::from(r)],
            _ => None,
        };
        if let Instruction::NativeScalarPointerLoadReg { dst, base, offset, soffset, dwords } = item.instruction {
            let lo = usize::from(base);
            let root = origin[lo].filter(|o| o % 2 == 0 && *o <= 104 && table_roots.contains(o));
            let pair_ok = root.is_some_and(|o| {
                if compact_roots.contains(&o) { zero[lo + 1] } else { origin[lo + 1] == Some(o + 1) }
            });
            if let (Some(root), true) = (root, pair_ok) {
                if dwords != 4 || dst % 4 != 0 || u16::from(dst) + 4 > 106 || offset % 4 != 0 || item.byte_len != 8 || soffset > 105 {
                    return Err("V66 dynamic descriptor load must be one aligned buffer descriptor");
                }
                let index = value[usize::from(soffset)].ok_or("V66 descriptor index is not a function of user data")?;
                let mut original = [0u8; 8];
                original.copy_from_slice(&code[item.offset..item.offset + 8]);
                out.push(PhoenixV66DynamicTransfer { at: item.offset, dst, dwords, root, offset, index, original });
            }
        }
        // Apply this instruction's SGPR effect. Capture sources first.
        let (prior, prior_origin, prior_zero) = (value, origin, zero);
        match crate::phoenix_v56_sgpr_effect(item.instruction) {
            Some(Some((dst, n))) => {
                for r in usize::from(dst)..(usize::from(dst) + usize::from(n)).min(256) {
                    value[r] = None;
                    origin[r] = None;
                    zero[r] = false;
                }
                match item.instruction {
                    Instruction::ScalarUnary { op: ScalarUnaryOp::MovB32, dst, src } if dst <= 105 => {
                        let d = usize::from(dst);
                        value[d] = read(src, &prior);
                        if let ScalarSource::Register(s) = src {
                            if s <= 105 {
                                origin[d] = prior_origin[usize::from(s)];
                                zero[d] = prior_zero[usize::from(s)];
                            }
                        }
                        if src == ScalarSource::Immediate(0) {
                            zero[d] = true;
                        }
                    }
                    Instruction::ScalarAlu { op, dst, src0, src1 } if dst <= 105 && phoenix_v65_scalar_op(op) => {
                        value[usize::from(dst)] = match (read(src0, &prior), read(src1, &prior)) {
                            (Some(a), Some(b)) => PhoenixV66Index::combine(op, &a, &b),
                            _ => None,
                        };
                    }
                    _ => {}
                }
            }
            Some(None) => {
                // A V58 transport tag writes its descriptor span.
                if let Instruction::ScalarNop { cycles } = item.instruction {
                    if cycles & 0xf000 == 0x8000 {
                        let dst = usize::from((cycles & 127) as u8);
                        let n = usize::from(((cycles >> 7) & 31) as u8);
                        for r in dst..(dst + n).min(256) {
                            value[r] = None;
                            origin[r] = None;
                            zero[r] = false;
                        }
                    }
                }
            }
            None => {
                value = [None; 256];
                origin = [None; 256];
                zero = [false; 256];
            }
        }
    }
    Ok(out)
}

/// Rewrite each transfer in already-relocated code to the V58 timed transport
/// tag. A transfer whose bytes no longer match was folded to a static load by
/// V55 and is owned by V58; it is dropped from the returned list.
pub fn phoenix_v66_apply_dynamic_transfers(
    code: &mut [u8],
    transfers: &[PhoenixV66DynamicTransfer],
) -> Result<Vec<PhoenixV66DynamicTransfer>, &'static str> {
    let mut kept = Vec::new();
    for t in transfers {
        let Some(bytes) = code.get(t.at..t.at + 8) else { return Err("V66 transfer outside relocated code") };
        if bytes != t.original {
            continue;
        }
        if t.dst % 4 != 0 || t.dwords != 4 {
            return Err("V66 invalid dynamic transfer");
        }
        let tag = 0xbf80_8000u32 | (u32::from(t.dwords) << 7) | u32::from(t.dst);
        code[t.at..t.at + 4].copy_from_slice(&tag.to_le_bytes());
        code[t.at + 4..t.at + 8].copy_from_slice(&0xbf80_0000u32.to_le_bytes());
        kept.push(*t);
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    // s_lshl_b32 s14, s2, 5 ; s_load_dwordx4 s[4:7], s[16:17], s14 offset:0x20 ;
    // s_waitcnt lgkmcnt(0) ; s_endpgm
    const PROGRAM: [u32; 5] = [0x8f0e8502, 0xf4080108, 0x1c000020, 0xbf8cc07f, 0xbf810000];

    #[test]
    fn records_index_as_function_of_user_data() {
        let code = raw(&PROGRAM);
        let t = phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!((t[0].at, t[0].dst, t[0].root, t[0].offset), (4, 4, 16, 0x20));
        assert_eq!(t[0].index.steps(), [PhoenixV66Step::Entry(2), PhoenixV66Step::Const(5), PhoenixV66Step::Alu(ScalarAluOp::LshlB32)]);
        let bound = t[0].index.bind_entries(|r| (r == 2).then_some((3, 1))).unwrap();
        assert_eq!(bound.eval(|slot, word| (slot == 3 && word == 1).then_some(7)).unwrap(), 7 << 5);
        assert!(t[0].index.bind_entries(|_| None).is_err());
        assert!(t[0].index.eval(|_, _| Some(0)).is_err());
    }

    #[test]
    fn rewrites_only_unchanged_transfers() {
        let mut code = raw(&PROGRAM);
        let t = phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
        let kept = phoenix_v66_apply_dynamic_transfers(&mut code, &t).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(&code[4..12], &raw(&[0xbf808204, 0xbf800000])[..]);
        // A second application sees changed bytes and keeps nothing.
        assert!(phoenix_v66_apply_dynamic_transfers(&mut code, &t).unwrap().is_empty());
    }

    #[test]
    fn rejects_unproven_indices_and_pointers() {
        // Not a table root: left to the root-pointer path.
        assert!(phoenix_v66_dynamic_table_loads(&raw(&PROGRAM), &[24], &[]).unwrap().is_empty());
        // Index loaded from memory: s_load_dword s14, s[0:1], 0 first.
        let loaded = raw(&[0xf4000380, 0xfa000000, 0xbf8cc07f, 0xf4080108, 0x1c000020, 0xbf8cc07f, 0xbf810000]);
        assert!(phoenix_v66_dynamic_table_loads(&loaded, &[16], &[]).is_err());
        // Compact root needs a reaching zero high word.
        assert!(phoenix_v66_dynamic_table_loads(&raw(&PROGRAM), &[16], &[16]).unwrap().is_empty());
        let compact = raw(&[0xbe910380, 0x8f0e8502, 0xf4080108, 0x1c000020, 0xbf8cc07f, 0xbf810000]);
        assert_eq!(phoenix_v66_dynamic_table_loads(&compact, &[16], &[16]).unwrap().len(), 1);
        // Two descriptors (dwordx8) are not one buffer descriptor.
        let wide = raw(&[0x8f0e8502, 0xf40c0108, 0x1c000020, 0xbf8cc07f, 0xbf810000]);
        assert!(phoenix_v66_dynamic_table_loads(&wide, &[16], &[]).is_err());
    }

    #[test]
    fn alu_matches_msl_lowering() {
        assert_eq!(phoenix_v66_scalar_alu(ScalarAluOp::LshlB32, 1, 33), Some(2));
        assert_eq!(phoenix_v66_scalar_alu(ScalarAluOp::AshrI32, 0x8000_0000, 31), Some(u32::MAX));
        assert_eq!(phoenix_v66_scalar_alu(ScalarAluOp::SubU32, 0, 1), Some(u32::MAX));
        assert_eq!(phoenix_v66_scalar_alu(ScalarAluOp::MinI32, u32::MAX, 0), Some(u32::MAX));
        assert_eq!(phoenix_v66_scalar_alu(ScalarAluOp::Lshl4AddU32, 2, 3), Some(35));
    }
}
