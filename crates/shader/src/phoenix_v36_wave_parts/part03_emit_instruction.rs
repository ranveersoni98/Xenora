// ---------------------------------------------------------------------------
// Instruction emission
// ---------------------------------------------------------------------------

fn emit_instruction(
    out: &mut String,
    nodes: &[DecodedInstruction],
    i: usize,
    abi: &Abi,
    runtime: Option<&RuntimeWaveAbi>,
    fragment: Option<(&FragmentWaveAbi, u8)>,
) -> Result<(), String> {
    use Instruction::*;
    let d = nodes[i];
    let next = i + 1;
    writeln!(out, "case {i}u: {{").unwrap();
    match d.instruction {
        ScalarNop { .. } | VectorNop | InstructionPrefetch { .. } => {}
        EndProgram => out.push_str("finished=true;\n"),
        Branch { target } => {
            writeln!(out, "pc={}u; break; }}", index_of(nodes, target)?).unwrap();
            return Ok(());
        }
        BranchExecZero { target } | BranchExecNonzero { target } => {
            let op = if matches!(d.instruction, BranchExecZero { .. }) {
                "=="
            } else {
                "!="
            };
            writeln!(
                out,
                "pc=(((s[126]|s[127]){op}0u)?{}u:{next}u); break; }}",
                index_of(nodes, target)?
            )
            .unwrap();
            return Ok(());
        }
        BranchVccZero { target } | BranchVccNonzero { target } => {
            let op = if matches!(d.instruction, BranchVccZero { .. }) { "==" } else { "!=" };
            writeln!(
                out,
                "if(!svalid[106]||!svalid[107]) fault=true; pc=(((s[106]|s[107]){op}0u)?{}u:{next}u); break; }}",
                index_of(nodes, target)?
            )
            .unwrap();
            return Ok(());
        }
        BranchSccZero { target } | BranchSccNonzero { target } => {
            let condition = if matches!(d.instruction, BranchSccZero { .. }) {
                "!scc"
            } else {
                "scc"
            };
            writeln!(
                out,
                "if(!scc_known) fault=true; pc=({condition}?{}u:{next}u); break; }}",
                index_of(nodes, target)?
            )
            .unwrap();
            return Ok(());
        }
        MoveB32 { dst, src } => match src {
            VectorSource::Dpp(source) => {
                let old = format!("v[{dst}]");
                let expression = emit_dpp_read(out, &source, &old, i)?;
                writeln!(
                    out,
                    "if(active && !dpp_suppress_{i}) {{ uint value={expression}; v[{dst}]=value; vvalid[{dst}]=true; }}"
                )
                .unwrap();
            }
            other => emit_vwrite(out, dst, &read_source(other)?),
        },
        VectorUnary { op, dst, src } => match src {
            VectorSource::Dpp(source) => {
                let old = format!("v[{dst}]");
                let expression = emit_dpp_read(out, &source, &old, i)?;
                let lowered = crate::unary_expression(op.lowering(), &format!("({expression})"));
                writeln!(
                    out,
                    "if(active && !dpp_suppress_{i}) {{ uint value={lowered}; v[{dst}]=value; vvalid[{dst}]=true; }}"
                )
                .unwrap();
            }
            other => {
                let source = read_source(other)?;
                let value = crate::unary_expression(op.lowering(), &format!("({source})"));
                emit_vwrite(out, dst, &value);
            }
        },
        VectorUnaryVop3 { op, dst, src } => {
            let source = vread(src);
            let value = crate::unary_expression(op.base().lowering(), &format!("({source})"));
            emit_vwrite(out, dst, &value);
        }
        VectorSwap { dst, src, .. } => {
            writeln!(
                out,
                "if(active) {{ uint a={}; uint b={}; v[{dst}]=b; v[{src}]=a; vvalid[{dst}]=true; vvalid[{src}]=true; }}",
                vread(dst),
                vread(src)
            )
            .unwrap();
        }
        VectorAlu { op, dst, src0, src1 } => match src0 {
            VectorSource::Dpp(source) => {
                let old = format!("v[{dst}]");
                let a = emit_dpp_read(out, &source, &old, i)?;
                let b = vread(src1);
                writeln!(
                    out,
                    "if(active && !dpp_suppress_{i}) {{ uint a={a}; uint b={b};"
                )
                .unwrap();
                let value = vector_alu_expression(op, "a", "b")?;
                writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
            }
            other => {
                let a = read_source(other)?;
                let b = vread(src1);
                writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
                let value = vector_alu_expression(op, "a", "b")?;
                writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
            }
        },
        VectorAluVop3 { op, dst, src0, src1 } => {
            let a = vread(src0);
            let b = vread(src1);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
            let value = vector_alu_expression(op.base(), "a", "b")?;
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorBinaryVop3 { op, dst, src0, src1 }
        | VectorBinaryMixedVop3 { op, dst, src0: VectorSource::Register(src0), src1: VectorSource::Register(src1) } => {
            let kind = match op {
                VectorBinaryVop3Op::MulLoU32 => VectorBinary::MulUnsigned,
                VectorBinaryVop3Op::MulHiU32 => VectorBinary::MulHiUnsigned,
                VectorBinaryVop3Op::MulHiI32 => VectorBinary::MulHiSigned,
            };
            let a = vread(src0);
            let b = vread(src1);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
            let value = binary(kind, "a", "b").map_err(str::to_owned)?;
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorBinaryMixedVop3 { src0, src1, .. } => {
            let a = read_source(src0)?;
            let b = read_source(src1)?;
            return Err(format!(
                "mixed VOP3 binary source form is not lowered in this ABI ({a}, {b})"
            ));
        }
        VectorIntegerTernaryVop3 { op, dst, src0, src1, src2 }
        | VectorIntegerMixedVop3 { op, dst, src0: VectorSource::Register(src0), src1: VectorSource::Register(src1), src2: VectorSource::Register(src2) } => {
            let kind = op.lowering();
            let a = vread(src0);
            let b = vread(src1);
            let c = vread(src2);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b}; uint c={c};").unwrap();
            let value = ternary(kind, "a", "b", "c").map_err(str::to_owned)?;
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorIntegerMixedVop3 { .. } => {
            return Err("mixed integer ternary source form is not lowered in this ABI".into());
        }
        VectorFloatAluVop3 { op, dst, src0, src1, abs, neg, omod, clamp } => {
            let a = apply_float_modifiers(&read_source(src0)?, abs & 1, neg & 1);
            let b = apply_float_modifiers(&read_source(src1)?, abs & 2, neg & 2);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
            let mut value = vector_alu_expression(op.base(), "a", "b")?;
            if omod != 0 {
                value = format!("({value} * {}f)", [0.0f32, 2.0, 4.0, 0.5][omod as usize]);
            }
            if clamp {
                value = format!("(isnan({value}) ? 0.0f : clamp({value}, 0.0f, 1.0f))");
            }
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorF16AluVop3 { op, dst, src0, src1 } => {
            let a = read_source(src0)?;
            let b = read_source(src1)?;
            writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
            let value = vector_alu_expression(op.base(), "a", "b")?;
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorF16TernaryVop3 { op, dst, src0, src1, src2 } => {
            let a = read_source(src0)?;
            let b = read_source(src1)?;
            let c = read_source(src2)?;
            writeln!(out, "if(active) {{ uint a={a}; uint b={b}; uint c={c};").unwrap();
            let value = ternary(op.lowering(), "a", "b", "c").map_err(str::to_owned)?;
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        // PHOENIX_V50_SHADER_RESOURCE_RECOVERY: honor active EXEC lanes.
        // PHOENIX_V51_MASK_RESOURCE: read both source halves before writing either.
        NativeMaskLogic{dst,src0,src1,op}=>{
            let pair=|r:u8|r%2==0&&matches!(r,0..=104|106|126);
            if !pair(dst)||!pair(src0)||!pair(src1){return Err("V53 invalid logic pair".into());}
            let (al,ah,bl,bh)=(sread(src0)?,sread(src0+1)?,sread(src1)?,sread(src1+1)?);
            // Snapshot all operands before any destination write (pairs may alias).
            writeln!(out,"uint logic_al={al},logic_ah={ah},logic_bl={bl},logic_bh={bh};").unwrap();
            let (lo,hi)=match op{
                0=>("logic_al & logic_bl","logic_ah & logic_bh"),
                1=>("logic_al | logic_bl","logic_ah | logic_bh"),
                2=>("logic_al ^ logic_bl","logic_ah ^ logic_bh"),
                3=>("logic_al & ~logic_bl","logic_ah & ~logic_bh"),
                _=>return Err("V53 invalid pair logic opcode".into()),
            };
            writeln!(out,"uint logic_lo={lo},logic_hi={hi}; scc=(logic_lo|logic_hi)!=0u; scc_known=true;").unwrap();
            emit_swrite(out,dst,"logic_lo")?;emit_swrite(out,dst+1,"logic_hi")?;
        }
        NativeMaskPair{dst,src,wqm}=>{
            let pair=|r:u8|r%2==0&&matches!(r,0..=104|106|126);
            if !pair(dst)||!pair(src){return Err("V51 invalid mask pair".into());}
            let lo=sread(src)?;let hi=sread(src+1)?;
            writeln!(out,"uint pair_lo={lo},pair_hi={hi};").unwrap();
            if wqm {
                out.push_str("pair_lo=((pair_lo|(pair_lo>>1u)|(pair_lo>>2u)|(pair_lo>>3u))&0x11111111u)*15u; pair_hi=((pair_hi|(pair_hi>>1u)|(pair_hi>>2u)|(pair_hi>>3u))&0x11111111u)*15u; scc=(pair_lo|pair_hi)!=0u; scc_known=true;\n");
            }
            // The existing wave loop faults if EXEC includes a lane absent
            // from the explicit packet; never fabricate helper-lane inputs.
            emit_swrite(out,dst,"pair_lo")?;emit_swrite(out,dst+1,"pair_hi")?;
        }
        NativeFloatTripleMixed{dst,sources,mode,abs,neg}=>{
            let a=apply_float_modifiers(&read_source(sources[0])?,abs&1,neg&1);
            let b=apply_float_modifiers(&read_source(sources[1])?,abs&2,neg&2);
            let c=apply_float_modifiers(&read_source(sources[2])?,abs&4,neg&4);
            let (a,b,c)=(format!("as_type<float>({a})"),format!("as_type<float>({b})"),format!("as_type<float>({c})"));
            let value=match mode{0=>format!("fmin(fmin({a},{b}),{c})"),1=>format!("fmax(fmax({a},{b}),{c})"),2=>format!("fmax(fmin({a},{b}),fmin(fmax({a},{b}),{c}))"),_=>return Err("V51 triple mode".into())};
            writeln!(out,"if(active) {{ v[{dst}]=as_type<uint>({value}); vvalid[{dst}]=true; }}").unwrap();
        }
        NativeFmaF32{dst,sources,abs,neg,omod,clamp}=>{
            let a=apply_float_modifiers(&read_source(sources[0])?,abs&1,neg&1);
            let b=apply_float_modifiers(&read_source(sources[1])?,abs&2,neg&2);
            let c=apply_float_modifiers(&read_source(sources[2])?,abs&4,neg&4);
            let mut e=format!("fma(as_type<float>({a}),as_type<float>({b}),as_type<float>({c}))");
            if omod!=0{e=format!("({e} * {}f)",[0.0f32,2.0,4.0,0.5][omod as usize]);}
            if clamp{e=format!("(isnan({e}) ? 0.0f : clamp({e}, 0.0f, 1.0f))");}
            writeln!(out,"if(active) {{ v[{dst}]=as_type<uint>({e}); vvalid[{dst}]=true; }}").unwrap();
        }
        VectorTernaryVop3 { op, dst, src0, src1, src2, abs, neg } => {
            let a = apply_float_modifiers(&read_source(src0)?, abs & 1, neg & 1);
            let b = apply_float_modifiers(&read_source(src1)?, abs & 2, neg & 2);
            let c = apply_float_modifiers(&read_source(src2)?, abs & 4, neg & 4);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b}; uint c={c};").unwrap();
            let kind = op.lowering();
            let value = if matches!(kind, VectorTernary::Med3F32) {
                "xenora_med3_f32(a,b,c)".to_owned()
            } else {
                ternary(kind, "a", "b", "c").map_err(str::to_owned)?
            };
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorPackedVop3 { op, dst, src0, src1, select } => {
            let packed = op.lowering();
            let a = vread(src0);
            let b = vread(src1);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
            let value = crate::packed_expression(packed, "a", "b", select);
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorPackedMadVop3 { op, dst, src0, src1, src2, select } => {
            let packed = op.lowering();
            let a = vread(src0);
            let b = vread(src1);
            let c = vread(src2);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b}; uint c={c};").unwrap();
            let value = crate::packed_mad_expression(packed, "a", "b", "c", select);
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorPackedDotVop3 { op, dst, src0, src1, src2 } => {
            let packed = op.lowering();
            let helper = crate::dot_helper_name(packed);
            let a = vread(src0);
            let b = vread(src1);
            let c = vread(src2);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b}; uint c={c};").unwrap();
            writeln!(out, "v[{dst}]=xenora_{helper}(a,b,c); vvalid[{dst}]=true; }}").unwrap();
        }
        VectorPackedFloatVop3 { op, dst, src0, src1, low_neg, high_neg, select } => {
            let packed = op.lowering();
            let a = apply_packed_neg(&vread(src0), low_neg & 1, high_neg & 1);
            let b = apply_packed_neg(&vread(src1), low_neg & 2, high_neg & 2);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b};").unwrap();
            let value = crate::packed_expression(packed, "a", "b", select);
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorPackedFloatTernaryVop3 { op, dst, src0, src1, src2, low_neg, high_neg, select } => {
            let packed = op.lowering();
            let a = apply_packed_neg(&vread(src0), low_neg & 1, high_neg & 1);
            let b = apply_packed_neg(&vread(src1), low_neg & 2, high_neg & 2);
            let c = apply_packed_neg(&vread(src2), low_neg & 4, high_neg & 4);
            writeln!(out, "if(active) {{ uint a={a}; uint b={b}; uint c={c};").unwrap();
            let value = crate::packed_mad_expression(packed, "a", "b", "c", select);
            writeln!(out, "v[{dst}]={value}; vvalid[{dst}]=true; }}").unwrap();
        }
        VectorCompare { op, src0, src1 } => {
            if is_64_bit_compare(op) {
                let a = read_pair_source(src0)?;
                let b = (vread(src1), vread(src1 + 1));
                let pass = compare_64(op, (&a.0, &a.1), (&b.0, &b.1))?;
                writeln!(
                    out,
                    "bool pass=false; if(active) {{ pass={pass}; }}"
                )
                .unwrap();
            } else {
                let a = read_source(src0)?;
                let b = vread(src1);
                let pass = phoenix_v32_compare(op, &a, &b).map_err(str::to_owned)?;
                writeln!(
                    out,
                    "bool pass=false; if(active) {{ uint a={a}; uint b={b}; pass={pass}; }}"
                )
                .unwrap();
            }
            emit_ballot(out, "active && pass", Ballot::Vcc);
        }
        VectorCompareVop3 { .. } | VectorCompareVop3Pair { .. } => {
            return Err(
                "VOP3 compare mask destinations are Wave32-only and are not lowered in this Wave64 ABI"
                    .into(),
            );
        }
        NativeCmpxEqU32Mixed{src0,src1}=>{
            let a=read_source(src0)?;let b=vread(src1);
            writeln!(out,"bool pass=false; if(active) {{ uint a={a}; uint b={b}; pass=(a==b); }}").unwrap();
            emit_ballot(out,"active && pass",Ballot::Exec);
        }
        NativeCmpxEqU32 { src } => {
            let a = vread(src);
            writeln!(out, "bool pass=false; if(active) pass=({a}==0u);").unwrap();
            emit_ballot(out, "active && pass", Ballot::Exec);
        }
        NativeCndmaskImmediate { dst, src0, src1 } => {
            let value = format!(
                "(((s[106u+(lane>>5u)]>>(lane&31u))&1u)!=0u?0x{src1:08x}u:0x{src0:08x}u)"
            );
            out.push_str("if(active && (!svalid[106]||!svalid[107])) fault=true;\n");
            emit_vwrite(out, dst, &value);
        }
        // PHOENIX_V70_READFIRSTLANE: V_READFIRSTLANE_B32 reads the value of
        // the lowest EXEC-active lane (FindFirst1fromLSB(exec), and lane 0
        // when EXEC is empty), not this thread's own lane or an
        // unconditional slot 0. Register sources go through the lane
        // scratch exchange: publish the active bits, find the lowest set
        // lane, then publish and read the value at that lane of the full
        // 64-lane wave (never a half-wave). Scalar/immediate sources are
        // uniform by construction and are written directly.
        NativeReadFirstLane { dst, src } => match src {
            VectorSource::Register(r) => {
                writeln!(
                    out,
                    "scratch[lane]=active?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); uint first=64u; for(uint i=0u;i<64u;i++) {{ if(scratch[i]!=0u) {{ first=i; break; }} }} threadgroup_barrier(mem_flags::mem_threadgroup); scratch[lane]=v[{r}]; scratch_valid[lane]=vvalid[{r}]?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); first=(first==64u)?0u:first; if(scratch_valid[first]==0u) fault=true; uint value=scratch[first]; threadgroup_barrier(mem_flags::mem_threadgroup);"
                )
                .unwrap();
                emit_swrite(out, dst, "value")?;
            }
            _ => {
                let value = read_source(src)?;
                emit_swrite(out, dst, &value)?;
            }
        },
        NativeReadLane { dst, src, lane: from } => {
            if from >= 64 {
                return Err("readlane source lane out of range".into());
            }
            writeln!(
                out,
                "scratch[lane]=v[{src}]; scratch_valid[lane]=vvalid[{src}]?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); if(scratch_valid[{from}u]==0u) fault=true; uint value=scratch[{from}u]; threadgroup_barrier(mem_flags::mem_threadgroup);"
            )
            .unwrap();
            emit_swrite(out, dst, "value")?;
        }
        ScalarUnary { op, dst, src } => {
            if op.writes_exec() {
                if dst == 126 {
                    return Err("saveexec destination cannot be exec_lo".into());
                }
                let src = read_scalar(src)?;
                let (value, writes_value) = saveexec_value(op, &src);
                writeln!(
                    out,
                    "uint saved=s[126]; uint next={value}; s[126]=next; s[126]&=initial_lo; scc=(next!=0u); scc_known=true; svalid[126]=true;"
                )
                .unwrap();
                emit_swrite(out, dst, if writes_value { "next" } else { "saved" })?;
            } else {
                let src = read_scalar(src)?;
                let (value, scc) = scalar_unary_value(op, &src);
                emit_swrite(out, dst, &value)?;
                if let Some(scc) = scc {
                    writeln!(out, "scc={scc}; scc_known=true;").unwrap();
                }
            }
        }
        ScalarAlu { op, dst, src0, src1 } => {
            let a = read_scalar(src0)?;
            let b = read_scalar(src1)?;
            if op.reads_scc() {
                out.push_str("if(!scc_known) fault=true;\n");
            }
            writeln!(out, "uint a={a}; uint b={b};").unwrap();
            let (value, scc) = scalar_alu_value(op, "a", "b");
            emit_swrite(out, dst, &value)?;
            if let Some(scc) = scc {
                writeln!(out, "scc=({scc}); scc_known=true;").unwrap();
            }
        }
        ScalarCompare { op, src0, src1 } => {
            use ScalarCompareOp::*;
            if matches!(op, CmpEqU64 | CmpLgU64) {
                let a = read_pair_scalar(src0)?;
                let b = read_pair_scalar(src1)?;
                let test = scalar_compare_pair(op, (&a.0, &a.1), (&b.0, &b.1))?;
                writeln!(out, "scc=({test}); scc_known=true;").unwrap();
            } else {
                let a = read_scalar(src0)?;
                let b = read_scalar(src1)?;
                let test = scalar_compare(op, &a, &b)?;
                writeln!(out, "uint a={a}; uint b={b}; scc=({test}); scc_known=true;").unwrap();
            }
        }
        ScalarBitTest { op, src0, src1 } => {
            use ScalarBitTestOp::*;
            let bit = sread(src1)?;
            let value = match op {
                BitCmp0B32 | BitCmp1B32 => {
                    let word = sread(src0)?;
                    format!("((({word})>>(({bit})&31u))&1u)")
                }
                BitCmp0B64 | BitCmp1B64 => {
                    let lo = sread(src0)?;
                    let hi = sread(src0 + 1)?;
                    format!("((((ulong({hi})<<32ul)|ulong({lo}))>>(({bit})&63ul))&1ul)")
                }
            };
            let expect = if matches!(op, BitCmp1B32 | BitCmp1B64) {
                "1u"
            } else {
                "0u"
            };
            writeln!(out, "scc=({value})=={expect}; scc_known=true;").unwrap();
        }
        ScalarImmediate { op, dst, simm16 } => {
            let old = sread(dst)?;
            let (value, scc) = scalar_immediate_value(op, &old, simm16);
            if op == ScalarImmediateOp::CmovkI32 {
                out.push_str("if(!scc_known) fault=true;\n");
            }
            if let Some(value) = value {
                emit_swrite(out, dst, &value)?;
            }
            if let Some(scc) = scc {
                writeln!(out, "scc=({scc}); scc_known=true;").unwrap();
            }
        }
        ScalarImmediateCompare { op, src, simm16 } => {
            let value = sread(src)?;
            let test = scalar_immediate_compare(op, &value, simm16);
            writeln!(out, "uint a={value}; scc=({test}); scc_known=true;").unwrap();
        }
        ScalarBufferLoad {dst,resource,offset,soffset,dwords} => {
            let layout=runtime.ok_or("raw scalar load requires runtime ABI")?;
            if soffset.is_some() || offset%4!=0 || !matches!(dwords,1|2|4|8|16){return Err("V37.5 raw scalar load shape".into());}
            runtime_raw_load(out,layout,resource,dst,dwords,&format!("{offset}u"),true)?;
        }
        NativeBufferLoad3 {dst,address,resource} => {
            runtime_raw_load(out,runtime.ok_or("raw vector load requires runtime ABI")?,resource,dst,3,&vread(address),false)?;
        }
        NativeBufferLoad4Offset {dst,address,resource} => {
            runtime_raw_load(out,runtime.ok_or("raw vector load requires runtime ABI")?,resource,dst,4,&vread(address),false)?;
        }
        ScalarPointerLoad { dst, base, offset, dwords } => {
            if base % 2 != 0
                || base > 104
                || usize::from(dst) + usize::from(dwords) > 106
                || !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                || offset % 4 != 0
            {
                return Err("invalid scalar load".into());
            }
            if abi.regions.is_empty() {
                return Err("scalar pointer has no immutable resource regions".into());
            }
            writeln!(
                out,
                "uint ptr_hi={}; uint ptr_lo={}; ulong address=(ulong(ptr_hi)<<32u)|ulong(ptr_lo); if(address>0xfffffffffffffffful-{offset}ul) fault=true; else {{ address+={offset}ul;",
                sread(base + 1)?,
                sread(base)?
            )
            .unwrap();
            let bytes = u32::from(dwords) * 4;
            writeln!(
                out,
                "if((address&3ul)!=0ul || address>0xfffffffffffffffful-{bytes}ul) fault=true; else {{ bool found=false;"
            )
            .unwrap();
            for (j, r) in abi.regions.iter().enumerate() {
                let end = r.address + r.words.len() as u64 * 4;
                writeln!(
                    out,
                    "if(address>={}ul && address+{bytes}ul<={end}ul) {{ found=true; uint word=uint((address-{}ul)/4ul);",
                    r.address, r.address
                )
                .unwrap();
                for k in 0..dwords {
                    let reg = dst + k;
                    writeln!(
                        out,
                        "if(pending[{reg}]) fault=true; s[{reg}]=region{j}[word+{k}u]; svalid[{reg}]=false; pending[{reg}]=true;"
                    )
                    .unwrap();
                }
                out.push_str("}\n");
            }
            out.push_str("if(!found) fault=true; }}\n");
        }
        NativeScalarPointerLoadReg { dst, base, offset, soffset, dwords } => {
            if base % 2 != 0
                || base > 104
                || usize::from(dst) + usize::from(dwords) > 106
                || !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                || offset % 4 != 0
            {
                return Err("invalid scalar load".into());
            }
            if soffset>105 {return Err("V55 invalid SMEM offset register".into());}
            if abi.regions.is_empty() {
                return Err("scalar pointer has no immutable resource regions".into());
            }
            writeln!(
                out,
                "uint ptr_hi={}; uint ptr_lo={}; ulong delta=ulong({})+{offset}ul; ulong address=(ulong(ptr_hi)<<32u)|ulong(ptr_lo); if(address>0xfffffffffffffffful-delta) fault=true; else {{ address+=delta;",
                sread(base + 1)?,
                sread(base)?,
                sread(soffset)?
            )
            .unwrap();
            let bytes = u32::from(dwords) * 4;
            writeln!(
                out,
                "if((address&3ul)!=0ul || address>0xfffffffffffffffful-{bytes}ul) fault=true; else {{ bool found=false;"
            )
            .unwrap();
            for (j, r) in abi.regions.iter().enumerate() {
                let end = r.address + r.words.len() as u64 * 4;
                writeln!(
                    out,
                    "if(address>={}ul && address+{bytes}ul<={end}ul) {{ found=true; uint word=uint((address-{}ul)/4ul);",
                    r.address, r.address
                )
                .unwrap();
                for k in 0..dwords {
                    let reg = dst + k;
                    writeln!(
                        out,
                        "if(pending[{reg}]) fault=true; s[{reg}]=region{j}[word+{k}u]; svalid[{reg}]=false; pending[{reg}]=true;"
                    )
                    .unwrap();
                }
                out.push_str("}\n");
            }
            out.push_str("if(!found) fault=true; }}\n");
        }
        WaitScalarLoad | NativeWaitCounts { lgkm: 0, .. } => {
            out.push_str(
                "for(uint j=0u;j<106u;j++) if(pending[j]) {pending[j]=false;svalid[j]=true;}\n",
            );
        }
        WaitLoad | WaitStore | NativeWaitCounts { .. } => {}
        InterpolateMove {dst,parameter,attribute,component} => {
            let (f,_)=fragment.ok_or("interpolation requires explicit fragment ABI")?;
            if parameter!=2{return Err("V37.6 unsupported interpolation selector".into());}
            let i=f.interpolants.iter().position(|&x|x==(attribute,component)).ok_or("V37.6 missing interpolant")?;
            emit_vwrite(out,dst,&format!("input[{}u+gid*{}u+{i}u]",f.runtime.packet_words()?,f.interpolants.len()));
        }
        NativeCompressedExport {target,sources,done,valid_mask:true} if fragment.is_some() => {
            let slot = begin_color_export(out, fragment, target, done)?;
            writeln!(out,"uint p0={}; uint p1={}; colors[{slot}]=as_type<uint4>(float4(float(as_type<half>(ushort(p0&65535u))),float(as_type<half>(ushort(p0>>16u))),float(as_type<half>(ushort(p1&65535u))),float(as_type<half>(ushort(p1>>16u))))); }}",vread(sources[0]),vread(sources[1])).unwrap();
        }
        Export { target, sources } => match (target, abi.output) {
            (ExportTarget::RenderTarget{index,done},Output::Position) if fragment.is_some()=>{
                let slot = begin_color_export(out, fragment, index, done)?;
                for (k,r) in sources.into_iter().enumerate(){writeln!(out,"colors[{slot}][{k}]={};",vread(r)).unwrap();}
                out.push_str("}\n");
            }

            (ExportTarget::Position0, Output::Position) if fragment.is_none() => {
                out.push_str("if(active) { if(exported) fault=true;\n");
                for (k, r) in sources.into_iter().enumerate() {
                    writeln!(out, "position[{k}]={};", vread(r)).unwrap();
                }
                out.push_str("exported=true; }\n");
            }
            (ExportTarget::Position0, Output::Vertex { .. }) => {
                out.push_str("if(active) { if(exported) fault=true;\n");
                for (k, r) in sources.into_iter().enumerate() {
                    writeln!(out, "position[{k}]={};", vread(r)).unwrap();
                }
                out.push_str("exported=true; }\n");
            }
            (ExportTarget::Parameter(index), Output::Vertex { parameters })
                if index < parameters =>
            {
                out.push_str("if(active) {\n");
                for (k, r) in sources.into_iter().enumerate() {
                    writeln!(out, "parameter[{}u]={};", usize::from(index) * 4 + k, vread(r))
                        .unwrap();
                }
                writeln!(out, "exported_parameters|=1u<<{}u; }}", index).unwrap();
            }
            (target, _) => {
                return Err(format!("export target {target:?} is outside this output contract"));
            }
        },
        DataShareWrite { addr, data0, offset } => {
            let address = format!("(ulong({})+{offset}u)", vread(addr));
            emit_lds_store(out, &address, 4, &vread(data0))?;
        }
        DataShareWriteNarrow { addr, data0, offset, width } => {
            let bytes = match width {
                DataShareWriteWidth::Byte => 1,
                DataShareWriteWidth::Halfword => 2,
            };
            let address = format!("(ulong({})+{offset}u)", vread(addr));
            emit_lds_store(out, &address, bytes, &vread(data0))?;
        }
        DataShareWriteD16High { addr, data0, offset, width } => {
            let (bytes, shift) = match width {
                DataShareWriteWidth::Byte => (1, 16),
                DataShareWriteWidth::Halfword => (2, 16),
            };
            let address = format!("(ulong({})+{offset}u)", vread(addr));
            emit_lds_store(out, &address, bytes, &format!("({}>>{shift}u)", vread(data0)))?;
        }
        DataShareWriteWide { addr, data0, offset, width } => {
            let dwords = width.dwords();
            for k in 0..dwords {
                let address = format!("(ulong({})+{}u)", vread(addr), offset + u16::from(k) * 4);
                emit_lds_store_body(out, &address, 4, &vread(data0 + k))?;
            }
            emit_lds_seal(out);
        }
        DataShareRead { dst, addr, offset } => {
            let address = format!("(ulong({})+{offset}u)", vread(addr));
            emit_lds_load(out, dst, &address, 4, false)?;
        }
        DataShareReadNarrow { dst, addr, offset, width } => {
            let (bytes, sign) = match width {
                DataShareReadWidth::U8 => (1, false),
                DataShareReadWidth::I8 => (1, true),
                DataShareReadWidth::U16 => (2, false),
                DataShareReadWidth::I16 => (2, true),
            };
            let address = format!("(ulong({})+{offset}u)", vread(addr));
            emit_lds_load(out, dst, &address, bytes, sign)?;
        }
        DataShareReadD16 { dst, addr, offset, width, high } => {
            let (bytes, sign) = match width {
                DataShareD16ReadWidth::U8 => (1, false),
                DataShareD16ReadWidth::I8 => (1, true),
                DataShareD16ReadWidth::U16 => (2, false),
            };
            let address = format!("(ulong({})+{offset}u)", vread(addr));
            let shift = if high { 16 } else { 0 };
            writeln!(
                out,
                "if(active) {{ ulong ds_address={address}; uint value=0u; if((ds_address&{})!=0ul) fault=true; else if(ds_address<{LDS_BYTES}ul) {{ uint ds_first=uint(ds_address); for(uint b=0u;b<{bytes}u;b++) value|=uint(lds[ds_first+b])<<(b*8u); }}",
                if bytes == 1 { "0ul" } else { "1ul" }
            )
            .unwrap();
            if sign {
                match bytes {
                    1 => out.push_str(" value=uint(int(as_type<char>(uchar(value))));\n"),
                    _ => out.push_str(" value=uint(int(as_type<short>(ushort(value))));\n"),
                }
            }
            writeln!(
                out,
                " uint old={}; uint mask=0x{}u; v[{dst}]=(old&~mask)|((value<<{shift}u)&mask); vvalid[{dst}]=true; }}",
                vread(dst),
                if bytes == 1 { "0000ffff" } else { "ffff0000" }
            )
            .unwrap();
        }
        DataShareReadWide { dst, addr, offset, width } => {
            let dwords = width.dwords();
            for k in 0..dwords {
                let address = format!("(ulong({})+{}u)", vread(addr), offset + u16::from(k) * 4);
                emit_lds_load(out, dst + k, &address, 4, false)?;
            }
        }
        DataShareWrite2 { addr, data0, data1, offset0, offset1, stride } => {
            let first = format!("(ulong({})+{}u)", vread(addr), stride.byte_offset(offset0));
            emit_lds_store_body(out, &first, 4, &vread(data0))?;
            // Equal offsets perform only the first access (guide 12.13).
            // Both addresses share this lane's base, so address equality is
            // decided by the compile-time offsets alone; emitting the second
            // body unconditionally also keeps its threadgroup barriers out
            // of a per-lane branch.
            if stride.byte_offset(offset0) != stride.byte_offset(offset1) {
                let second =
                    format!("(ulong({})+{}u)", vread(addr), stride.byte_offset(offset1));
                emit_lds_store_body(out, &second, 4, &vread(data1))?;
            }
            emit_lds_seal(out);
        }
        DataShareRead2 { dst, addr, offset0, offset1, stride } => {
            let first = format!("(ulong({})+{}u)", vread(addr), stride.byte_offset(offset0));
            emit_lds_load(out, dst, &first, 4, false)?;
            let second = format!("(ulong({})+{}u)", vread(addr), stride.byte_offset(offset1));
            emit_lds_load(out, dst + 1, &second, 4, false)?;
        }
        DataShareWrite2Wide { addr, data0, data1, offset0, offset1, stride } => {
            let first = format!("(ulong({})+{}u)", vread(addr), stride.qword_byte_offset(offset0));
            emit_lds_store_body(out, &first, 4, &vread(data0))?;
            emit_lds_store_body(out, &format!("{first}+4ul"), 4, &vread(data0 + 1))?;
            // As in DataShareWrite2, the second address pair is decided by
            // the compile-time offsets alone (equal offsets: first access
            // only), which keeps the store barriers branch-free.
            if stride.qword_byte_offset(offset0) != stride.qword_byte_offset(offset1) {
                let second =
                    format!("(ulong({})+{}u)", vread(addr), stride.qword_byte_offset(offset1));
                emit_lds_store_body(out, &second, 4, &vread(data1))?;
                emit_lds_store_body(out, &format!("{second}+4ul"), 4, &vread(data1 + 1))?;
            }
            emit_lds_seal(out);
        }
        DataShareRead2Wide { dst, addr, offset0, offset1, stride } => {
            let first = format!("(ulong({})+{}u)", vread(addr), stride.qword_byte_offset(offset0));
            let second = format!("(ulong({})+{}u)", vread(addr), stride.qword_byte_offset(offset1));
            emit_lds_load(out, dst, &first, 4, false)?;
            emit_lds_load(out, dst + 1, &format!("{first}+4ul"), 4, false)?;
            emit_lds_load(out, dst + 2, &second, 4, false)?;
            emit_lds_load(out, dst + 3, &format!("{second}+4ul"), 4, false)?;
        }
        DataShareWriteAddTid { data0, offset } => {
            out.push_str("if(!svalid[124]) fault=true; uint m0=s[124];\n");
            let address = format!("(ulong(m0&0xffffu)+{offset}u+4ul*ulong(lane))");
            emit_lds_store(out, &address, 4, &vread(data0))?;
        }
        DataShareReadAddTid { dst, offset } => {
            out.push_str("if(!svalid[124]) fault=true; uint m0=s[124];\n");
            let address = format!("(ulong(m0&0xffffu)+{offset}u+4ul*ulong(lane))");
            emit_lds_load(out, dst, &address, 4, false)?;
        }
        DataShareSwizzle { dst, data, pattern } => {
            // Validate the pattern here so an unsupported mode is rejected at
            // compile time rather than in the shader.
            for lane in 0..64u32 {
                phoenix_v29_swizzle_lane(pattern, lane).map_err(|_| {
                    format!(
                        "wave64-exactness gate: ds_swizzle_b32 pattern {pattern:#06x} at offset {:#x}: rotate/bit-reverse swizzle modes are not lowered exactly by the two-half threadgroup path; dropped-with-reason",
                        d.offset
                    )
                })?;
            }
            let target = swizzle_expression(pattern)?;
            emit_cross_lane(out, dst, data, &target)?;
        }
        DataSharePermute { dst, addr, data0, offset, scatter } => {
            // The selector is a 5-bit index inside one 32-lane half, matching
            // the independent reference. The payload of the highest active
            // sender wins when two lanes select the same destination. An
            // active sender with an uninitialized data or address VGPR
            // faults (merged at the wave exit); an inactive sender
            // contributes zero and is never read.
            writeln!(
                out,
                "if(active&&!vvalid[{data0}]) fault=true; if(active&&!vvalid[{addr}]) fault=true; atomic_data[lane]=active?v[{data0}]:0u; atomic_address[lane]=(ulong(v[{addr}])+{offset}u); atomic_exec[lane]=active?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup);"
            )
            .unwrap();
            if scatter {
                out.push_str(
                    "if(lane==0u) { for(uint j=0u;j<64u;j++) { scratch[j]=0u; scratch_valid[j]=0u; } for(uint s=0u;s<64u;s++) if(atomic_exec[s]!=0u) { uint sel=uint((atomic_address[s]>>2ul)&31ul); uint half=s&32u; scratch[half|sel]=atomic_data[s]; scratch_valid[half|sel]=1u; } } threadgroup_barrier(mem_flags::mem_threadgroup);",
                );
            } else {
                out.push_str(
                    "if(lane==0u) { for(uint s=0u;s<64u;s++) if(atomic_exec[s]!=0u) { uint sel=uint((atomic_address[s]>>2ul)&31ul); uint half=s&32u; scratch[s]=atomic_data[half|sel]; scratch_valid[s]=1u; } } threadgroup_barrier(mem_flags::mem_threadgroup);",
                );
            }
            writeln!(
                out,
                "if(active) {{ v[{dst}]=scratch[lane]; vvalid[{dst}]=true; }} threadgroup_barrier(mem_flags::mem_threadgroup);"
            )
            .unwrap();
        }
        DataShareAtomicAdd { addr, data0, offset } => {
            emit_atomic(out, None, &vread(addr), &vread(data0), None, offset, "OLD+DATA")?;
        }
        DataShareAtomicAddReturn { dst, addr, data0, offset } => {
            emit_atomic(out, Some(dst), &vread(addr), &vread(data0), None, offset, "OLD+DATA")?;
        }
        DataShareAtomicAddF32 { dst, addr, data0, offset } => {
            emit_atomic(out, dst, &vread(addr), &vread(data0), None, offset,
                "as_type<uint>(as_type<float>(OLD)+as_type<float>(DATA))")?;
        }
        DataShareAtomicBitwise { op, dst, addr, data0, offset } => {
            let update = match op {
                DataShareBitwiseOp::And => "OLD&DATA",
                DataShareBitwiseOp::Or => "OLD|DATA",
                DataShareBitwiseOp::Xor => "OLD^DATA",
            };
            emit_atomic(out, dst, &vread(addr), &vread(data0), None, offset, update)?;
        }
        DataShareAtomicMinMax { op, dst, addr, data0, offset } => {
            let update = match op {
                DataShareMinMaxOp::MinI32 => "as_type<uint>(min(as_type<int>(OLD),as_type<int>(DATA)))",
                DataShareMinMaxOp::MaxI32 => "as_type<uint>(max(as_type<int>(OLD),as_type<int>(DATA)))",
                DataShareMinMaxOp::MinU32 => "min(OLD,DATA)",
                DataShareMinMaxOp::MaxU32 => "max(OLD,DATA)",
            };
            emit_atomic(out, dst, &vread(addr), &vread(data0), None, offset, update)?;
        }
        DataShareAtomicArithmetic { op, dst, addr, data0, offset } => {
            let update = match op {
                DataShareArithmeticOp::Sub => "OLD-DATA",
                DataShareArithmeticOp::Rsub => "DATA-OLD",
                DataShareArithmeticOp::Inc => "OLD>=DATA?0u:OLD+1u",
                DataShareArithmeticOp::Dec => "OLD==0u?DATA:OLD-1u",
            };
            emit_atomic(out, dst, &vread(addr), &vread(data0), None, offset, update)?;
        }
        DataShareAtomicExchange { op, dst, addr, data0, data1, offset } => {
            let second = match op {
                DataShareExchangeOp::Exchange => "0u".to_owned(),
                _ => {
                    let data1 = data1.ok_or("exchange atomic needs two data operands")?;
                    vread(data1)
                }
            };
            let update = match op {
                DataShareExchangeOp::MaskedOr => "(OLD&~DATA)|DATA2",
                DataShareExchangeOp::CompareStore => "(OLD==DATA)?DATA2:OLD",
                // The reference compares the two bit patterns as floats and
                // accepts either equal values or two signed zeros. A NaN on
                // either side never stores.
                DataShareExchangeOp::CompareStoreF32 => {
                    "((as_type<float>(OLD)==as_type<float>(OLD)) && (as_type<float>(DATA)==as_type<float>(DATA)) && ((OLD==DATA)||(((OLD|DATA)&0x7fffffffu)==0u)))?DATA2:OLD"
                }
                DataShareExchangeOp::Exchange => "DATA",
            };
            emit_atomic(out, dst, &vread(addr), &vread(data0), Some(&second), offset, update)?;
        }
        DataShareAtomicExchange2 { dst, addr, data0, data1, offset0, offset1, stride } => {
            emit_pair_atomic(out, dst, addr, data0, data1, offset0, offset1, stride)?;
        }
        Barrier => {
            out.push_str("threadgroup_barrier(mem_flags::mem_threadgroup);\n");
        }
        other => {
            return Err(format!(
                "unsupported decoded instruction at {:#x}: {other:?}",
                d.offset
            ));
        }
    }
    writeln!(out, "pc={next}u; break; }}").unwrap();
    Ok(())
}
