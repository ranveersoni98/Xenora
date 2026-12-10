// PHOENIX_FIRST_LIGHT_V16

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct V17DirectRoot {pub root_slot:u8,pub register:u32,pub address:u64,pub bytes:u64,pub writable:bool}
impl NativeRecordCensus {
    /// Verify normal direct buffer roots against the bound values and guest
    /// address space. No attempt to synthesize native T#/S# encodings.
    pub fn validate_v17_direct_roots(&self,values:&[V14RootValue],spans:&[V17DirectRoot],m:&crate::memory::GuestMemory)->Result<Vec<V17DirectRoot>,&'static str>{
        if values.len()>4096||spans.len()>256{return Err("direct root count");}
        let mut out=Vec::new();
        for r in self.roots.iter().filter(|r|r.kind==1){
            if r.words!=2{return Err("direct root address width");}
            let mut v=values.iter().filter(|v|v.root_slot==r.root_slot&&v.register==r.register&&v.table_offset_dwords==r.table_offset_dwords);
            let v0=v.next().ok_or("missing direct root value")?;if v.next().is_some()||v0.words.len()!=2{return Err("ambiguous direct root address");}
            let address=u64::from(v0.words[0])|(u64::from(v0.words[1])<<32);
            let mut p=spans.iter().filter(|p|p.root_slot==r.root_slot&&p.register==r.register);
            let p0=p.next().ok_or("missing direct root extent")?;
            if p.next().is_some()||address!=p0.address||address==0||address%4!=0||p0.bytes==0||address.checked_add(p0.bytes).is_none(){return Err("invalid direct root extent");}
            let len=usize::try_from(p0.bytes).map_err(|_|"direct root size")?;
            if !m.cxxviii_is_physical_span(address,p0.bytes)&&m.clxxvii_sparse_backing(address,p0.bytes).is_none(){return Err("direct root backing not live");}
            if m.validate_access(address,len,"read").is_err(){return Err("direct root backing not readable");}
            if p0.writable&&m.check_write(address,len).is_err(){return Err("direct root backing not writable");}
            out.push(p0.clone());
        }
        Ok(out)
    }
}
#[cfg(test)]
#[test]
fn phoenix_v17_direct_root_refuses_unmapped_address(){
    let r=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:1,resource_count:0,vgprs:8,roots:vec![NativeRootBinding{kind:1,table_offset_dwords:0,words:2,register:0,user_data:8,root_slot:0}],used:vec![]};
    let v=V14RootValue{root_slot:0,table_offset_dwords:0,register:0,words:vec![0x1000,0]};
    let p=V17DirectRoot{root_slot:0,register:0,address:0x1000,bytes:64,writable:false};let m=crate::memory::GuestMemory::new();
    assert!(r.validate_v17_direct_roots(&[v.clone()],&[p.clone()],&m).is_err());assert!(r.validate_v17_direct_roots(&[v.clone()],&[],&m).is_err());
    let mut m=crate::memory::GuestMemory::new();m.wave48_configure_gpu_va(4).unwrap();let base=m.wave49_commit_gpu_va(0x200000).unwrap();
    let v=V14RootValue{words:vec![base as u32,(base>>32)as u32],..v};let p=V17DirectRoot{address:base,writable:true,..p};
    assert_eq!(r.validate_v17_direct_roots(&[v.clone()],&[p.clone()],&m).unwrap(),vec![p]);
    for stage in ["LS","HS","ES","GS","MS"] {let mut record=r.clone();record.slot=stage;let (bank,_) = record.resolve_v14_tables(&[v.clone()],&[],|_,_|panic!("direct root has no table" )).unwrap();assert_eq!(bank[16],Some(base as u32));assert_eq!(bank[17],Some((base>>32)as u32));assert_eq!(bank[8],None);}
}

// PHOENIX_FIRST_LIGHT_V17

/// Validated values from the caller's current root state. Retains direct GPU
/// addresses separately from native descriptor words and immediate samplers.
#[derive(Clone,Debug)]
pub struct V18ResolvedBindings {pub sgprs:[Option<u32>;106],pub tables:Vec<V14Descriptor>,pub direct:Vec<V17DirectRoot>,pub samplers:Vec<V16StaticSampler>}
impl NativeRecordCensus {
    pub fn resolve_v18_bindings(&self,roots:&[V14RootValue],tables:&[V14Table],samplers:&[V16StaticSampler],direct:&[V17DirectRoot],m:&crate::memory::GuestMemory)->Result<V18ResolvedBindings,&'static str>{
        if self.used.len()>4096||self.roots.len()>4096{return Err("native binding count");}
        let direct=self.validate_v17_direct_roots(roots,direct,m)?;
        // Do not feed direct SRV/CBV/UAV roots through table pointer decoding.
        for u in self.used.iter().filter(|u|u.root_kind==1){
            if !matches!(u.kind,0|2|3)||!direct.iter().any(|d|d.root_slot==u.root_slot&&d.register==u.register&&(u.kind!=3||d.writable)){return Err("direct resource has no compatible live extent");}
        }
        let mut record=self.clone();record.used.retain(|u|u.root_kind!=1);
        let (sgprs,tables,samplers)=record.resolve_v16_table_and_static(roots,tables,samplers,m)?;
        Ok(V18ResolvedBindings{sgprs,tables,direct,samplers})
    }
}
#[cfg(test)]
#[test]
fn phoenix_v18_unified_direct_and_static(){
    let mut m=crate::memory::GuestMemory::new();m.wave48_configure_gpu_va(4).unwrap();let base=m.wave49_commit_gpu_va(0x200000).unwrap();
    let r=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:2,resource_count:2,vgprs:8,roots:vec![NativeRootBinding{kind:1,table_offset_dwords:0,words:2,register:0,user_data:8,root_slot:0},NativeRootBinding{kind:4,table_offset_dwords:0,words:0,register:3,user_data:0,root_slot:11}],used:vec![NativeUsedBinding{kind:0,root_kind:1,table_offset_dwords:0,register:0,stride:1,descriptor_words:4,user_data:8,root_slot:0},NativeUsedBinding{kind:1,root_kind:4,table_offset_dwords:0,register:3,stride:0,descriptor_words:4,user_data:0,root_slot:11}]};
    let roots=[V14RootValue{root_slot:0,table_offset_dwords:0,register:0,words:vec![base as u32,(base>>32)as u32]}];let d=[V17DirectRoot{root_slot:0,register:0,address:base,bytes:64,writable:false}];let samplers=[V16StaticSampler{root_slot:11,register:3,words:[1,2,3,4]}];
    let b=r.resolve_v18_bindings(&roots,&[],&samplers,&d,&m).unwrap();assert_eq!(b.direct.len(),1);assert_eq!(b.samplers.len(),1);assert_eq!(b.sgprs[8],Some(base as u32));assert!(b.tables.is_empty());assert!(r.resolve_v18_bindings(&roots,&[],&samplers,&[],&m).is_err());
}

