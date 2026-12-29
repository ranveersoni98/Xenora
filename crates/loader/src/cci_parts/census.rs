// PHOENIX_STREAM_BATCH_V2: independent parser for the reference-observed numeric
// XDAT directory. This is a census, not an executable shader ABI contract.
// No native instructions are submitted until bindings/stage I/O are validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumericXdatEntry {
    pub kind: u32,
    pub offset: usize,
    pub size: usize,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRecordCensus {
    pub slot: &'static str,
    pub code_offset: usize,
    pub code_size: usize,
    pub wave32: bool,
    pub root_count: u32,
    pub resource_count: u32,
    pub roots:Vec<NativeRootBinding>,
    pub used:Vec<NativeUsedBinding>,
    pub vgprs:u32,
}

// PHOENIX_FIRST_LIGHT_V11: preserve root/resource table metadata rather than
// inventing a fixture binding. All numeric kinds remain visible to the caller.
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct NativeRootBinding {pub kind:u32,pub table_offset_dwords:u32,pub words:u32,pub register:u32,pub user_data:u8,pub root_slot:u8}
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct NativeUsedBinding {pub kind:u8,pub root_kind:u8,pub table_offset_dwords:u32,pub register:u32,pub stride:u32,pub descriptor_words:u8,pub user_data:u8,pub root_slot:u8}
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct NativeUserData {pub root_slot:u8,pub table_offset_dwords:u32,pub words:Vec<u32>}
impl NativeRecordCensus {
    /// Assemble a checked initial SGPR bank from explicitly supplied guest
    /// values, not from guessed offsets or fabricated GPU addresses. This is
    /// a binding primitive; the command-list descriptor resolver is separate.
    pub fn build_user_sgprs(&self,values:&[NativeUserData])->Result<[Option<u32>;106],&'static str>{
        let base=if matches!(self.slot,"LS"|"HS"|"ES"|"GS"|"MS"){8usize}else{0};
        let mut bank=[None;106];
        for root in &self.roots {
            if !matches!(root.kind,0|1|3|4|5|6)||root.words==0||root.words>32{return Err("unsupported root type or word count");}
            let first=base+usize::from(root.user_data);let count=root.words as usize;
            let end=first.checked_add(count).ok_or("SGPR range")?;if end>bank.len(){return Err("SGPR range");}
            let mut matching=values.iter().filter(|v|v.root_slot==root.root_slot&&v.table_offset_dwords==root.table_offset_dwords);
            let value=matching.next().ok_or("missing root user data")?;
            if matching.next().is_some()||value.words.len()!=count{return Err("ambiguous or wrong-sized user data");}
            for (target,&word) in bank[first..end].iter_mut().zip(&value.words){if target.is_some_and(|v|v!=word){return Err("overlapping SGPR bindings");}*target=Some(word);}
        }
        Ok(bank)
    }
}
fn phoenix_v11_root_records(payload:&[u8],record:&[u8],count:u32)->Result<Vec<NativeRootBinding>,&'static str>{
    if count==0{return Ok(Vec::new());}if count>4096{return Err("root count");}
    let b=v2_span(payload,v2_usize(v2_u64(record,0x28)?)?,count as usize*20)?;
    b.chunks_exact(20).map(|e|Ok(NativeRootBinding{kind:v2_u32(e,0)?,table_offset_dwords:v2_u32(e,4)?,words:v2_u32(e,8)?,register:v2_u32(e,12)?,user_data:e[16],root_slot:e[17]})).collect()
}
fn phoenix_v11_used_records(payload:&[u8],record:&[u8],count:u32)->Result<Vec<NativeUsedBinding>,&'static str>{
    if count==0{return Ok(Vec::new());}if count>4096{return Err("resource count");}
    let b=v2_span(payload,v2_usize(v2_u64(record,0x30)?)?,count as usize*20)?;
    b.chunks_exact(20).map(|e|Ok(NativeUsedBinding{kind:e[0],root_kind:e[1],table_offset_dwords:v2_u32(e,4)?,register:v2_u32(e,8)?,stride:v2_u32(e,12)?,descriptor_words:e[16],user_data:e[17],root_slot:e[18]})).collect()
}

