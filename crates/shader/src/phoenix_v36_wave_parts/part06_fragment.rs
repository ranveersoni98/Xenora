// PHOENIX_V37_6_FRAGMENT_BINDINGS
/// Evaluate a complete, explicitly ordered 64-lane fragment wave. The caller
/// supplies already interpolated inputs. This does not invent coverage,
/// helper lanes, derivatives, discard, implicit LOD or rasterization.
/// Position output storage is reused internally as four float color words;
/// this is a separate public ABI, never a vertex position or a presented frame.
#[derive(Clone, Debug)]
pub struct FragmentWaveAbi {
    pub runtime: RuntimeWaveAbi,
    /// Unique (parameter, component) pairs, in packet-column order.
    pub interpolants: Vec<(u8,u8)>,
}
impl FragmentWaveAbi {
    pub fn validate(&self)->Result<(),String>{
        self.runtime.validate()?;
        let a=&self.runtime.base;
        if a.output!=Output::Position || a.invocations%64!=0 || a.vertex_id.is_some() || self.interpolants.len()>32 {
            return Err("V37.6 requires full explicitly ordered fragment waves and four-word color storage".into());
        }
        for (i,&(p,c)) in self.interpolants.iter().enumerate(){
            if p>=8||c>=4||self.interpolants[..i].contains(&(p,c)){return Err("V37.6 invalid/duplicate interpolant".into());}
        }
        Ok(())
    }
    // PHOENIX_V38_AUTHORED_INTEGRATION
    fn interpolant_word_count(&self) -> Result<usize, String> {
        (self.runtime.base.invocations as usize)
            .checked_mul(self.interpolants.len())
            .ok_or_else(|| "V38 interpolant word count overflow".into())
    }

    pub fn packet_words(&self) -> Result<usize, String> {
        self.validate()?;
        self.runtime.packet_words()?.checked_add(self.interpolant_word_count()?)
            .ok_or_else(|| "V38 fragment packet overflow".into())
    }

    pub fn packet(&self, vgprs: &[u32], sgprs: &[u32], regions: &[&[u32]], interpolated: &[f32]) -> Result<Vec<u32>, String> {
        let packet = self.runtime.packet(vgprs, sgprs, regions)?;
        self.packet_from_runtime(packet, interpolated)
    }

    /// Extend an already assembled runtime packet. This is a transport helper,
    /// not a rasterizer: interpolation and ordering must be supplied by caller.
    pub fn packet_from_runtime(&self, mut packet: Vec<u32>, interpolated: &[f32]) -> Result<Vec<u32>, String> {
        let total = self.packet_words()?;
        if packet.len() != self.runtime.packet_words()? {
            return Err("V38 runtime packet extent mismatch".into());
        }
        if interpolated.len() != self.interpolant_word_count()? || interpolated.iter().any(|v| !v.is_finite()) {
            return Err("V38 interpolant extent/nonfinite value".into());
        }
        let extra = total.checked_sub(packet.len()).ok_or("V38 packet extent underflow")?;
        packet.try_reserve_exact(extra).map_err(|_| "V38 fragment packet allocation")?;
        packet.extend(interpolated.iter().map(|v| v.to_bits()));
        Ok(packet)
    }
    pub fn read_colors(&self,words:&[u32])->Result<Vec<[f32;4]>,String>{
        self.validate()?;
        if words.len()!=self.runtime.base.invocations as usize*4{return Err("V37.6 color readback extent".into());}
        words.chunks_exact(4).map(|x|{
            let rgba=std::array::from_fn(|i|f32::from_bits(x[i]));
            if rgba.iter().any(|v|!v.is_finite()){Err("V37.6 fragment execution fault or nonfinite color".into())}else{Ok(rgba)}
        }).collect()
    }
}
pub fn compile_fragment_runtime(code:&[u8],abi:&FragmentWaveAbi)->Result<String,String>{
    if code.is_empty()||code.len()>MAX_CODE||code.len()%4!=0{return Err("V37.6 invalid code extent".into());}
    let nodes=xenora_decoder::decode(Architecture::Gfx1030,code).map_err(|e|format!("native decode: {e:?}"))?;
    compile_fragment_runtime_decoded(&nodes,abi)
}
pub fn compile_fragment_runtime_decoded(nodes:&[DecodedInstruction],abi:&FragmentWaveAbi)->Result<String,String>{
    abi.validate()?;
    if !nodes.iter().any(|d|matches!(d.instruction,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},..}|Instruction::NativeCompressedExport{target:0,done:true,valid_mask:true,..})){
        return Err("V37.6 fragment MRT0 export missing".into());
    }
    compile_decoded_impl(nodes,&abi.runtime.base,Some(&abi.runtime),Some(abi))
}

