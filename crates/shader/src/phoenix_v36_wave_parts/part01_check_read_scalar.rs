/// Every emitted program must be a contiguous instruction list that ends in
/// `s_endpgm`, and every branch target must name a real instruction.
fn check_nodes(nodes: &[DecodedInstruction]) -> Result<(), String> {
    if nodes.is_empty() || nodes.len() > 4096 || nodes[0].offset != 0 {
        return Err("invalid instruction list".into());
    }
    for pair in nodes.windows(2) {
        if pair[0].byte_len == 0
            || pair[0].offset.checked_add(usize::from(pair[0].byte_len)) != Some(pair[1].offset)
        {
            return Err("noncontiguous instruction list".into());
        }
    }
    if nodes.last().is_some_and(|d| d.byte_len == 0) {
        return Err("zero instruction length".into());
    }
    if !matches!(nodes.last().unwrap().instruction, Instruction::EndProgram) {
        return Err("no final end program".into());
    }
    for node in nodes {
        if let Some(target) = branch_target(&node.instruction) {
            index_of(nodes, target)?;
        }
    }
    Ok(())
}

fn branch_target(instruction: &Instruction) -> Option<usize> {
    match instruction {
        Instruction::Branch { target }
        | Instruction::BranchSccZero { target }
        | Instruction::BranchSccNonzero { target }
        | Instruction::BranchExecZero { target }
        | Instruction::BranchExecNonzero { target }
        | Instruction::BranchVccZero { target }
        | Instruction::BranchVccNonzero { target } => Some(*target),
        _ => None,
    }
}

fn index_of(nodes: &[DecodedInstruction], offset: usize) -> Result<usize, String> {
    nodes
        .binary_search_by_key(&offset, |d| d.offset)
        .map_err(|_| format!("branch not on instruction boundary: {offset}"))
}

fn vread(r: u8) -> String {
    format!("rdv(v,vvalid,{r}u,fault)")
}

fn sread(r: u8) -> Result<String, String> {
    if !matches!(r, 0..=107 | 124 | 126 | 127) {
        return Err(format!("unsupported SGPR {r}"));
    }
    Ok(format!("rds(s,svalid,pending,{r}u,fault)"))
}

fn read_source(source: VectorSource) -> Result<String, String> {
    match source {
        VectorSource::Register(r) => Ok(vread(r)),
        VectorSource::Immediate(x) => Ok(format!("0x{x:08x}u")),
        VectorSource::Scalar(r) => sread(r),
        VectorSource::Dpp(_) => Err("DPP source must be lowered with its lane contract".into()),
    }
}

fn read_scalar(source: ScalarSource) -> Result<String, String> {
    match source {
        ScalarSource::Register(r) => sread(r),
        ScalarSource::Immediate(x) => Ok(format!("0x{x:08x}u")),
    }
}

fn emit_vwrite(out: &mut String, dst: u8, expression: &str) {
    writeln!(
        out,
        "if(active) {{ uint value={expression}; v[{dst}]=value; vvalid[{dst}]=true; }}"
    )
    .unwrap();
}

fn emit_swrite(out: &mut String, dst: u8, expression: &str) -> Result<(), String> {
    if !matches!(dst, 0..=107 | 124..=127) {
        return Err("unsupported scalar destination".into());
    }
    writeln!(
        out,
        "if(pending[{dst}]) fault=true; s[{dst}]={expression}; svalid[{dst}]=true;"
    )
    .unwrap();
    Ok(())
}

/// Full-wave ballot. Every physical lane reaches this point because the scalar
/// PC is uniform; lanes outside the dispatch are counted as false.
fn emit_ballot(out: &mut String, condition: &str, destination: Ballot) {
    writeln!(
        out,
        "scratch[lane]=({condition})?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); uint lo=0u,hi=0u; for(uint j=0u;j<32u;j++) {{ lo|=scratch[j]<<j; hi|=scratch[j+32u]<<j; }} threadgroup_barrier(mem_flags::mem_threadgroup);"
    )
    .unwrap();
    match destination {
        Ballot::Vcc => out.push_str(
            "s[106]=lo; s[107]=hi; svalid[106]=true; svalid[107]=true;\n",
        ),
        Ballot::Exec => out.push_str("s[126]=lo; s[127]=hi;\n"),
    }
}

#[derive(Clone, Copy)]
enum Ballot {
    Vcc,
    Exec,
}

// ---------------------------------------------------------------------------
// Scalar lowering
// ---------------------------------------------------------------------------