fn v2_u32(b: &[u8], at: usize) -> Result<u32, &'static str> {
    let end = at.checked_add(4).ok_or("integer overflow")?;
    Ok(u32::from_le_bytes(b.get(at..end).ok_or("truncated u32")?.try_into().map_err(|_| "u32")?))
}
fn v2_u64(b: &[u8], at: usize) -> Result<u64, &'static str> {
    let end = at.checked_add(8).ok_or("integer overflow")?;
    Ok(u64::from_le_bytes(b.get(at..end).ok_or("truncated u64")?.try_into().map_err(|_| "u64")?))
}
fn v2_usize(v:u64)->Result<usize,&'static str> { usize::try_from(v).map_err(|_|"size overflow") }
fn v2_span(b:&[u8], at:usize, size:usize)->Result<&[u8],&'static str> {
    b.get(at..at.checked_add(size).ok_or("range overflow")?).ok_or("range outside payload")
}
/// The numeric directory uses DXIL-part-relative offsets, unlike authored XDAT.
pub fn numeric_xdat(part:&[u8])->Result<Vec<NumericXdatEntry>,&'static str> {
    if part.len()>MAX_CONTAINER_BYTES || part.get(8..12)!=Some(&b"DXIL"[..]) || part.get(24..28)!=Some(&b"XDAT"[..]) {return Err("not a numeric XDAT envelope");}
    if (v2_u32(part,4)? as usize).checked_mul(4)!=Some(part.len()) {return Err("DXIL size mismatch");}
    let count=v2_u32(part,28)? as usize;
    if !(1..=64).contains(&count) {return Err("XDAT entry count");}
    let table_end=36+count*12;
    v2_span(part,0,table_end)?;
    let mut entries:Vec<NumericXdatEntry>=Vec::with_capacity(count);
    for i in 0..count {
        let at=36+i*12;
        let kind=v2_u32(part,at)?;
        let offset=v2_u32(part,at+4)? as usize;
        let size=v2_u32(part,at+8)? as usize;
        if offset<table_end || size==0 {return Err("entry overlaps directory or is empty");}
        v2_span(part,offset,size)?;
        if entries.iter().any(|e| offset<e.offset+e.size && e.offset<offset+size) {return Err("overlapping numeric entries");}
        entries.push(NumericXdatEntry{kind,offset,size});
    }
    Ok(entries)
}
const V2_NATIVE_MAX:usize=16*1024*1024;
fn v2_unpack(blob:&[u8])->Result<Vec<u8>,&'static str> {
    if blob.get(..4)!=Some(&b"XBCH"[..]) || v2_u32(blob,4)?!=3 {return Err("unsupported XBCH version");}
    let packed=v2_usize(v2_u64(blob,8)?)?;
    let unpacked=v2_usize(v2_u64(blob,16)?)?;
    if packed==0 || unpacked==0 || packed>V2_NATIVE_MAX || unpacked>V2_NATIVE_MAX {return Err("XBCH size limit");}
    let input=v2_span(blob,24,packed)?;
    crate::zlib::decompress_zlib_exact(input,unpacked,V2_NATIVE_MAX).map_err(|_|"XBCH inflate failed")
}
fn v2_fssm(blob:&[u8])->Result<Vec<NativeRecordCensus>,&'static str> {
    if blob.get(..4)!=Some(&b"FSSM"[..]) || v2_u32(blob,4)?!=0x101 {return Err("unsupported FSSM version");}
    let size=v2_usize(v2_u64(blob,8)?)?;
    let payload=v2_span(blob,16,size)?;
    if v2_u64(payload,0)?!=6 {return Err("unsupported FSSM graphics slot count");}
    let mut out=Vec::new();
    for (slot,at) in [("LS",8),("HS",16),("ES",24),("GS",32),("VS",40),("PS",48),("MS",72),("CS",96)] {
        // Optional later slot locations are not read past the payload.
        if at+8>payload.len() {continue;}
        let off=v2_u64(payload,at)?;
        if off==0 || off==0xdeadbeef_deadbeef {continue;}
        let off=v2_usize(off)?;
        let record=v2_span(payload,off,0x54)?;
        let code_offset=v2_usize(v2_u64(record,0)?)?;
        let code_size=v2_usize(v2_u64(record,8)?)?;
        if code_size==0 || code_size%4!=0 || code_offset%4!=0 {return Err("invalid native code range");}
        v2_span(payload,code_offset,code_size)?;
        let root_count=v2_u32(record,0x38)?;
        let resource_count=v2_u32(record,0x3c)?;
        for (table,count) in [(0x28,root_count),(0x30,resource_count)] {
            if count>4096 {return Err("resource table count");}
            if count!=0 {v2_span(payload,v2_usize(v2_u64(record,table)?)?,count as usize*20)?;}
        }
        let roots=phoenix_v11_root_records(payload,record,root_count)?;
        let used=phoenix_v11_used_records(payload,record,resource_count)?;
        let vgprs=v2_u32(record,0x50)?&0x3ff;
        out.push(NativeRecordCensus{slot,code_offset,code_size,wave32:v2_u32(record,0x14)?&32!=0,root_count,resource_count,roots,used,vgprs});
    }
    Ok(out)
}
/// Returns metadata only, not native executable code or executable MSL.
pub fn numeric_native_census(part:&[u8])->Result<Vec<NativeRecordCensus>,&'static str> {
    let mut out=Vec::new();
    let mut total=0usize;
    for e in numeric_xdat(part)? {
        if e.kind!=0x0c && e.kind!=0x0d {continue;}
        let blob=v2_span(part,e.offset,e.size)?;
        let owned;
        let raw=if e.kind==0x0d {owned=v2_unpack(blob)?;owned.as_slice()}else{blob};
        total=total.checked_add(raw.len()).ok_or("native census overflow")?;
        if total>V2_NATIVE_MAX {return Err("aggregate native census limit");}
        out.extend(v2_fssm(raw)?);
    }
    Ok(out)
}
#[cfg(test)]
mod phoenix_v2_numeric_tests {
    use super::*;
    fn put32(b:&mut[u8],at:usize,v:u32){b[at..at+4].copy_from_slice(&v.to_le_bytes());}
    fn put64(b:&mut[u8],at:usize,v:u64){b[at..at+8].copy_from_slice(&v.to_le_bytes());}
    fn fixture(compressed:bool)->Vec<u8>{
        let mut payload=vec![0u8;256];
        put64(&mut payload,0,6);
        for at in [8,16,24,32,40,48,72,96] {put64(&mut payload,at,0xdeadbeef_deadbeef);}
        put64(&mut payload,40,112);
        put64(&mut payload,112,224);put64(&mut payload,120,4);put32(&mut payload,112+0x14,32);
        let mut fssm=vec![0u8;16];fssm[..4].copy_from_slice(b"FSSM");put32(&mut fssm,4,0x101);put64(&mut fssm,8,payload.len() as u64);fssm.extend(payload);
        let blob=if compressed {
            let packed=crate::zlib::compress_zlib_stored(&fssm);
            let mut b=vec![0u8;24];b[..4].copy_from_slice(b"XBCH");put32(&mut b,4,3);put64(&mut b,8,packed.len() as u64);put64(&mut b,16,fssm.len() as u64);b.extend(packed);b
        }else{fssm};
        let mut part=vec![0u8;48];part[8..12].copy_from_slice(b"DXIL");part[24..28].copy_from_slice(b"XDAT");put32(&mut part,28,1);put32(&mut part,32,12);
        put32(&mut part,36,if compressed{13}else{12});put32(&mut part,40,48);put32(&mut part,44,blob.len() as u32);part.extend(blob);
        let len=part.len().next_multiple_of(4);part.resize(len,0);put32(&mut part,4,(len/4) as u32);part
    }
    #[test]fn phoenix_v2_numeric_raw_and_packed(){
        for compressed in [false,true] {
            let part=fixture(compressed);
            let records=numeric_native_census(&part).unwrap();assert_eq!(records.len(),1);assert_eq!(records[0].slot,"VS");assert_eq!(records[0].code_size,4);assert!(records[0].wave32);
        }
    }
    #[test]fn phoenix_v3_extracts_owned_code_and_checks_stage(){
        for compressed in [false,true] {
            let mut part=fixture(compressed);
            put32(&mut part,0,0x00010066);
            let programs=phoenix_v3_extract_part(&part,ShaderStage::Vertex).unwrap();
            assert_eq!(programs.len(),1);
            assert_eq!(programs[0].code,vec![0;4]);
            assert!(phoenix_v3_extract_part(&part,ShaderStage::Pixel).is_err());
        }
    }
    #[test]fn phoenix_v2_numeric_rejects_bad_ranges(){
        let mut part=fixture(false);put32(&mut part,40,36);assert!(numeric_xdat(&part).is_err());
        let mut part=fixture(true);put64(&mut part,48+16,u64::MAX);assert!(numeric_native_census(&part).is_err());
        let mut part=fixture(false);put64(&mut part,48+16+112+8,u64::MAX);assert!(numeric_native_census(&part).is_err());
    }
}

