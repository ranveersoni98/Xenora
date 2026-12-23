#[cfg(test)]
mod phoenix_v9_nop_tests {
    use super::*;
    fn words(v:&[u32])->Vec<u8>{v.iter().flat_map(|w|w.to_le_bytes()).collect()}
    #[test] fn phoenix_v9_literal_framing() {
        // Synthetic VOP3 marker, not extracted game data.
        let code=words(&[0xd580_1234, 255<<18, 0x1234_abcd, 0xbf80_0000, 0xbf81_0000]);
        let d=decode(Architecture::Gfx1030,&code).unwrap();
        assert_eq!(d.len(),3);
        assert_eq!(d[0].instruction,Instruction::VectorNop);
        assert_eq!(d[0].byte_len,12);
        assert_eq!(d[1].offset,12);
        assert_eq!(d[2].offset,16);
        assert!(decode(Architecture::Gfx1030,&code[..8]).is_err());
        for shift in [0,9,18] {
            let code=words(&[0xd580_0000,255<<shift,0,0xbf81_0000]);
            assert_eq!(decode(Architecture::Gfx1030,&code).unwrap()[0].byte_len,12);
        }
        assert_eq!(decode(Architecture::Gfx1030,&words(&[0xd580_0000,0])).unwrap()[0].byte_len,8);
        assert!(decode(Architecture::Gfx1030,&words(&[0xbf80_0010])).is_err());
    }
}


#[cfg(test)]
#[test]
fn phoenix_v10_prefetch_framing() {
    let bytes: Vec<u8> = [0xbfa00003u32, 0xbfa01234, 0xbf810000]
        .into_iter().flat_map(u32::to_le_bytes).collect();
    let d = decode(Architecture::Gfx1030, &bytes).unwrap();
    assert_eq!(d.len(), 3);
    assert_eq!(d[0].instruction, Instruction::InstructionPrefetch { hint: 3 });
    assert_eq!(d[1].instruction, Instruction::InstructionPrefetch { hint: 0x1234 });
    assert_eq!(d[2].offset, 8);
    assert_eq!(d[0].instruction.to_string(), "s_inst_prefetch 0x3");
}