// PHOENIX_FIRST_LIGHT_V18

// PHOENIX_FIRST_LIGHT_V23


/// A validated metadata-only plan for one shader stage. Descriptor words are
/// still resolved at execution time from the actual bound resource storage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoenixV373ResourcePlan {
    pub tables: Vec<(u8,u32)>, // root slot, minimum dword extent
    pub direct: Vec<(u8,u32)>, // root slot, register
    pub static_samplers: Vec<(u8,u32)>,
}

impl NativeRecordCensus {
    pub fn phoenix_v373_resource_plan(&self) -> Result<PhoenixV373ResourcePlan,&'static str> {
        use std::collections::{BTreeMap,BTreeSet};
        if !matches!(self.slot,"VS"|"PS"|"CS") || self.roots.len()>4096 || self.used.len()>4096 ||
           self.root_count as usize!=self.roots.len() || self.resource_count as usize!=self.used.len() {
            return Err("V37.3 stage/count mismatch");
        }
        let mut tables=BTreeMap::<u8,u32>::new();
        let mut direct=BTreeSet::<(u8,u32)>::new();
        let mut static_samplers=BTreeSet::<(u8,u32)>::new();
        let mut ranges=BTreeMap::<u8,Vec<(u32,u32,&NativeUsedBinding)>>::new();
        for u in &self.used {
            if !matches!(u.descriptor_words,4|8) || !matches!(u.kind,0..=3) {
                return Err("V37.3 unsupported resource kind/width");
            }
            let mut roots=self.roots.iter().filter(|r|r.kind==u32::from(u.root_kind) && r.root_slot==u.root_slot && r.register==u.register && r.table_offset_dwords==u.table_offset_dwords && r.user_data==u.user_data);
            let r=roots.next().ok_or("V37.3 used resource has no matching root record")?;
            if roots.next().is_some(){return Err("V37.3 ambiguous root record");}
            match u.root_kind {
                1 if r.words==2 && r.table_offset_dwords==0 && u.kind!=1 => {
                    direct.insert((u.root_slot,u.register));
                }
                // A caller-authored two-dword table address is supported only
                // with the live pointer/extent checks in the resolver below.
                // The existing one-dword token contract is unchanged.
                3 if matches!(r.words,1|2) => {
                    let end=u.table_offset_dwords.checked_add(u32::from(u.descriptor_words)).ok_or("V37.3 descriptor overflow")?;
                    if end>4*1024*1024 {return Err("V37.3 descriptor range exceeds 16 MiB");}
                    let previous=ranges.entry(u.root_slot).or_default();
                    for &(start,stop,old) in previous.iter(){
                        if start<end && u.table_offset_dwords<stop && old!=u {
                            return Err("V37.3 overlapping incompatible descriptors");
                        }
                    }
                    previous.push((u.table_offset_dwords,end,u));
                    tables.entry(u.root_slot).and_modify(|n|*n=(*n).max(end)).or_insert(end);
                }
                4 if r.words==0 && u.kind==1 && u.descriptor_words==4 => {
                    static_samplers.insert((u.root_slot,u.register));
                }
                _=>return Err("V37.3 unimplemented native resource root form"),
            }
        }
        Ok(PhoenixV373ResourcePlan {tables:tables.into_iter().collect(),direct:direct.into_iter().collect(),static_samplers:static_samplers.into_iter().collect()})
    }

    /// Resolve the complete live descriptor set using the existing V18
    /// memory authority, after checking the per-stage minimum table extents.
    /// This does not invent descriptor data or claim a shader was dispatched.
    pub fn phoenix_v373_resolve_resources(&self,roots:&[V14RootValue],tables:&[V14Table],samplers:&[V16StaticSampler],direct:&[V17DirectRoot],m:&crate::memory::GuestMemory)->Result<V18ResolvedBindings,&'static str>{
        let p=self.phoenix_v373_resource_plan()?;
        for &(slot,words) in &p.tables {
            let mut found=tables.iter().filter(|t|t.root_slot==slot);
            let t=found.next().ok_or("V37.3 required table missing")?;
            if found.next().is_some() || t.dwords<words {return Err("V37.3 ambiguous/short table");}
            // PHOENIX_V42_SLOT86_RESOURCE: do not treat a two-word address as
            // an opaque one-word token. Require the actual caller-bound table
            // pointer for every associated root record; V15 checks mapped backing.
            for r in self.roots.iter().filter(|r|r.kind==3 && r.root_slot==slot && r.words==2) {
                let mut values=roots.iter().filter(|v|v.root_slot==r.root_slot &&
                    v.register==r.register && v.table_offset_dwords==r.table_offset_dwords);
                let v=values.next().ok_or("V42 missing two-word table address")?;
                if values.next().is_some() || v.words.len()!=2 {
                    return Err("V42 ambiguous or invalid two-word table address");
                }
                let address=u64::from(v.words[0]) | (u64::from(v.words[1])<<32);
                if address==0 || address!=t.gpu_base || address%4!=0 {
                    return Err("V42 table address differs from live bound table");
                }
            }
        }
        for &(slot,reg) in &p.direct {
            if direct.iter().filter(|d|d.root_slot==slot&&d.register==reg).count()!=1{return Err("V37.3 required direct resource missing/ambiguous");}
        }
        for &(slot,reg) in &p.static_samplers {
            if samplers.iter().filter(|s|s.root_slot==slot&&s.register==reg).count()!=1{return Err("V37.3 required static sampler missing/ambiguous");}
        }
        self.resolve_v18_bindings(roots,tables,samplers,direct,m)
    }
}