// PHOENIX_GRAPHICS_BATCH_V3: owned native code plus verified record bounds.
// The returned code is not an executable graphics ABI. No shader is submitted here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoenixV3Program {
    pub record: NativeRecordCensus,
    pub code: Vec<u8>,
}
fn phoenix_v3_extract_part(part: &[u8], expected: ShaderStage) -> Result<Vec<PhoenixV3Program>, &'static str> {
    let kind = (v2_u32(part,0)? >> 16) as u16;
    if ShaderStage::from_dxil_kind(kind) != Some(expected) { return Err("native stage mismatch"); }
    let wanted = match expected {
        ShaderStage::Vertex => "VS", ShaderStage::Pixel => "PS", ShaderStage::Compute => "CS",
        _ => return Err("stage extraction unsupported"),
    };
    let mut total = 0usize;
    let mut programs = Vec::new();
    for entry in numeric_xdat(part)? {
        if !matches!(entry.kind, 0x0c | 0x0d) { continue; }
        let blob = v2_span(part,entry.offset,entry.size)?;
        let owned;
        let raw = if entry.kind == 0x0d { owned=v2_unpack(blob)?; owned.as_slice() } else { blob };
        total=total.checked_add(raw.len()).ok_or("aggregate overflow")?;
        if total>V2_NATIVE_MAX { return Err("aggregate extraction limit"); }
        let records=v2_fssm(raw)?;
        let payload=v2_span(raw,16,v2_usize(v2_u64(raw,8)?)?)?;
        for record in records.into_iter().filter(|r| r.slot==wanted) {
            let code=v2_span(payload,record.code_offset,record.code_size)?.to_vec();
            programs.push(PhoenixV3Program{record,code});
        }
    }
    if programs.is_empty() { return Err("requested native hardware stage absent"); }
    Ok(programs)
}
pub fn phoenix_v3_extract_numeric_programs(container: &[u8], expected: ShaderStage) -> Result<Vec<PhoenixV3Program>, &'static str> {
    let parsed=DxbcContainer::parse(container).map_err(|_|"invalid DXBC")?;
    let part=parsed.part(&DXIL_MAGIC).ok_or("missing DXIL")?;
    phoenix_v3_extract_part(part,expected)
}


