/// docs/shaders/vector-compare.md section 6: code skipped by `s_cbranch_vccz`
/// on a lane-derived VCC_LO may hold only integer vector ALU instructions
/// whose destinations and sources are ready at the branch. Checked on the
/// code itself, whether or not the branch is taken.
/// The normal SGPR an operation writes, apart from a scalar load.
fn scalar_destination(op: Op) -> Option<usize> {
    match op {
        Op::ScalarMove(dst, _)
        | Op::ScalarUnary(_, dst, _)
        | Op::Scalar(_, dst, ..)
        | Op::CompareVop3 { dst, .. }
        | Op::ReadFirstLane(dst, _) => Some(usize::from(dst)),
        Op::ScalarImmediate(kind, dst, _) if !matches!(kind, ScalarImmediate::Compare(_)) => {
            Some(usize::from(dst))
        }
        _ => None,
    }
}

/// The normal SGPRs a scalar operation reads, as far as their origin matters.
fn scalar_sources(op: Op) -> impl Iterator<Item = usize> {
    let reg = |r| Some(Source::Register(r));
    let sources = match op {
        Op::ScalarMove(_, source) | Op::ScalarUnary(_, _, source) => {
            [Some(source), None, None, None]
        }
        Op::Scalar(_, _, left, right)
        | Op::CompareEqual(left, right)
        | Op::ScalarCompare(_, left, right) => [Some(left), Some(right), None, None],
        Op::ScalarCompare64 { src0, src1, .. } => {
            [reg(src0), reg(src0 + 1), reg(src1), reg(src1 + 1)]
        }
        Op::ScalarBitTest {
            wide, src0, src1, ..
        } => [
            reg(src0),
            wide.then_some(Source::Register(src0 + 1)),
            reg(src1),
            None,
        ],
        Op::ScalarImmediate(kind, register, _) if kind != ScalarImmediate::Move => {
            [reg(register), None, None, None]
        }
        Op::ReadFirstLane(_, CompareSource::Scalar(src)) => [reg(src), None, None, None],
        _ => [None, None, None, None],
    };
    sources
        .into_iter()
        .flatten()
        .filter_map(|source| match source {
            Source::Register(register) => Some(usize::from(register)),
            Source::Immediate(_) => None,
        })
}

#[allow(clippy::too_many_arguments)]
fn check_runtime_region(
    following: &[DecodedInstruction],
    end: usize,
    registers: &[[Option<u32>; 256]],
    scalars: &[Option<u32>; 128],
    exec: u32,
    load_pending: bool,
    allow_else: bool,
    branch: usize,
) -> Result<(), ReferenceError> {
    if load_pending {
        return Err(error(branch, "runtime branch with an outstanding load"));
    }
    // An `s_branch` that ends the skipped part makes the code up to its target
    // an `else` part, under the same rules.
    let mut end = end;
    let mut has_else = false;
    let ready = |register: u8| {
        registers
            .iter()
            .all(|lane| lane[usize::from(register)].is_some())
    };
    for instruction in following {
        let offset = instruction.offset;
        if offset >= end {
            break;
        }
        if let Op::Branch {
            target,
            condition: BranchCondition::Always,
        } = instruction.op
            && allow_else
            && !has_else
            && offset + instruction.byte_len == end
        {
            if target < end {
                return Err(error(offset, "runtime else requires a forward target"));
            }
            (end, has_else) = (target, true);
            continue;
        }
        let (dst, vector_sources, scalar_source) = match instruction.op {
            Op::Move(dst, Source::Register(src)) => (dst, vec![src], None),
            Op::Move(dst, Source::Immediate(_)) => (dst, vec![], None),
            Op::MoveScalar(dst, src) => (dst, vec![], Some(src)),
            Op::Add(dst, lhs, rhs) => (dst, vec![lhs, rhs], None),
            Op::Vector(_, dst, lhs, rhs) => (dst, vec![lhs, rhs], None),
            _ => {
                return Err(error(
                    offset,
                    "runtime branch skips a non-integer-vector instruction",
                ));
            }
        };
        if dst == 0 || !ready(dst) {
            return Err(error(
                offset,
                "runtime branch skips a write to an uninitialized VGPR",
            ));
        }
        if exec == 0 {
            continue;
        }
        if vector_sources.into_iter().any(|register| !ready(register)) {
            return Err(error(offset, "runtime branch skips an unready VGPR read"));
        }
        if let Some(register) = scalar_source
            && scalars[usize::from(register)].is_none()
        {
            return Err(error(offset, "runtime branch skips an unknown SGPR read"));
        }
    }
    Ok(())
}
