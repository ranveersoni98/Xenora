fn scalar_compare_pair(op: ScalarCompareOp, a: (&str, &str), b: (&str, &str)) -> Result<String, String> {
    use ScalarCompareOp::*;
    let (alo, ahi) = a;
    let (blo, bhi) = b;
    let al = format!("((ulong({ahi})<<32ul)|ulong({alo}))");
    let bl = format!("((ulong({bhi})<<32ul)|ulong({blo}))");
    Ok(match op {
        CmpEqU64 => format!("{al}=={bl}"),
        CmpLgU64 => format!("{al}!={bl}"),
        _ => return Err("scalar compare operation is not a 64-bit form".into()),
    })
}

fn scalar_immediate_value(
    op: ScalarImmediateOp,
    dst: &str,
    simm16: u16,
) -> (Option<String>, Option<String>) {
    use ScalarImmediateOp::*;
    let immediate = format!("0x{:08x}u", (simm16 as i16) as u32);
    match op {
        MovkI32 => (Some(immediate), None),
        CmovkI32 => (Some(format!("scc?{immediate}:({dst})")), None),
        AddkI32 => {
            let value = format!("({dst}+{immediate})");
            let scc = format!(
                "((((~({dst})^{immediate})&(({dst})^({value})))>>31u)!=0u)"
            );
            (Some(value), Some(scc))
        }
        MulkI32 => (Some(format!("({dst}*{immediate})")), None),
    }
}

fn scalar_immediate_compare(
    op: ScalarImmediateCompareOp,
    src: &str,
    simm16: u16,
) -> String {
    use ScalarImmediateCompareOp::*;
    let signed = format!("0x{:08x}u", (simm16 as i16) as u32);
    let unsigned = format!("0x{:08x}u", u32::from(simm16));
    match op {
        CmpkEqI32 => format!("{src}=={signed}"),
        CmpkLgI32 => format!("{src}!={signed}"),
        CmpkGtI32 => format!("as_type<int>({src})>as_type<int>({signed})"),
        CmpkGeI32 => format!("as_type<int>({src})>=as_type<int>({signed})"),
        CmpkLtI32 => format!("as_type<int>({src})<as_type<int>({signed})"),
        CmpkLeI32 => format!("as_type<int>({src})<=as_type<int>({signed})"),
        CmpkEqU32 => format!("{src}=={unsigned}"),
        CmpkLgU32 => format!("{src}!={unsigned}"),
        CmpkGtU32 => format!("{src}>{unsigned}"),
        CmpkGeU32 => format!("{src}>={unsigned}"),
        CmpkLtU32 => format!("{src}<{unsigned}"),
        CmpkLeU32 => format!("{src}<={unsigned}"),
    }
}

// ---------------------------------------------------------------------------
// Vector lowering
// ---------------------------------------------------------------------------

fn is_64_bit_compare(op: VectorCompareOp) -> bool {
    use VectorCompareOp::*;
    matches!(
        op,
        CmpLtI64
            | CmpEqI64
            | CmpLeI64
            | CmpGtI64
            | CmpNeI64
            | CmpGeI64
            | CmpLtU64
            | CmpEqU64
            | CmpLeU64
            | CmpGtU64
            | CmpNeU64
            | CmpGeU64
            | CmpFI64
            | CmpTI64
            | CmpFU64
            | CmpTU64
    )
}

fn compare_64(op: VectorCompareOp, a: (&str, &str), b: (&str, &str)) -> Result<String, String> {
    use VectorCompareOp::*;
    let al = format!("((ulong({})<<32ul)|ulong({}))", a.1, a.0);
    let bl = format!("((ulong({})<<32ul)|ulong({}))", b.1, b.0);
    let signed_a = format!("(long({al}))");
    let signed_b = format!("(long({bl}))");
    Ok(match op {
        CmpLtI64 => format!("{signed_a}<{signed_b}"),
        CmpEqI64 | CmpEqU64 => format!("{al}=={bl}"),
        CmpLeI64 => format!("{signed_a}<={signed_b}"),
        CmpGtI64 => format!("{signed_a}>{signed_b}"),
        CmpNeI64 | CmpNeU64 => format!("{al}!={bl}"),
        CmpGeI64 => format!("{signed_a}>={signed_b}"),
        CmpLtU64 => format!("{al}<{bl}"),
        CmpLeU64 => format!("{al}<={bl}"),
        CmpGtU64 => format!("{al}>{bl}"),
        CmpGeU64 => format!("{al}>={bl}"),
        CmpFI64 | CmpFU64 => "false".into(),
        CmpTI64 | CmpTU64 => "true".into(),
        _ => return Err("not a 64-bit compare".into()),
    })
}