// PHOENIX_COMPUTE_BATCH_V8: independently authored bounded FSPX reader. The
// ACCC part can carry this envelope rather than a DXIL/XDAT native record.
// Preserve raw resource fields separately from XDAT: root and resource
// kind numbers are format-specific. These records do not size constants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FspxResource {
    pub kind: u8,
    pub root_kind: u8,
    pub table_offset_dwords: u32,
    pub lower_bound: u32,
    pub descriptor_words: u8,
    pub user_data: u8,
    pub root_slot: u8,
}

fn fspx_resources(records: &[u8]) -> Result<Vec<FspxResource>, &'static str> {
    let mut resources = Vec::new();
    let mut chunks = records.chunks_exact(32);
    for record in chunks.by_ref() {
        match record[0] {
            0x43 => return Ok(resources),
            0x42 => continue,
            0x41 => {}
            _ => return Err("unknown FSPX metadata record"),
        }
        if resources.len() == 1024 {
            return Err("FSPX resource census limit");
        }
        resources.push(FspxResource {
            kind: record[4],
            root_kind: record[5],
            table_offset_dwords: v2_u32(record, 8)?,
            lower_bound: v2_u32(record, 12)?,
            descriptor_words: record[20],
            user_data: record[21],
            root_slot: record[22],
        });
    }
    if !chunks.remainder().is_empty() {
        return Err("truncated FSPX metadata record");
    }
    Ok(resources)
}