#[cfg(test)]
#[test]
fn phoenix_v37_3_multi_resource_metadata_plan(){
    let make=|kind:u8,root_kind:u8,offset:u32,register:u32,words:u8,user_data:u8,root_slot:u8| NativeUsedBinding{kind,root_kind,table_offset_dwords:offset,register,stride:0,descriptor_words:words,user_data,root_slot};
    let used=vec![make(0,3,0,10,8,4,0),make(3,3,8,11,8,4,0),make(2,3,16,12,4,4,0),make(1,4,0,3,4,0,1),make(0,1,0,4,4,8,2)];
    let roots=used.iter().map(|u|NativeRootBinding{kind:u32::from(u.root_kind),table_offset_dwords:u.table_offset_dwords,words:match u.root_kind{1=>2,3=>1,_=>0},register:u.register,user_data:u.user_data,root_slot:u.root_slot}).collect();
    let mut r=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:5,resource_count:5,roots,used,vgprs:8};
    let p=r.phoenix_v373_resource_plan().unwrap();
    assert_eq!(p.tables,vec![(0,20)]);assert_eq!(p.direct,vec![(2,4)]);assert_eq!(p.static_samplers,vec![(1,3)]);
    let mut m=crate::memory::GuestMemory::new();
    assert!(r.phoenix_v373_resolve_resources(&[],&[V14Table{root_slot:0,gpu_base:0x1000,dwords:19}],&[],&[],&m).is_err());
    m.wave48_configure_gpu_va(4).unwrap();
    let base=m.wave49_commit_gpu_va(0x200000).unwrap();
    let table_words:Vec<u32>=(0..20).map(|i|0x100+i).collect();
    let bytes:Vec<u8>=table_words.iter().flat_map(|x|x.to_le_bytes()).collect();
    m.write_bytes(base,&bytes).unwrap();
    let address=base+4096;
    let values=vec![V14RootValue{root_slot:0,table_offset_dwords:0,register:10,words:vec![17]},
        V14RootValue{root_slot:0,table_offset_dwords:8,register:11,words:vec![17]},
        V14RootValue{root_slot:0,table_offset_dwords:16,register:12,words:vec![17]},
        V14RootValue{root_slot:2,table_offset_dwords:0,register:4,words:vec![address as u32,(address>>32)as u32]}];
    let table=V14Table{root_slot:0,gpu_base:base,dwords:20};
    let direct=V17DirectRoot{root_slot:2,register:4,address,bytes:64,writable:false};
    let sampler=V16StaticSampler{root_slot:1,register:3,words:[1,2,3,4]};
    let result=r.phoenix_v373_resolve_resources(&values,&[table],&[sampler],&[direct],&m).unwrap();
    assert_eq!(result.sgprs[4],Some(17));assert_eq!(result.sgprs[8],Some(address as u32));
    assert_eq!(result.tables.len(),3);assert_eq!(result.tables[0].words,table_words[0..8]);
    assert_eq!(result.tables[1].words,table_words[8..16]);assert_eq!(result.tables[2].words,table_words[16..20]);
    assert_eq!(result.direct.len(),1);assert_eq!(result.samplers.len(),1);
    r.used[1].table_offset_dwords=4;r.roots[1].table_offset_dwords=4;
    assert_eq!(r.phoenix_v373_resource_plan().unwrap_err(),"V37.3 overlapping incompatible descriptors");
    r.used[1].table_offset_dwords=8;r.roots[1].table_offset_dwords=8;
    r.used[0].register=99;
    assert!(r.phoenix_v373_resource_plan().is_err());
}