#[cfg(test)]
#[test]
fn phoenix_v11_mixed_integer_framing() {
    use VectorSource::*;
    assert_eq!(phoenix_v11_int_src(132,&[],"test").unwrap(),(Immediate(4),8));
    assert_eq!(phoenix_v11_int_src(208,&[],"test").unwrap(),(Immediate(0xfffffff0),8));
    assert_eq!(phoenix_v11_int_src(3,&[],"test").unwrap(),(Scalar(3),8));
    assert_eq!(phoenix_v11_int_src(259,&[],"test").unwrap(),(Register(3),8));
    assert!(phoenix_v11_int_src(255,&[0;8],"test").is_err());
    let mut b=[0u8;12];b[8..12].copy_from_slice(&0x12345678u32.to_le_bytes());
    assert_eq!(phoenix_v11_int_src(255,&b,"test").unwrap(),(Immediate(0x12345678),12));
    let d=decode(Architecture::Gfx1030,&[0x0a,0x00,0x85,0xbf,0,0,0x81,0xbf]);
    assert!(d.is_err()); // target outside stream, never silently accepted
    let d=decode(Architecture::Gfx1030,&[0,0,0x85,0xbf,0,0,0x81,0xbf]).unwrap();
    assert_eq!(d[0].branch_target(),Some(4));
    assert_eq!(d[0].instruction,Instruction::BranchSccNonzero{target:4});
    let b:Vec<u8>=[0xd7460002u32,(3u32<<18)|(131u32<<9)|256u32,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let d=decode(Architecture::Gfx1030,&b).unwrap();
    assert_eq!(d[0].byte_len,8);
    assert_eq!(d[0].instruction,Instruction::VectorIntegerMixedVop3{op:VectorIntegerTernaryVop3Op::LshlAddU32,dst:2,src0:Register(0),src1:Immediate(3),src2:Scalar(3)});
    let b:Vec<u8>=[0x34020480u32,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let d=decode(Architecture::Gfx1030,&b).unwrap();
    assert!(matches!(d[0].instruction,Instruction::VectorAlu{op:VectorAluOp::LshlrevB32,src0:Immediate(0),..}));
}

#[cfg(test)]
#[test]
fn phoenix_v12_observed_decoder_forms(){
    let code=|words:&[u32]|words.iter().flat_map(|w|w.to_le_bytes()).collect::<Vec<_>>();
    let d=decode(Architecture::Gfx1030,&code(&[0xf4080202,0xfa000040,0xbf810000])).unwrap();
    assert_eq!(d[0].instruction,Instruction::ScalarPointerLoad{dst:8,base:4,offset:64,dwords:4});
    let d=decode(Architecture::Gfx1030,&code(&[0xf40c0202,0xfa000000,0xbf810000])).unwrap();
    assert_eq!(d[0].instruction,Instruction::ScalarPointerLoad{dst:8,base:4,offset:0,dwords:8});
    let d=decode(Architecture::Gfx1030,&code(&[0xc80a0002,0xbf810000])).unwrap();
    assert_eq!(d[0].instruction,Instruction::InterpolateMove{dst:2,parameter:2,attribute:0,component:0});
    let d=decode(Architecture::Gfx1030,&code(&[0xd5690001,0x00020005,0xbf810000])).unwrap();
    assert!(matches!(d[0].instruction,Instruction::VectorBinaryMixedVop3{dst:1,src0:VectorSource::Scalar(5),src1:VectorSource::Register(0),..}));
    assert!(decode(Architecture::Gfx1030,&code(&[0xf4080202,0xfa000041,0xbf810000])).is_err());
    assert!(decode(Architecture::Gfx1030,&code(&[0xc80a0003,0xbf810000])).is_err());
}


// RDNA2 binary32 inline constants: retain the exact IEEE encoding, not an
// integer cast and not a host-dependent approximation of the constant.
fn phoenix_v13_fp32_inline(selector:u32)->Option<u32>{
    Some(match selector {240=>0x3f000000,241=>0xbf000000,
        242=>0x3f800000,243=>0xbf800000,244=>0x40000000,
        245=>0xc0000000,246=>0x40800000,247=>0xc0800000,
        248=>0x3e22f983,_=>return None})
}
#[cfg(test)]
#[test]
fn phoenix_v13_inline_and_mixed_sources(){
    for (selector,bits) in [(240,0x3f000000),(241,0xbf000000),(248,0x3e22f983)] {
        let code:Vec<u8>=[0x06000000u32|selector,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
        let d=decode(Architecture::Gfx1030,&code).unwrap();
        assert_eq!(d[0].byte_len,4);
        assert!(matches!(d[0].instruction,Instruction::VectorAlu{src0:VectorSource::Immediate(v),..} if v==bits));
    }
    let code:Vec<u8>=[0x361c0281u32,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let d=decode(Architecture::Gfx1030,&code).unwrap();
    assert!(matches!(d[0].instruction,Instruction::VectorAlu{src0:VectorSource::Immediate(1),..}));
    // Guest form: v_cndmask_b32 v5, 1.0 (selector 242), v7 with vcc_lo.
    let code:Vec<u8>=[0x020a0ef2u32,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let d=decode(Architecture::Gfx1030,&code).unwrap();
    assert!(matches!(d[0].instruction,Instruction::VectorAlu{op:xenora_isa::VectorAluOp::CndmaskB32,src0:VectorSource::Immediate(0x3f800000),..}));
    assert!(phoenix_v13_fp32_inline(249).is_none());
}

fn phoenix_v14_decode(first:u32,bytes:&[u8])->Result<Option<(Instruction,u8)>,DecodeErrorKind>{
    // Every mask below fixes the primary opcode (bits 31-26), so a word from
    // another family cannot match: skip the mask chain for it.
    if !matches!(first>>26,0x1f|0x2f|0x38|0x3c|0x3e){return Ok(None);}
    // Leave the historical exact waits to their established representations.
    if first&0xffff_0000==0xbf8c_0000 && !matches!(first,0xbf8c3f70|0xbf8cc07f) {
        if first&0x80!=0{return Err(unsupported("s_waitcnt","reserved wait bit"));}
        return Ok(Some((Instruction::NativeWaitCounts{vm:((first&15)|((first>>10)&48))as u8,exp:((first>>4)&7)as u8,lgkm:((first>>8)&63)as u8},4)));
    }
    let image=first&!0x0000_0f00;
    if image==0xf090_0028 || image==0xf11c_0008 {
        let second=word(bytes,8)?;
        let dmask=((first>>8)&15)as u8;
        let dst=((second>>8)&255)as u8;let coord=second as u8;
        let resource=(((second>>16)&31)*4)as u8;let sampler=(((second>>21)&31)*4)as u8;
        let gather=image==0xf11c_0008;
        let n=if gather{4}else{dmask.count_ones() as u16};let addresses=if gather{2}else{4};
        if second&0xfc00_0000!=0 || dmask==0 || (gather&&!dmask.is_power_of_two()) || u16::from(dst)+n>256 || u16::from(coord)+addresses>256 || resource>98 || sampler>102 {
            return Err(unsupported("native image","descriptor, coordinate or result span"));
        }
        return Ok(Some((if gather{Instruction::NativeGather4Lz{dst,coord,resource,sampler,dmask}}else{Instruction::NativeSampleArrayL{dst,coord,resource,sampler,dmask}},8)));
    }
    if first==0xe03c_1000 {
        let second=word(bytes,8)?;
        // OFFEN, immediate byte offset 0, null/inline-zero SOFFSET, no flags.
        if second&0xffe0_0000!=0x8000_0000 {return Err(unsupported("buffer_load_dwordx3","unsupported offset or flags"));}
        let dst=((second>>8)&255)as u8;let address=second as u8;let resource=(((second>>16)&31)*4)as u8;
        if dst>253||resource>102{return Err(unsupported("buffer_load_dwordx3","register span"));}
        return Ok(Some((Instruction::NativeBufferLoad3{dst,address,resource},8)));
    }
    // Full compressed color export with VM. Only the MRT index and DONE vary.
    if first & 0xffff_f78f == 0xf800_140f {
        let second = word(bytes, 8)?;
        if second >> 16 != 0 {
            return Err(unsupported("exp", "compressed MRT encoding"));
        }
        return Ok(Some((
            Instruction::NativeCompressedExport {
                target: ((first >> 4) & 7) as u8,
                sources: [second as u8, (second >> 8) as u8],
                done: first & 0x800 != 0,
                valid_mask: true,
            },
            8,
        )));
    }
    if first&0xfe01_fe00==0x7e00_4e00 {
        let (src,len)=if let Some(bits)=phoenix_v13_fp32_inline(first&511){(VectorSource::Immediate(bits),4)}else{vector_src0(first,bytes,"v_log_f32")?};
        if matches!(src,VectorSource::Dpp(_)){return Err(unsupported("v_log_f32","DPP log requires separate lowering"));}
        return Ok(Some((Instruction::NativeLogF32{dst:((first>>17)&255)as u8,src},len)));
    }
    Ok(None)
}
#[cfg(test)]
#[test]
fn phoenix_v14_native_forms(){
    let d=|words:&[u32]|decode(Architecture::Gfx1030,&words.iter().flat_map(|w|w.to_le_bytes()).collect::<Vec<_>>()).unwrap();
    assert_eq!(d(&[0xbf8c3f71])[0].instruction,Instruction::NativeWaitCounts{vm:1,exp:7,lgkm:63});
    assert_eq!(d(&[0xbf8cc27f])[0].instruction,Instruction::NativeWaitCounts{vm:63,exp:7,lgkm:2});
    assert_eq!(d(&[0xf0900728,0x00020000])[0].instruction,Instruction::NativeSampleArrayL{dst:0,coord:0,resource:8,sampler:0,dmask:7});
    assert_eq!(d(&[0xf11c0108,0x00820303])[0].instruction,Instruction::NativeGather4Lz{dst:3,coord:3,resource:8,sampler:16,dmask:1});
    assert_eq!(d(&[0xe03c1000,0x80000101])[0].instruction,Instruction::NativeBufferLoad3{dst:1,address:1,resource:0});
    assert_eq!(d(&[0xf8001c0f,0x00000100])[0].instruction,Instruction::NativeCompressedExport{target:0,sources:[0,1],done:true,valid_mask:true});
    assert_eq!(d(&[0x7e064f03])[0].instruction,Instruction::NativeLogF32{dst:3,src:VectorSource::Register(3)});
    assert!(decode(Architecture::Gfx1030,&0xf0900728u32.to_le_bytes()).is_err());
    assert!(decode(Architecture::Gfx1030,&0xbf8c0080u32.to_le_bytes()).is_err());
}

/// `phoenix_vop1_form` gates the three phoenix scans in `decode_vop1_vopc`.
/// Pin it against the decoders themselves: over every VOP1/VOPC opcode field
/// and 9-bit selector, whenever the gate is false all three must return
/// `Ok(None)` (a form or an error would mean the gate skipped real work).
#[cfg(test)]
#[test]
fn phoenix_scan_gate_covers_every_vop1_form() {
    let mut failures = Vec::new();
    for base in [0x7c00_0000u32, 0x7d00_0000, 0x7e00_0000, 0x7f00_0000] {
        for opcode in 0..256u32 {
            for selector in 0..512u32 {
                let first = base | (opcode << 17) | (opcode << 9) | selector;
                if phoenix_vop1_form(first) {
                    continue;
                }
                let raw = [first.to_le_bytes(), 0x3f80_0000u32.to_le_bytes(), 0u32.to_le_bytes()].concat();
                if !matches!(phoenix_v16_decode(first, &raw), Ok(None))
                    || !matches!(phoenix_v15_decode(first, &raw), Ok(None))
                    || !matches!(phoenix_v14_decode(first, &raw), Ok(None))
                {
                    failures.push(first);
                }
            }
        }
    }
    assert!(failures.is_empty(), "ungated phoenix forms: {failures:x?}");
}


// Observed forms checked against GFX1030 disassembly. Modifier and operand
// restrictions are intentional; do not discard unknown bits.
fn phoenix_v15_decode(first:u32,bytes:&[u8])->Result<Option<(Instruction,u8)>,DecodeErrorKind>{
    // Every mask below fixes the primary opcode (bits 31-26), so a word from
    // another family cannot match: skip the mask chain for it.
    if !matches!(first>>26,0x0f|0x15|0x1f|0x35|0x38|0x3c){return Ok(None);}
    let fp_src=|word0:u32,name:&'static str| -> Result<(VectorSource,u8),DecodeErrorKind> {
        let selector=word0&511;
        if let Some(bits)=phoenix_v13_fp32_inline(selector){return Ok((VectorSource::Immediate(bits),4));}
        if matches!(selector,129..=208){return Err(unsupported(name,"integer inline float selector"));}
        let (src,len)=vector_src0(word0,bytes,name)?;
        if matches!(src,VectorSource::Dpp(_)){return Err(unsupported(name,"DPP requires wave semantics"));} Ok((src,len))
    };
    if first&0xfe00_0000==0x5600_0000 {
        let (src0,len)=fp_src(first,"v_fmac_f32")?;
        return Ok(Some((Instruction::NativeFmacF32{dst:((first>>17)&255)as u8,src0,src1:VectorSource::Register(((first>>9)&255)as u8),abs:0,neg:0,omod:0,clamp:false},len)));
    }
    // V_MAC_F32 (VOP2 opcode 31): dst = src0 * vsrc1 + dst, the
    // non-flushing sibling of the legacy mac form. Same accumulate
    // contract as NativeFmacF32 above (no denormal flush is modeled
    // there either). Guest LLPC output uses this form extensively.
    if first&0xfe00_0000==0x3e00_0000 {
        let (src0,len)=fp_src(first,"v_mac_f32")?;
        return Ok(Some((Instruction::NativeFmacF32{dst:((first>>17)&255)as u8,src0,src1:VectorSource::Register(((first>>9)&255)as u8),abs:0,neg:0,omod:0,clamp:false},len)));
    }
    let mode=match first&0xffff_ff00 {0xd5510000=>Some(0),0xd5540000=>Some(1),0xd5570000=>Some(2),_=>None};
    if let Some(mode)=mode {
        let second=word(bytes,8)?;let sels=[second&511,(second>>9)&511,(second>>18)&511];
        if second>>27!=0 || sels.iter().any(|x|*x<256){return Err(unsupported("v_min/max/med3_f32","expected three VGPRs and no modifiers"));}
        return Ok(Some((Instruction::NativeFloatTriple{dst:first as u8,sources:sels.map(|x|x as u8),mode},8)));
    }
    if first&0xfe01_fe00==0x7e00_4a00 {
        let (src,len)=fp_src(first,"v_exp_f32")?;
        return Ok(Some((Instruction::NativeExpF32{dst:((first>>17)&255)as u8,src},len)));
    }
    if first==0xe0381000 {
        let second=word(bytes,8)?;let dst=(second>>8)as u8;let address=second as u8;let resource=(((second>>16)&31)*4)as u8;
        if second&0xffe0_0000!=0x8000_0000 || dst>252 || resource>102{return Err(unsupported("buffer_load_dwordx4","offen operand bounds"));}
        return Ok(Some((Instruction::NativeBufferLoad4Offset{dst,address,resource},8)));
    }
    let form=first&!0xf00;
    if matches!(form,0xf0201028|0xf020100a) {
        let second=word(bytes,8)?;let data=(second>>8)as u8;let addr=second as u8;let resource=(((second>>16)&31)*4)as u8;let dmask=((first>>8)&15)as u8;
        if second&0xffe0_0000!=0||resource>98||dmask==0||u16::from(data)+dmask.count_ones()as u16>256{return Err(unsupported("image_store","descriptor/data span"));}
        let array=form==0xf0201028;
        let (coords,len)=if array {if addr>253{return Err(unsupported("image_store","array address span"));}([addr,addr+1,addr+2],8)}else{let extra=word(bytes,12)?;if extra>>8!=0{return Err(unsupported("image_store","NSA padding"));}([addr,extra as u8,0],12)};
        return Ok(Some((Instruction::NativeImageStore{data,coords,array,resource,dmask},len)));
    }
    Ok(None)
}
#[cfg(test)]
#[test]
fn phoenix_v15_decode_forms(){
    let d=|w:&[u32]|decode(Architecture::Gfx1030,&w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>()).unwrap();
    assert_eq!(d(&[0x560402ff,0x3e800000])[0].instruction,Instruction::NativeFmacF32{dst:2,src0:VectorSource::Immediate(0x3e800000),src1:VectorSource::Register(1),abs:0,neg:0,omod:0,clamp:false});
    assert_eq!(d(&[0xd5510014,0x040a0300])[0].instruction,Instruction::NativeFloatTriple{dst:20,sources:[0,1,2],mode:0});
    assert_eq!(d(&[0xd5540009,0x041e0d05])[0].instruction,Instruction::NativeFloatTriple{dst:9,sources:[5,6,7],mode:1});
    assert_eq!(d(&[0xd5570009,0x041e0d05])[0].instruction,Instruction::NativeFloatTriple{dst:9,sources:[5,6,7],mode:2});
    assert_eq!(d(&[0x7e064b03])[0].instruction,Instruction::NativeExpF32{dst:3,src:VectorSource::Register(3)});
    assert_eq!(d(&[0xe0381000,0x80000400])[0].instruction,Instruction::NativeBufferLoad4Offset{dst:4,address:0,resource:0});
    // Legacy IDXEN still takes the established route, not the OFFEN extension.
    assert_eq!(d(&[0xe0382000,0x80000400])[0].instruction,Instruction::BufferLoad{data:4,index:0,resource:0,width:BufferLoadWidth::Dwordx4});
    let bad=|w:&[u32]|decode(Architecture::Gfx1030,&w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>()).is_err();
    assert!(bad(&[0xe0381000])); // truncated
    assert!(bad(&[0xe0381000,0x8000fd00])); // result span exceeds v255
    assert!(bad(&[0xe0381000,0x801f0400])); // descriptor exceeds normal SGPRs
    assert!(bad(&[0xe0381000,0x82000400])); // nonzero scalar offset selector
    assert!(bad(&[0xe0383000,0x80000400])); // combined IDXEN/OFFEN not admitted

    assert_eq!(d(&[0xf0201f28,0x00020004])[0].instruction,Instruction::NativeImageStore{data:0,coords:[4,5,6],array:true,resource:8,dmask:15});
    let n=d(&[0xf0201f0a,0x00000812,0x00000011,0xbf810000]);assert_eq!(n[0].byte_len,12);assert_eq!(n[1].offset,12);
    assert_eq!(n[0].instruction,Instruction::NativeImageStore{data:8,coords:[18,17,0],array:false,resource:0,dmask:15});
    assert!(decode(Architecture::Gfx1030,&0xf0201f0au32.to_le_bytes()).is_err());
}

// PHOENIX_FIRST_LIGHT_V15

// Exact observed GFX1030 forms, with register and reserved-bit checks.
// NSA 2D-array addresses have THREE VGPRs, not a contiguous 2D pair.
fn phoenix_v16_decode(first:u32,bytes:&[u8])->Result<Option<(Instruction,u8)>,DecodeErrorKind>{
    // Every mask below fixes the primary opcode (bits 31-26), so a word from
    // another family cannot match: skip the mask chain for it.
    if !matches!(first>>26,0x1f|0x2f|0x35|0x3c){return Ok(None);}
    if first&!0xf00==0xf020102a {
        let second=word(bytes,8)?;let extra=word(bytes,12)?;
        let data=(second>>8)as u8;let resource=(((second>>16)&31)*4)as u8;let dmask=((first>>8)&15)as u8;
        if second&0xffe0_0000!=0||extra>>16!=0||resource>98||dmask==0||u16::from(data)+dmask.count_ones()as u16>256{return Err(unsupported("image_store","NSA array operands"));}
        return Ok(Some((Instruction::NativeImageStore{data,coords:[second as u8,extra as u8,(extra>>8)as u8],array:true,resource,dmask},12)));
    }
    if first&0xffff_ff00==0xd7600000 {
        let second=word(bytes,8)?;let dst=first as u8;let src=second&511;let lane=(second>>9)&511;
        if dst>105||src<256||!(128..=191).contains(&lane)||second>>18!=0{return Err(unsupported("v_readlane_b32","normal SGPR, VGPR and inline lane 0..63 required"));}
        return Ok(Some((Instruction::NativeReadLane{dst,src:src as u8,lane:(lane-128)as u8},8)));
    }
    // CMPX updates EXEC, NOT VCC on RDNA2; only the observed inline-zero form.
    if first&0xfffe_01ff==0x7da40080 {
        return Ok(Some((Instruction::NativeCmpxEqU32{src:((first>>9)&255)as u8},4)));
    }
    if first==0xbefd0380{return Ok(Some((Instruction::NativeNullMove,4)));}
    Ok(None)
}
#[cfg(test)]
#[test]
fn phoenix_v16_observed_forms(){
    let d=|w:&[u32]|decode(Architecture::Gfx1030,&w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>()).unwrap();
    let a=d(&[0xf0201f2a,0x0002040b,0x00000a0c,0xbf810000]);assert_eq!(a[0].byte_len,12);assert_eq!(a[1].offset,12);
    assert_eq!(a[0].instruction,Instruction::NativeImageStore{data:4,coords:[11,12,10],array:true,resource:8,dmask:15});
    assert_eq!(d(&[0xf0201f2a,0x00040411,0x0000160e])[0].instruction,Instruction::NativeImageStore{data:4,coords:[17,14,22],array:true,resource:16,dmask:15});
    assert_eq!(d(&[0xd7600021,0x00010108])[0].instruction,Instruction::NativeReadLane{dst:33,src:8,lane:0});
    assert_eq!(d(&[0xd7600000,0x00010908])[0].instruction,Instruction::NativeReadLane{dst:0,src:8,lane:4});
    assert_eq!(d(&[0xd7600000,0x00017f08])[0].instruction,Instruction::NativeReadLane{dst:0,src:8,lane:63});
    assert_eq!(d(&[0x7da40880])[0].instruction,Instruction::NativeCmpxEqU32{src:4});
    assert_eq!(d(&[0x7da41c80])[0].instruction,Instruction::NativeCmpxEqU32{src:14});
    assert_eq!(d(&[0xbefd0380])[0].instruction,Instruction::NativeNullMove);
    // Each first-failure window in the supplied V15.1 trace, in isolation.
    let windows:&[(&[u32],u8)]=&[
        (&[0xf0201f2a,0x0002040b,0x00000a0c],12),
        (&[0xf0201f2a,0x0006040f,0x00000e10],12),
        (&[0xd7600000,0x00010108],8),
        (&[0xf0201f2a,0x0004040b,0x00000a0c],12),
        (&[0xf0201f2a,0x0004040f,0x00000e10],12),
        (&[0xd7600001,0x00010108],8),
        (&[0xf0201f2a,0x0002040c,0x00000a0d],12),
        (&[0xf0201f2a,0x00040411,0x00001610],12),
        (&[0xd7600002,0x00010108],8),
        (&[0xf0201f2a,0x0002040a,0x0000140b],12),
        (&[0xf0201f2a,0x00040411,0x0000160e],12),
        (&[0xbefd0380],4),
        (&[0xd7600000,0x00010908],8),
        (&[0xd7600021,0x00010108],8),
        (&[0xd7600000,0x00010908],8),
        (&[0xd760001c,0x00010108],8),
        (&[0x7da40880],4),
        (&[0x7da41c80],4),
        (&[0x7da40880],4),
        (&[0x7da40a80],4),
    ];
    for &(words,len) in windows {let raw:Vec<u8>=words.iter().flat_map(|x|x.to_le_bytes()).collect();let item=decode_at(Architecture::Gfx1030,&raw,0).unwrap();assert_eq!(item.byte_len,len);}
    let bad=|w:&[u32]|decode(Architecture::Gfx1030,&w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>()).is_err();
    assert!(bad(&[0xf0201f2a,0x0002040b]));assert!(bad(&[0xf0201f2a,0x0002040b,0x10000]));assert!(bad(&[0xd7600000]));assert!(bad(&[0xd760006a,0x00010108]));
}

// PHOENIX_FIRST_LIGHT_V16

// V17: preserve scalar register classes and immediate VCC selection. The
// older VGPR-only forms remain authoritative for everything else.
fn phoenix_v17_decode(first:u32,bytes:&[u8])->Result<Option<(Instruction,u8)>,DecodeErrorKind>{
    // Every mask below fixes the primary opcode (bits 31-26), so a word from
    // another family cannot match: skip the mask chain for it.
    if first>>26!=0x35{return Ok(None);}
    if first&0xffff_ff00==0xd5030000 {
        let second=word(bytes,8)?;let x=second&511;let y=(second>>9)&511;
        if x<=105&&y<=105&&matches!(second>>18,0|128){
            return Ok(Some((Instruction::NativeScalarAddF32{dst:first as u8,src0:x as u8,src1:y as u8},8)));
        }
    }
    if first&0xffff_ff00==0xd5010000 {
        let second=word(bytes,8)?;let x=second&511;let y=(second>>9)&511;
        if second>>18==106{
            let imm=|v:u32|match v{128..=192=>Some(v-128),193..=208=>Some(192u32.wrapping_sub(v)),_=>phoenix_v13_fp32_inline(v)};
            if let (Some(src0),Some(src1))=(imm(x),imm(y)){
                return Ok(Some((Instruction::NativeCndmaskImmediate{dst:first as u8,src0,src1},8)));
            }
        }
    }
    Ok(None)
}
#[cfg(test)]
#[test]
fn phoenix_v17_observed_vop3(){
    let words:&[(u32,u32)]=&[(0xd5030007,0x00000002),(0xd503000a,0x00000203),(0xd5030007,0x00000404),(0xd5030000,0x00000806),(0xd5030001,0x00000200),(0xd503000a,0x00004223),(0xd5030003,0x00000200),(0xd5030000,0x0000381e),(0xd5010001,0x01a90280),(0xd5010001,0x01a90280)];
    for &(a,b) in words {let raw:Vec<u8>=[a,b,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();let d=decode(Architecture::Gfx1030,&raw).unwrap();assert_eq!(d[0].byte_len,8);assert_eq!(d[1].offset,8);if a&0xffff_ff00==0xd5030000{assert_eq!(d[0].instruction,Instruction::NativeScalarAddF32{dst:a as u8,src0:(b&511)as u8,src1:((b>>9)&511)as u8});}else{assert_eq!(d[0].instruction,Instruction::NativeCndmaskImmediate{dst:1,src0:0,src1:1});}}
    for (a,b) in [(0xd5030107u32,2u32),(0xd5030007,0x80000002),(0xd5010001,0x01ad0280)] {let raw:Vec<u8>=[a,b].into_iter().flat_map(u32::to_le_bytes).collect();assert!(phoenix_v17_decode(a,&raw).unwrap().is_none());}
    let d=decode(Architecture::Gfx1030,&0x7d840c80u32.to_le_bytes()).unwrap();assert!(matches!(d[0].instruction,Instruction::VectorCompare{src0:VectorSource::Immediate(0),src1:6,..}));
    assert!(phoenix_v17_decode(0xd5030007,&0xd5030007u32.to_le_bytes()).is_err());
}

// PHOENIX_FIRST_LIGHT_V17

#[cfg(test)]
#[test]
fn phoenix_v50_wide_smem_and_fma_decode(){
    let code=|ws:&[u32]|ws.iter().flat_map(|w|w.to_le_bytes()).collect::<Vec<_>>();
    for (opcode,count) in [(0xf42c0000u32,8),(0xf4300008,16)] {
        let d=decode(Architecture::Gfx1030,&code(&[opcode,0xfa000040,0xbf810000])).unwrap();
        assert!(matches!(d[0].instruction,Instruction::ScalarBufferLoad{dwords,offset:64,..} if dwords==count));
        assert_eq!(d[1].offset,8);
    }
    let d=decode(Architecture::Gfx1030,&code(&[0xd54b0108,0x20000000|256|(257<<9)|(258<<18),0xbf810000])).unwrap();
    assert_eq!(d[0].instruction,Instruction::NativeFmaF32{dst:8,sources:[VectorSource::Register(0),VectorSource::Register(1),VectorSource::Register(2)],abs:1,neg:1,omod:0,clamp:false});
    let literal=decode(Architecture::Gfx1030,&code(&[0xd54b0008,256|(1<<9)|(255<<18),0x3f800000,0xbf810000])).unwrap();
    assert_eq!(literal[0].byte_len,12);assert_eq!(literal[1].offset,12);
    assert!(decode(Architecture::Gfx1030,&code(&[0xf4300001,0xfa000000])).is_err());
    // PHOENIX_V71_OMOD: CLAMP bit (first bit 15) is now transported.
    assert!(matches!(decode(Architecture::Gfx1030,&code(&[0xd54b8000,0,0xbf810000])).unwrap()[0].instruction,Instruction::NativeFmaF32{clamp:true,omod:0,..}));
    assert!(decode(Architecture::Gfx1030,&code(&[0xd54b0000])).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v51_pair_and_mixed_decode(){
    let raw=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    for (w,dst) in [(0xbe8e047eu32,14),(0xbe84047e,4),(0xbe94047e,20),(0xbea0047e,32),(0xbeb0047e,48)]{
        let d=decode_at(Architecture::Gfx1030,&raw(&[w]),0).unwrap();
        assert_eq!(d.instruction,Instruction::NativeMaskPair{dst,src:126,wqm:false});
    }
    assert_eq!(decode_at(Architecture::Gfx1030,&raw(&[0xbefe0a7e]),0).unwrap().instruction,Instruction::NativeMaskPair{dst:126,src:126,wqm:true});
    assert!(decode_at(Architecture::Gfx1030,&raw(&[0xbe8f047e]),0).is_err());
    assert!(matches!(decode_at(Architecture::Gfx1030,&raw(&[0xf4300100,0xfa000000]),0).unwrap().instruction,Instruction::ScalarBufferLoad{dst:4,dwords:16,..}));
    assert!(decode_at(Architecture::Gfx1030,&raw(&[0xf4300080,0xfa000000]),0).is_err());
    let d=decode_at(Architecture::Gfx1030,&raw(&[0xd5510108,256|(1<<9)|(242<<18)]),0).unwrap();
    assert_eq!(d.instruction,Instruction::NativeFloatTripleMixed{dst:8,sources:[VectorSource::Register(0),VectorSource::Scalar(1),VectorSource::Immediate(0x3f800000)],mode:0,abs:1,neg:0});
}

#[cfg(test)]
#[test]
fn phoenix_v53_pair_logic_decode(){
    let make=|opcode:u32,dst:u8,a:u8,b:u8|opcode|(u32::from(dst)<<16)|(u32::from(b)<<8)|u32::from(a);
    for (op,base) in [(0,0x87800000),(1,0x88800000),(2,0x89800000),(3,0x8a800000)] {
        let word=make(base,126,126,14);
        let d=decode_at(Architecture::Gfx1030,&word.to_le_bytes(),0).unwrap();
        assert_eq!(d.instruction,Instruction::NativeMaskLogic{dst:126,src0:126,src1:14,op});
        assert_eq!(d.byte_len,4);
        assert!(decode_at(Architecture::Gfx1030,&make(base,126,126,15).to_le_bytes(),0).is_err());
    }
}

#[cfg(test)]
#[test]
fn phoenix_v55_operand_forms(){
    let raw=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    let d=|w:&[u32]|decode(Architecture::Gfx1030,&raw(w)).unwrap();
    let n=d(&[0xf0800f08,0x00c01302,0xbf810000]);
    assert_eq!(n[0].instruction,Instruction::NativeImageSample2d{dst:19,coords:[2,3],resource:0,sampler:24,dmask:15});
    assert_eq!(n[1].offset,8);
    let n=d(&[0xf0800f0a,0x00681304,7,0xbf810000]);
    assert_eq!(n[0].instruction,Instruction::NativeImageSample2d{dst:19,coords:[4,7],resource:32,sampler:12,dmask:15});
    assert_eq!(n[1].offset,12);
    assert_eq!(d(&[0x7da40d09])[0].instruction,Instruction::NativeCmpxEqU32Mixed{src0:VectorSource::Register(9),src1:6});
    assert_eq!(d(&[0xf4080314,0,0xbf810000])[0].instruction,Instruction::NativeScalarPointerLoadReg{dst:12,base:40,offset:0,soffset:0,dwords:4});
    assert_eq!(d(&[0xf4080a14,0x02000000])[0].instruction,Instruction::NativeScalarPointerLoadReg{dst:40,base:40,offset:0,soffset:1,dwords:4});
    for w in [&[0xf0800f0a,0x00681304][..],&[0xf0800f0a,0x00681304,0x107],&[0xf0800f08,0x00c013ff],&[0xf4080314],&[0xf4080314,1]] {
        assert!(decode(Architecture::Gfx1030,&raw(w)).is_err(),"{w:x?}");
    }
}

#[cfg(test)]
#[test]
fn phoenix_v58_descriptor_transport_decode(){
    let raw=0xbf808208u32.to_le_bytes();
    let n=decode(Architecture::Gfx1030,&raw).unwrap();
    assert_eq!(n[0].instruction,Instruction::ScalarNop{cycles:0x8208});
    assert!(decode(Architecture::Gfx1030,&0xbf808209u32.to_le_bytes()).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v59_legacy_decode(){
    let raw=|w:&[u32]|w.iter().flat_map(|v|v.to_le_bytes()).collect::<Vec<_>>();
    let n=decode(Architecture::Gfx1030,&raw(&[0xd5070002,0x00000602,0xbf810000])).unwrap();
    assert!(matches!(n[0].instruction,Instruction::VectorFloatAluVop3{dst:2,src0:VectorSource::Scalar(2),src1:VectorSource::Scalar(3),abs:0,neg:0,..}));
    assert_eq!(n[1].offset,8);
    assert!(decode(Architecture::Gfx1030,&raw(&[0xd5070002,0x00040602])).is_err());
}

// PHOENIX_V59_RCP: GFX10 VOP1 opcode 42 (v_rcp_f32).
#[cfg(test)]
#[test]
fn phoenix_v59_rcp_decode() {
    let raw=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    let n=decode(Architecture::Gfx1030,&raw(&[0x7e185404,0xbf810000])).unwrap();
    assert_eq!(n[0].instruction,Instruction::NativeRcpF32{dst:12,src:VectorSource::Scalar(4)});
    assert_eq!(n[1].offset,4);
    let n=decode(Architecture::Gfx1030,&raw(&[0x7e185504])).unwrap();
    assert_eq!(n[0].instruction,Instruction::NativeRcpF32{dst:12,src:VectorSource::Register(4)});
    let n=decode(Architecture::Gfx1030,&raw(&[0x7e1854ff,0x40000000,0xbf810000])).unwrap();
    assert_eq!(n[0].byte_len,8);assert_eq!(n[1].offset,8);
    assert!(decode(Architecture::Gfx1030,&raw(&[0x7e1854ff])).is_err());
}

// PHOENIX_V70_READFIRSTLANE: VOP1 opcode 2 (v_readfirstlane_b32), words
// observed in guest pixel shaders (0x7e000501 family). Selectors use the
// decoder's source convention (256+n = VGPRn, 0..105 = SGPRn).
#[cfg(test)]
#[test]
fn phoenix_v70_readfirstlane_decode() {
    let raw=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    // v_readfirstlane_b32 s1, v1
    let n=decode(Architecture::Gfx1030,&raw(&[0x7e02_0501,0xbf810000])).unwrap();
    assert_eq!(n[0].instruction,Instruction::NativeReadFirstLane{dst:1,src:VectorSource::Register(1)});
    // guest word 0x7e000501: s0, selector 257 -> v1
    let n=decode(Architecture::Gfx1030,&raw(&[0x7e00_0501,0xbf810000])).unwrap();
    assert_eq!(n[0].instruction,Instruction::NativeReadFirstLane{dst:0,src:VectorSource::Register(1)});
    // v_readfirstlane_b32 s1, s6 (scalar selector)
    let n=decode(Architecture::Gfx1030,&raw(&[0x7e02_0406,0xbf810000])).unwrap();
    assert_eq!(n[0].instruction,Instruction::NativeReadFirstLane{dst:1,src:VectorSource::Scalar(6)});
    // literal selector 255 consumes a second word
    let n=decode(Architecture::Gfx1030,&raw(&[0x7e02_04ff,0x3f800000,0xbf810000])).unwrap();
    assert_eq!(n[0].instruction,Instruction::NativeReadFirstLane{dst:1,src:VectorSource::Immediate(0x3f800000)});
    assert_eq!(n[0].byte_len,8);assert_eq!(n[1].offset,8);
    assert!(decode(Architecture::Gfx1030,&raw(&[0x7e02_04ff])).is_err());
}

// PHOENIX_V70_CMP_MIXED: guest cmp_e64 words (0xd4010000/0x40002010):
// sdst=s0 pair, SRC0=Scalar(16), SRC1=Scalar(16) negated (bit30).
#[cfg(test)]
#[test]
fn phoenix_v70_cmp_mixed_decode() {
    let raw=|w:&[u32]|w.iter().flat_map(|x|x.to_le_bytes()).collect::<Vec<_>>();
    let n=decode(Architecture::Gfx1030,&raw(&[0xd4010000,0x40002010,0xbf810000])).unwrap();
    assert_eq!(n[0].instruction,Instruction::NativeCmpVop3Mixed{op:xenora_isa::VectorCompareVop3Op::CmpLtF32,sdst:0,src0:VectorSource::Scalar(16),src1:VectorSource::Scalar(16),abs:0,neg:2});
    assert_eq!(n[0].byte_len,8);assert_eq!(n[1].offset,8);
    // The both-VGPR form keeps the existing VectorCompareVop3 contract.
    let n=decode(Architecture::Gfx1030,&raw(&[0xd401006a,0x02020300,0xbf810000])).unwrap();
    assert!(matches!(n[0].instruction,Instruction::VectorCompareVop3{sdst:106,src0:0,src1:1,..}),"{:?}",n[0].instruction);
}

#[cfg(test)]
#[test]
fn phoenix_v59_masks_decode(){
    let raw=|w:&[u32]|w.iter().flat_map(|v|v.to_le_bytes()).collect::<Vec<_>>();
    let n=decode(Architecture::Gfx1030,&raw(&[0x7c020e80,0x7c080cf2,0xd5010008,0x01a900f2,0xbf810000])).unwrap();
    assert!(matches!(n[0].instruction,Instruction::VectorCompare{src0:VectorSource::Immediate(0),src1:7,..}));
    assert!(matches!(n[1].instruction,Instruction::VectorCompare{src0:VectorSource::Immediate(0x3f800000),src1:6,..}));
    assert_eq!(n[2].instruction,Instruction::NativeCndmaskImmediate{dst:8,src0:0x3f800000,src1:0});
    assert_eq!(n[3].offset,16);
}

#[cfg(test)]
#[test]
fn phoenix_v62_mixed_f32_decode(){
    let raw=|w:&[u32]|w.iter().flat_map(|v|v.to_le_bytes()).collect::<Vec<_>>();
    let n=decode(Architecture::Gfx1030,&raw(&[0xd5040205,0x000208f2,0xbf810000])).unwrap();
    assert_eq!(n[0].instruction,Instruction::NativeBinaryF32Vop3{op:VectorAluVop3Op::SubF32,dst:5,src0:VectorSource::Immediate(0x3f800000),src1:VectorSource::Register(4),abs:2,neg:0,omod:0,clamp:false});
    assert_eq!(n[1].offset,8);
    let n=decode(Architecture::Gfx1030,&raw(&[0xd5040007,0x00002080,0xbf810000])).unwrap();
    assert!(matches!(n[0].instruction,Instruction::NativeBinaryF32Vop3{src0:VectorSource::Immediate(0),src1:VectorSource::Scalar(16),..}));
    // PHOENIX_V71_OMOD: CLAMP bit (first bit 15) is now transported.
    assert!(matches!(decode(Architecture::Gfx1030,&raw(&[0xd5048007,0x00002080,0xbf810000])).unwrap()[0].instruction,Instruction::NativeBinaryF32Vop3{clamp:true,omod:0,..}));
    assert!(matches!(decode(Architecture::Gfx1030,&raw(&[0xd5040007,0x08002080,0xbf810000])).unwrap()[0].instruction,Instruction::NativeBinaryF32Vop3{omod:1,clamp:false,..}));
}

#[cfg(test)]
#[test]
fn phoenix_v63_mixed_bfi_literal(){
    let raw:Vec<u8>=[0xd54a0006u32,0x0411e4ff,0x7fffffff,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let d=decode(Architecture::Gfx1030,&raw).unwrap();
    assert!(matches!(d[0].instruction,Instruction::VectorIntegerMixedVop3{op:VectorIntegerTernaryVop3Op::BfiB32,dst:6,src0:VectorSource::Immediate(0x7fffffff),..}));
    assert_eq!(d[0].byte_len,12);assert_eq!(d[1].offset,12);
    assert!(decode(Architecture::Gfx1030,&raw[..8]).is_err());
}
