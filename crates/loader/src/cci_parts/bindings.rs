// PHOENIX_FIRST_LIGHT_V13: typed native shader binding preparation.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum V13BindingKind { Constants, Cbv, Srv, Uav, Sampler }
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct V13Binding {
    pub root_slot:u8,
    pub table_offset_dwords:u32,
    pub register:u32,
    pub kind:V13BindingKind,
    pub words:Vec<u32>,
    pub gpu_span:Option<(u64,u64)>,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct V13GpuRegion {pub address:u64,pub size:u64,pub writable:bool}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct V13PreparedBindings {pub sgprs:[Option<u32>;106],pub resources:Vec<V13Binding>}

impl NativeRecordCensus {
    /// Check explicit command-state bindings against parsed root/resource metadata.
    /// Numeric resource kinds are intentionally supplied by a verified caller
    /// mapping: no hard-coded interpretation of undocumented FSSM kinds.
    pub fn prepare_v13_bindings(&self,bindings:&[V13Binding],regions:&[V13GpuRegion],kind_map:&[(u8,V13BindingKind)])->Result<V13PreparedBindings,&'static str>{
        if bindings.len()>4096 || regions.len()>4096 || kind_map.len()>256{return Err("binding bounds");}
        for (i,r) in regions.iter().enumerate(){
            let end=r.address.checked_add(r.size).ok_or("GPU region overflow")?;
            if r.size==0{return Err("empty GPU region");}
            for q in &regions[..i]{if r.address<q.address.checked_add(q.size).ok_or("GPU region overflow")? && q.address<end{return Err("overlapping GPU regions");}}
        }
        for (i,(kind,_)) in kind_map.iter().enumerate(){if kind_map[..i].iter().any(|(k,_)|k==kind){return Err("duplicate kind mapping");}}
        for (i,b) in bindings.iter().enumerate(){
            if b.words.is_empty()||b.words.len()>32{return Err("binding words");}
            if bindings[..i].iter().any(|q|q.root_slot==b.root_slot&&q.table_offset_dwords==b.table_offset_dwords&&q.register==b.register){return Err("duplicate binding");}
            match b.kind {
                V13BindingKind::Constants|V13BindingKind::Sampler=>if b.gpu_span.is_some(){return Err("unexpected GPU span");},
                V13BindingKind::Cbv|V13BindingKind::Srv|V13BindingKind::Uav=>{
                    let (address,size)=b.gpu_span.ok_or("missing GPU span")?;
                    let end=address.checked_add(size).ok_or("GPU binding overflow")?;
                    if size==0||address%4!=0{return Err("invalid GPU binding span");}
                    if b.kind==V13BindingKind::Cbv && address%256!=0{return Err("CBV alignment");}
                    if !regions.iter().any(|r|address>=r.address&&end<=r.address+r.size&&(b.kind!=V13BindingKind::Uav||r.writable)){return Err("unmapped or readonly GPU resource");}
                }
            }
        }
        let mut root_values=Vec::with_capacity(self.roots.len());
        for r in &self.roots {
            let mut found=bindings.iter().filter(|b|b.root_slot==r.root_slot&&b.table_offset_dwords==r.table_offset_dwords&&b.register==r.register);
            let b=found.next().ok_or("missing root binding")?;
            if found.next().is_some(){return Err("ambiguous root binding");}
            root_values.push(NativeUserData{root_slot:r.root_slot,table_offset_dwords:r.table_offset_dwords,words:b.words.clone()});
        }
        let sgprs=self.build_user_sgprs(&root_values)?;
        let mut resources=Vec::with_capacity(self.used.len());
        for u in &self.used {
            let kind=kind_map.iter().find(|(k,_)|*k==u.kind).map(|(_,v)|*v).ok_or("unverified descriptor kind")?;
            let mut found=bindings.iter().filter(|b|b.root_slot==u.root_slot&&b.table_offset_dwords==u.table_offset_dwords&&b.register==u.register&&b.kind==kind);
            let b=found.next().ok_or("missing used resource")?;
            if found.next().is_some() || usize::from(u.descriptor_words)!=b.words.len(){return Err("invalid descriptor size");}
            if u.stride!=0 && b.gpu_span.is_some_and(|(_,size)|size<u64::from(u.stride)){return Err("descriptor stride exceeds span");}
            resources.push(b.clone());
        }
        Ok(V13PreparedBindings{sgprs,resources})
    }
}
#[cfg(test)]
#[test]
fn phoenix_v13_binding_checks(){
    let n=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:1,resource_count:1,vgprs:16,
        roots:vec![NativeRootBinding{kind:3,table_offset_dwords:8,words:2,register:12,user_data:5,root_slot:2}],
        used:vec![NativeUsedBinding{kind:7,root_kind:3,table_offset_dwords:8,register:12,stride:4,descriptor_words:2,user_data:5,root_slot:2}]};
    let b=V13Binding{root_slot:2,table_offset_dwords:8,register:12,kind:V13BindingKind::Uav,words:vec![0x1000,0],gpu_span:Some((0x1000,256))};
    let r=V13GpuRegion{address:0x1000,size:4096,writable:true};
    let k=[(7,V13BindingKind::Uav)];
    let x=n.prepare_v13_bindings(&[b.clone()],&[r],&k).unwrap();
    assert_eq!(x.sgprs[5],Some(0x1000));assert_eq!(x.resources,vec![b.clone()]);
    assert!(n.prepare_v13_bindings(&[b.clone()],&[V13GpuRegion{writable:false,..r}],&k).is_err());
    assert!(n.prepare_v13_bindings(&[b.clone()],&[r],&[]).is_err());
    assert!(n.prepare_v13_bindings(&[b.clone(),b.clone()],&[r],&k).is_err());
    assert!(n.prepare_v13_bindings(&[b],&[r,r],&k).is_err());
}


