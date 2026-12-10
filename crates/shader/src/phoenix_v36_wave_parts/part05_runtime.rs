// PHOENIX_V37_5_WAVE_RUNTIME
/// Explicit immutable raw byte-addressed buffer contract. The caller must
/// establish that this descriptor has raw, unformatted offset-only semantics.
/// Its four exact SGPR words are checked at execution, not inferred from VA.
/// This is deliberately not a general AMD typed/structured descriptor decoder.
#[derive(Clone, Debug)]
pub struct RuntimeRawBuffer {
    pub descriptor: [u32;4],
    pub region: usize,
}

/// Layout for runtime Wave64 inputs. `base.scalar_words` supplies register
/// identities; `base.regions` supplies address and size, not contents. Values
/// are provided to packet() on each dispatch. The layout is part of the PSO.
#[derive(Clone, Debug)]
pub struct RuntimeWaveAbi {
    pub base: Abi,
    pub vgprs: Vec<u8>,
    pub raw_buffers: Vec<RuntimeRawBuffer>,
}
impl RuntimeWaveAbi {
    pub fn validate(&self)->Result<(),String>{
        self.base.validate()?;
        if self.vgprs.is_empty() || self.vgprs.len()>32 || !self.vgprs.contains(&self.base.input) || self.raw_buffers.len()>32 || self.base.regions.len()>32 {
            return Err("V37.5 invalid runtime layout count".into());
        }
        let mut seen=[false;256];
        for &r in &self.vgprs {
            if std::mem::replace(&mut seen[usize::from(r)],true) || self.base.lane==Some(r) || self.base.vertex_id==Some(r) {
                return Err("V37.5 overlapping VGPR inputs".into());
            }
        }
        for (i,b) in self.raw_buffers.iter().enumerate(){
            let r=self.base.regions.get(b.region).ok_or("V37.5 raw region index")?;
            let addr=u64::from(b.descriptor[0]) | (u64::from(b.descriptor[1]&0xffff)<<32);
            if addr!=r.address || addr==0 || self.raw_buffers[..i].iter().any(|old|old.descriptor==b.descriptor) {
                return Err("V37.5 raw descriptor address or duplicate".into());
            }
        }
        Ok(())
    }
    fn scalar_offset(&self)->usize {
        self.base.invocations.div_ceil(64) as usize * 64 * self.vgprs.len()
    }
    fn region_offset(&self,i:usize)->usize {
        self.scalar_offset()+self.base.scalar_words.len()+self.base.regions[..i].iter().map(|r|r.words.len()).sum::<usize>()
    }
    pub fn packet_words(&self)->Result<usize,String>{
        self.validate()?;
        Ok(self.region_offset(self.base.regions.len()))
    }
    /// Row-major per-invocation VGPRs, uniform SGPRs, then immutable regions.
    /// Inactive tail lanes have initialized zero input; the existing EXEC
    /// mask still controls their execution. No data enters generated MSL.
    pub fn packet(&self,vgpr_words:&[u32],scalar_words:&[u32],regions:&[&[u32]])->Result<Vec<u32>,String>{
        let total=self.packet_words()?;
        if vgpr_words.len()!=self.base.invocations as usize*self.vgprs.len() || scalar_words.len()!=self.base.scalar_words.len() || regions.len()!=self.base.regions.len() || regions.iter().zip(&self.base.regions).any(|(data,r)|data.len()!=r.words.len()) {
            return Err("V37.5 runtime packet shape".into());
        }
        let mut result=Vec::new();result.try_reserve_exact(total).map_err(|_|"V37.5 packet allocation")?;
        result.extend_from_slice(vgpr_words);result.resize(self.scalar_offset(),0);
        result.extend_from_slice(scalar_words);
        for r in regions{result.extend_from_slice(r);}
        debug_assert_eq!(result.len(),total);Ok(result)
    }
}

/// Convert a packed four-channel vertex attribute to the exact four VGPR
/// bit patterns. Bounds and byte order are explicit; no implicit float cast
/// for integer formats. Supports the public DXGI 28/30/31/32 formats.
pub fn runtime_packed_rgba8(bytes:&[u8],index:usize,stride:usize,offset:usize,format:u32)->Result<[u32;4],String>{
    if stride==0 || offset.checked_add(4).is_none_or(|end|end>stride){return Err("V37.5 vertex attribute stride".into());}
    let at=index.checked_mul(stride).and_then(|n|n.checked_add(offset)).ok_or("V37.5 vertex offset")?;
    let end=at.checked_add(4).ok_or("V37.5 vertex extent")?;
    let rgba:[u8;4]=bytes.get(at..end).ok_or("V37.5 vertex bounds")?.try_into().unwrap();
    Ok(match format {
        28=>rgba.map(|x|(f32::from(x)/255.0).to_bits()),
        30=>rgba.map(u32::from),
        31=>rgba.map(|x|(f32::from(x as i8)/127.0).max(-1.0).to_bits()),
        32=>rgba.map(|x|i32::from(x as i8) as u32),
        _=>return Err("V37.5 unsupported packed vertex format".into()),
    })
}

