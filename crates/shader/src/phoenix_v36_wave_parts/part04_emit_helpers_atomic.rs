fn apply_float_modifiers(source: &str, abs_bit: u8, neg_bit: u8) -> String {
    let mut value = format!("({source})");
    if abs_bit != 0 {
        value = format!("as_type<uint>(fabs(as_type<float>({value})))");
    }
    if neg_bit != 0 {
        value = format!("as_type<uint>(-as_type<float>({value}))");
    }
    value
}

fn apply_packed_neg(source: &str, low_neg: u8, high_neg: u8) -> String {
    if low_neg == 0 && high_neg == 0 {
        return format!("({source})");
    }
    let low = format!("(({source})&0xffffu)");
    let high = format!("((({source})>>16u)&0xffffu)");
    let low = if low_neg != 0 {
        format!("({low}^0x8000u)")
    } else {
        low
    };
    let high = if high_neg != 0 {
        format!("({high}^0x8000u)")
    } else {
        high
    };
    format!("({low}|({high}<<16u))")
}

fn read_pair_source(source: VectorSource) -> Result<(String, String), String> {
    match source {
        VectorSource::Register(r) => Ok((vread(r), vread(r + 1))),
        VectorSource::Scalar(r) => Ok((sread(r)?, sread(r + 1)?)),
        VectorSource::Immediate(x) => Ok((
            format!("0x{x:08x}u"),
            format!("0x{:08x}u", if (x as i32) < 0 { u32::MAX } else { 0 }),
        )),
        VectorSource::Dpp(_) => Err(
            "wave64-exactness gate: 64-bit DPP source is not supported in the Wave64 threadgroup ABI; dropped-with-reason"
                .into(),
        ),
    }
}

fn read_pair_scalar(source: ScalarSource) -> Result<(String, String), String> {
    match source {
        ScalarSource::Register(r) => Ok((sread(r)?, sread(r + 1)?)),
        ScalarSource::Immediate(x) => Ok((
            format!("0x{x:08x}u"),
            format!("0x{:08x}u", if (x as i32) < 0 { u32::MAX } else { 0 }),
        )),
    }
}

fn swizzle_expression(pattern: u16) -> Result<String, String> {
    match pattern {
        0..=0x7fff => Ok(format!(
            "((lane&32u)|((((lane&31u)&{}u)|{}u)^{}u))",
            pattern & 31,
            (pattern >> 5) & 31,
            (pattern >> 10) & 31
        )),
        0x8000..=0xbfff => Ok(format!(
            "((lane&60u)|(({}u>>(2u*(lane&3u)))&3u))",
            pattern & 255
        )),
        _ => Err(
            "wave64-exactness gate: unsupported DS swizzle mode (rotate/bit-reverse patterns are not lowered exactly); dropped-with-reason"
                .into(),
        ),
    }
}

