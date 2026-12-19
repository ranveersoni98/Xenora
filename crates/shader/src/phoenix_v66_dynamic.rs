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
//! memory at an unproven address, SCC-dependent operations, conflicting
//! reaching definitions, or derived pointers.
//!
//! The admitted copy forms match the reference copy propagation: `s_mov_b32`,
//! `s_mov_b64` pair copies, `s_movk`/`s_addk`/`s_mulk` immediates, the SCC-free
//! SOP2 set, `s_not_b32` and `s_sext_i32_i8/i16` folded to SOP2 steps, and a
//! `v_mov_b32` from a proven scalar read back on lane 0 (`v_readfirstlane_b32`
//! / lane-0 `v_readlane_b32`). Each is a value identity a host program can
//! reproduce exactly; nothing else feeds the index.
//!
//! One memory form is admitted: a scalar load whose address is an intact
//! entry SGPR pair (the pair still holds its entry/root value, so the base
//! is proven) plus a static dword offset, where that pair is not one of the
//! descriptor-table/sampler roots this pass was asked about. The loaded
//! dword is recorded as a `Loaded` leaf; at stage planning the loader binds
//! it to the bound buffer (CBV) stream for that root SGPR, and at draw time
//! the host reads the dword from the same live snapshot it already binds
//! for the stage. Loads through table roots (descriptor-heap memory, no
//! such stream) and loads at unproven addresses stay rejected.
//!
//! A second memory form is admitted: a scalar buffer load through a
//! descriptor quad *materialized by an earlier recorded transfer of this
//! same pass* (the `s_load_dwordx4` above), where the quad's destination
//! SGPR is not a table/compact root, the transfer was loop-invariant, and
//! no write to any quad SGPR intervened (any SGPR effect, V58 transport
//! tag, branch/backedge/header merge mismatch, or unknown-target clear
//! drops the materialization fact; a second materialization of the same
//! quad clears it instead of replacing it). The first loaded dword is
//! recorded as a `Loaded` leaf rooted at the materialization destination
//! SGPR and resolved through the same buffer-stream binding as the
//! entry-pair form. This is the measured two-transfer chain shape: the
//! first transfer materializes a descriptor into `s[4:7]`, a buffer load
//! through that quad yields the next index's first leaf, and the second
//! transfer consumes it.