fn vector_alu_expression(op: VectorAluOp, a: &str, b: &str) -> Result<String, String> {
    match op.lowering() {
        VectorLowering::Binary(kind) => {
            let (left, right) = if op.swaps_sources() { (b, a) } else { (a, b) };
            binary(kind, left, right).map_err(str::to_owned)
        }
        VectorLowering::Vcc(kind) => match kind {
            // An invalid VCC pair is an uninitialized-mask read, never a silent
            // carry/select fallback (the same rule NativeCndmaskImmediate uses).
            VectorVcc::Select => Ok(format!(
                "(svalid[106]&&svalid[107])?((((s[106u+(lane>>5u)]>>(lane&31u))&1u)!=0u)?{b}:{a}):(fault=true,({a}))"
            )),
            VectorVcc::AddCarry => Ok(format!(
                "(svalid[106]&&svalid[107])?({a}+{b}+(((s[106u+(lane>>5u)]>>(lane&31u))&1u)!=0u?1u:0u)):(fault=true,({a}+{b}))"
            )),
            VectorVcc::SubtractBorrow => Ok(format!(
                "(svalid[106]&&svalid[107])?({a}-{b}-(((s[106u+(lane>>5u)]>>(lane&31u))&1u)!=0u?1u:0u)):(fault=true,({a}-{b}))"
            )),
        },
    }
}

// ---------------------------------------------------------------------------
// DPP lowering
// ---------------------------------------------------------------------------

fn quad_selector(selectors: [u8; 4]) -> String {
    format!(
        "((lane&3u)==0u?{0}u:((lane&3u)==1u?{1}u:((lane&3u)==2u?{2}u:{3}u)))",
        selectors[0], selectors[1], selectors[2], selectors[3]
    )
}

fn dpp16_lane(control: Dpp16Control) -> (String, String) {
    match control {
        Dpp16Control::QuadPerm(selectors) => (
            format!("((lane&~3u)|{})", quad_selector(selectors)),
            "true".into(),
        ),
        Dpp16Control::RowShiftLeft(amount) => (
            format!("(lane+{amount}u)"),
            format!("((lane&15u)+{amount}u)<16u"),
        ),
        Dpp16Control::RowShiftRight(amount) => (
            format!("(lane-{amount}u)"),
            format!("(lane&15u)>={amount}u"),
        ),
        Dpp16Control::RowRotateRight(amount) => (
            format!("((lane&~15u)|(((lane&15u)+16u-{amount}u)&15u))"),
            "true".into(),
        ),
        Dpp16Control::RowMirror => (
            "((lane&~15u)|(15u-(lane&15u)))".into(),
            "true".into(),
        ),
        Dpp16Control::RowHalfMirror => (
            "((lane&~7u)|(7u-(lane&7u)))".into(),
            "true".into(),
        ),
        Dpp16Control::RowShare(lane) => (
            format!("((lane&~15u)|{lane}u)"),
            "true".into(),
        ),
        Dpp16Control::RowXMask(mask) => (
            format!("((lane&~15u)|((lane&15u)^{mask}u))"),
            "true".into(),
        ),
    }
}