/// Apply one serialized dword LDS atomic.
///
/// Every active lane publishes its address and operands, lane 0 applies the
/// updates in lane order, then each lane collects its own previous value.
/// Misaligned addresses fault in the owning lane; out-of-range word indices
/// return zero without a write, matching `xenora_ref::apply_lds_atomic`.
/// `update` uses `OLD`, `DATA` and `DATA2` as placeholders.
fn emit_atomic(
    out: &mut String,
    dst: Option<u8>,
    addr: &str,
    data0: &str,
    data1: Option<&str>,
    offset: u16,
    update: &str,
) -> Result<(), String> {
    let second = data1.unwrap_or("0u");
    writeln!(
        out,
        "atomic_address[lane]=(ulong({addr})+{offset}u); atomic_data[lane]={data0}; atomic_data2[lane]={second}; atomic_exec[lane]=active?1u:0u; if(active && (atomic_address[lane]&3ul)!=0ul) fault=true; threadgroup_barrier(mem_flags::mem_threadgroup);"
    )
    .unwrap();
    let value = update
        .replace("DATA2", "atomic_data2[s]")
        .replace("DATA", "atomic_data[s]")
        .replace("OLD", "old");
    writeln!(
        out,
        "if(lane==0u) {{ for(uint s=0u;s<64u;s++) if(atomic_exec[s]!=0u && (atomic_address[s]&3ul)==0ul) {{ uint old=0u; if(atomic_address[s]<{LDS_BYTES}ul) {{ uint ds_address=uint(atomic_address[s]); old=uint(lds[ds_address])|(uint(lds[ds_address+1u])<<8u)|(uint(lds[ds_address+2u])<<16u)|(uint(lds[ds_address+3u])<<24u); uint value={value}; for(uint b=0u;b<4u;b++) lds[ds_address+b]=uchar((value>>(b*8u))&0xffu); }} atomic_return[s]=old; }} }} threadgroup_barrier(mem_flags::mem_threadgroup);"
    )
    .unwrap();
    if let Some(dst) = dst {
        writeln!(
            out,
            "if(active) {{ v[{dst}]=atomic_return[lane]; vvalid[{dst}]=true; }} threadgroup_barrier(mem_flags::mem_threadgroup);"
        )
        .unwrap();
    }
    Ok(())
}

/// `ds_atomic_cmp_swap`/`ds_append`-style pair exchange. Both dwords are
/// published as one lane-ordered transaction, so a lane that swaps with
/// itself sees its own prior value for both halves.
fn emit_pair_atomic(
    out: &mut String,
    dst: u8,
    addr: u8,
    data0: u8,
    data1: u8,
    offset0: u8,
    offset1: u8,
    stride: DataSharePairStride,
) -> Result<(), String> {
    let first = format!("(ulong({})+{}u)", vread(addr), stride.byte_offset(offset0));
    let second = format!("(ulong({})+{}u)", vread(addr), stride.byte_offset(offset1));
    writeln!(
        out,
        "atomic_address[lane]={first}; atomic_address2[lane]={second}; atomic_data[lane]={}; atomic_data2[lane]={}; atomic_exec[lane]=active?1u:0u; if(active && (((atomic_address[lane]&3ul)!=0ul)||((atomic_address2[lane]&3ul)!=0ul))) fault=true; threadgroup_barrier(mem_flags::mem_threadgroup); if(lane==0u) {{ for(uint s=0u;s<64u;s++) if(atomic_exec[s]!=0u && (atomic_address[s]&3ul)==0ul && (atomic_address2[s]&3ul)==0ul) {{ uint a=uint(atomic_address[s]); uint b=uint(atomic_address2[s]); uint old=0u,old2=0u; if(atomic_address[s]<{LDS_BYTES}ul) {{ old=uint(lds[a])|(uint(lds[a+1u])<<8u)|(uint(lds[a+2u])<<16u)|(uint(lds[a+3u])<<24u); uint value=atomic_data[s]; for(uint k=0u;k<4u;k++) lds[a+k]=uchar((value>>(k*8u))&0xffu); }} if(b!=a && atomic_address2[s]<{LDS_BYTES}ul) {{ old2=uint(lds[b])|(uint(lds[b+1u])<<8u)|(uint(lds[b+2u])<<16u)|(uint(lds[b+3u])<<24u); uint value=atomic_data2[s]; for(uint k=0u;k<4u;k++) lds[b+k]=uchar((value>>(k*8u))&0xffu); }} atomic_return[s]=old; atomic_return2[s]=old2; }} }} threadgroup_barrier(mem_flags::mem_threadgroup); if(active) {{ v[{dst}]=atomic_return[lane]; v[{dst}+1u]=atomic_return2[lane]; vvalid[{dst}]=true; vvalid[{dst}+1u]=true; }} threadgroup_barrier(mem_flags::mem_threadgroup);",
        vread(data0),
        vread(data1)
    )
    .unwrap();
    Ok(())
}
