// SPDX-License-Identifier: GPL-3.0-or-later
//! Authored structured Wave64 IR. Explicitly not an RDNA decoder or a guest ABI.
//! Each logical wave uses one full Metal threadgroup. Every physical thread
//! executes the same barrier sequence, even when its logical EXEC bit is off.
//! Inputs and all other registers are defined by this test ABI. Inactive
//! source lanes in Gather return zero; this is an IR rule, not an ISA claim.
use std::fmt::Write as _;

const REGISTERS: usize = 8;
const MAX_DEPTH: usize = 8;
const MAX_COST: usize = 4096;

#[derive(Clone, Debug)]
pub enum Op {
    Imm { dst: u8, value: u32 },
    Lane { dst: u8 },
    Mov { dst: u8, src: u8 },
    Add { dst: u8, a: u8, b: u8 },
    Sub { dst: u8, a: u8, b: u8 },
    Xor { dst: u8, a: u8, b: u8 },
    And { dst: u8, a: u8, b: u8 },
    Lt { dst: u8, a: u8, b: u8 },
    Eq { dst: u8, a: u8, b: u8 },
    If { cond: u8, yes: Vec<Op>, no: Vec<Op> },
    While { cond: u8, max: u8, body: Vec<Op> },
    Ballot { lo: u8, hi: u8, pred: u8 },
    Gather { dst: u8, src: u8, index: u8 },
    Sum { dst: u8, src: u8 },
    First { dst: u8, src: u8 },
}
#[derive(Clone, Debug)]
pub struct Program {
    pub ops: Vec<Op>,
    pub output: u8,
}

fn valid_reg(r: u8) -> Result<(), &'static str> {
    if usize::from(r) < REGISTERS {
        Ok(())
    } else {
        Err("register out of range")
    }
}
fn validate_block(ops: &[Op], depth: usize) -> Result<usize, &'static str> {
    if depth > MAX_DEPTH {
        return Err("nesting limit");
    }
    let mut cost = 0usize;
    for op in ops {
        let c = match op {
            Op::Imm { dst, .. } | Op::Lane { dst } => {
                valid_reg(*dst)?;
                1
            }
            Op::Mov { dst, src } | Op::Sum { dst, src } | Op::First { dst, src } => {
                valid_reg(*dst)?;
                valid_reg(*src)?;
                1
            }
            Op::Add { dst, a, b }
            | Op::Sub { dst, a, b }
            | Op::Xor { dst, a, b }
            | Op::And { dst, a, b }
            | Op::Lt { dst, a, b }
            | Op::Eq { dst, a, b } => {
                valid_reg(*dst)?;
                valid_reg(*a)?;
                valid_reg(*b)?;
                1
            }
            Op::Ballot { lo, hi, pred } => {
                valid_reg(*lo)?;
                valid_reg(*hi)?;
                valid_reg(*pred)?;
                if lo == hi {
                    return Err("ballot destinations alias");
                }
                1
            }
            Op::Gather { dst, src, index } => {
                valid_reg(*dst)?;
                valid_reg(*src)?;
                valid_reg(*index)?;
                1
            }
            Op::If { cond, yes, no } => {
                valid_reg(*cond)?;
                1 + validate_block(yes, depth + 1)? + validate_block(no, depth + 1)?
            }
            Op::While { cond, max, body } => {
                valid_reg(*cond)?;
                if *max == 0 || *max > 64 {
                    return Err("loop bound");
                }
                1 + usize::from(*max) * (1 + validate_block(body, depth + 1)?)
            }
        };
        cost = cost.checked_add(c).ok_or("program cost overflow")?;
        if cost > MAX_COST {
            return Err("program cost limit");
        }
    }
    Ok(cost)
}
impl Program {
    pub fn validate(&self) -> Result<(), &'static str> {
        valid_reg(self.output)?;
        validate_block(&self.ops, 0)?;
        Ok(())
    }
}