// PHOENIX_FIRST_LIGHT_V14: separate root SGPR payloads from descriptor-table
// contents. A two-word pointer is not a four/eight-word resource descriptor.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct V14RootValue {pub root_slot:u8,pub table_offset_dwords:u32,pub register:u32,pub words:Vec<u32>}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct V14Table {pub root_slot:u8,pub gpu_base:u64,pub dwords:u32}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct V14Descriptor {pub metadata:NativeUsedBinding,pub address:u64,pub words:Vec<u32>}
impl NativeRecordCensus {
    /// `read` must read actual, currently mapped guest GPU descriptor storage.
    /// The caller supplies the table range from the bound command state.
    /// Zero-word roots consume no SGPRs, but their table ranges must still be
    /// resolved for any used descriptor. No inference of private kind values.
    pub fn resolve_v14_tables<F>(&self,roots:&[V14RootValue],tables:&[V14Table],mut read:F)->Result<([Option<u32>;106],Vec<V14Descriptor>),&'static str>
    where F:FnMut(u64,&mut [u32])->Result<(),&'static str>{
        if roots.len()>4096||tables.len()>256||self.used.len()>4096{return Err("binding count");}
        let mut bank=[None;106];let base=if matches!(self.slot,"LS"|"HS"|"ES"|"GS"|"MS"){8usize}else{0};
        for (i,t) in tables.iter().enumerate(){if t.dwords==0||t.gpu_base%4!=0||t.gpu_base.checked_add(u64::from(t.dwords)*4).is_none(){return Err("table extent");}if tables[..i].iter().any(|q|q.root_slot==t.root_slot){return Err("ambiguous root table");}}
        for r in &self.roots {
            if r.words==0 {continue;}
            let mut matches=roots.iter().filter(|v|v.root_slot==r.root_slot&&v.table_offset_dwords==r.table_offset_dwords&&v.register==r.register);
            let v=matches.next().ok_or("missing root value")?;
            if matches.next().is_some()||v.words.len()!=r.words as usize||r.words>32{return Err("root value size or ambiguity");}
            let first=base+usize::from(r.user_data);let end=first.checked_add(v.words.len()).ok_or("SGPR range")?;
            let dest=bank.get_mut(first..end).ok_or("SGPR range")?;
            for (d,&w) in dest.iter_mut().zip(&v.words){if d.is_some_and(|x|x!=w){return Err("overlapping SGPR values");}*d=Some(w);}
        }
        // Validate all descriptor extents before reading any guest memory.
        let mut plan=Vec::with_capacity(self.used.len());
        for u in &self.used {
            if !matches!(u.descriptor_words,4|8){return Err("unsupported descriptor width");}
            let t=tables.iter().find(|t|t.root_slot==u.root_slot).ok_or("missing descriptor table")?;
            let end=u.table_offset_dwords.checked_add(u32::from(u.descriptor_words)).ok_or("descriptor extent overflow")?;
            if end>t.dwords{return Err("descriptor outside root table");}
            let address=t.gpu_base.checked_add(u64::from(u.table_offset_dwords)*4).ok_or("descriptor address overflow")?;
            plan.push((u,address));
        }
        let mut descriptors=Vec::with_capacity(plan.len());
        for (u,address) in plan{let mut words=vec![0;usize::from(u.descriptor_words)];read(address,&mut words)?;descriptors.push(V14Descriptor{metadata:u.clone(),address,words});}
        Ok((bank,descriptors))
    }
}
#[cfg(test)]
#[test]
fn phoenix_v14_root_pointer_and_descriptor_are_distinct(){
    let record=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:2,resource_count:1,vgprs:8,
      roots:vec![NativeRootBinding{kind:4,table_offset_dwords:0,words:0,register:17,user_data:0,root_slot:0},NativeRootBinding{kind:1,table_offset_dwords:0,words:2,register:0,user_data:8,root_slot:1}],
      used:vec![NativeUsedBinding{kind:0,root_kind:1,table_offset_dwords:4,register:0,stride:1,descriptor_words:4,user_data:8,root_slot:1}]};
    let root=V14RootValue{root_slot:1,table_offset_dwords:0,register:0,words:vec![0x1000,0]};
    let table=V14Table{root_slot:1,gpu_base:0x1000,dwords:8};
    let (bank,d)=record.resolve_v14_tables(&[root.clone()],&[table.clone()],|a,w|{assert_eq!(a,0x1010);w.copy_from_slice(&[1,2,3,4]);Ok(())}).unwrap();
    assert_eq!(bank[8],Some(0x1000));assert_eq!(bank[9],Some(0));assert_eq!(d[0].words,vec![1,2,3,4]);
    assert!(record.resolve_v14_tables(&[root],&[V14Table{dwords:7,..table}],|_,_|panic!("must validate before read")).is_err());
}