// PHOENIX_V37_6_FRAGMENT_BINDINGS
/// A caller-verified raw buffer view. This is not a typed RDNA descriptor
/// decoder. The byte extent and raw semantics must be established from the
/// live resource/view contract, not inferred from opaque descriptor words.
#[derive(Clone,Debug)]
pub struct V376RawView {
    pub root_slot:u8,pub register:u32,pub table_offset_dwords:u32,
    pub address:u64,pub bytes:u64,
}
#[derive(Clone,Debug)]
pub struct V376WaveSnapshot {
    pub layout:xenora_shader::phoenix_v36_wave::RuntimeWaveAbi,
    pub resolved:V18ResolvedBindings,
}
impl V376WaveSnapshot {
    pub fn packet(&self,vgprs:&[u32])->Result<Vec<u32>,String>{
        let sgprs:Vec<_>=self.layout.base.scalar_words.iter().map(|&(_,v)|v).collect();
        let regions:Vec<_>=self.layout.base.regions.iter().map(|r|r.words.as_slice()).collect();
        self.layout.packet(vgprs,&sgprs,&regions)
    }
}
fn v376_snapshot_region(regions:&mut Vec<xenora_shader::phoenix_v36_wave::Region>,memory:&crate::memory::GuestMemory,address:u64,bytes:u64)->Result<usize,String>{
    if address==0||address%4!=0||bytes==0||bytes%4!=0||bytes>32768{return Err("V37.6 immutable snapshot extent".into());}
    let end=address.checked_add(bytes).ok_or("V37.6 region overflow")?;
    for (i,r) in regions.iter().enumerate(){
        let stop=r.address.checked_add(r.words.len() as u64*4).ok_or("V37.6 existing region overflow")?;
        if r.address==address&&stop==end{return Ok(i);}
        if address<stop&&r.address<end{return Err("V37.6 overlapping snapshot regions".into());}
    }
    if regions.len()>=32||regions.iter().map(|r|r.words.len()).sum::<usize>()+bytes as usize/4>8192{return Err("V37.6 snapshot budget".into());}
    if !memory.cxxviii_is_physical_span(address,bytes)&&memory.clxxvii_sparse_backing(address,bytes).is_none(){return Err("V37.6 resource backing not live".into());}
    memory.validate_access(address,bytes as usize,"read").map_err(|_|"V37.6 resource not readable")?;
    let mut raw=vec![0u8;bytes as usize];memory.read_bytes(address,&mut raw).map_err(|_|"V37.6 resource snapshot read")?;
    let words=raw.chunks_exact(4).map(|b|u32::from_le_bytes(b.try_into().unwrap())).collect();
    let i=regions.len();regions.push(xenora_shader::phoenix_v36_wave::Region{address,words});Ok(i)
}
impl NativeRecordCensus {
    /// Resolve actual mapped table/direct-root data and build a V37.5 packet
    /// layout. Caller supplies recorded stage bindings, proven raw view
    /// extents and vertex/fragment input registers. No implicit table pointer
    /// encoding or fabricated descriptor; writable resources are unsupported.
    #[allow(clippy::too_many_arguments)]
    pub fn phoenix_v376_wave_snapshot(&self,roots:&[V14RootValue],tables:&[V14Table],samplers:&[V16StaticSampler],direct:&[V17DirectRoot],raw:&[V376RawView],memory:&crate::memory::GuestMemory,mut base:xenora_shader::phoenix_v36_wave::Abi,vgprs:Vec<u8>)->Result<V376WaveSnapshot,String>{
        use xenora_shader::phoenix_v36_wave::{RuntimeRawBuffer,RuntimeWaveAbi};
        if self.wave32||!base.regions.is_empty()||!base.scalar_words.is_empty()||raw.len()>32||direct.iter().any(|d|d.writable)||self.used.iter().any(|u|u.kind==3){return Err("V37.6 unsupported mutable resource or wave/layout mode".into());}
        let resolved=self.phoenix_v373_resolve_resources(roots,tables,samplers,direct,memory)?;
        base.scalar_words=resolved.sgprs.iter().enumerate().filter_map(|(i,v)|v.map(|w|(i as u8,w))).collect();
        let mut regions=Vec::new();let mut raw_buffers=Vec::new();
        for t in tables{v376_snapshot_region(&mut regions,memory,t.gpu_base,u64::from(t.dwords)*4)?;}
        for d in &resolved.direct{v376_snapshot_region(&mut regions,memory,d.address,d.bytes)?;}
        for view in raw{
            let mut matches=resolved.tables.iter().filter(|d|d.metadata.root_slot==view.root_slot&&d.metadata.register==view.register&&d.metadata.table_offset_dwords==view.table_offset_dwords&&d.metadata.kind==0&&d.metadata.descriptor_words==4);
            let desc=matches.next().ok_or("V37.6 raw view missing from resolved descriptors")?;
            if matches.next().is_some(){return Err("V37.6 ambiguous raw view".into());}
            let descriptor:[u32;4]=desc.words.as_slice().try_into().map_err(|_|"V37.6 descriptor width")?;
            let address=u64::from(descriptor[0])|(u64::from(descriptor[1]&65535)<<32);
            if address!=view.address{return Err("V37.6 raw view address mismatch".into());}
            let region=v376_snapshot_region(&mut regions,memory,view.address,view.bytes)?;
            raw_buffers.push(RuntimeRawBuffer{descriptor,region});
        }
        base.regions=regions;
        let layout=RuntimeWaveAbi{base,vgprs,raw_buffers};layout.validate()?;
        Ok(V376WaveSnapshot{layout,resolved})
    }
}
#[cfg(test)]
#[test]
fn phoenix_v37_6_live_snapshot_refresh(){
    use xenora_shader::phoenix_v36_wave::Abi;
    let mut m=crate::memory::GuestMemory::new();m.wave48_configure_gpu_va(4).unwrap();let base=m.wave49_commit_gpu_va(0x200000).unwrap();
    let record=NativeRecordCensus{slot:"VS",code_offset:0,code_size:4,wave32:false,root_count:1,resource_count:1,vgprs:8,
        roots:vec![NativeRootBinding{kind:1,table_offset_dwords:0,words:2,register:0,user_data:8,root_slot:0}],
        used:vec![NativeUsedBinding{kind:0,root_kind:1,table_offset_dwords:0,register:0,stride:0,descriptor_words:4,user_data:8,root_slot:0}]};
    let roots=[V14RootValue{root_slot:0,table_offset_dwords:0,register:0,words:vec![base as u32,(base>>32)as u32]}];
    let spans=[V17DirectRoot{root_slot:0,register:0,address:base,bytes:16,writable:false}];
    m.write_bytes(base,&[1,0,0,0,2,0,0,0,3,0,0,0,4,0,0,0]).unwrap();
    let x=record.phoenix_v376_wave_snapshot(&roots,&[],&[],&spans,&[],&m,Abi::register(64,0,0),vec![0]).unwrap();
    assert_eq!(&x.packet(&[0;64]).unwrap()[66..],&[1,2,3,4]);
    m.write_bytes(base,&9u32.to_le_bytes()).unwrap();
    let y=record.phoenix_v376_wave_snapshot(&roots,&[],&[],&spans,&[],&m,Abi::register(64,0,0),vec![0]).unwrap();
    assert_eq!(&y.packet(&[0;64]).unwrap()[66..],&[9,2,3,4]);assert_eq!(x.packet(&[0;64]).unwrap()[66],1);
    let mut bad=spans.clone();bad[0].writable=true;assert!(record.phoenix_v376_wave_snapshot(&roots,&[],&[],&bad,&[],&m,Abi::register(64,0,0),vec![0]).is_err());
}


// PHOENIX_V38_AUTHORED_INTEGRATION
/// An immutable, explicitly authored fragment input snapshot. Does not
/// establish raster coverage, helper lanes or derivatives. Recreate after
/// relevant resource updates. No implicit writable resource support.
#[derive(Clone, Debug)]
pub struct V38FragmentSnapshot {
    pub wave: V376WaveSnapshot,
    interpolants: Vec<(u8, u8)>,
}

impl V38FragmentSnapshot {
    pub fn abi(&self) -> Result<xenora_shader::phoenix_v36_wave::FragmentWaveAbi, String> {
        let abi = xenora_shader::phoenix_v36_wave::FragmentWaveAbi {
            runtime: self.wave.layout.clone(),
            interpolants: self.interpolants.clone(),
        };
        abi.validate()?;
        Ok(abi)
    }