type Wave = [[u32; REGISTERS]; 64];
fn active(mask: u64, lane: usize) -> bool {
    mask & (1u64 << lane) != 0
}
fn predicate(w: &Wave, mask: u64, reg: u8) -> u64 {
    (0..64)
        .filter(|&i| active(mask, i) && w[i][usize::from(reg)] != 0)
        .fold(0, |m, i| m | (1u64 << i))
}
fn execute(ops: &[Op], w: &mut Wave, mask: u64) -> Result<(), &'static str> {
    for op in ops {
        match op {
            Op::If { cond, yes, no } => {
                let taken = predicate(w, mask, *cond);
                execute(yes, w, taken)?;
                execute(no, w, mask & !taken)?;
            }
            Op::While { cond, max, body } => {
                let mut live = mask;
                for _ in 0..*max {
                    live = predicate(w, live, *cond);
                    if live == 0 {
                        break;
                    }
                    execute(body, w, live)?;
                }
                if predicate(w, live, *cond) != 0 {
                    return Err("loop exhausted");
                }
            }
            Op::Ballot { lo, hi, pred } => {
                let bits = predicate(w, mask, *pred);
                for (i, r) in w.iter_mut().enumerate() {
                    if active(mask, i) {
                        r[usize::from(*lo)] = bits as u32;
                        r[usize::from(*hi)] = (bits >> 32) as u32;
                    }
                }
            }
            Op::Gather { dst, src, index } => {
                let old = *w;
                for (i, r) in w.iter_mut().enumerate() {
                    if active(mask, i) {
                        let j = old[i][usize::from(*index)] as usize;
                        r[usize::from(*dst)] = if j < 64 && active(mask, j) {
                            old[j][usize::from(*src)]
                        } else {
                            0
                        };
                    }
                }
            }
            Op::Sum { dst, src } | Op::First { dst, src } => {
                let mut values = w
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| active(mask, *i))
                    .map(|(_, r)| r[usize::from(*src)]);
                let result = if matches!(op, Op::Sum { .. }) {
                    values.fold(0u32, u32::wrapping_add)
                } else {
                    values.next().unwrap_or(0)
                };
                for (i, r) in w.iter_mut().enumerate() {
                    if active(mask, i) {
                        r[usize::from(*dst)] = result;
                    }
                }
            }
            _ => {
                for (i, r) in w.iter_mut().enumerate() {
                    if active(mask, i) {
                        let (dst, v) = match *op {
                            Op::Imm { dst, value } => (dst, value),
                            Op::Lane { dst } => (dst, i as u32),
                            Op::Mov { dst, src } => (dst, r[src as usize]),
                            Op::Add { dst, a, b } => {
                                (dst, r[a as usize].wrapping_add(r[b as usize]))
                            }
                            Op::Sub { dst, a, b } => {
                                (dst, r[a as usize].wrapping_sub(r[b as usize]))
                            }
                            Op::Xor { dst, a, b } => (dst, r[a as usize] ^ r[b as usize]),
                            Op::And { dst, a, b } => (dst, r[a as usize] & r[b as usize]),
                            Op::Lt { dst, a, b } => (dst, u32::from(r[a as usize] < r[b as usize])),
                            Op::Eq { dst, a, b } => {
                                (dst, u32::from(r[a as usize] == r[b as usize]))
                            }
                            _ => unreachable!(),
                        };
                        r[dst as usize] = v;
                    }
                }
            }
        }
    }
    Ok(())
}
/// Full Wave64 CPU oracle for authored programs, independent of Metal.
pub fn reference(program: &Program, input: &[u32; 64]) -> Result<[u32; 64], &'static str> {
    program.validate()?;
    let mut w = [[0; REGISTERS]; 64];
    for (r, x) in w.iter_mut().zip(input) {
        r[0] = *x;
    }
    execute(&program.ops, &mut w, u64::MAX)?;
    Ok(std::array::from_fn(|i| w[i][program.output as usize]))
}