/// Publishes the source VGPR across the wave and returns the expression that
/// reads the DPP-selected lane.
///
/// Exactness contract (docs/shaders/rdna2-preparation.md, DPP8/DPP16):
/// row/bank masks and (with bound_ctrl clear) an out-of-range source lane
/// *suppress the destination write*; callers honour the returned
/// `dpp_suppress_{index}` flag. Fetch-inactive clear reads zero from an
/// inactive source lane and faults on an active but uninitialized one;
/// fetch-inactive set reads the inactive lane's VGPR and faults if it is
/// uninitialized. Bound_ctrl set on a row shift that can go out of range
/// needs the substituted value the guide does not specify, so admission is
/// refused with a dropped-with-reason diagnostic instead of approximating
/// it with zero. The exchange itself is the synchronised 64-lane
/// threadgroup publish above plus a barrier, so a selected lane in the
/// other 32-lane half is read exactly.
fn emit_dpp_read(
    out: &mut String,
    source: &DppSource,
    old: &str,
    index: usize,
) -> Result<String, String> {
    let reg = source.register;
    let name = format!("dpp_value_{index}");
    let suppress = format!("dpp_suppress_{index}");
    writeln!(
        out,
        "uint {name}={old}; bool {suppress}=false; dpp[lane]=v[{reg}]; dpp_valid[lane]=vvalid[{reg}]?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup);"
    )
    .unwrap();
    match source.kind {
        DppKind::Dpp16 {
            control,
            fetch_inactive,
            bound_control,
            row_mask,
            bank_mask,
        } => {
            let out_of_range_possible = match control {
                Dpp16Control::RowShiftLeft(amount) | Dpp16Control::RowShiftRight(amount) => {
                    amount > 0
                }
                _ => false,
            };
            if bound_control && out_of_range_possible {
                return Err(format!(
                    "wave64-exactness gate: DPP16 bound_ctrl=1 row-shift source v{reg} at instruction {index}: the substituted value for an out-of-range source lane is unspecified, so this form is dropped-with-reason instead of approximated"
                ));
            }
            let (target, in_range) = dpp16_lane(control);
            writeln!(
                out,
                "if((({row_mask}u&(1u<<(lane/16u)))==0u)||(({bank_mask}u&(1u<<(lane&3u)))==0u)) {{ {suppress}=true; }} else if(!({in_range})) {{ {suppress}=true; }} else {{ uint sel={target}; if(sel>=64u) {{ {suppress}=true; }} else if({fetch_inactive}) {{ if(dpp_valid[sel]==0u) fault=true; {name}=dpp[sel]; }} else {{ bool on=(((s[126u+(sel>>5u)]>>(sel&31u))&1u)!=0u); if(on&&dpp_valid[sel]==0u) fault=true; {name}=on?dpp[sel]:0u; }} }} threadgroup_barrier(mem_flags::mem_threadgroup);"
            )
            .unwrap();
        }
        DppKind::Dpp8 {
            lane_select,
            fetch_inactive,
        } => {
            let choice = format!(
                "((lane&7u)==0u?{0}u:((lane&7u)==1u?{1}u:((lane&7u)==2u?{2}u:((lane&7u)==3u?{3}u:((lane&7u)==4u?{4}u:((lane&7u)==5u?{5}u:((lane&7u)==6u?{6}u:{7}u)))))))",
                lane_select[0],
                lane_select[1],
                lane_select[2],
                lane_select[3],
                lane_select[4],
                lane_select[5],
                lane_select[6],
                lane_select[7]
            );
            writeln!(
                out,
                "uint sel=((lane&~7u)|{choice}); if({fetch_inactive}) {{ if(dpp_valid[sel]==0u) fault=true; {name}=dpp[sel]; }} else {{ bool on=(((s[126u+(sel>>5u)]>>(sel&31u))&1u)!=0u); if(on&&dpp_valid[sel]==0u) fault=true; {name}=on?dpp[sel]:0u; }} threadgroup_barrier(mem_flags::mem_threadgroup);"
            )
            .unwrap();
        }
    }
    Ok(name)
}

// ---------------------------------------------------------------------------
// LDS and cross-lane payload helpers
// ---------------------------------------------------------------------------