    pub fn packet(&self, vgprs: &[u32], interpolated: &[f32]) -> Result<Vec<u32>, String> {
        self.abi()?.packet_from_runtime(self.wave.packet(vgprs)?, interpolated)
    }
}

impl NativeRecordCensus {
    /// Authored-stage bridge: resolve actual read-only resources before
    /// assembling transport inputs. Reject other stages and unknown bindings.
    #[allow(clippy::too_many_arguments)]
    pub fn phoenix_v38_fragment_snapshot(
        &self, roots: &[V14RootValue], tables: &[V14Table],
        samplers: &[V16StaticSampler], direct: &[V17DirectRoot], raw: &[V376RawView],
        memory: &crate::memory::GuestMemory, base: xenora_shader::phoenix_v36_wave::Abi,
        vgprs: Vec<u8>, interpolants: Vec<(u8, u8)>,
    ) -> Result<V38FragmentSnapshot, String> {
        if self.slot != "PS" { return Err("V38 expected pixel stage".into()); }
        let wave = self.phoenix_v376_wave_snapshot(roots, tables, samplers, direct, raw, memory, base, vgprs)?;
        let result = V38FragmentSnapshot { wave, interpolants };
        result.abi()?;
        Ok(result)
    }
}

#[cfg(test)]
#[test]
fn phoenix_v38_fragment_snapshot_refresh_and_reject() {
    use xenora_shader::phoenix_v36_wave::Abi;
    let mut m = crate::memory::GuestMemory::new();
    m.wave48_configure_gpu_va(4).unwrap();
    let addr = m.wave49_commit_gpu_va(0x200000).unwrap();
    let mut r = NativeRecordCensus {
        slot: "PS", code_offset: 0, code_size: 4, wave32: false,
        root_count: 1, resource_count: 1, vgprs: 8,
        roots: vec![NativeRootBinding { kind: 1, table_offset_dwords: 0, words: 2, register: 0, user_data: 8, root_slot: 0 }],
        used: vec![NativeUsedBinding { kind: 0, root_kind: 1, table_offset_dwords: 0, register: 0, stride: 0, descriptor_words: 4, user_data: 8, root_slot: 0 }],
    };
    let roots = [V14RootValue { root_slot: 0, table_offset_dwords: 0, register: 0, words: vec![addr as u32, (addr >> 32) as u32] }];
    let spans = [V17DirectRoot { root_slot: 0, register: 0, address: addr, bytes: 16, writable: false }];
    let v = [0u32; 64];
    let varying = [0.25f32; 64];
    let capture = |rec: &NativeRecordCensus, mem: &crate::memory::GuestMemory| {
        rec.phoenix_v38_fragment_snapshot(&roots, &[], &[], &spans, &[], mem, Abi::position(64, 0), vec![0], vec![(0, 0)])
    };
    m.write_bytes(addr, &[1,0,0,0,2,0,0,0,3,0,0,0,4,0,0,0]).unwrap();
    let a = capture(&r, &m).unwrap();
    let first = a.packet(&v, &varying).unwrap();
    let prefix = a.wave.packet(&v).unwrap();
    assert_eq!(&first[..prefix.len()], prefix.as_slice());
    assert_eq!(&prefix[prefix.len()-4..], &[1,2,3,4]);
    assert_eq!(first[prefix.len()], 0.25f32.to_bits());
    assert_eq!(first.len(), a.abi().unwrap().packet_words().unwrap());
    m.write_bytes(addr, &9u32.to_le_bytes()).unwrap();
    let b = capture(&r, &m).unwrap();
    assert_eq!(b.packet(&v, &varying).unwrap()[prefix.len()-4], 9);
    assert_eq!(a.packet(&v, &varying).unwrap(), first);
    assert!(a.packet(&v, &varying[..63]).is_err());
    assert!(a.packet(&v[..63], &varying).is_err());
    r.slot = "VS"; assert!(capture(&r, &m).is_err());
    r.slot = "PS"; r.wave32 = true; assert!(capture(&r, &m).is_err());
    r.wave32 = false;
    let mut writable = spans.clone(); writable[0].writable = true;
    assert!(r.phoenix_v38_fragment_snapshot(&roots, &[], &[], &writable, &[], &m, Abi::position(64,0), vec![0], vec![(0,0)]).is_err());
}

// PHOENIX_V42_SLOT86_RESOURCE: metadata only. No shader bytes or memory dumps.
impl NativeRecordCensus {
    pub fn phoenix_v42_resource_diagnostics(&self) -> Vec<String> {
        let mut out=vec![format!("stage={} wave32={} roots={} used={}",self.slot,self.wave32,self.roots.len(),self.used.len())];
        for r in self.roots.iter().take(32) {
            out.push(format!("root kind={} slot={} reg={} offset_dw={} words={} sgpr={}",
                r.kind,r.root_slot,r.register,r.table_offset_dwords,r.words,r.user_data));
        }
        for u in self.used.iter().take(32) {
            let matching: Vec<_>=self.roots.iter().filter(|r|r.kind==u32::from(u.root_kind) &&
                r.root_slot==u.root_slot && r.register==u.register &&
                r.table_offset_dwords==u.table_offset_dwords && r.user_data==u.user_data).collect();
            let reason=if matching.len()!=1 {"missing-or-ambiguous-root"}
                else if !matches!(u.descriptor_words,4|8) || !matches!(u.kind,0..=3) {"unsupported-kind-or-width"}
                else {let r=matching[0]; match u.root_kind {
                    1 if r.words==2 && r.table_offset_dwords==0 && u.kind!=1 => "direct-candidate",
                    3 if matches!(r.words,1|2) => "table-candidate",
                    4 if r.words==0 && u.kind==1 && u.descriptor_words==4 => "static-sampler-candidate",
                    _=>"unsupported-root-form",
                }};
            out.push(format!("used kind={} root_kind={} slot={} reg={} offset_dw={} width={} sgpr={} stride={} match_count={} classification={}",
                u.kind,u.root_kind,u.root_slot,u.register,u.table_offset_dwords,u.descriptor_words,u.user_data,u.stride,matching.len(),reason));
        }
        if self.roots.len()>32 || self.used.len()>32 {out.push("metadata trace truncated at 32 records per category".into());}
        out
    }
}