fn emit_block(ops: &[Op], mask: &str, out: &mut String, id: &mut usize) {
    for op in ops {
        *id += 1;
        let n = *id;
        match op {
            Op::If { cond, yes, no } => {
                // Capture both paths before either can overwrite the condition.
                writeln!(
                    out,
                    "{{ bool yes{n}={mask} && r[{cond}]!=0u; bool no{n}={mask} && r[{cond}]==0u;"
                )
                .unwrap();
                emit_block(yes, &format!("yes{n}"), out, id);
                emit_block(no, &format!("no{n}"), out, id);
                out.push_str("}\n");
            }
            Op::While { cond, max, body } => {
                // Uniform loop count. No barrier is hidden behind a lane branch.
                writeln!(out,"{{ bool live{n}={mask}; for(uint step{n}=0u;step{n}<{max}u;step{n}++) {{ live{n}=live{n} && r[{cond}]!=0u;").unwrap();
                emit_block(body, &format!("live{n}"), out, id);
                writeln!(out, "}} if(live{n} && r[{cond}]!=0u) fault=true; }}").unwrap();
            }
            Op::Ballot { lo, hi, pred } => {
                writeln!(out,"{{ scratch[lane]=({mask} && r[{pred}]!=0u)?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); uint low=0u,high=0u; for(uint i=0u;i<32u;i++) {{ low|=scratch[i]<<i; high|=scratch[i+32u]<<i; }} threadgroup_barrier(mem_flags::mem_threadgroup); if({mask}) {{ r[{lo}]=low; r[{hi}]=high; }} }}").unwrap();
            }
            Op::Gather { dst, src, index } => {
                writeln!(out,"{{ scratch[lane]={mask}?r[{src}]:0u; threadgroup_barrier(mem_flags::mem_threadgroup); uint at=r[{index}]; uint value=at<64u?scratch[at]:0u; threadgroup_barrier(mem_flags::mem_threadgroup); if({mask}) r[{dst}]=value; }}").unwrap();
            }
            Op::Sum { dst, src } => {
                writeln!(out,"{{ scratch[lane]={mask}?r[{src}]:0u; threadgroup_barrier(mem_flags::mem_threadgroup); uint value=0u; for(uint i=0u;i<64u;i++) value+=scratch[i]; threadgroup_barrier(mem_flags::mem_threadgroup); if({mask}) r[{dst}]=value; }}").unwrap();
            }
            Op::First { dst, src } => {
                writeln!(out,"{{ scratch[lane]={mask}?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); uint first=64u; for(uint i=0u;i<64u;i++) if(scratch[i]!=0u) {{ first=i; break; }} threadgroup_barrier(mem_flags::mem_threadgroup); scratch[lane]=r[{src}]; threadgroup_barrier(mem_flags::mem_threadgroup); uint value=first<64u?scratch[first]:0u; threadgroup_barrier(mem_flags::mem_threadgroup); if({mask}) r[{dst}]=value; }}").unwrap();
            }
            _ => {
                let (dst, expr) = match *op {
                    Op::Imm { dst, value } => (dst, format!("{value}u")),
                    Op::Lane { dst } => (dst, "lane".into()),
                    Op::Mov { dst, src } => (dst, format!("r[{src}]")),
                    Op::Add { dst, a, b } => (dst, format!("r[{a}]+r[{b}]")),
                    Op::Sub { dst, a, b } => (dst, format!("r[{a}]-r[{b}]")),
                    Op::Xor { dst, a, b } => (dst, format!("r[{a}]^r[{b}]")),
                    Op::And { dst, a, b } => (dst, format!("r[{a}]&r[{b}]")),
                    Op::Lt { dst, a, b } => (dst, format!("uint(r[{a}]<r[{b}])")),
                    Op::Eq { dst, a, b } => (dst, format!("uint(r[{a}]==r[{b}])")),
                    _ => unreachable!(),
                };
                writeln!(out, "if({mask}) r[{dst}]={expr};").unwrap();
            }
        }
    }
}
/// Authored test kernel: one 64-lane wave per workgroup, complete groups only.
/// Loop exhaustion publishes an explicit poison word to every lane. Production
/// integration must use a separate status buffer, not this fixture sentinel.
pub fn metal_source(program: &Program) -> Result<String, &'static str> {
    program.validate()?;
    let mut out = String::from(
        "#include <metal_stdlib>\nusing namespace metal;\nkernel void phoenix_v34_divergent(device const uint* input [[buffer(0)]],device uint* output [[buffer(1)]],uint gid [[thread_position_in_grid]],uint lane [[thread_index_in_threadgroup]],uint width [[threads_per_threadgroup]]) {\nif(width!=64u) return;\nthreadgroup uint scratch[64]; uint r[8]={0u}; r[0]=input[gid]; bool fault=false;\n",
    );
    emit_block(&program.ops, "true", &mut out, &mut 0);
    writeln!(out,"scratch[lane]=fault?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); bool failed=false; for(uint i=0u;i<64u;i++) failed|=scratch[i]!=0u; output[gid]=failed?0xdeadbeefu:r[{}]; }}",program.output).unwrap();
    Ok(out)
}