// Preserve threadgroup and register information without inventing a root ABI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoenixV8Fspx {
    pub code: Vec<u8>,
    pub threads: [u32;3],
    pub wave32: bool,
    pub pgm_rsrc: [u32;2],
    pub metadata_bytes: usize,
    pub resources: Result<Vec<FspxResource>, &'static str>,
}
pub fn phoenix_v8_extract_fspx(part: &[u8]) -> Result<PhoenixV8Fspx, &'static str> {
    if part.len()>MAX_CONTAINER_BYTES || part.get(..4)!=Some(&b"FSPX"[..]) || v2_u32(part,4)?!=1 {
        return Err("not supported FSPX v1");
    }
    // PHOENIX_NATIVE_BATCH_V9: bound the declared FSPX extent before offsets.
    if v2_u32(part,12)? as usize != part.len() {return Err("FSPX declared size mismatch");}
    let n=v2_u32(part,8)? as usize;
    if !(1..=64).contains(&n) {return Err("FSPX entry count");}
    let header=16+n*16;
    v2_span(part,0,header)?;
    let mut spans:Vec<(usize,usize)>=Vec::with_capacity(n);
    let mut entries=std::collections::BTreeMap::new();
    for i in 0..n {
        let at=16+i*16;
        let k=v2_u32(part,at)?;
        let o=v2_u32(part,at+4)? as usize;
        let len=v2_u32(part,at+8)? as usize;
        if o<header || len==0 {return Err("FSPX invalid entry");}
        let b=v2_span(part,o,len)?;
        let end=o.checked_add(len).ok_or("FSPX overflow")?;
        if spans.iter().any(|&(a,z)|o<z && a<end) {return Err("FSPX overlap");}
        spans.push((o,end));
        if entries.insert(k,b).is_some() {return Err("FSPX duplicate entry");}
    }
    let regs=*entries.get(&0).ok_or("FSPX registers absent")?;
    let code=*entries.get(&6).ok_or("FSPX code absent")?;
    let meta=*entries.get(&7).ok_or("FSPX metadata absent")?;
    if regs.len()<28 || meta.len()<24 || code.len()>MAX_NATIVE_CODE_BYTES || code.len()%4!=0 {
        return Err("FSPX invalid code or header size");
    }
    if (v2_u32(meta,8)? as usize).checked_mul(4)!=Some(code.len()) {return Err("FSPX code size mismatch");}
    let w=|o:usize| -> u32 {u16::from_le_bytes([regs[o],regs[o+1]]) as u32};
    let threads=[w(12),w(14),w(16)];
    let product=threads.iter().try_fold(1u32,|a,&b|a.checked_mul(b)).ok_or("FSPX group overflow")?;
    if threads.contains(&0) || product>1024 {return Err("FSPX invalid threadgroup");}
    Ok(PhoenixV8Fspx{code:code.to_vec(),threads,wave32:w(18)&16!=0,
        pgm_rsrc:[v2_u32(regs,20)?,v2_u32(regs,24)?],metadata_bytes:meta.len(),
        resources:fspx_resources(&meta[24..])})
}