fn emit_lds_store_body(
    out: &mut String,
    address: &str,
    bytes: u32,
    value: &str,
) -> Result<(), String> {
    if !matches!(bytes, 1 | 2 | 4) {
        return Err("unsupported LDS store width".into());
    }
    // Ordinary data-share stores are applied in lane order by one owning
    // thread. Checking per byte in the owning thread is race-free, and it
    // reproduces the reference rule that two active lanes writing the same
    // byte in one instruction is a conflict. Misalignment faults; a store
    // outside the 1 KiB model is ignored.
    writeln!(
        out,
        "ds_payload[lane]=uint({value}); ds_address[lane]=ulong({address}); ds_bytes[lane]={bytes}u; ds_exec[lane]=active?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); if(lane==0u) {{ uint conflict=0u; for(uint s=0u;s<64u;s++) if(ds_exec[s]!=0u) {{ ulong a=ds_address[s]; if((a&{0}ul)!=0ul) conflict=1u; else if(a<{LDS_BYTES}ul) {{ for(uint b=0u;b<{bytes}u;b++) {{ if(a+ulong(b)>=ulong({LDS_BYTES})) break; uint byte=uint(a)+b; if(lds_stamp[byte]==ds_seq) conflict=1u; else {{ lds_stamp[byte]=ds_seq; lds[byte]=uchar((ds_payload[s]>>(b*8u))&0xffu); }} }} }} }} ds_conflict=conflict; }} threadgroup_barrier(mem_flags::mem_threadgroup); if(ds_conflict!=0u) fault=true;",
        if bytes == 1 { "0" } else if bytes == 2 { "1" } else { "3" }
    )
    .unwrap();
    Ok(())
}

fn emit_lds_seal(out: &mut String) {
    out.push_str(
        "threadgroup_barrier(mem_flags::mem_threadgroup); if(lane==0u) ds_seq++; threadgroup_barrier(mem_flags::mem_threadgroup);\n",
    );
}

fn emit_lds_store(
    out: &mut String,
    address: &str,
    bytes: u32,
    value: &str,
) -> Result<(), String> {
    emit_lds_store_body(out, address, bytes, value)?;
    emit_lds_seal(out);
    Ok(())
}

fn emit_lds_load(
    out: &mut String,
    dst: u8,
    address: &str,
    bytes: u32,
    sign: bool,
) -> Result<(), String> {
    writeln!(
        out,
        "if(active) {{ ulong ds_address={address}; uint value=0u; if((ds_address&{})!=0ul) fault=true; else if(ds_address<{LDS_BYTES}ul) {{ uint ds_first=uint(ds_address); for(uint b=0u;b<{bytes}u;b++) value|=uint(lds[ds_first+b])<<(b*8u); }}",
        if bytes == 1 { "0ul" } else if bytes == 2 { "1ul" } else { "3ul" }
    )
    .unwrap();
    match (bytes, sign) {
        (1, true) => out.push_str(" value=uint(int(as_type<char>(uchar(value))));\n"),
        (2, true) => out.push_str(" value=uint(int(as_type<short>(ushort(value))));\n"),
        _ => {}
    }
    writeln!(out, " v[{dst}]=value; vvalid[{dst}]=true; }}").unwrap();
    Ok(())
}

fn emit_cross_lane(
    out: &mut String,
    dst: u8,
    data: u8,
    target: &str,
) -> Result<(), String> {
    // Synchronised 64-lane threadgroup exchange (never a 32-lane hardware
    // shuffle): the selected lane may sit in either half of the wave. An
    // EXEC-inactive source lane contributes zero and an active but
    // uninitialized one faults, matching the independent reference model's
    // payload rule for ds_swizzle_b32.
    writeln!(
        out,
        "scratch[lane]=v[{data}]; scratch_valid[lane]=vvalid[{data}]?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); if(active) {{ uint sel={target}; if(sel>=64u) fault=true; else {{ bool on=(((s[126u+(sel>>5u)]>>(sel&31u))&1u)!=0u); if(on&&scratch_valid[sel]==0u) fault=true; v[{dst}]=on?scratch[sel]:0u; vvalid[{dst}]=true; }} }} threadgroup_barrier(mem_flags::mem_threadgroup);"
    )
    .unwrap();
    Ok(())
}