pub(crate) fn scalar_unary_value(op: ScalarUnaryOp, src: &str) -> (String, Option<String>) {
    use ScalarUnaryOp::*;
    match op {
        MovB32 => (src.to_owned(), None),
        NotB32 => {
            let value = format!("~({src})");
            (value.clone(), Some(format!("({value})!=0u")))
        }
        BrevB32 => ("xenora_brev(".to_owned() + src + ")", None),
        Bcnt0I32B32 => {
            let value = format!("popcount(~({src}))");
            (value.clone(), Some(format!("{value}!=0u")))
        }
        Bcnt1I32B32 => {
            let value = format!("popcount({src})");
            (value.clone(), Some(format!("{value}!=0u")))
        }
        Ff0I32B32 => (
            format!("((~({src}))==0u?0xffffffffu:ctz(~({src})))"),
            None,
        ),
        Ff1I32B32 => (format!("({src}==0u?0xffffffffu:ctz({src}))"), None),
        FlbitI32B32 => (format!("({src}==0u?0xffffffffu:clz({src}))"), None),
        FlbitI32 => (
            format!("(({src}==0u||{src}==0xffffffffu)?0xffffffffu:clz(({src})^(0u-(({src})>>31u))))"),
            None,
        ),
        SextI32I8 => (format!("uint(int(as_type<char>(uchar({src}))))"), None),
        SextI32I16 => (format!("uint(int(as_type<short>(ushort({src}))))"), None),
        AbsI32 => {
            let value = format!("(as_type<int>({src})<0?(0u-({src})):({src}))");
            (value.clone(), Some(format!("{value}!=0u")))
        }
        AndSaveExecB32 | OrSaveExecB32 | XorSaveExecB32 | Andn2SaveExecB32
        | Orn2SaveExecB32 | NandSaveExecB32 | NorSaveExecB32 | XnorSaveExecB32
        | Andn1SaveExecB32 | Orn1SaveExecB32 | Andn1WrexecB32 | Andn2WrexecB32 => {
            unreachable!("saveexec forms are emitted by saveexec_value")
        }
    }
}

fn saveexec_value(op: ScalarUnaryOp, src: &str) -> (String, bool) {
    use ScalarUnaryOp::*;
    match op {
        AndSaveExecB32 => (format!("s[126]&({src})"), false),
        OrSaveExecB32 => (format!("s[126]|({src})"), false),
        XorSaveExecB32 => (format!("s[126]^({src})"), false),
        Andn2SaveExecB32 => (format!("s[126]&~({src})"), false),
        Orn2SaveExecB32 => (format!("s[126]|~({src})"), false),
        NandSaveExecB32 => (format!("~(s[126]&({src}))"), false),
        NorSaveExecB32 => (format!("~(s[126]|({src}))"), false),
        XnorSaveExecB32 => (format!("~(s[126]^({src}))"), false),
        Andn1SaveExecB32 => (format!("({src})&~s[126]"), false),
        Orn1SaveExecB32 => (format!("({src})|~s[126]"), false),
        Andn1WrexecB32 => (format!("({src})&~s[126]"), true),
        Andn2WrexecB32 => (format!("s[126]&~({src})"), true),
        _ => unreachable!(),
    }
}