/// Read-only native decode and compute-lowering evidence. Do not expose guest
/// code or generated source in logs; do not install a pipeline from a probe.
pub fn phoenix_v8_probe_native(container:&[u8], stage:ShaderStage, lower_compute:bool) {
    use xenora_shader::{Architecture,phoenix_v8_native_decode_census};
    // PHOENIX_NATIVE_BATCH_V10: bound distinct input diagnostics rather
    // than spending the entire budget on repeated calls to the same shader.
    // This hash is diagnostic-only; never used as an executable cache key.
    use std::hash::{Hash,Hasher};
    static SEEN:std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u64>>>=std::sync::OnceLock::new();
    let mut hash=std::collections::hash_map::DefaultHasher::new();
    stage.name().hash(&mut hash);container.hash(&mut hash);lower_compute.hash(&mut hash);
    let key=hash.finish();
    let Ok(mut seen)=SEEN.get_or_init(Default::default).lock() else {return;};
    if seen.len()>=1024 || !seen.insert(key) {return;}
    drop(seen);
    let inspect=|code:&[u8],wave:Option<bool>,kind:&str| {
        phoenix_v161_capture_code(code,stage.name(),kind);
        match phoenix_v8_native_decode_census(code) {
            Ok((insns,branches))=>eprintln!("[PHOENIX-V8-ISA] stage={} kind={kind} bytes={} instructions={insns} branches={branches} wave32={wave:?}",stage.name(),code.len()),
            Err(e)=>{
                eprintln!("[PHOENIX-V8-ISA] stage={} kind={kind} bytes={} decode_error={e:?}",stage.name(),code.len());
                if let xenora_shader::CompileError::Decode(ref d)=e {
                    let end=d.offset.saturating_add(16).min(code.len());
                    if let Some(window)=code.get(d.offset..end){eprintln!("[PHOENIX-V11-OPCODE] stage={} offset={} words={:08x?}",stage.name(),d.offset,window.chunks_exact(4).map(|b|u32::from_le_bytes(b.try_into().unwrap())).collect::<Vec<_>>());}
                }
            },
        }
        // Only probe the existing bounded compiler; it does not implement the
        // console's resource layout or wave64 lowering. Never use this result
        // for real dispatch. Avoid applying a fixture ABI to unknown wave64.
        if lower_compute && stage==ShaderStage::Compute && wave==Some(true) {
            match xenora_shader::compile(Architecture::Gfx1030,code) {
                Ok(out)=>eprintln!("[PHOENIX-V8-MSL] stage=compute bytes={} output={:?} execution=unverified",out.msl.len(),out.compute_output),
                Err(e)=>eprintln!("[PHOENIX-V8-MSL] stage=compute rejected={e:?}"),
            }
        }
    };
    if stage==ShaderStage::Compute {
        if let Ok(c)=DxbcContainer::parse(container) {
            if let Some(p)=c.part(b"ACCC") {
                match phoenix_v8_extract_fspx(p) {
                    Ok(p)=>{
                        eprintln!("[PHOENIX-V8-FSPX] group={:?} wave32={} rsrc={:x?} metadata_bytes={} resource_count={:?} first_resources={:?}",
                            p.threads,p.wave32,p.pgm_rsrc,p.metadata_bytes,
                            p.resources.as_ref().map(Vec::len),
                            p.resources.as_ref().map(|r| &r[..r.len().min(8)]));
                        inspect(&p.code,Some(p.wave32),"FSPX");
                    },
                    Err(e)=>eprintln!("[PHOENIX-V8-FSPX] rejected={e}"),
                }
                return;
            }
        }
    }
    match phoenix_v3_extract_numeric_programs(container,stage) {
        Ok(programs)=>for p in programs {
            eprintln!("[PHOENIX-V11-ABI] stage={} hw={} wave32={} vgprs={} roots={:?} used={:?}",stage.name(),p.record.slot,p.record.wave32,p.record.vgprs,p.record.roots,p.record.used);
            inspect(&p.code,Some(p.record.wave32),"XDAT");
        },
        Err(reason)=>match ConsoleShader::parse(container,stage) {
            Ok(s)=>match s.code(stage) {Some(code)=>inspect(code,None,"authored"),None=>eprintln!("[PHOENIX-V8-ISA] stage={} no native code",stage.name())},
            Err(e)=>eprintln!("[PHOENIX-V8-ISA] stage={} extraction={reason} authored={e}",stage.name()),
        },
    }
}

