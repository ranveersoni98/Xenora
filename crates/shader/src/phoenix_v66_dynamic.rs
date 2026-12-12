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
//! memory, SCC-dependent operations, conflicting reaching definitions, or derived pointers.
//!
//! The admitted copy forms match the reference copy propagation: `s_mov_b32`,
//! `s_mov_b64` pair copies, `s_movk`/`s_addk`/`s_mulk` immediates, the SCC-free
//! SOP2 set, `s_not_b32` and `s_sext_i32_i8/i16` folded to SOP2 steps, and a
//! `v_mov_b32` from a proven scalar read back on lane 0 (`v_readfirstlane_b32`
//! / lane-0 `v_readlane_b32`). Each is a value identity a host program can
//! reproduce exactly; nothing else feeds the index.

use crate::{phoenix_v47_graphics_extent, phoenix_v65_scalar_op};
use xenora_decoder::{
    Architecture, Instruction, ScalarAluOp, ScalarImmediateOp, ScalarSource, ScalarUnaryOp,
    VectorSource,
};

/// Maximum number of postfix steps in one index program.
pub const PHOENIX_V66_MAX_STEPS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhoenixV66Step {
    /// The entry value of a user-data SGPR (before the host maps it).
    Entry(u8),
    /// Word `word` of host binding `slot` (after the host maps an entry SGPR).
    Uniform {
        slot: u8,
        word: u32,
    },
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
    pub fn bind_entries(
        &self,
        mut source: impl FnMut(u8) -> Option<(u8, u32)>,
    ) -> Result<Self, u8> {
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
    pub fn eval(
        &self,
        mut uniform: impl FnMut(u8, u32) -> Option<u32>,
    ) -> Result<u32, &'static str> {
        let mut stack = [0u32; PHOENIX_V66_MAX_STEPS];
        let mut depth = 0usize;
        for step in self.steps() {
            let value = match *step {
                PhoenixV66Step::Const(bits) => bits,
                PhoenixV66Step::Uniform { slot, word } => {
                    uniform(slot, word).ok_or("V66 index word unavailable")?
                }
                PhoenixV66Step::Entry(_) => return Err("V66 index has an unbound entry SGPR"),
                PhoenixV66Step::Alu(op) => {
                    if depth < 2 {
                        return Err("V66 malformed index program");
                    }
                    depth -= 2;
                    phoenix_v66_scalar_alu(op, stack[depth], stack[depth + 1])
                        .ok_or("V66 index uses an unsupported scalar op")?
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

/// `s_not_b32` of a proven value, as `x ^ 0xffff_ffff` (SOP2 xor is in the
/// admitted set; the result bits are identical).
fn v66_not(index: &PhoenixV66Index) -> Option<PhoenixV66Index> {
    PhoenixV66Index::combine(
        ScalarAluOp::XorB32,
        index,
        &PhoenixV66Index::leaf(PhoenixV66Step::Const(u32::MAX)),
    )
}

/// Sign-extension of the low `bits` of a proven value, as a left/right
/// shift pair with the admitted SOP2 ops (identical 32-bit result).
fn v66_sext(index: &PhoenixV66Index, bits: u32) -> Option<PhoenixV66Index> {
    let shift = PhoenixV66Index::leaf(PhoenixV66Step::Const(32 - bits));
    let shifted = PhoenixV66Index::combine(ScalarAluOp::LshlB32, index, &shift)?;
    PhoenixV66Index::combine(ScalarAluOp::AshrI32, &shifted, &shift)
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

/// Trace-only last-writer provenance for one SGPR (see the `[v66-trace]`
/// prints below). Mirrors the `classify_write` precedent in
/// `tests/v70_offline_census.rs`: the written SGPR range comes from
/// `phoenix_v56_sgpr_effect`, this tag only names the writing instruction
/// kind. Never consulted for acceptance.
#[derive(Clone, Copy, Debug)]
enum V66Writer {
    Entry,
    Unknown,
    Sopk {
        at: usize,
        op: ScalarImmediateOp,
        simm: i32,
    },
    MovB32 {
        at: usize,
    },
    ScalarAlu {
        at: usize,
        op: ScalarAluOp,
    },
    ScalarUnary {
        at: usize,
        op: ScalarUnaryOp,
    },
    LoadBuffer {
        at: usize,
    },
    LoadScalar {
        at: usize,
    },
    Image {
        at: usize,
    },
    Other {
        at: usize,
    },
}

fn v66_writer_tag(ins: Instruction, at: usize) -> V66Writer {
    match ins {
        Instruction::ScalarImmediate { op, simm16, .. } => V66Writer::Sopk {
            at,
            op,
            simm: i32::from(simm16 as i16),
        },
        Instruction::ScalarUnary {
            op: ScalarUnaryOp::MovB32,
            ..
        } => V66Writer::MovB32 { at },
        Instruction::ScalarUnary { op, .. } => V66Writer::ScalarUnary { at, op },
        Instruction::ScalarAlu { op, .. } => V66Writer::ScalarAlu { at, op },
        Instruction::ScalarBufferLoad { .. } => V66Writer::LoadBuffer { at },
        Instruction::ScalarPointerLoad { .. } | Instruction::NativeScalarPointerLoadReg { .. } => {
            V66Writer::LoadScalar { at }
        }
        Instruction::NativeImageSample2d { .. }
        | Instruction::NativeImageSample2dArray { .. }
        | Instruction::NativeImageStore { .. }
        | Instruction::ImageGetResInfo { .. }
        | Instruction::ImageSampleLz { .. }
        | Instruction::ImageSampleL { .. }
        | Instruction::ImageSampleB { .. }
        | Instruction::ImageSampleD { .. }
        | Instruction::ImageGather4 { .. } => V66Writer::Image { at },
        _ => V66Writer::Other { at },
    }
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
    // Each forward edge carries the facts true at the branch. A load in
    // either arm can use definitions local to that arm. At a join only
    // facts common to every incoming path survive.
    type Fact = (Option<PhoenixV66Index>, Option<u8>, bool);
    let mut incoming = std::collections::HashMap::<usize, Vec<Fact>>::new();
    let mut fallthrough = true;
    // V77-D loop support: index backward branches by header with the set
    // of SGPRs written in the body. At a backedge, provenance written in
    // the body merges conservatively against the header snapshot (the
    // same rule as V50 relocation); loop-invariant provenance survives,
    // and an enclosing region stays open across the loop.
    let mut loop_written: std::collections::HashMap<usize, [bool; 256]> =
        std::collections::HashMap::new();
    let mut loop_ranges: std::collections::HashMap<usize, (usize, [bool; 256])> =
        std::collections::HashMap::new();
    for (idx, item) in decoded.iter().enumerate() {
        let Some(target) = item.branch_target() else {
            continue;
        };
        if target >= item.offset {
            continue;
        }
        let Some(header_idx) = decoded.iter().position(|n| n.offset == target) else {
            continue;
        };
        let mut written = [false; 256];
        for n in &decoded[header_idx..idx] {
            if let Some(Some((dst, m))) = crate::phoenix_v56_sgpr_effect(n.instruction) {
                for r in usize::from(dst)..(usize::from(dst) + usize::from(m)).min(256) {
                    written[r] = true;
                }
            }
        }
        loop_written.insert(target, written);
        loop_ranges.insert(target, (item.offset, written));
    }
    let mut loop_snapshots: std::collections::HashMap<
        usize,
        (
            [Option<PhoenixV66Index>; 256],
            [Option<u8>; 256],
            [bool; 256],
        ),
    > = std::collections::HashMap::new();
    let mut value: [Option<PhoenixV66Index>; 256] = std::array::from_fn(|r| {
        (r <= 105).then(|| PhoenixV66Index::leaf(PhoenixV66Step::Entry(r as u8)))
    });
    let mut origin: [Option<u8>; 256] = std::array::from_fn(|r| (r <= 105).then_some(r as u8));
    let mut zero = [false; 256];
    let mut writer = [V66Writer::Entry; 256];
    // Provenance of VGPRs written by a plain `v_mov_b32` from a proven
    // scalar (or another such VGPR), consumed only by lane-0/lane-0 reads
    // (`v_readfirstlane_b32`, `v_readlane_b32` lane 0). Any other vector
    // writer, join, or loop merge clears it conservatively: a VGPR proven
    // here holds the same value in every lane by construction.
    let mut vgpr: [Option<PhoenixV66Index>; 256] = [None; 256];
    for item in &decoded {
        if let Some(saved) = incoming.remove(&item.offset) {
            for (r, fact) in saved.into_iter().enumerate() {
                if !fallthrough {
                    (value[r], origin[r], zero[r]) = fact;
                    writer[r] = V66Writer::Unknown;
                } else if (value[r], origin[r], zero[r]) != fact {
                    value[r] = None;
                    origin[r] = None;
                    zero[r] = false;
                    writer[r] = V66Writer::Unknown;
                }
            }
            fallthrough = true;
            // VGPR provenance is not part of branch snapshots; a join (or
            // an adopted arm entry) drops it rather than guessing.
            vgpr = [None; 256];
        } else if !fallthrough {
            continue;
        }
        if loop_written.contains_key(&item.offset) {
            loop_snapshots
                .entry(item.offset)
                .or_insert((value, origin, zero));
        }
        if let Some(target) = item.branch_target() {
            if target > item.offset {
                // Keep storage bounded for hostile streams with many
                // distinct unresolved targets. Only s0..s105 carry facts.
                if let Some(saved) = incoming.get_mut(&target) {
                    for (r, fact) in saved.iter_mut().enumerate() {
                        if *fact != (value[r], origin[r], zero[r]) {
                            *fact = (None, None, false);
                        }
                    }
                } else {
                    if incoming.len() >= 128 {
                        return Err("V66 forward branch snapshot limit exceeded");
                    }
                    incoming.insert(
                        target,
                        (0..=105).map(|r| (value[r], origin[r], zero[r])).collect(),
                    );
                }
                fallthrough = !matches!(item.instruction, Instruction::Branch { .. });
                continue;
            } else if let Some(written) = loop_written.get(&target) {
                // V77-D loop support: merge against the header snapshot
                // instead of clearing everything. Registers written in
                // the body whose provenance changed since the header lose
                // it; loop-invariant roots/indexes stay proven. An
                // enclosing region remains open across the loop.
                if let Some((header_value, header_origin, header_zero)) =
                    loop_snapshots.get(&target)
                {
                    for r in 0..256 {
                        if written[r]
                            && (value[r] != header_value[r]
                                || origin[r] != header_origin[r]
                                || zero[r] != header_zero[r])
                        {
                            value[r] = None;
                            origin[r] = None;
                            zero[r] = false;
                            writer[r] = V66Writer::Unknown;
                        }
                    }
                } else {
                    for r in 0..256 {
                        if written[r] {
                            value[r] = None;
                            origin[r] = None;
                            zero[r] = false;
                            writer[r] = V66Writer::Unknown;
                        }
                    }
                }
                vgpr = [None; 256];
            } else {
                value = [None; 256];
                origin = [None; 256];
                zero = [false; 256];
                writer = [V66Writer::Unknown; 256];
                vgpr = [None; 256];
                for saved in incoming.values_mut() {
                    saved.fill((None, None, false));
                }
            }
        }
        let read = |s: ScalarSource, value: &[Option<PhoenixV66Index>; 256]| match s {
            ScalarSource::Immediate(bits) => {
                Some(PhoenixV66Index::leaf(PhoenixV66Step::Const(bits)))
            }
            ScalarSource::Register(r) if r <= 105 => value[usize::from(r)],
            _ => None,
        };
        if let Instruction::NativeScalarPointerLoadReg {
            dst,
            base,
            offset,
            soffset,
            dwords,
        } = item.instruction
        {
            let lo = usize::from(base);
            // PHOENIX_V70_COMPACT_ORIGIN: a compact one-word root may sit at
            // an odd SGPR (e.g. s11); it is admitted only when declared
            // compact, with the reaching zero high word proven below.
            let root = origin[lo].filter(|o| {
                (o % 2 == 0 || compact_roots.contains(o)) && *o <= 104 && table_roots.contains(o)
            });
            let pair_ok = root.is_some_and(|o| {
                if compact_roots.contains(&o) {
                    zero[lo + 1]
                } else {
                    origin[lo + 1] == Some(o + 1)
                }
            });
            if let (Some(root), true) = (root, pair_ok) {
                if !matches!(dwords, 4 | 8)
                    || dst % 4 != 0
                    || u16::from(dst) + u16::from(dwords) > 106
                    || offset % 4 != 0
                    || item.byte_len != 8
                    || soffset > 105
                {
                    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                        eprintln!(
                            "[v66-trace] offset={:#x} dst=s{dst} dwords={dwords} offset={offset} byte_len={} soffset=s{soffset} root=s{root} soff_writer={:?} dst_writer={:?}",
                            item.offset,
                            item.byte_len,
                            writer[usize::from(soffset)],
                            writer[usize::from(dst)]
                        );
                    }
                    return Err(
                        "V66 dynamic descriptor load must be one aligned buffer descriptor",
                    );
                }
                let index = match value[usize::from(soffset)] {
                    Some(index) => index,
                    None => {
                        if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
                            eprintln!(
                                "[v66-trace] offset={:#x} dst=s{dst} dwords={dwords} soffset=s{soffset} root=s{root} index_unbound soff_writer={:?} dst_writer={:?}",
                                item.offset,
                                writer[usize::from(soffset)],
                                writer[usize::from(dst)]
                            );
                        }
                        return Err("V66 descriptor index is not a function of user data");
                    }
                };
                // V77-D: a transfer recorded inside a loop body replays
                // every iteration with the same bound slot; admit it only
                // when the root pair and every entry leaf of the index
                // expression are loop-invariant.
                let loop_invariant = loop_ranges.iter().all(|(header, (backedge, written))| {
                    if !(*header <= item.offset && item.offset < *backedge) {
                        return true;
                    }
                    !written[lo]
                        && !written[lo + 1]
                        && !written[usize::from(root)]
                        && !written[usize::from(root) + 1]
                        && !index.steps().iter().any(
                            |st| matches!(st, PhoenixV66Step::Entry(r) if written[usize::from(*r)]),
                        )
                });
                if loop_invariant {
                    let mut original = [0u8; 8];
                    original.copy_from_slice(&code[item.offset..item.offset + 8]);
                    out.push(PhoenixV66DynamicTransfer {
                        at: item.offset,
                        dst,
                        dwords,
                        root,
                        offset,
                        index,
                        original,
                    });
                }
            }
        }
        // Apply this instruction's SGPR effect. Capture sources first.
        let (prior, prior_origin, prior_zero, prior_vgpr) = (value, origin, zero, vgpr);
        match crate::phoenix_v56_sgpr_effect(item.instruction) {
            Some(Some((dst, n))) => {
                let tag = v66_writer_tag(item.instruction, item.offset);
                for r in usize::from(dst)..(usize::from(dst) + usize::from(n)).min(256) {
                    value[r] = None;
                    origin[r] = None;
                    zero[r] = false;
                    writer[r] = tag;
                }
                match item.instruction {
                    Instruction::ScalarUnary {
                        op: ScalarUnaryOp::MovB32,
                        dst,
                        src,
                    } if dst <= 105 => {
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
                    // `s_mov_b64` (non-WQM) copies both dwords; a proven
                    // source pair stays proven in the destination pair.
                    Instruction::NativeMaskPair {
                        dst,
                        src,
                        wqm: false,
                    } if dst <= 104 && src <= 104 => {
                        for k in 0..2usize {
                            let d = usize::from(dst) + k;
                            let s = usize::from(src) + k;
                            value[d] = prior[s];
                            origin[d] = prior_origin[s];
                            zero[d] = prior_zero[s];
                        }
                    }
                    Instruction::ScalarUnary {
                        op: ScalarUnaryOp::NotB32,
                        dst,
                        src,
                    } if dst <= 105 => {
                        value[usize::from(dst)] = read(src, &prior).and_then(|a| v66_not(&a));
                    }
                    Instruction::ScalarUnary {
                        op: ScalarUnaryOp::SextI32I8,
                        dst,
                        src,
                    } if dst <= 105 => {
                        value[usize::from(dst)] = read(src, &prior).and_then(|a| v66_sext(&a, 8));
                    }
                    Instruction::ScalarUnary {
                        op: ScalarUnaryOp::SextI32I16,
                        dst,
                        src,
                    } if dst <= 105 => {
                        value[usize::from(dst)] = read(src, &prior).and_then(|a| v66_sext(&a, 16));
                    }
                    // Lane-0 reads of a VGPR proven uniform by `v_mov_b32`
                    // (see `vgpr` above) copy that proven value.
                    Instruction::NativeReadFirstLane { dst, src } if dst <= 105 => {
                        value[usize::from(dst)] = match src {
                            VectorSource::Register(v) => prior_vgpr[usize::from(v)],
                            VectorSource::Scalar(s) if s <= 105 => prior[usize::from(s)],
                            VectorSource::Immediate(bits) => {
                                Some(PhoenixV66Index::leaf(PhoenixV66Step::Const(bits)))
                            }
                            _ => None,
                        };
                    }
                    Instruction::NativeReadLane { dst, src, lane: 0 } if dst <= 105 => {
                        value[usize::from(dst)] = prior_vgpr[usize::from(src)];
                    }
                    Instruction::ScalarAlu {
                        op,
                        dst,
                        src0,
                        src1,
                    } if dst <= 105 && phoenix_v65_scalar_op(op) => {
                        value[usize::from(dst)] = match (read(src0, &prior), read(src1, &prior)) {
                            (Some(a), Some(b)) => PhoenixV66Index::combine(op, &a, &b),
                            _ => None,
                        };
                    }
                    Instruction::ScalarImmediate { op, dst, simm16 } if dst <= 105 => {
                        let imm = PhoenixV66Index::leaf(PhoenixV66Step::Const(i32::from(
                            simm16 as i16,
                        )
                            as u32));
                        value[usize::from(dst)] = match op {
                            ScalarImmediateOp::MovkI32 => Some(imm),
                            ScalarImmediateOp::AddkI32 => prior[usize::from(dst)].and_then(|p| {
                                PhoenixV66Index::combine(ScalarAluOp::AddI32, &p, &imm)
                            }),
                            ScalarImmediateOp::MulkI32 => prior[usize::from(dst)].and_then(|p| {
                                PhoenixV66Index::combine(ScalarAluOp::MulI32, &p, &imm)
                            }),
                            ScalarImmediateOp::CmovkI32 => None,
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
                        let tag = v66_writer_tag(item.instruction, item.offset);
                        for r in dst..(dst + n).min(256) {
                            value[r] = None;
                            origin[r] = None;
                            zero[r] = false;
                            writer[r] = tag;
                        }
                    }
                }
                match item.instruction {
                    // `v_mov_b32` from a proven scalar/immediate (or a
                    // VGPR already proven uniform) proves that VGPR.
                    Instruction::MoveB32 { dst, src } => {
                        vgpr[usize::from(dst)] = match src {
                            VectorSource::Scalar(s) if s <= 105 => prior[usize::from(s)],
                            VectorSource::Register(v) => prior_vgpr[usize::from(v)],
                            VectorSource::Immediate(bits) => {
                                Some(PhoenixV66Index::leaf(PhoenixV66Step::Const(bits)))
                            }
                            _ => None,
                        };
                    }
                    // Forms with no VGPR write keep VGPR provenance; every
                    // other vector-writing form drops it conservatively.
                    Instruction::ScalarNop { .. }
                    | Instruction::VectorNop
                    | Instruction::InstructionPrefetch { .. }
                    | Instruction::EndProgram
                    | Instruction::WaitLoad
                    | Instruction::WaitStore
                    | Instruction::WaitScalarLoad
                    | Instruction::NativeWaitCounts { .. }
                    | Instruction::ScalarCompare { .. }
                    | Instruction::ScalarBitTest { .. }
                    | Instruction::ScalarImmediateCompare { .. }
                    | Instruction::NativeScalarAddF32 { .. }
                    | Instruction::NativeCndmaskImmediate { .. }
                    | Instruction::NativeCmpxEqU32 { .. }
                    | Instruction::NativeCmpxEqU32Mixed { .. }
                    | Instruction::Branch { .. }
                    | Instruction::BranchSccZero { .. }
                    | Instruction::BranchSccNonzero { .. }
                    | Instruction::BranchExecZero { .. }
                    | Instruction::BranchExecNonzero { .. }
                    | Instruction::BranchVccZero { .. }
                    | Instruction::BranchVccNonzero { .. }
                    | Instruction::Barrier
                    | Instruction::NativeNullMove => {}
                    _ => {
                        vgpr = [None; 256];
                    }
                }
            }
            None => {
                value = [None; 256];
                origin = [None; 256];
                zero = [false; 256];
                writer = [v66_writer_tag(item.instruction, item.offset); 256];
                vgpr = [None; 256];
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
    // PHOENIX_V70_DESC_LIFETIME: per-destination materialization sequence
    // (8+seq in the s_nop delay field) encoded in the tag's second word so the lifter can rebind
    // a reused quad to the exact descriptor materialized at this point.
    let mut per_dst_seq: std::collections::BTreeMap<u8, u8> = std::collections::BTreeMap::new();
    for t in transfers {
        let Some(bytes) = code.get(t.at..t.at + 8) else {
            return Err("V66 transfer outside relocated code");
        };
        if bytes != t.original {
            continue;
        }
        if t.dst % 4 != 0
            || !matches!(t.dwords, 4 | 8)
            || u16::from(t.dst) + u16::from(t.dwords) > 106
        {
            return Err("V66 invalid dynamic transfer");
        }
        let tag = 0xbf80_8000u32 | (u32::from(t.dwords) << 7) | u32::from(t.dst);
        code[t.at..t.at + 4].copy_from_slice(&tag.to_le_bytes());
        let seq = per_dst_seq.entry(t.dst).or_insert(0);
        if *seq > 7 {
            return Err("V66 dynamic descriptor sequence code space exceeded");
        }
        let code_word = 0xbf80_0000u32 | (8 + u32::from(*seq));
        *seq += 1;
        code[t.at + 4..t.at + 8].copy_from_slice(&code_word.to_le_bytes());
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
        assert_eq!(
            (t[0].at, t[0].dst, t[0].root, t[0].offset),
            (4, 4, 16, 0x20)
        );
        assert_eq!(
            t[0].index.steps(),
            [
                PhoenixV66Step::Entry(2),
                PhoenixV66Step::Const(5),
                PhoenixV66Step::Alu(ScalarAluOp::LshlB32)
            ]
        );
        let bound = t[0]
            .index
            .bind_entries(|r| (r == 2).then_some((3, 1)))
            .unwrap();
        assert_eq!(
            bound
                .eval(|slot, word| (slot == 3 && word == 1).then_some(7))
                .unwrap(),
            7 << 5
        );
        assert!(t[0].index.bind_entries(|_| None).is_err());
        assert!(t[0].index.eval(|_, _| Some(0)).is_err());
    }

    #[test]
    fn rewrites_only_unchanged_transfers() {
        let mut code = raw(&PROGRAM);
        let t = phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
        let kept = phoenix_v66_apply_dynamic_transfers(&mut code, &t).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(&code[4..12], &raw(&[0xbf808204, 0xbf800008])[..]); // second word: 8 + per-dst seq 0 (dynamic code space)
                                                                       // A second application sees changed bytes and keeps nothing.
        assert!(phoenix_v66_apply_dynamic_transfers(&mut code, &t)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn rejects_unproven_indices_and_pointers() {
        // Not a table root: left to the root-pointer path.
        assert!(phoenix_v66_dynamic_table_loads(&raw(&PROGRAM), &[24], &[])
            .unwrap()
            .is_empty());
        // Index loaded from memory: s_load_dword s14, s[0:1], 0 first.
        let loaded = raw(&[
            0xf4000380, 0xfa000000, 0xbf8cc07f, 0xf4080108, 0x1c000020, 0xbf8cc07f, 0xbf810000,
        ]);
        assert!(phoenix_v66_dynamic_table_loads(&loaded, &[16], &[]).is_err());
        // Compact root needs a reaching zero high word.
        assert!(
            phoenix_v66_dynamic_table_loads(&raw(&PROGRAM), &[16], &[16])
                .unwrap()
                .is_empty()
        );
        let compact = raw(&[
            0xbe910380, 0x8f0e8502, 0xf4080108, 0x1c000020, 0xbf8cc07f, 0xbf810000,
        ]);
        assert_eq!(
            phoenix_v66_dynamic_table_loads(&compact, &[16], &[16])
                .unwrap()
                .len(),
            1
        );
        // Two descriptors (dwordx8) are recorded as one wide transfer.
        let wide = raw(&[0x8f0e8502, 0xf40c0108, 0x1c000020, 0xbf8cc07f, 0xbf810000]);
        let t = phoenix_v66_dynamic_table_loads(&wide, &[16], &[]).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!((t[0].dst, t[0].dwords), (4, 8));
    }

    #[test]
    fn local_compact_high_and_index_do_not_escape_the_branch() {
        let code = raw(&[
            0xbf86_0004, // s_cbranch_vccz skips the setup and first load
            0xbe91_0380, // s_mov_b32 s17, 0
            0x8f0e_8502, // s_lshl_b32 s14, s2, 5
            0xf408_0108,
            0x1c00_0020,
            0xf408_0108,
            0x1c00_0020, // high word unknown at join
            0xbf81_0000,
        ]);
        let loads = phoenix_v66_dynamic_table_loads(&code, &[16], &[16]).unwrap();
        assert_eq!(loads.len(), 1);
        assert_eq!((loads[0].at, loads[0].root), (12, 16));
        assert_eq!(loads[0].index.steps()[0], PhoenixV66Step::Entry(2));
    }

    #[test]
    fn alternate_arm_uses_original_entry_even_when_first_load_overwrites_it() {
        // llvm-mc gfx1030. Both arms use s2 << 4 and load into s[0:3].
        let code = raw(&[
            0xbf86_0004, // s_cbranch_vccz else
            0x8f1e_8402,
            0xf408_0008,
            0x3c00_0000,
            0xbf82_0003, // s_branch join
            0x8f00_8402,
            0xf408_0008,
            0x0000_0000,
            0xbf81_0000,
        ]);
        let loads = phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
        assert_eq!(loads.len(), 2);
        assert_eq!((loads[0].at, loads[1].at), (8, 24));
        for load in loads {
            assert_eq!(
                load.index.steps(),
                [
                    PhoenixV66Step::Entry(2),
                    PhoenixV66Step::Const(4),
                    PhoenixV66Step::Alu(ScalarAluOp::LshlB32),
                ]
            );
        }
    }

    #[test]
    fn differing_indices_at_join_are_unproven() {
        let code = raw(&[
            0xbf86_0001,
            0x8f0e_8502,
            0xf408_0108,
            0x1c00_0020,
            0xbf81_0000,
        ]);
        assert_eq!(
            phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap_err(),
            "V66 descriptor index is not a function of user data"
        );
    }

    #[test]
    fn sopk_immediate_index_tracking() {
        // s_mulk_i32 s14, 3 ; s_addk_i32 s14, -2 ;
        // s_load_dwordx4 s[4:7], s[16:17], s14 offset:0x20 ; wait ; end
        let mulk = 0xb000_0000 | (16 << 23) | (14 << 16) | 3;
        let addk = 0xb000_0000 | (15 << 23) | (14 << 16) | 0xfffe;
        let code = raw(&[mulk, addk, 0xf4080108, 0x1c000020, 0xbf8cc07f, 0xbf810000]);
        let t = phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(
            t[0].index.steps(),
            [
                PhoenixV66Step::Entry(14),
                PhoenixV66Step::Const(3),
                PhoenixV66Step::Alu(ScalarAluOp::MulI32),
                PhoenixV66Step::Const(0xffff_fffe),
                PhoenixV66Step::Alu(ScalarAluOp::AddI32),
            ]
        );
        let bound = t[0]
            .index
            .bind_entries(|r| (r == 14).then_some((2, 0)))
            .unwrap();
        assert_eq!(
            bound
                .eval(|slot, word| (slot == 2 && word == 0).then_some(2))
                .unwrap(),
            4
        );
        // s_movk_i32 s0, -1 ; s_addk_i32 s0, 1 ; load via s0 (soffset word carries only the offset).
        let code = raw(&[
            0xb000_ffff,
            0xb000_0000 | (15 << 23) | 1,
            0xf4080108,
            0x0000_0020,
            0xbf8cc07f,
            0xbf810000,
        ]);
        let t = phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
        assert_eq!(
            t[0].index.steps(),
            [
                PhoenixV66Step::Const(u32::MAX),
                PhoenixV66Step::Const(1),
                PhoenixV66Step::Alu(ScalarAluOp::AddI32)
            ]
        );
        assert_eq!(t[0].index.eval(|_, _| Some(0)).unwrap(), 0);
        // s_cmovk_i32 is SCC-dependent: the index stays unproven.
        let code = raw(&[
            0xb000_0000 | (2 << 23) | 1,
            0xf4080108,
            0x0000_0020,
            0xbf8cc07f,
            0xbf810000,
        ]);
        assert_eq!(
            phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap_err(),
            "V66 descriptor index is not a function of user data"
        );
    }

    #[test]
    fn pair_copy_and_unary_folds_feed_the_index() {
        // s_mov_b64 s[28:29], s[8:9] ; s_lshl_b32 s1, s28, 5 ;
        // s_load_dwordx4 s[4:7], s[16:17], s1 offset:0x20
        let code = raw(&[
            0xbe9c_0408,
            0x8f01_851c,
            0xf408_0108,
            0x0200_0020,
            0xbf8c_c07f,
            0xbf81_0000,
        ]);
        let t = phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(
            t[0].index.steps(),
            [
                PhoenixV66Step::Entry(8),
                PhoenixV66Step::Const(5),
                PhoenixV66Step::Alu(ScalarAluOp::LshlB32),
            ]
        );
        let bound = t[0]
            .index
            .bind_entries(|r| (r == 8).then_some((1, 0)))
            .unwrap();
        assert_eq!(bound.eval(|_, _| Some(3)).unwrap(), 3 << 5);
        // The WQM pair form is not a plain copy proof: still rejected.
        let code = raw(&[
            0xbe9c_0a08,
            0x8f01_851c,
            0xf408_0108,
            0x0200_0020,
            0xbf8c_c07f,
            0xbf81_0000,
        ]);
        assert_eq!(
            phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap_err(),
            "V66 descriptor index is not a function of user data"
        );
        // s_not_b32 s14, s2 ; load via s14
        let code = raw(&[
            0xbe8e_0702,
            0xf408_0108,
            0x1c00_0020,
            0xbf8c_c07f,
            0xbf81_0000,
        ]);
        let t = phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
        assert_eq!(
            t[0].index.steps(),
            [
                PhoenixV66Step::Entry(2),
                PhoenixV66Step::Const(u32::MAX),
                PhoenixV66Step::Alu(ScalarAluOp::XorB32),
            ]
        );
        // s_sext_i32_i16 s14, s2 ; load via s14
        let code = raw(&[
            0xbe8e_1a02,
            0xf408_0108,
            0x1c00_0020,
            0xbf8c_c07f,
            0xbf81_0000,
        ]);
        let t = phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
        assert_eq!(
            t[0].index.steps(),
            [
                PhoenixV66Step::Entry(2),
                PhoenixV66Step::Const(16),
                PhoenixV66Step::Alu(ScalarAluOp::LshlB32),
                PhoenixV66Step::Const(16),
                PhoenixV66Step::Alu(ScalarAluOp::AshrI32),
            ]
        );
        let bound = t[0]
            .index
            .bind_entries(|r| (r == 2).then_some((1, 0)))
            .unwrap();
        assert_eq!(bound.eval(|_, _| Some(0x7fff)).unwrap(), 0x7fff);
        assert_eq!(bound.eval(|_, _| Some(0xffff)).unwrap(), u32::MAX);
    }

    #[test]
    fn lane0_round_trip_feeds_the_index() {
        // v_mov_b32 v3, s2 ; v_readfirstlane_b32 s14, v3 ; load via s14
        let code = raw(&[
            0x7e06_0202,
            0x7e1c_0503,
            0xf408_0108,
            0x1c00_0020,
            0xbf8c_c07f,
            0xbf81_0000,
        ]);
        let t = phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].index.steps(), [PhoenixV66Step::Entry(2)]);
        // A readfirstlane of a VGPR never proven uniform stays unproven.
        let code = raw(&[
            0x7e1c_0503,
            0xf408_0108,
            0x1c00_0020,
            0xbf8c_c07f,
            0xbf81_0000,
        ]);
        assert_eq!(
            phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap_err(),
            "V66 descriptor index is not a function of user data"
        );
    }

    #[test]
    fn long_affine_chain_fits_the_program_bound() {
        // s_movk_i32 s14, 1 then eight s_addk_i32 s14, 1: 17 postfix steps.
        let mut words = vec![0xb000_0000 | (14 << 16) | 1];
        for _ in 0..8 {
            words.push(0xb000_0000 | (15 << 23) | (14 << 16) | 1);
        }
        words.extend_from_slice(&[0xf408_0108, 0x1c00_0020, 0xbf8c_c07f, 0xbf81_0000]);
        let t = phoenix_v66_dynamic_table_loads(&raw(&words), &[16], &[]).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].index.steps().len(), 17);
        assert_eq!(t[0].index.eval(|_, _| Some(0)).unwrap(), 9);
    }

    #[test]
    fn alu_matches_msl_lowering() {
        assert_eq!(phoenix_v66_scalar_alu(ScalarAluOp::LshlB32, 1, 33), Some(2));
        assert_eq!(
            phoenix_v66_scalar_alu(ScalarAluOp::AshrI32, 0x8000_0000, 31),
            Some(u32::MAX)
        );
        assert_eq!(
            phoenix_v66_scalar_alu(ScalarAluOp::SubU32, 0, 1),
            Some(u32::MAX)
        );
        assert_eq!(
            phoenix_v66_scalar_alu(ScalarAluOp::MinI32, u32::MAX, 0),
            Some(u32::MAX)
        );
        assert_eq!(
            phoenix_v66_scalar_alu(ScalarAluOp::Lshl4AddU32, 2, 3),
            Some(35)
        );
    }
}