pub(crate) fn scalar_alu_value(op: ScalarAluOp, a: &str, b: &str) -> (String, Option<String>) {
    use ScalarAluOp::*;
    let nonzero = |value: &str| Some(format!("{value}!=0u"));
    match op {
        AddU32 => {
            let value = format!("({a}+{b})");
            (value, Some(format!("ulong({a})+ulong({b})>0xfffffffful")))
        }
        SubU32 => {
            let value = format!("({a}-{b})");
            (value, Some(format!("{a}<{b}")))
        }
        AddI32 => {
            let value = format!("({a}+{b})");
            (value, Some(format!("(((~({a})^{b})&(({a})^({a}+{b})))>>31u)!=0u")))
        }
        SubI32 => {
            let value = format!("({a}-{b})");
            (value, Some(format!("(((({a})^{b})&(({a})^({a}-{b})))>>31u)!=0u")))
        }
        AddcU32 => {
            let value = format!("({a}+{b}+(scc?1u:0u))");
            (
                value,
                Some(format!(
                    "ulong({a})+ulong({b})+(scc?1ul:0ul)>0xfffffffful"
                )),
            )
        }
        SubbU32 => {
            let value = format!("({a}-{b}-(scc?1u:0u))");
            (
                value,
                Some(format!(
                    "ulong({a})<ulong({b})+(scc?1ul:0ul)"
                )),
            )
        }
        AndB32 => {
            let value = format!("({a}&{b})");
            (value.clone(), nonzero(&value))
        }
        OrB32 => {
            let value = format!("({a}|{b})");
            (value.clone(), nonzero(&value))
        }
        XorB32 => {
            let value = format!("({a}^{b})");
            (value.clone(), nonzero(&value))
        }
        Andn2B32 => {
            let value = format!("({a}&~{b})");
            (value.clone(), nonzero(&value))
        }
        Orn2B32 => {
            let value = format!("({a}|~{b})");
            (value.clone(), nonzero(&value))
        }
        NandB32 => {
            let value = format!("~({a}&{b})");
            (value.clone(), nonzero(&value))
        }
        NorB32 => {
            let value = format!("~({a}|{b})");
            (value.clone(), nonzero(&value))
        }
        XnorB32 => {
            let value = format!("~({a}^{b})");
            (value.clone(), nonzero(&value))
        }
        LshlB32 => {
            let value = format!("({a}<<({b}&31u))");
            (value.clone(), nonzero(&value))
        }
        LshrB32 => {
            let value = format!("({a}>>({b}&31u))");
            (value.clone(), nonzero(&value))
        }
        AshrI32 => {
            let value = format!("as_type<uint>(as_type<int>({a})>>({b}&31u))");
            (value.clone(), nonzero(&value))
        }
        MinI32 => {
            let value = format!("as_type<uint>(min(as_type<int>({a}),as_type<int>({b})))");
            (value.clone(), nonzero(&value))
        }
        MinU32 => {
            let value = format!("min({a},{b})");
            (value.clone(), nonzero(&value))
        }
        MaxI32 => {
            let value = format!("as_type<uint>(max(as_type<int>({a}),as_type<int>({b})))");
            (value.clone(), nonzero(&value))
        }
        MaxU32 => {
            let value = format!("max({a},{b})");
            (value.clone(), nonzero(&value))
        }
        CselectB32 => (format!("(scc?{a}:{b})"), None),
        BfmB32 => (
            format!("(((1u<<(({a})&31u))-1u)<<(({b})&31u))"),
            None,
        ),
        MulI32 => (format!("({a}*{b})"), None),
        BfeU32 => {
            let value = format!("xenora_bfe_u32({a},{b})");
            (value.clone(), nonzero(&value))
        }
        BfeI32 => {
            let value = format!("xenora_bfe_i32({a},{b})");
            (value.clone(), nonzero(&value))
        }
        AbsdiffI32 => {
            let value = format!("as_type<uint>(abs(as_type<int>({a})-as_type<int>({b})))");
            (value.clone(), nonzero(&value))
        }
        Lshl1AddU32 => {
            let value = format!("(({a}<<1u)+{b})");
            (value, Some(format!("(ulong({a})<<1ul)+ulong({b})>0xfffffffful")))
        }
        Lshl2AddU32 => {
            let value = format!("(({a}<<2u)+{b})");
            (value, Some(format!("(ulong({a})<<2ul)+ulong({b})>0xfffffffful")))
        }
        Lshl3AddU32 => {
            let value = format!("(({a}<<3u)+{b})");
            (value, Some(format!("(ulong({a})<<3ul)+ulong({b})>0xfffffffful")))
        }
        Lshl4AddU32 => {
            let value = format!("(({a}<<4u)+{b})");
            (value, Some(format!("(ulong({a})<<4ul)+ulong({b})>0xfffffffful")))
        }
        MulHiU32 => (format!("uint((ulong({a})*ulong({b}))>>32ul)"), None),
        MulHiI32 => (
            format!("uint((long(as_type<int>({a}))*long(as_type<int>({b})))>>32)"),
            None,
        ),
    }
}

pub(crate) fn scalar_compare(op: ScalarCompareOp, a: &str, b: &str) -> Result<String, String> {
    use ScalarCompareOp::*;
    Ok(match op {
        CmpEqI32 | CmpEqU32 => format!("{a}=={b}"),
        CmpLgI32 | CmpLgU32 => format!("{a}!={b}"),
        CmpGtI32 => format!("as_type<int>({a})>as_type<int>({b})"),
        CmpGeI32 => format!("as_type<int>({a})>=as_type<int>({b})"),
        CmpLtI32 => format!("as_type<int>({a})<as_type<int>({b})"),
        CmpLeI32 => format!("as_type<int>({a})<=as_type<int>({b})"),
        CmpGtU32 => format!("{a}>{b}"),
        CmpGeU32 => format!("{a}>={b}"),
        CmpLtU32 => format!("{a}<{b}"),
        CmpLeU32 => format!("{a}<={b}"),
        CmpEqU64 => format!("ulong({a})==ulong({b})"),
        CmpLgU64 => format!("ulong({a})!=ulong({b})"),
    })
}