#[cfg(test)]
mod phoenix_v8_fspx_tests {
    use super::*;
    #[test]
    fn resource_records_preserve_raw_fields_and_reject_partial_results() {
        let mut p = fixture();
        p.resize(216, 0);
        p[12..16].copy_from_slice(&216u32.to_le_bytes());
        p[56..60].copy_from_slice(&120u32.to_le_bytes());
        p[120] = 0x42;
        p[152] = 0x41;
        p[156..158].copy_from_slice(&[3, 3]);
        p[160..168].copy_from_slice(&[8, 1, 0, 0, 7, 0, 0, 0]);
        p[172..175].copy_from_slice(&[8, 5, 2]);
        p[184] = 0x43;
        assert_eq!(phoenix_v8_extract_fspx(&p).unwrap().resources.unwrap(), vec![FspxResource {
            kind: 3, root_kind: 3, table_offset_dwords: 264, lower_bound: 7,
            descriptor_words: 8, user_data: 5, root_slot: 2,
        }]);
        assert!(fspx_resources(&p[120..215]).is_err());
        p[184] = 0xff;
        assert!(phoenix_v8_extract_fspx(&p).unwrap().resources.is_err());
        assert!(fspx_resources(&[0x41; 32 * 1025]).is_err());
    }
    fn fixture()->Vec<u8>{
        let mut p=vec![0u8;120];p[..4].copy_from_slice(b"FSPX");
        for (o,v) in [(4,1u32),(8,3),(12,120),(16,0),(20,64),(24,28),(32,6),(36,92),(40,4),(48,7),(52,96),(56,24),(76,1|(1<<16)),(80,1|(16<<16)),(92,0xbf810000),(104,1)] {
            p[o..o+4].copy_from_slice(&v.to_le_bytes());
        }
        p
    }
    #[test]fn phoenix_v8_fspx_bounds_and_group(){
        let p=fixture();let f=phoenix_v8_extract_fspx(&p).unwrap();
        assert_eq!(f.threads,[1,1,1]);assert!(f.wave32);assert_eq!(f.code,0xbf810000u32.to_le_bytes());
        assert!(phoenix_v8_extract_fspx(&p[..119]).is_err());
        let mut bad=p.clone();bad[36..40].copy_from_slice(&64u32.to_le_bytes());assert!(phoenix_v8_extract_fspx(&bad).is_err());
        let mut bad=p.clone();bad[76..80].fill(0);assert!(phoenix_v8_extract_fspx(&bad).is_err());
        let mut bad=p;bad[104..108].fill(0);assert!(phoenix_v8_extract_fspx(&bad).is_err());
    }
}


#[cfg(test)]
#[test]
fn phoenix_v11_native_binding_records(){
    let mut payload=[0u8;40];let mut record=[0u8;0x54];
    record[0x30..0x38].copy_from_slice(&20u64.to_le_bytes());
    for (o,v) in [(0,3u32),(4,8),(8,1),(12,12)]{payload[o..o+4].copy_from_slice(&v.to_le_bytes());}
    payload[16]=5;payload[17]=2;
    payload[20]=0;payload[21]=3;payload[24..28].copy_from_slice(&8u32.to_le_bytes());payload[28..32].copy_from_slice(&12u32.to_le_bytes());payload[32..36].copy_from_slice(&8u32.to_le_bytes());payload[36]=8;payload[37]=5;payload[38]=2;
    let roots=phoenix_v11_root_records(&payload,&record,1).unwrap();let used=phoenix_v11_used_records(&payload,&record,1).unwrap();
    assert_eq!(roots[0].root_slot,2);assert_eq!(roots[0].user_data,5);assert_eq!(used[0].descriptor_words,8);
    let n=NativeRecordCensus{slot:"CS",code_offset:0,code_size:4,wave32:false,root_count:1,resource_count:1,roots,used,vgprs:16};
    let bank=n.build_user_sgprs(&[NativeUserData{root_slot:2,table_offset_dwords:8,words:vec![0x1234]}]).unwrap();assert_eq!(bank[5],Some(0x1234));assert_eq!(bank[4],None);
    assert!(n.build_user_sgprs(&[]).is_err());assert!(phoenix_v11_root_records(&payload,&record,4097).is_err());
}