use crate::phoenix_v65_scalar_op;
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
    /// Dword at `byte_offset` of the buffer bound at entry SGPR `root`,
    /// loaded by the shader through the intact entry pair `(root, root+1)`.
    /// Bound to `Uniform` at stage planning via the buffer's host slot.
    Loaded {
        root: u8,
        byte_offset: u32,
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
    /// Fails if any entry SGPR has no host source. A `Loaded` step has no
    /// source through this entry-only mapping and fails with its root SGPR;
    /// use [`Self::bind_entries_loaded`] where loaded dwords are admitted.
    pub fn bind_entries(&self, source: impl FnMut(u8) -> Option<(u8, u32)>) -> Result<Self, u8> {
        self.bind_entries_loaded(source, |_, _| None)
    }

    /// Replace every `Entry` via `source` and every `Loaded { root,
    /// byte_offset }` with `Uniform { slot, word: byte_offset / 4 }`, where
    /// `loaded_source(root, byte_offset)` returns the host slot of the
    /// buffer bound at that root SGPR. Fails with the offending SGPR (entry
    /// SGPR or loaded root) if any leaf has no host source.
    pub fn bind_entries_loaded(
        &self,
        mut source: impl FnMut(u8) -> Option<(u8, u32)>,
        mut loaded_source: impl FnMut(u8, u32) -> Option<u8>,
    ) -> Result<Self, u8> {
        let mut out = *self;
        for step in &mut out.steps[..usize::from(self.len)] {
            match *step {
                PhoenixV66Step::Entry(r) => {
                    let (slot, word) = source(r).ok_or(r)?;
                    *step = PhoenixV66Step::Uniform { slot, word };
                }
                PhoenixV66Step::Loaded { root, byte_offset } => {
                    let slot = loaded_source(root, byte_offset).ok_or(root)?;
                    *step = PhoenixV66Step::Uniform {
                        slot,
                        word: byte_offset / 4,
                    };
                }
                _ => {}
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
                PhoenixV66Step::Loaded { .. } => {
                    return Err("V66 index has an unbound loaded dword");
                }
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

/// The constant value of a leaf-only program, if every step is a constant
/// or an admitted ALU op over constants (no entry/loaded/uniform leaves).
fn v66_const_value(index: &PhoenixV66Index) -> Option<u32> {
    index.eval(|_, _| None).ok()
}

/// Leaf for the first dword of a scalar load through SGPR pair `base` at
/// static `byte_offset`, admitted only when the pair still holds its entry
/// root value (`prior_origin` pair intact) and that root is not one of the
/// descriptor-table/sampler roots handed to this pass. The loader binds the
/// resulting `Loaded` leaf to the buffer stream bound at the root SGPR; a
/// root with no such buffer fails binding there, never silently.
fn v66_loaded_leaf(
    base: u8,
    byte_offset: u32,
    prior_origin: &[Option<u8>; 256],
    table_roots: &[u8],
    compact_roots: &[u8],
) -> Option<PhoenixV66Index> {
    if byte_offset % 4 != 0 || base > 104 {
        return None;
    }
    let root = prior_origin[usize::from(base)]?;
    if root > 104
        || prior_origin[usize::from(base) + 1] != Some(root + 1)
        || table_roots.contains(&root)
        || compact_roots.contains(&root)
    {
        return None;
    }
    Some(PhoenixV66Index::leaf(PhoenixV66Step::Loaded {
        root,
        byte_offset,
    }))
}

/// Leaf for the first dword of a scalar buffer load through the descriptor
/// quad at `base` that an earlier recorded transfer of this pass
/// materialized there (see module docs). Mirrors [`v66_loaded_leaf`]: the
/// quad must still be fully materialized and its base must not be one of
/// the descriptor-table/sampler roots handed to this pass. The leaf is
/// rooted at the materialization destination SGPR itself.
fn v66_materialized_leaf(
    base: u8,
    byte_offset: u32,
    prior_materialized: &[bool; 256],
    table_roots: &[u8],
    compact_roots: &[u8],
) -> Option<PhoenixV66Index> {
    // A buffer-load resource quad needs base+3 within the tracked SGPRs.
    if byte_offset % 4 != 0 || base > 102 {
        return None;
    }
    if table_roots.contains(&base) || compact_roots.contains(&base) {
        return None;
    }
    let lo = usize::from(base);
    if !prior_materialized[lo..lo + 4].iter().all(|m| *m) {
        return None;
    }
    Some(PhoenixV66Index::leaf(PhoenixV66Step::Loaded {
        root: base,
        byte_offset,
    }))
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

/// One arm result staged until after the written SGPR range is cleared.
///
/// The predecessor code snapshotted six 256-entry state arrays before every
/// instruction so the arms could read pre-instruction values after the range
/// clear. `value` and `vgpr` alone were ~135 KiB of copy per instruction
/// (`Option<PhoenixV66Index>` is 260 bytes), which dominated the pass. The
/// arms now run against the live pre-clear state and stage their writes here;
/// the clear then runs exactly as before and the staged writes are applied
/// afterwards, so the resulting state is identical.
#[derive(Clone, Copy)]
struct V66Staged {
    reg: u8,
    value: Option<Option<PhoenixV66Index>>,
    origin: Option<Option<u8>>,
    zero: Option<bool>,
}

impl V66Staged {
    const NONE: Self = Self {
        reg: 0,
        value: None,
        origin: None,
        zero: None,
    };

    fn apply(
        self,
        value: &mut [Option<PhoenixV66Index>; 256],
        origin: &mut [Option<u8>; 256],
        zero: &mut [bool; 256],
    ) {
        let reg = usize::from(self.reg);
        if let Some(staged) = self.value {
            value[reg] = staged;
        }
        if let Some(staged) = self.origin {
            origin[reg] = staged;
        }
        if let Some(staged) = self.zero {
            zero[reg] = staged;
        }
    }
}

/// Set one VGPR provenance entry and keep the proven-register bitset in sync,
/// so clearing provenance touches only the entries that are set instead of
/// memsetting the whole 256-entry array (65 KiB) per instruction.
fn v66_vgpr_set(
    vgpr: &mut [Option<PhoenixV66Index>; 256],
    proven: &mut [u64; 4],
    reg: usize,
    index: Option<PhoenixV66Index>,
) {
    vgpr[reg] = index;
    let bit = 1u64 << (reg & 63);
    if index.is_some() {
        proven[reg >> 6] |= bit;
    } else {
        proven[reg >> 6] &= !bit;
    }
}

fn v66_vgpr_clear(vgpr: &mut [Option<PhoenixV66Index>; 256], proven: &mut [u64; 4]) {
    for (word, bits) in proven.iter_mut().enumerate() {
        while *bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            vgpr[word * 64 + bit] = None;
            *bits &= *bits - 1;
        }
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
    // The extent decode is the same decode this stage already performs in
    // its callers; `decode_native_graphics` memoizes it by content digest,
    // so the second pass over one shader (sampler roots after table roots)
    // reuses the first result.
    let (code, decoded) = crate::decode_native_graphics(Architecture::Gfx1030, code)?;
    let mut out = Vec::new();
    // Each forward edge carries the facts true at the branch. A load in
    // either arm can use definitions local to that arm. At a join only
    // facts common to every incoming path survive. The fourth component
    // is the materialized-quad fact (see module docs): this SGPR is part
    // of a descriptor quad an earlier recorded transfer materialized and
    // no write since has touched it.
    type Fact = (Option<PhoenixV66Index>, Option<u8>, bool, bool);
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
            [bool; 256],
        ),
    > = std::collections::HashMap::new();
    let mut value: [Option<PhoenixV66Index>; 256] = std::array::from_fn(|r| {
        (r <= 105).then(|| PhoenixV66Index::leaf(PhoenixV66Step::Entry(r as u8)))
    });
    let mut origin: [Option<u8>; 256] = std::array::from_fn(|r| (r <= 105).then_some(r as u8));
    let mut zero = [false; 256];
    let mut materialized = [false; 256];
    let mut writer = [V66Writer::Entry; 256];
    // Provenance of VGPRs written by a plain `v_mov_b32` from a proven
    // scalar (or another such VGPR), consumed only by lane-0/lane-0 reads
    // (`v_readfirstlane_b32`, `v_readlane_b32` lane 0). Any other vector
    // writer, join, or loop merge clears it conservatively: a VGPR proven
    // here holds the same value in every lane by construction.
    let mut vgpr: [Option<PhoenixV66Index>; 256] = [None; 256];
    // Registers with a `Some` entry in `vgpr`, so a provenance clear visits
    // only those instead of the whole array.
    let mut vgpr_proven = [0u64; 4];
    // Producer evidence for trace-only diagnostics: for each SOP2 whose
    // result stayed unproven, the (register, writer) of each unproven
    // register operand at that point. Recorded only under the trace env.
    let trace_enabled = std::env::var_os("XENORA_SLOT86_TRACE").is_some();
    let mut alu_unproven: std::collections::HashMap<
        usize,
        (Option<(u8, V66Writer)>, Option<(u8, V66Writer)>),
    > = std::collections::HashMap::new();
    for item in decoded.iter() {
        if let Some(saved) = incoming.remove(&item.offset) {
            for (r, fact) in saved.into_iter().enumerate() {
                if !fallthrough {
                    (value[r], origin[r], zero[r], materialized[r]) = fact;
                    writer[r] = V66Writer::Unknown;
                } else if (value[r], origin[r], zero[r], materialized[r]) != fact {
                    value[r] = None;
                    origin[r] = None;
                    zero[r] = false;
                    materialized[r] = false;
                    writer[r] = V66Writer::Unknown;
                }
            }
            fallthrough = true;
            // VGPR provenance is not part of branch snapshots; a join (or
            // an adopted arm entry) drops it rather than guessing.
            v66_vgpr_clear(&mut vgpr, &mut vgpr_proven);
        } else if !fallthrough {
            continue;
        }
        if loop_written.contains_key(&item.offset) {
            loop_snapshots
                .entry(item.offset)
                .or_insert((value, origin, zero, materialized));
        }
        if let Some(target) = item.branch_target() {
            if target > item.offset {
                // Keep storage bounded for hostile streams with many
                // distinct unresolved targets. Only s0..s105 carry facts.
                if let Some(saved) = incoming.get_mut(&target) {
                    for (r, fact) in saved.iter_mut().enumerate() {
                        if *fact != (value[r], origin[r], zero[r], materialized[r]) {
                            *fact = (None, None, false, false);
                        }
                    }
                } else {
                    if incoming.len() >= 128 {
                        return Err("V66 forward branch snapshot limit exceeded");
                    }
                    incoming.insert(
                        target,
                        (0..=105)
                            .map(|r| (value[r], origin[r], zero[r], materialized[r]))
                            .collect(),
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
                if let Some((header_value, header_origin, header_zero, header_materialized)) =
                    loop_snapshots.get(&target)
                {
                    for r in 0..256 {
                        if written[r]
                            && (value[r] != header_value[r]
                                || origin[r] != header_origin[r]
                                || zero[r] != header_zero[r]
                                || materialized[r] != header_materialized[r])
                        {
                            value[r] = None;
                            origin[r] = None;
                            zero[r] = false;
                            materialized[r] = false;
                            writer[r] = V66Writer::Unknown;
                        }
                    }
                } else {
                    for r in 0..256 {
                        if written[r] {
                            value[r] = None;
                            origin[r] = None;
                            zero[r] = false;
                            materialized[r] = false;
                            writer[r] = V66Writer::Unknown;
                        }
                    }
                }
                v66_vgpr_clear(&mut vgpr, &mut vgpr_proven);
            } else {
                value = [None; 256];
                origin = [None; 256];
                zero = [false; 256];
                materialized = [false; 256];
                writer = [V66Writer::Unknown; 256];
                v66_vgpr_clear(&mut vgpr, &mut vgpr_proven);
                for saved in incoming.values_mut() {
                    saved.fill((None, None, false, false));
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
        // Set only in the recorded-transfer block below (after `out.push`)
        // when every admission condition holds; the SGPR-effect application
        // further down in this same iteration must not erase a quad set
        // there, so it skips exactly this range. Every other SGPR write
        // clears the fact in the generic clear below.
        let mut just_materialized: Option<u8> = None;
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
                            // Producer evidence: if the soffset writer is a
                            // SOP2, name its unproven register operands and,
                            // when one was written by a load, that load.
                            let mut producer = String::new();
                            if let V66Writer::ScalarAlu { at, .. } = writer[usize::from(soffset)] {
                                if let Some((src0, src1)) = alu_unproven.get(&at) {
                                    producer.push_str(&format!(
                                        " soff_producer@{at:#x} src0={src0:?} src1={src1:?}"
                                    ));
                                    for &(_reg, wtag) in
                                        [src0, src1].iter().filter_map(|o| o.as_ref())
                                    {
                                        let load_at = match wtag {
                                            V66Writer::LoadScalar { at }
                                            | V66Writer::LoadBuffer { at } => Some(at),
                                            _ => None,
                                        };
                                        if let Some(load_at) = load_at {
                                            if let Ok(i) =
                                                decoded.binary_search_by_key(&load_at, |n| n.offset)
                                            {
                                                producer.push_str(&format!(
                                                    " producer_load@{load_at:#x}={:?}",
                                                    decoded[i].instruction
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                            eprintln!(
                                "[v66-trace] offset={:#x} dst=s{dst} dwords={dwords} soffset=s{soffset} root=s{root} index_unbound soff_writer={:?} dst_writer={:?}{producer}",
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
                        && !index.steps().iter().any(|st| match st {
                            PhoenixV66Step::Entry(r) => written[usize::from(*r)],
                            PhoenixV66Step::Loaded { root, .. } => {
                                written[usize::from(*root)] || written[usize::from(*root) + 1]
                            }
                            _ => false,
                        })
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
                    // Materialized-quad admission (module docs): only a
                    // dwordx4 transfer into a non-root destination that is
                    // not already materialized sets the fact. Any other
                    // recorded transfer into this destination clears it.
                    // `dst + dwords <= 106` was validated above, so the
                    // quad range is in bounds when `dwords == 4`.
                    let first_materialization = dwords == 4
                        && (usize::from(dst)..usize::from(dst) + 4).all(|r| !materialized[r]);
                    if first_materialization
                        && !table_roots.contains(&dst)
                        && !compact_roots.contains(&dst)
                    {
                        for r in usize::from(dst)..usize::from(dst) + 4 {
                            materialized[r] = true;
                        }
                        just_materialized = Some(dst);
                    } else {
                        for r in usize::from(dst)..(usize::from(dst) + usize::from(dwords)).min(256)
                        {
                            materialized[r] = false;
                        }
                    }
                }
            }
        }
        // Apply this instruction's SGPR effect. The arms below run against
        // the pre-clear state (exactly what the former whole-array snapshot
        // preserved) and stage their writes; the range clear runs afterwards
        // and the staged writes are applied on top, so the final state is
        // identical to the snapshot version without copying six 256-entry
        // arrays per instruction.
        match crate::phoenix_v56_sgpr_effect(item.instruction) {
            Some(Some((dst, n))) => {
                let tag = v66_writer_tag(item.instruction, item.offset);
                let mut staged = [V66Staged::NONE; 2];
                match item.instruction {
                    Instruction::ScalarUnary {
                        op: ScalarUnaryOp::MovB32,
                        dst,
                        src,
                    } if dst <= 105 => {
                        staged[0].reg = dst;
                        staged[0].value = Some(read(src, &value));
                        if let ScalarSource::Register(s) = src
                            && s <= 105
                        {
                            staged[0].origin = Some(origin[usize::from(s)]);
                            staged[0].zero = Some(zero[usize::from(s)]);
                        }
                        if src == ScalarSource::Immediate(0) {
                            staged[0].zero = Some(true);
                        }
                    }
                    // `s_mov_b64` (non-WQM) copies both dwords; a proven
                    // source pair stays proven in the destination pair.
                    Instruction::NativeMaskPair {
                        dst,
                        src,
                        wqm: false,
                    } if dst <= 104 && src <= 104 => {
                        // Read the whole source pair first: src may alias dst.
                        let old_value = [value[usize::from(src)], value[usize::from(src) + 1]];
                        let old_origin = [origin[usize::from(src)], origin[usize::from(src) + 1]];
                        let old_zero = [zero[usize::from(src)], zero[usize::from(src) + 1]];
                        for k in 0..2usize {
                            staged[k].reg = dst + k as u8;
                            staged[k].value = Some(old_value[k]);
                            staged[k].origin = Some(old_origin[k]);
                            staged[k].zero = Some(old_zero[k]);
                        }
                    }
                    Instruction::ScalarUnary {
                        op: ScalarUnaryOp::NotB32,
                        dst,
                        src,
                    } if dst <= 105 => {
                        staged[0].reg = dst;
                        staged[0].value = Some(read(src, &value).and_then(|a| v66_not(&a)));
                    }
                    Instruction::ScalarUnary {
                        op: ScalarUnaryOp::SextI32I8,
                        dst,
                        src,
                    } if dst <= 105 => {
                        staged[0].reg = dst;
                        staged[0].value = Some(read(src, &value).and_then(|a| v66_sext(&a, 8)));
                    }
                    Instruction::ScalarUnary {
                        op: ScalarUnaryOp::SextI32I16,
                        dst,
                        src,
                    } if dst <= 105 => {
                        staged[0].reg = dst;
                        staged[0].value = Some(read(src, &value).and_then(|a| v66_sext(&a, 16)));
                    }
                    // Lane-0 reads of a VGPR proven uniform by `v_mov_b32`
                    // (see `vgpr` above) copy that proven value.
                    Instruction::NativeReadFirstLane { dst, src } if dst <= 105 => {
                        staged[0].reg = dst;
                        staged[0].value = Some(match src {
                            VectorSource::Register(v) => vgpr[usize::from(v)],
                            VectorSource::Scalar(s) if s <= 105 => value[usize::from(s)],
                            VectorSource::Immediate(bits) => {
                                Some(PhoenixV66Index::leaf(PhoenixV66Step::Const(bits)))
                            }
                            _ => None,
                        });
                    }
                    Instruction::NativeReadLane { dst, src, lane: 0 } if dst <= 105 => {
                        staged[0].reg = dst;
                        staged[0].value = Some(vgpr[usize::from(src)]);
                    }
                    Instruction::ScalarAlu {
                        op,
                        dst,
                        src0,
                        src1,
                    } if dst <= 105 && phoenix_v65_scalar_op(op) => {
                        let a = read(src0, &value);
                        let b = read(src1, &value);
                        let combined = match (&a, &b) {
                            (Some(a), Some(b)) => PhoenixV66Index::combine(op, a, b),
                            _ => None,
                        };
                        staged[0].reg = dst;
                        staged[0].value = Some(combined);
                        if trace_enabled && combined.is_none() {
                            let unproven = |src: &ScalarSource, got: &Option<PhoenixV66Index>| {
                                match (src, got) {
                                    (ScalarSource::Register(r), None) => {
                                        Some((*r, writer[usize::from(*r)]))
                                    }
                                    _ => None,
                                }
                            };
                            alu_unproven
                                .insert(item.offset, (unproven(&src0, &a), unproven(&src1, &b)));
                        }
                    }
                    // SMEM buffer load through an intact descriptor quad
                    // that is not a known table/compact root: first dword
                    // is a `Loaded` leaf at the effective byte offset.
                    // This is the producer form behind the observed
                    // `s_buffer_load_dword s1, s[4:7], 0` → `s_lshl` →
                    // dynamic-descriptor chain. When the quad is not an
                    // intact entry quad, fall back to the second admitted
                    // form (module docs): a quad materialized by an
                    // earlier recorded transfer of this pass, with the
                    // same offset + constant-soffset math.
                    Instruction::ScalarBufferLoad {
                        dst,
                        resource,
                        offset,
                        soffset,
                        dwords,
                    } if dst <= 105 && dwords >= 1 => {
                        let soff_const = match soffset {
                            None => Some(0),
                            Some(s) if s <= 105 => {
                                value[usize::from(s)].and_then(|p| v66_const_value(&p))
                            }
                            Some(_) => None,
                        };
                        let quad_ok = (0..4).all(|i| {
                            origin
                                .get(usize::from(resource) + i)
                                .copied()
                                .flatten()
                                .is_some()
                        }) && origin[usize::from(resource)]
                            .zip(origin[usize::from(resource) + 1])
                            .is_some_and(|(a, b)| b == a + 1)
                            && origin[usize::from(resource) + 2]
                                .zip(origin[usize::from(resource) + 3])
                                .is_some_and(|(a, b)| b == a + 1)
                            && origin[usize::from(resource) + 2]
                                == origin[usize::from(resource)].map(|r| r + 2);
                        let loaded = if quad_ok {
                            soff_const
                                .and_then(|s| offset.checked_add(s))
                                .and_then(|byte_offset| {
                                    v66_loaded_leaf(
                                        resource,
                                        byte_offset,
                                        &origin,
                                        table_roots,
                                        compact_roots,
                                    )
                                })
                        } else {
                            soff_const
                                .and_then(|s| offset.checked_add(s))
                                .and_then(|byte_offset| {
                                    v66_materialized_leaf(
                                        resource,
                                        byte_offset,
                                        &materialized,
                                        table_roots,
                                        compact_roots,
                                    )
                                })
                        };
                        staged[0].reg = dst;
                        staged[0].value = Some(loaded);
                    }
                    // Scalar load through an intact entry pair that is not a
                    // known table/sampler root: first dword is a `Loaded`
                    // leaf (see module docs). Any other load stays unproven.
                    Instruction::ScalarPointerLoad {
                        dst, base, offset, ..
                    } if dst <= 105 => {
                        staged[0].reg = dst;
                        staged[0].value = Some(v66_loaded_leaf(
                            base,
                            offset,
                            &origin,
                            table_roots,
                            compact_roots,
                        ));
                    }
                    Instruction::NativeScalarPointerLoadReg {
                        dst,
                        base,
                        offset,
                        soffset,
                        ..
                    } if dst <= 105 => {
                        let soff_const = if soffset == 125 {
                            Some(0)
                        } else if soffset <= 105 {
                            value[usize::from(soffset)].and_then(|p| v66_const_value(&p))
                        } else {
                            None
                        };
                        staged[0].reg = dst;
                        staged[0].value =
                            Some(soff_const.and_then(|s| offset.checked_add(s)).and_then(
                                |byte_offset| {
                                    v66_loaded_leaf(
                                        base,
                                        byte_offset,
                                        &origin,
                                        table_roots,
                                        compact_roots,
                                    )
                                },
                            ));
                    }
                    Instruction::ScalarImmediate { op, dst, simm16 } if dst <= 105 => {
                        let imm = PhoenixV66Index::leaf(PhoenixV66Step::Const(i32::from(
                            simm16 as i16,
                        )
                            as u32));
                        let updated = match op {
                            ScalarImmediateOp::MovkI32 => Some(imm),
                            ScalarImmediateOp::AddkI32 => value[usize::from(dst)].and_then(|p| {
                                PhoenixV66Index::combine(ScalarAluOp::AddI32, &p, &imm)
                            }),
                            ScalarImmediateOp::MulkI32 => value[usize::from(dst)].and_then(|p| {
                                PhoenixV66Index::combine(ScalarAluOp::MulI32, &p, &imm)
                            }),
                            ScalarImmediateOp::CmovkI32 => None,
                        };
                        staged[0].reg = dst;
                        staged[0].value = Some(updated);
                    }
                    _ => {}
                }
                for r in usize::from(dst)..(usize::from(dst) + usize::from(n)).min(256) {
                    value[r] = None;
                    origin[r] = None;
                    zero[r] = false;
                    // Any SGPR write clears materialization, except the
                    // quad this very transfer just materialized above.
                    let just_set = just_materialized
                        .is_some_and(|d| (usize::from(d)..usize::from(d) + 4).contains(&r));
                    if !just_set {
                        materialized[r] = false;
                    }
                    writer[r] = tag;
                }
                for staged in staged {
                    staged.apply(&mut value, &mut origin, &mut zero);
                }
            }
            Some(None) => {
                // `v_mov_b32` reads the pre-tag state (the former snapshot);
                // capture its source before the transport tag below writes.
                let move_source = match item.instruction {
                    Instruction::MoveB32 { dst, src } => Some((
                        usize::from(dst),
                        match src {
                            VectorSource::Scalar(s) if s <= 105 => value[usize::from(s)],
                            VectorSource::Register(v) => vgpr[usize::from(v)],
                            VectorSource::Immediate(bits) => {
                                Some(PhoenixV66Index::leaf(PhoenixV66Step::Const(bits)))
                            }
                            _ => None,
                        },
                    )),
                    _ => None,
                };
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
                            materialized[r] = false;
                            writer[r] = tag;
                        }
                    }
                }
                match item.instruction {
                    // `v_mov_b32` from a proven scalar/immediate (or a
                    // VGPR already proven uniform) proves that VGPR.
                    Instruction::MoveB32 { .. } => {
                        if let Some((dst, source)) = move_source {
                            v66_vgpr_set(&mut vgpr, &mut vgpr_proven, dst, source);
                        }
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
                        v66_vgpr_clear(&mut vgpr, &mut vgpr_proven);
                    }
                }
            }
            None => {
                value = [None; 256];
                origin = [None; 256];
                zero = [false; 256];
                materialized = [false; 256];
                writer = [v66_writer_tag(item.instruction, item.offset); 256];
                v66_vgpr_clear(&mut vgpr, &mut vgpr_proven);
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
        assert!(
            phoenix_v66_apply_dynamic_transfers(&mut code, &t)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn rejects_unproven_indices_and_pointers() {
        // Not a table root: left to the root-pointer path.
        assert!(
            phoenix_v66_dynamic_table_loads(&raw(&PROGRAM), &[24], &[])
                .unwrap()
                .is_empty()
        );
        // Index loaded through an intact entry pair: s_load_dword s14, s[0:1], 0
        // first. The address is proven (entry pair), so the dword is a
        // `Loaded` leaf; entry-only binding still refuses it (the loader
        // must bind the buffer stream for root s0, if one exists).
        let loaded = raw(&[
            0xf4000380, 0xfa000000, 0xbf8cc07f, 0xf4080108, 0x1c000020, 0xbf8cc07f, 0xbf810000,
        ]);
        let t = phoenix_v66_dynamic_table_loads(&loaded, &[16], &[]).unwrap();
        assert_eq!(
            t[0].index.steps(),
            [PhoenixV66Step::Loaded {
                root: 0,
                byte_offset: 0
            }]
        );
        assert!(t[0].index.bind_entries(|_| Some((1, 0))).is_err());
        // Index loaded at an unproven address (pair high word/entry clobbered
        // by s_mov_b32 s0, 0 before the load) stays rejected.
        let unproven = raw(&[
            0xbe80_0380,
            0xf4000380,
            0xfa000000,
            0xbf8cc07f,
            0xf4080108,
            0x1c000020,
            0xbf8cc07f,
            0xbf81_0000,
        ]);
        assert!(phoenix_v66_dynamic_table_loads(&unproven, &[16], &[]).is_err());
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
    fn loaded_dword_from_entry_pair_feeds_the_index() {
        // s_load_dword s4, s[8:9], 0x40 ; s_lshl_b32 s1, s4, 5 ;
        // s_load_dwordx8 s[4:11], s[16:17], s1 offset:0
        let code = raw(&[
            0xf400_0104,
            0xfa00_0040,
            0x8f01_8504,
            0xf40c_0108,
            0x0200_0000,
            0xbf8c_c07f,
            0xbf81_0000,
        ]);
        let t = phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(
            t[0].index.steps(),
            [
                PhoenixV66Step::Loaded {
                    root: 8,
                    byte_offset: 0x40
                },
                PhoenixV66Step::Const(5),
                PhoenixV66Step::Alu(ScalarAluOp::LshlB32),
            ]
        );
        // Entry-only binding cannot resolve a loaded dword.
        assert!(t[0].index.bind_entries(|_| Some((1, 0))).is_err());
        // Buffer-slot binding: root s8 -> slot 9, word = 0x40 / 4 = 16.
        let bound = t[0]
            .index
            .bind_entries_loaded(
                |_| None,
                |root, off| (root == 8 && off == 0x40).then_some(9),
            )
            .unwrap();
        assert_eq!(
            bound.steps()[0],
            PhoenixV66Step::Uniform { slot: 9, word: 16 }
        );
        assert_eq!(
            bound
                .eval(|slot, word| (slot == 9 && word == 16).then_some(3))
                .unwrap(),
            3 << 5
        );
        // Through a table root the same load is heap memory: unproven.
        assert_eq!(
            phoenix_v66_dynamic_table_loads(&code, &[8, 16], &[]).unwrap_err(),
            "V66 descriptor index is not a function of user data"
        );
        // With the pair high word zeroed the pair is not intact: unproven.
        let broken = raw(&[
            0xbe89_0380,
            0xf400_0104,
            0xfa00_0040,
            0x8f01_8504,
            0xf40c_0108,
            0x0200_0000,
            0xbf8c_c07f,
            0xbf81_0000,
        ]);
        assert_eq!(
            phoenix_v66_dynamic_table_loads(&broken, &[16], &[]).unwrap_err(),
            "V66 descriptor index is not a function of user data"
        );
        // Register-offset load with a constant soffset: 0x40 + 8.
        let reg_off = raw(&[
            0xb01e_0008,
            0xf400_0104,
            0x3c00_0040,
            0x8f01_8504,
            0xf40c_0108,
            0x0200_0000,
            0xbf8c_c07f,
            0xbf81_0000,
        ]);
        let t = phoenix_v66_dynamic_table_loads(&reg_off, &[16], &[]).unwrap();
        assert_eq!(
            t[0].index.steps()[0],
            PhoenixV66Step::Loaded {
                root: 8,
                byte_offset: 0x48
            }
        );
    }

    #[test]
    fn buffer_loaded_dword_from_entry_quad_feeds_the_index() {
        // s_buffer_load_dword s4, s[8:11], 0x40 ; s_lshl_b32 s1, s4, 5 ;
        // s_load_dwordx8 s[4:11], s[16:17], s1 offset:0 — the guest's
        // 0x78 producer shape (SMEM load through an intact descriptor quad).
        let code = raw(&[
            0xf420_0104,
            0xfa00_0040,
            0x8f01_8504,
            0xf40c_0108,
            0x0200_0000,
            0xbf8c_c07f,
            0xbf81_0000,
        ]);
        let t = phoenix_v66_dynamic_table_loads(&code, &[16], &[]).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(
            t[0].index.steps(),
            [
                PhoenixV66Step::Loaded {
                    root: 8,
                    byte_offset: 0x40
                },
                PhoenixV66Step::Const(5),
                PhoenixV66Step::Alu(ScalarAluOp::LshlB32),
            ]
        );
        let bound = t[0]
            .index
            .bind_entries_loaded(
                |_| None,
                |root, off| (root == 8 && off == 0x40).then_some(9),
            )
            .unwrap();
        assert_eq!(
            bound.steps()[0],
            PhoenixV66Step::Uniform { slot: 9, word: 16 }
        );
        // Through a table root the same load is heap memory: unproven.
        assert_eq!(
            phoenix_v66_dynamic_table_loads(&code, &[8, 16], &[]).unwrap_err(),
            "V66 descriptor index is not a function of user data"
        );
    }

    #[test]
    fn materialized_descriptor_from_713_chain_feeds_second_transfer() {
        // The measured 713 chain (phoenix-52185-713-PS-slot86.rdna):
        // s_mov_b32 s2, s11 ; s_mov_b32 s11, 0 ; s_lshl_b32 s1, s9, 5 ;
        // s_mov_b32 m0, s2 ; s_load_dwordx4 s[4:7], s[10:11], s1 offset:0
        // (compact root s10, high word zeroed above) ;
        // s_buffer_load_dword s1, s[4:7], 0 (through the quad the first
        // transfer materialized) ; s_lshl_b32 s1, s1, 5 ;
        // s_load_dwordx8 s[4:11], s[10:11], s1 offset:0.
        let chain = [
            0xbe82_030b,
            0xbe8b_0380,
            0x8f01_8509,
            0xbefc_0302,
            0xf408_0105,
            0x0200_0000,
            0xf420_0042,
            0xfa00_0000,
            0x8f01_8501,
            0xf40c_0105,
            0x0200_0000,
        ];
        let mut words = chain.to_vec();
        words.extend_from_slice(&[0xbf8c_c07f, 0xbf81_0000]);
        let t = phoenix_v66_dynamic_table_loads(&raw(&words), &[10], &[10]).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(
            (t[0].at, t[0].dst, t[0].dwords, t[0].root, t[0].offset),
            (16, 4, 4, 10, 0)
        );
        assert_eq!(
            t[0].index.steps(),
            [
                PhoenixV66Step::Entry(9),
                PhoenixV66Step::Const(5),
                PhoenixV66Step::Alu(ScalarAluOp::LshlB32),
            ]
        );
        assert_eq!(
            (t[1].at, t[1].dst, t[1].dwords, t[1].root, t[1].offset),
            (36, 4, 8, 10, 0)
        );
        assert_eq!(
            t[1].index.steps(),
            [
                PhoenixV66Step::Loaded {
                    root: 4,
                    byte_offset: 0
                },
                PhoenixV66Step::Const(5),
                PhoenixV66Step::Alu(ScalarAluOp::LshlB32),
            ]
        );
        // (b) An intervening write to a quad SGPR (s_mov_b32 s4, 0)
        // clears the materialization: the buffer load is unproven and
        // the second transfer's index is not a function of user data.
        let mut words = chain[..6].to_vec();
        words.push(0xbe84_0380);
        words.extend_from_slice(&chain[6..]);
        words.extend_from_slice(&[0xbf8c_c07f, 0xbf81_0000]);
        assert_eq!(
            phoenix_v66_dynamic_table_loads(&raw(&words), &[10], &[10]).unwrap_err(),
            "V66 descriptor index is not a function of user data"
        );
        // (c) A second materialization of the same quad is rejected:
        // it clears the fact instead of replacing it, so the buffer
        // load that follows is unproven.
        let mut words = chain[..6].to_vec();
        words.extend_from_slice(&chain[4..6]);
        words.extend_from_slice(&chain[6..]);
        words.extend_from_slice(&[0xbf8c_c07f, 0xbf81_0000]);
        assert_eq!(
            phoenix_v66_dynamic_table_loads(&raw(&words), &[10], &[10]).unwrap_err(),
            "V66 descriptor index is not a function of user data"
        );
        // (d) A join where only one arm materialized the quad keeps no
        // materialization fact, and a materialization destination that
        // is itself a table root is never admitted.
        let mut words = chain[..4].to_vec();
        words.push(0xbf86_0002); // s_cbranch_vccz to the buffer load
        words.extend_from_slice(&chain[4..]);
        words.extend_from_slice(&[0xbf8c_c07f, 0xbf81_0000]);
        assert_eq!(
            phoenix_v66_dynamic_table_loads(&raw(&words), &[10], &[10]).unwrap_err(),
            "V66 descriptor index is not a function of user data"
        );
        let mut words = chain.to_vec();
        words.extend_from_slice(&[0xbf8c_c07f, 0xbf81_0000]);
        assert_eq!(
            phoenix_v66_dynamic_table_loads(&raw(&words), &[10, 4], &[10]).unwrap_err(),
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