#[cfg(test)]
#[test]
fn phoenix_v37_6_fragment_codegen_and_packet(){
    let a=FragmentWaveAbi{runtime:RuntimeWaveAbi{base:Abi::position(64,0),vgprs:vec![0],raw_buffers:vec![]},interpolants:vec![(0,0),(0,1)]};
    let node=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[node(0,Instruction::InterpolateMove{dst:8,parameter:2,attribute:0,component:0}),node(4,Instruction::InterpolateMove{dst:9,parameter:2,attribute:0,component:1}),node(8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[8,9,8,9]}),node(12,Instruction::EndProgram)];
    let msl=compile_fragment_runtime_decoded(&nodes,&a).unwrap();assert!(msl.contains("input[64u+gid*2u+0u]"));assert!(msl.contains("exported=true"));
    let p=a.packet(&[0;64],&[],&[],&[0.25;128]).unwrap();assert_eq!(p.len(),192);assert_eq!(p[64],0.25f32.to_bits());
    assert!(a.packet(&[0;64],&[],&[],&[0.25;127]).is_err());
    let mut bad=a.clone();bad.interpolants.pop();assert!(compile_fragment_runtime_decoded(&nodes,&bad).is_err());
    assert!(compile_runtime_decoded(&nodes,&a.runtime).is_err());
    let mut bad=a.clone();bad.runtime.base.invocations=63;assert!(bad.validate().is_err());
    assert!(a.read_colors(&[0x7fc00000;256]).is_err());
}


#[cfg(test)]
#[test]
fn phoenix_v38_fragment_packet_transport() {
    let a = FragmentWaveAbi {
        runtime: RuntimeWaveAbi { base: Abi::position(64, 0), vgprs: vec![0], raw_buffers: vec![] },
        interpolants: vec![(0, 0), (0, 1)],
    };
    let v = [0u32; 64];
    let data: Vec<f32> = (0..64).flat_map(|i| [i as f32 / 64.0, 0.25]).collect();
    let prefix = a.runtime.packet(&v, &[], &[]).unwrap();
    let result = a.packet_from_runtime(prefix.clone(), &data).unwrap();
    assert_eq!(result, a.packet(&v, &[], &[], &data).unwrap());
    assert_eq!(&result[..prefix.len()], prefix.as_slice());
    assert_eq!(result.len(), a.packet_words().unwrap());
    for (i, value) in data.iter().enumerate() {
        assert_eq!(result[prefix.len() + i], value.to_bits());
    }
    assert!(a.packet_from_runtime(prefix[..63].to_vec(), &data).is_err());
    let mut long = prefix.clone(); long.push(0);
    assert!(a.packet_from_runtime(long, &data).is_err());
    assert!(a.packet_from_runtime(prefix.clone(), &data[..127]).is_err());
    let mut invalid = data.clone(); invalid[13] = f32::INFINITY;
    assert!(a.packet_from_runtime(prefix.clone(), &invalid).is_err());
    let mut duplicated = a.clone(); duplicated.interpolants[1] = (0, 0);
    assert!(duplicated.packet_from_runtime(prefix.clone(), &data).is_err());
    let mut no_interpolation = a.clone(); no_interpolation.interpolants.clear();
    assert_eq!(no_interpolation.packet_from_runtime(prefix.clone(), &[]).unwrap(), prefix);
    assert!(a.read_colors(&[0; 255]).is_err());
    assert!(a.read_colors(&[f32::INFINITY.to_bits(); 256]).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v55_wave_dynamic_load_and_cmpx(){
    let mut abi=Abi::register(64,0,0);
    abi.scalar_words=vec![(8,0x1000),(9,0),(2,4)];
    abi.regions=vec![Region{address:0x1000,words:vec![11,22,33,44]}];
    let d=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[
        d(0,Instruction::NativeScalarPointerLoadReg{dst:12,base:8,offset:0,soffset:2,dwords:1}),
        d(4,Instruction::WaitScalarLoad),
        d(8,Instruction::NativeCmpxEqU32Mixed{src0:VectorSource::Scalar(12),src1:0}),
        d(12,Instruction::EndProgram),
    ];
    let msl=compile_decoded(&nodes,&abi).unwrap();
    assert!(msl.contains("ulong delta=ulong("));
    assert!(msl.contains("pass=(a==b)"));
    assert!(msl.contains("address+=delta"));
}