// V15: resolve known table memory through the live GuestMemory authority.
// An explicit table supplied by the caller is still required; root-kind 4 is
// not treated as a pointer. Sparse bytes and physical mappings are admitted
// independently, and each read must remain inside one declared extent.
impl NativeRecordCensus {
    pub fn resolve_v15_guest_tables(&self,roots:&[V14RootValue],tables:&[V14Table],m:&crate::memory::GuestMemory)->Result<([Option<u32>;106],Vec<V14Descriptor>),&'static str>{
        for t in tables {
            let n=u64::from(t.dwords)*4;
            if n==0||n>16*1024*1024{return Err("descriptor table size");}
            if !m.cxxviii_is_physical_span(t.gpu_base,n)&&m.clxxvii_sparse_backing(t.gpu_base,n).is_none(){return Err("descriptor table lacks live mapped backing");}
        }
        self.resolve_v14_tables(roots,tables,|addr,words|{
            let mut raw=vec![0u8;words.len()*4];m.read_bytes(addr,&mut raw).map_err(|_|"descriptor memory read")?;
            for (dst,bytes) in words.iter_mut().zip(raw.chunks_exact(4)){*dst=u32::from_le_bytes(bytes.try_into().map_err(|_|"descriptor dword")?);}
            Ok(())
        })
    }
}

// PHOENIX_FIRST_LIGHT_V15

// V16: static sampler payloads are supplied by the bound root signature,
// rather than incorrectly looking them up in a guest descriptor table.
#[derive(Clone,Debug)]
pub struct V16StaticSampler{pub root_slot:u8,pub register:u32,pub words:[u32;4]}
impl NativeRecordCensus {
    pub fn resolve_v16_table_and_static(&self,roots:&[V14RootValue],tables:&[V14Table],samplers:&[V16StaticSampler],m:&crate::memory::GuestMemory)->Result<([Option<u32>;106],Vec<V14Descriptor>,Vec<V16StaticSampler>),&'static str>{
        let mut record=self.clone();record.used.retain(|u|u.root_kind!=4);
        // Only table-backed descriptors enter the table reader. A root
        // constant/direct descriptor must use its own explicit contract.
        if record.used.iter().any(|u|u.root_kind!=3){return Err("non-table resource requires direct root binding");}
        let mut static_used=Vec::new();
        for u in self.used.iter().filter(|u|u.root_kind==4){
            if u.kind!=1||u.descriptor_words!=4{return Err("invalid immediate sampler metadata");}
            let mut found=samplers.iter().filter(|s|s.root_slot==u.root_slot&&s.register==u.register);
            let value=found.next().ok_or("missing root signature sampler")?;if found.next().is_some(){return Err("ambiguous static sampler");}static_used.push(value.clone());
        }
        let (bank,descriptors)=record.resolve_v15_guest_tables(roots,tables,m)?;Ok((bank,descriptors,static_used))
    }
}

#[cfg(test)]
#[test]
fn phoenix_v16_static_sampler_is_not_a_table(){
    let record=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:1,resource_count:1,vgprs:8,
        roots:vec![NativeRootBinding{kind:4,table_offset_dwords:0,words:0,register:3,user_data:0,root_slot:11}],
        used:vec![NativeUsedBinding{kind:1,root_kind:4,table_offset_dwords:0,register:3,stride:0,descriptor_words:4,user_data:0,root_slot:11}]};
    let memory=crate::memory::GuestMemory::new();let sampler=V16StaticSampler{root_slot:11,register:3,words:[1,2,3,4]};
    let (bank,descriptors,immediate)=record.resolve_v16_table_and_static(&[],&[],&[sampler.clone()],&memory).unwrap();
    assert!(bank.iter().all(Option::is_none));assert!(descriptors.is_empty());assert_eq!(immediate[0].words,[1,2,3,4]);
    assert!(record.resolve_v16_table_and_static(&[],&[],&[],&memory).is_err());
    assert!(record.resolve_v16_table_and_static(&[],&[],&[sampler.clone(),sampler],&memory).is_err());
}