#[cfg(test)]
#[test]
fn phoenix_v42_two_word_table_address_contract() {
    let mut memory=crate::memory::GuestMemory::new();
    memory.wave48_configure_gpu_va(4).unwrap();
    let base=memory.wave49_commit_gpu_va(0x200000).unwrap();
    let words=[11u32,22,33,44];
    let bytes:Vec<u8>=words.iter().flat_map(|w|w.to_le_bytes()).collect();
    memory.write_bytes(base,&bytes).unwrap();
    let mut record=NativeRecordCensus{slot:"PS",code_offset:0,code_size:4,wave32:false,
        root_count:1,resource_count:1,vgprs:8,
        roots:vec![NativeRootBinding{kind:3,table_offset_dwords:0,words:2,register:7,user_data:4,root_slot:0}],
        used:vec![NativeUsedBinding{kind:0,root_kind:3,table_offset_dwords:0,register:7,stride:0,descriptor_words:4,user_data:4,root_slot:0}]};
    let value=V14RootValue{root_slot:0,table_offset_dwords:0,register:7,words:vec![base as u32,(base>>32)as u32]};
    let table=V14Table{root_slot:0,gpu_base:base,dwords:4};
    assert_eq!(record.phoenix_v373_resource_plan().unwrap().tables,vec![(0,4)]);
    let resolved=record.phoenix_v373_resolve_resources(&[value.clone()],&[table.clone()],&[],&[],&memory).unwrap();
    assert_eq!(resolved.sgprs[4],Some(base as u32));
    assert_eq!(resolved.sgprs[5],Some((base>>32)as u32));
    assert_eq!(resolved.tables[0].words.as_slice(),&words);
    let mut wrong=value.clone(); wrong.words[0]^=4;
    assert!(record.phoenix_v373_resolve_resources(&[wrong],&[table.clone()],&[],&[],&memory).is_err());
    assert!(record.phoenix_v373_resolve_resources(&[],&[table.clone()],&[],&[],&memory).is_err());
    assert!(record.phoenix_v373_resolve_resources(&[value.clone(),value.clone()],&[table.clone()],&[],&[],&memory).is_err());
    assert!(record.phoenix_v373_resolve_resources(&[value],&[V14Table{dwords:3,..table}],&[],&[],&memory).is_err());
    assert!(record.phoenix_v42_resource_diagnostics().iter().any(|s|s.contains("classification=table-candidate")));
    record.roots[0].words=3;
    assert!(record.phoenix_v373_resource_plan().is_err());
    assert!(record.phoenix_v42_resource_diagnostics().iter().any(|s|s.contains("classification=unsupported-root-form")));
}


// PHOENIX_V48_VERTEX_FETCH
#[derive(Clone,Debug,PartialEq,Eq)]
pub(crate) struct PhoenixV48FetchInput {
    pub semantic:String,
    pub semantic_index:u32,
    pub component_type:u32,
    pub vgpr:u8,
    pub components:u8,
}
#[derive(Clone,Debug)]
struct PhoenixV48SignatureInput {
    semantic:String,index:u32,component_type:u32,system_value:u32,register:u32,mask:u8,read_mask:u8,
}

fn phoenix_v48_signature(part:&[u8])->Result<Vec<PhoenixV48SignatureInput>,&'static str>{
    // Public ISG1 signature: count, record offset, 32-byte records.
    let count=v2_u32(part,0)? as usize;
    let start=v2_u32(part,4)? as usize;
    if !(1..=32).contains(&count)||start<8||start%4!=0{return Err("V48 ISG1 header");}
    let end=start.checked_add(count*32).ok_or("V48 ISG1 extent")?;
    let entries=v2_span(part,start,count*32)?;
    let mut result=Vec::new();
    for r in entries.chunks_exact(32){
        if v2_u32(r,0)?!=0{return Err("V48 nonzero signature stream");}
        let off=v2_u32(r,4)? as usize;
        if off<end{return Err("V48 signature string overlaps records");}
        let tail=part.get(off..).ok_or("V48 signature string offset")?;
        let len=tail.iter().take(129).position(|v|*v==0).ok_or("V48 signature name length")?;
        if len==0||!tail[..len].iter().all(|c|c.is_ascii_alphanumeric()||*c==b'_'){return Err("V48 signature semantic name");}
        let semantic=std::str::from_utf8(&tail[..len]).map_err(|_|"V48 signature text")?.to_ascii_uppercase();
        let input=PhoenixV48SignatureInput{semantic,index:v2_u32(r,8)?,system_value:v2_u32(r,12)?,component_type:v2_u32(r,16)?,register:v2_u32(r,20)?,mask:r[24],read_mask:r[25]};
        if input.mask==0||input.mask&!15!=0||input.read_mask&!input.mask!=0{return Err("V49 signature mask");}
        if result.iter().any(|p:&PhoenixV48SignatureInput|p.register==input.register||(p.semantic==input.semantic&&p.index==input.index)){return Err("V48 ambiguous signature input");}
        result.push(input);
    }
    Ok(result)
}