/// Independently authored cases exercise both halves, nested masks, and loops.
pub fn witnesses() -> Vec<Program> {
    use Op::*;
    let half = vec![
        Lane { dst: 1 },
        Imm { dst: 2, value: 32 },
        Lt { dst: 3, a: 1, b: 2 },
    ];
    let mut nested = half.clone();
    nested.push(If {
        cond: 3,
        yes: vec![
            Imm { dst: 4, value: 1 },
            And { dst: 5, a: 1, b: 4 },
            If {
                cond: 5,
                yes: vec![Imm { dst: 0, value: 7 }],
                no: vec![Imm { dst: 0, value: 11 }],
            },
        ],
        no: vec![Imm { dst: 0, value: 19 }],
    });
    let mut ballot = half.clone();
    ballot.extend([If {
        cond: 3,
        yes: vec![
            Ballot {
                lo: 4,
                hi: 5,
                pred: 3,
            },
            Mov { dst: 0, src: 4 },
        ],
        no: vec![
            Imm { dst: 6, value: 1 },
            Ballot {
                lo: 4,
                hi: 5,
                pred: 6,
            },
            Mov { dst: 0, src: 5 },
        ],
    }]);
    let mut gather = half.clone();
    gather.extend([
        Xor { dst: 4, a: 1, b: 2 },
        Gather {
            dst: 0,
            src: 0,
            index: 4,
        },
    ]);
    let mut masked_gather = half.clone();
    masked_gather.extend([
        Xor { dst: 4, a: 1, b: 2 },
        If {
            cond: 3,
            yes: vec![Gather {
                dst: 0,
                src: 0,
                index: 4,
            }],
            no: vec![],
        },
    ]);
    let mut sum = half.clone();
    sum.push(If {
        cond: 3,
        yes: vec![Sum { dst: 0, src: 0 }],
        no: vec![First { dst: 0, src: 0 }],
    });
    let mut looped = half.clone();
    looped.extend([
        Imm { dst: 4, value: 7 },
        And { dst: 5, a: 0, b: 4 },
        Imm { dst: 6, value: 1 },
        Imm { dst: 7, value: 0 },
        While {
            cond: 5,
            max: 7,
            body: vec![Add { dst: 7, a: 7, b: 6 }, Sub { dst: 5, a: 5, b: 6 }],
        },
        Mov { dst: 0, src: 7 },
    ]);
    vec![nested, ballot, gather, masked_gather, sum, looped]
        .into_iter()
        .map(|ops| Program { ops, output: 0 })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn phoenix_v34_divergent_reference() {
        let input = std::array::from_fn(|i| i as u32 + 1);
        let p = witnesses();
        let expected: [[u32; 64]; 6] = [
            std::array::from_fn(|i| {
                if i >= 32 {
                    19
                } else if i % 2 == 1 {
                    7
                } else {
                    11
                }
            }),
            [u32::MAX; 64],
            std::array::from_fn(|i| input[i ^ 32]),
            std::array::from_fn(|i| if i < 32 { 0 } else { input[i] }),
            std::array::from_fn(|i| if i < 32 { 528 } else { 33 }),
            std::array::from_fn(|i| input[i] & 7),
        ];
        for (p, expected) in p.iter().zip(expected) {
            assert_eq!(reference(p, &input).unwrap(), expected);
            assert!(metal_source(p).unwrap().contains("phoenix_v34_divergent"));
        }
    }
    #[test]
    fn phoenix_v34_divergent_refuses_invalid() {
        use Op::*;
        let bad = Program {
            ops: vec![Imm { dst: 8, value: 1 }],
            output: 0,
        };
        assert!(metal_source(&bad).is_err());
        let alias = Program {
            ops: vec![Ballot {
                lo: 2,
                hi: 2,
                pred: 0,
            }],
            output: 0,
        };
        assert!(metal_source(&alias).is_err());
        let p = Program {
            ops: vec![While {
                cond: 0,
                max: 2,
                body: vec![],
            }],
            output: 0,
        };
        assert_eq!(reference(&p, &[1; 64]), Err("loop exhausted"));
        assert_eq!(reference(&p, &[0; 64]).unwrap(), [0; 64]);
        let expensive = Program {
            ops: vec![While {
                cond: 0,
                max: 64,
                body: vec![While {
                    cond: 0,
                    max: 64,
                    body: vec![Imm { dst: 0, value: 0 }],
                }],
            }],
            output: 0,
        };
        assert!(expensive.validate().is_err());
    }
}