pub fn compile_runtime(code:&[u8],abi:&RuntimeWaveAbi)->Result<String,String>{
    if code.is_empty() || code.len()>MAX_CODE || code.len()%4!=0{return Err("invalid native code extent".into());}
    let nodes=xenora_decoder::decode(Architecture::Gfx1030,code).map_err(|e|format!("native decode: {e:?}"))?;
    compile_runtime_decoded(&nodes,abi)
}
pub fn compile_runtime_decoded(nodes:&[DecodedInstruction],abi:&RuntimeWaveAbi)->Result<String,String>{
    abi.validate()?;
    compile_decoded_impl(nodes,&abi.base,Some(abi),None)
}

// The exact descriptor words are matched before accessing a region. This
// supports only explicitly verified raw buffer loads, and refuses typed,
// swizzled, index/stride or out-of-bounds semantics rather than guessing.
fn runtime_raw_load(out:&mut String,abi:&RuntimeWaveAbi,resource:u8,dst:u8,dwords:u8,offset:&str,scalar:bool)->Result<(),String>{
    if resource%4!=0 || resource>100 || abi.raw_buffers.is_empty() || !matches!(dwords,1|2|3|4|8|16) || usize::from(dst)+usize::from(dwords)>(if scalar{106}else{256}){return Err("V37.5 raw load ABI".into());}
    if !scalar{out.push_str("if(active) {\n");}
    writeln!(out,"{{ uint raw_offset={offset}; bool raw_found=false;").unwrap();
    for b in &abi.raw_buffers{
        let r=&abi.base.regions[b.region];
        let checks=(0..4u8).map(|j|Ok(format!("{}==0x{:08x}u",sread(resource+j)?,b.descriptor[usize::from(j)]))).collect::<Result<Vec<_>,String>>()?.join(" && ");
        let size=r.words.len()*4;let width=usize::from(dwords)*4;
        writeln!(out,"if({checks}) {{ raw_found=true;").unwrap();
        if size<width{out.push_str("fault=true;\n");}
        else{
            writeln!(out,"if((raw_offset&3u)!=0u || raw_offset>{}u) fault=true; else {{ uint raw_word=raw_offset/4u;",size-width).unwrap();
            for j in 0..dwords{
                let reg=dst+j;
                if scalar{writeln!(out,"if(pending[{reg}]) fault=true; s[{reg}]=region{}[raw_word+{j}u]; svalid[{reg}]=false; pending[{reg}]=true;",b.region).unwrap();}
                else{writeln!(out,"v[{reg}]=region{}[raw_word+{j}u]; vvalid[{reg}]=true;",b.region).unwrap();}
            }
            out.push_str("}\n");
        }
        out.push_str("}\n");
    }
    out.push_str("if(!raw_found) fault=true; }\n");
    if !scalar{out.push_str("}\n");}
    Ok(())
}


#[cfg(test)]
#[test]
fn phoenix_v37_5_runtime_packet_and_packed_attributes(){
    let mut base=Abi::register(65,0,3);base.scalar_words=vec![(8,0),(9,0)];
    base.regions=vec![Region{address:0x1000,words:vec![0;4]},Region{address:0x2000,words:vec![0;2]}];
    let mut a=RuntimeWaveAbi{base,vgprs:vec![0,1,2,3],raw_buffers:vec![]};
    let input=vec![123;65*4];let p=a.packet(&input,&[1,2],&[&[5,6,7,8],&[9,10]]).unwrap();
    assert_eq!(p.len(),128*4+2+6);assert!(p[65*4..128*4].iter().all(|&x|x==0));assert_eq!(&p[512..],&[1,2,5,6,7,8,9,10]);
    assert!(a.packet(&input,&[1],&[&[5,6,7,8],&[9,10]]).is_err());
    assert!(a.packet(&input,&[1,2],&[&[5,6,7],&[9,10]]).is_err());
    a.vgprs.push(0);assert!(a.validate().is_err());
    let data=[0,127,128,255];
    assert_eq!(runtime_packed_rgba8(&data,0,4,0,30).unwrap(),[0,127,128,255]);
    assert_eq!(runtime_packed_rgba8(&data,0,4,0,32).unwrap(),[0,127,(-128i32)as u32,(-1i32)as u32]);
    assert_eq!(runtime_packed_rgba8(&data,0,4,0,31).unwrap()[2],(-1.0f32).to_bits());
    assert_eq!(runtime_packed_rgba8(&data,0,4,0,28).unwrap()[3],1.0f32.to_bits());
    assert!(runtime_packed_rgba8(&data,1,4,0,28).is_err());assert!(runtime_packed_rgba8(&data,0,4,1,28).is_err());
}
#[cfg(test)]
#[test]
fn phoenix_v37_5_runtime_code_has_no_payload_literals(){
    let mut base=Abi::register(64,0,0);
    base.scalar_words=vec![(8,0xdeadbeef),(9,0)];base.regions=vec![Region{address:0x1000,words:vec![0xcafebabe;4]}];
    let a=RuntimeWaveAbi{base,vgprs:vec![0,1],raw_buffers:vec![]};
    let nodes=[DecodedInstruction{offset:0,byte_len:4,instruction:Instruction::EndProgram}];
    let msl=compile_runtime_decoded(&nodes,&a).unwrap();assert!(!msl.contains("0xdeadbeef"));assert!(!msl.contains("0xcafebabe"));assert!(msl.contains("v[1]=input[gid*2u+1u]"));assert!(msl.contains("region0=input+130u"));
}