fn phoenix_v48_fetch_table(header:&[u8],signature:&[PhoenixV48SignatureInput])->Result<Vec<PhoenixV48FetchInput>,&'static str>{
    // Experimental FSSM v0x101 header contract. These offsets are a bounded
    // hypothesis until witnessed on the user's local, authorized corpus.
    // Never scan other offsets or infer unknown record kinds from code.
    const START:usize=0x138;
    const COUNT:usize=0x1d8;
    if header.get(..4)!=Some(&b"FSSM"[..])||v2_u32(header,4)?!=0x101{return Err("V48 fetch header version");}
    let count=v2_u32(header,COUNT)? as usize;
    if !(1..=32).contains(&count)||START+count*5>COUNT{return Err("V48 fetch record count/header layout");}
    let records=v2_span(header,START,count*5)?;
    let mut out=Vec::new();
    let mut occupied=[false;256];
    for rec in records.chunks_exact(5){
        let kind=rec[0];let register=u32::from(rec[1]);let mask=rec[2];let vgpr=rec[3];
        let components=rec[4].checked_add(1).filter(|n|(1..=4).contains(n)).ok_or("V48 fetch component count")?;
        // Independently authored subset: kind zero, ordinary contiguous full
        // format loads. Other kinds and partial/missing components need a
        // measured contract rather than speculative defaults.
        if kind!=0 {return Err("V48 unverified fetch record kind");}
        if mask!=((1u16<<components)-1)as u8{return Err("V48 sparse fetch mask unsupported");}
        let input=signature.iter().find(|p|p.register==register).ok_or("V48 fetch signature register")?;
        if input.system_value!=0||input.mask!=mask||!(1..=3).contains(&input.component_type){return Err("V48 signature/fetch mismatch");}
        let start=usize::from(vgpr);let end=start+usize::from(components);
        if end>256||occupied[start..end].iter().any(|p|*p){return Err("V48 fetch VGPR overlap");}
        if out.iter().any(|p:&PhoenixV48FetchInput|p.semantic==input.semantic&&p.semantic_index==input.index){return Err("V48 duplicate fetched semantic");}
        occupied[start..end].fill(true);
        out.push(PhoenixV48FetchInput{semantic:input.semantic.clone(),semantic_index:input.index,component_type:input.component_type,vgpr,components});
    }
    Ok(out)
}

/// Resolve metadata only from the exact numeric container that supplied the
/// vertex program. No raw shader file, arbitrary address, or alternate header
/// offset is substituted for this validated container.
pub(crate) fn phoenix_v48_fetch_inputs(container:&[u8],code:&[u8])->Result<Vec<PhoenixV48FetchInput>,&'static str>{
    let parsed=DxbcContainer::parse(container).map_err(|_|"V48 invalid DXBC")?;
    if parsed.parts.iter().filter(|p|p.tag==*b"ISG1").count()!=1||parsed.parts.iter().filter(|p|p.tag==*b"DXIL").count()!=1{return Err("V48 unique DXIL/ISG1 required");}
    let signature=phoenix_v48_signature(parsed.part(b"ISG1").ok_or("V48 ISG1 missing")?)?;
    let part=parsed.part(b"DXIL").ok_or("V48 DXIL missing")?;
    let mut found=None;
    for e in numeric_xdat(part)?{
        if !matches!(e.kind,0x0c|0x0d){continue;}
        let blob=v2_span(part,e.offset,e.size)?;
        let owned;
        let raw=if e.kind==0x0d{owned=v2_unpack(blob)?;owned.as_slice()}else{blob};
        let payload=v2_span(raw,16,v2_usize(v2_u64(raw,8)?)?)?;
        for rec in v2_fssm(raw)?.into_iter().filter(|r|r.slot=="VS"){
            if v2_span(payload,rec.code_offset,rec.code_size)?!=code{continue;}
            if found.is_some(){return Err("V48 ambiguous matching native vertex record");}
            let header=v2_span(raw,0,16usize.checked_add(rec.code_offset).ok_or("V48 header extent")?)?;
            if std::env::var_os("XENORA_SLOT86_TRACE").is_some(){
                // Bounded metadata-only evidence. No shader bytes or assets.
                let count=v2_u32(header,0x1d8).ok();
                let kinds=count.filter(|n|(1..=32).contains(n)).and_then(|n|v2_span(header,0x138,n as usize*5).ok()).map(|r|r.chunks_exact(5).map(|x|x[0]).collect::<Vec<_>>());
                eprintln!("[PHOENIX-V48-FETCH-HEADER] header_bytes={} count={count:?} kinds={kinds:?} signature_inputs={}",header.len(),signature.len());
            }
            found=Some(phoenix_v49_fetch_contract(header,&signature)?);
        }
    }
    found.ok_or("V48 matching fetch header absent")
}

#[cfg(test)]
#[test]
fn phoenix_v48_fetch_table_is_semantic_not_declaration_order(){
    let mut sig=vec![0u8;80];
    let put=|b:&mut[u8],at:usize,v:u32|b[at..at+4].copy_from_slice(&v.to_le_bytes());
    put(&mut sig,0,2);put(&mut sig,4,8);
    for (at,name,reg,mask) in [(8,72,4,3u8),(40,76,1,15u8)]{
        put(&mut sig,at+4,name);put(&mut sig,at+16,3);put(&mut sig,at+20,reg);sig[at+24]=mask;
    }
    sig[72..76].copy_from_slice(b"POS\0");sig[76..80].copy_from_slice(b"COL\0");
    let sig=phoenix_v48_signature(&sig).unwrap();
    let mut h=vec![0u8;0x1dc];h[..4].copy_from_slice(b"FSSM");put(&mut h,4,0x101);put(&mut h,0x1d8,2);
    h[0x138..0x142].copy_from_slice(&[0,1,15,8,3,0,4,3,2,1]);
    let plan=phoenix_v48_fetch_table(&h,&sig).unwrap();
    assert_eq!((plan[0].semantic.as_str(),plan[0].vgpr,plan[0].components),("COL",8,4));
    assert_eq!((plan[1].semantic.as_str(),plan[1].vgpr,plan[1].components),("POS",2,2));
    let mut bad=h.clone();bad[0x138]=7;assert!(phoenix_v48_fetch_table(&bad,&sig).is_err());
    let mut bad=h.clone();bad[0x140]=9;assert!(phoenix_v48_fetch_table(&bad,&sig).is_err());
    let mut bad=h.clone();bad[0x139]=99;assert!(phoenix_v48_fetch_table(&bad,&sig).is_err());
    let mut bad=h.clone();bad[0x13a]=5;assert!(phoenix_v48_fetch_table(&bad,&sig).is_err());
    assert!(phoenix_v48_fetch_table(&h[..0x1d8],&sig).is_err());
}


// PHOENIX_V49_SIGNATURE_RECOVERY
fn phoenix_v49_signature_plan(
    signature: &[PhoenixV48SignatureInput],
) -> Result<Vec<PhoenixV48FetchInput>, &'static str> {
    if signature.is_empty() || signature.len() > 32 {
        return Err("V49 vertex signature count");
    }
    let read_info = signature.iter().any(|s| s.read_mask != 0);
    let mut active: Vec<_> = signature.iter()
        .filter(|s| !read_info || s.read_mask != 0).collect();
    active.sort_by_key(|s| s.register);
    let mut result = Vec::with_capacity(active.len());
    let mut previous = None;
    for (ordinal, entry) in active.into_iter().enumerate() {
        if entry.system_value != 0 || entry.semantic.starts_with("SV_") {
            return Err("V49 system vertex input needs explicit hardware ABI");
        }
        if previous == Some(entry.register) || entry.register >= 32 {
            return Err("V49 ambiguous or out-of-range signature register");
        }
        previous = Some(entry.register);
        let components = entry.mask.count_ones() as u8;
        if components == 0 || components > 4 || entry.mask != ((1u16 << components)-1) as u8
            || entry.read_mask & !entry.mask != 0 || !(1..=3).contains(&entry.component_type) {
            return Err("V49 sparse/invalid vertex signature component contract");
        }
        let vgpr = u8::try_from(4usize + ordinal*4).map_err(|_| "V49 VGPR extent")?;
        result.push(PhoenixV48FetchInput {
            semantic: entry.semantic.clone(), semantic_index: entry.index,
            component_type: entry.component_type, vgpr, components,
        });
    }
    if result.is_empty() { return Err("V49 no active vertex attributes"); }
    Ok(result)
}

fn phoenix_v49_fetch_contract(header: &[u8], signature: &[PhoenixV48SignatureInput])
    -> Result<Vec<PhoenixV48FetchInput>, &'static str>
{
    if header.get(..4) != Some(&b"FSSM"[..]) || v2_u32(header,4)? != 0x101 {
        return Err("V49 unsupported FSSM envelope");
    }
    // Keep the previously authored kind-zero fixture valid, but do not
    // transplant its speculative record-field interpretation into kind six.
    let count = v2_u32(header,0x1d8)? as usize;
    if !(1..=32).contains(&count) { return Err("V49 fetch metadata count"); }
    let records = v2_span(header,0x138,count*5)?;
    if records.chunks_exact(5).all(|r| r[0] == 0) {
        return phoenix_v48_fetch_table(header,signature);
    }
    if v2_u32(header,0x10)? != 6 || !records.chunks_exact(5).all(|r| r[0] == 6) {
        return Err("V49 unsupported vertex signature metadata generation");
    }
    let plan = phoenix_v49_signature_plan(signature)?;
    // Corroborate the signature against the bounded header count observed
    // by V48. Other record bytes are NOT claimed to be physical registers.
    if count != signature.len() && count != plan.len() {
        return Err("V49 header/signature count disagreement");
    }
    if std::env::var_os("XENORA_SLOT86_TRACE").is_some() {
        use std::sync::{Mutex, OnceLock};
        static SEEN: OnceLock<Mutex<std::collections::BTreeSet<String>>> = OnceLock::new();
        let message = format!("[PHOENIX-V49-FETCH-PLAN] declared={} active={} plan={plan:?}",signature.len(),plan.len());
        if let Ok(mut set) = SEEN.get_or_init(||Mutex::new(std::collections::BTreeSet::new())).lock() {
            if set.len() < 128 && set.insert(message.clone()) { eprintln!("{message}"); }
        }
    }
    Ok(plan)
}

#[cfg(test)]
#[test]
fn phoenix_v49_signature_order_and_read_masks() {
    let input = |name:&str, register, mask, read_mask| PhoenixV48SignatureInput {
        semantic:name.into(),index:0,component_type:3,system_value:0,register,mask,read_mask,
    };
    let sig = vec![input("UV",7,3,3),input("UNUSED",2,15,0),input("POSITION",0,3,3),input("COLOR",4,15,15)];
    let plan=phoenix_v49_signature_plan(&sig).unwrap();
    let mapped:Vec<_>=plan.iter().map(|p|(p.semantic.as_str(),p.vgpr,p.components)).collect();
    assert_eq!(mapped,[("POSITION",4,2),("COLOR",8,4),("UV",12,2)]);
    let mut bad=sig.clone();bad[0].read_mask=8;
    assert!(phoenix_v49_signature_plan(&bad).is_err());
    let mut bad=sig.clone();bad[0].register=4;
    assert!(phoenix_v49_signature_plan(&bad).is_err());
    let mut bad=sig.clone();bad[0].system_value=6;
    assert!(phoenix_v49_signature_plan(&bad).is_err());
    let mut bad=sig.clone();bad[0].mask=5;bad[0].read_mask=1;
    assert!(phoenix_v49_signature_plan(&bad).is_err());
    // No read-mask information: retain every declared input, rather than
    // assuming unread or shifting a later physical register down.
    let mut all=sig.clone();for p in &mut all {p.read_mask=0;}
    assert_eq!(phoenix_v49_signature_plan(&all).unwrap().len(),4);
}

#[cfg(test)]
#[test]
fn phoenix_v49_kind6_metadata_is_not_a_vgpr_address() {
    let sig=[PhoenixV48SignatureInput{semantic:"POSITION".into(),index:0,
        component_type:3,system_value:0,register:3,mask:3,read_mask:3}];
    let mut h=vec![0u8;0x308];
    h[..4].copy_from_slice(b"FSSM");h[4..8].copy_from_slice(&0x101u32.to_le_bytes());
    h[0x10..0x14].copy_from_slice(&6u32.to_le_bytes());h[0x1d8..0x1dc].copy_from_slice(&1u32.to_le_bytes());
    // Unknown bytes in the old guessed VGPR field must not choose a VGPR.
    h[0x138..0x13d].copy_from_slice(&[6,3,3,99,0]);
    let plan=phoenix_v49_fetch_contract(&h,&sig).unwrap();assert_eq!(plan[0].vgpr,4);
    h[0x138]=7;assert!(phoenix_v49_fetch_contract(&h,&sig).is_err());
    h[0x138]=6;h[0x10]=5;assert!(phoenix_v49_fetch_contract(&h,&sig).is_err());
    assert!(phoenix_v49_fetch_contract(&h[..100],&sig).is_err());
}
