// SPDX-License-Identifier: GPL-3.0-or-later
//! PHOENIX_FIRST_LIGHT_V11: bounded wave64 execution primitives.
//! One logical 64-lane wave is one 64-thread Metal workgroup. The exchange
//! uses threadgroup memory rather than assuming adjacent hardware SIMDgroups.
//! The native ALU subset uses an explicitly supplied test ABI, not an inferred
//! console binding. A successful test is not title execution.
use crate::{Architecture,Instruction,VectorSource,VectorBinary,VectorLowering,VectorTernary};
use std::fmt::Write;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mask64(pub u64);
impl Mask64 {
    pub const FULL:Self=Self(u64::MAX);
    pub fn active(self,lane:usize)->bool{lane<64 && self.0&(1u64<<lane)!=0}
    pub fn first(self)->Option<usize>{(self.0!=0).then(||self.0.trailing_zeros() as usize)}
    pub fn halves(self)->[u32;2]{[self.0 as u32,(self.0>>32) as u32]}
    pub fn from_halves(low:u32,high:u32)->Self{Self(u64::from(low)|(u64::from(high)<<32))}
    pub fn count(self)->u32{self.0.count_ones()}
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wave64 {pub exec:Mask64,pub vcc:Mask64}
impl Default for Wave64 {fn default()->Self{Self{exec:Mask64::FULL,vcc:Mask64(0)}}}
impl Wave64 {
    pub fn ballot(&self,predicate:&[bool;64])->Mask64{
        Mask64(predicate.iter().enumerate().fold(0u64,|m,(i,&p)|if p&&self.exec.active(i){m|(1u64<<i)}else{m}))
    }
    pub fn compare(&mut self,predicate:&[bool;64]){self.vcc=self.ballot(predicate);}
    pub fn masked_write(&self,dest:&mut [u32;64],value:&[u32;64]){
        for i in 0..64{if self.exec.active(i){dest[i]=value[i];}}
    }
    pub fn read_lane(&self,values:&[u32;64],lane:u32)->u32{values[(lane&63) as usize]}
    pub fn read_first_lane(&self,values:&[u32;64])->Option<u32>{self.exec.first().map(|i|values[i])}
    pub fn reduce_add(&self,values:&[u32;64])->u32{values.iter().enumerate().filter(|(i,_)|self.exec.active(*i)).fold(0u32,|a,(_,v)|a.wrapping_add(*v))}
    pub fn exchange(&self,values:&[u32;64],selectors:&[u32;64],old:&[u32;64])->[u32;64]{
        let mut result=*old;for i in 0..64{if self.exec.active(i){result[i]=self.read_lane(values,selectors[i]);}}result
    }
}

/// These operations are group-uniform and must be called by all 64 threads.
/// Barriers before and after each exchange protect scratch reuse. Logical
/// lanes are explicitly indexed; the hardware SIMD scheduling is irrelevant.
pub const EXCHANGE_MSL:&str=r#"
inline uint x_readlane64(threadgroup uint *s,uint lane,uint v,uint source) {
    s[lane]=v; threadgroup_barrier(mem_flags::mem_threadgroup);
    uint r=s[source&63u]; threadgroup_barrier(mem_flags::mem_threadgroup); return r;
}
inline uint2 x_ballot64(threadgroup uint *s,uint lane,bool pred,uint2 exec) {
    bool active=((lane<32u?exec.x:exec.y)>>(lane&31u))&1u;
    s[lane]=(pred && active)?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup);
    uint2 result=uint2(0u); for(uint i=0u;i<32u;i++){result.x|=s[i]<<i;result.y|=s[i+32u]<<i;}
    threadgroup_barrier(mem_flags::mem_threadgroup);return result;
}
inline uint x_reduce_add64(threadgroup uint *s,uint lane,uint v,uint2 exec) {
    bool active=((lane<32u?exec.x:exec.y)>>(lane&31u))&1u;
    s[lane]=active?v:0u;threadgroup_barrier(mem_flags::mem_threadgroup);
    uint r=0u;for(uint i=0u;i<64u;i++){r+=s[i];}
    threadgroup_barrier(mem_flags::mem_threadgroup);return r;
}
inline uint x_readfirst64(threadgroup uint *s,uint lane,uint v,uint2 exec) {
    uint first=exec.x!=0u?ctz(exec.x):(exec.y!=0u?32u+ctz(exec.y):0u);
    return x_readlane64(s,lane,v,first);
}
"#;

/// A genuine native GPU conformance workload, not a guest-frame generator.
/// Input size must be a nonzero multiple of 64 and workgroup width exactly 64.
pub fn exchange_witness_msl()->String{
    format!("#include <metal_stdlib>\nusing namespace metal;\n{EXCHANGE_MSL}\n{}",r#"
kernel void phoenix_wave64(device const uint *input [[buffer(0)]], device uint *output [[buffer(1)]],
    uint gid [[thread_position_in_grid]],uint lane [[thread_index_in_threadgroup]]) {
    threadgroup uint scratch[64]; uint v=input[gid];
    uint2 exec=uint2(0x55555555u,0xaaaaaaaau);
    uint other=x_readlane64(scratch,lane,v,lane^32u);
    uint2 mask=x_ballot64(scratch,lane,(v&1u)!=0u,exec);
    uint sum=x_reduce_add64(scratch,lane,v,exec);
    uint first=x_readfirst64(scratch,lane,v,exec);
    bool active=((lane<32u?exec.x:exec.y)>>(lane&31u))&1u;
    output[gid]=active?(other^sum^first^mask.x^mask.y):v;
}
"#)
}
pub fn exchange_witness_reference(input:&[u32])->Result<Vec<u32>,&'static str>{
    if input.is_empty()||!input.len().is_multiple_of(64){return Err("wave64 grid must contain complete groups");}
    let mut result=Vec::with_capacity(input.len());
    let wave=Wave64{exec:Mask64::from_halves(0x55555555,0xaaaaaaaa),vcc:Mask64(0)};
    for chunk in input.chunks_exact(64){let values:&[u32;64]=chunk.try_into().map_err(|_|"group")?;
        let mask=wave.ballot(&std::array::from_fn(|i|values[i]&1!=0)).halves();
        let sum=wave.reduce_add(values);let first=wave.read_first_lane(values).ok_or("empty EXEC")?;
        for i in 0..64{result.push(if wave.exec.active(i){values[i^32]^sum^first^mask[0]^mask[1]}else{values[i]});}
    }Ok(result)
}

/// Explicit, small, checked register-only ABI for the native ALU compiler.
/// Guest CBV/SRV/UAV metadata must not be converted into this ABI implicitly.
#[derive(Clone,Debug)]
pub struct AluAbi {pub input_vgpr:u8,pub lane_vgpr:Option<u8>,pub output_vgpr:u8,pub scalar_words:Vec<(u8,u32)>}
// PHOENIX_FIRST_LIGHT_V12: scalar state holds MSL expressions; raw pointer
// loads are admitted only through an explicitly validated immutable region.
fn source(src:VectorSource,known:&[bool;256],scalar:&[Option<String>;108])->Result<String,&'static str>{
    match src {
        VectorSource::Register(r) if known[usize::from(r)]=>Ok(format!("v{r}")),
        VectorSource::Register(_)=>Err("uninitialized VGPR"),
        VectorSource::Scalar(r)=>scalar.get(usize::from(r)).and_then(|v|v.clone()).ok_or("uninitialized SGPR"),
        VectorSource::Immediate(v)=>Ok(format!("0x{v:08x}u")),
        VectorSource::Dpp(_)=>Err("DPP requires stage-specific lane execution"),
    }
}
fn write_vgpr(out:&mut String,known:&mut [bool;256],r:u8,expr:&str){
    if known[usize::from(r)]{writeln!(out,"v{r}={expr};").unwrap();}else{writeln!(out,"uint v{r}={expr};").unwrap();known[usize::from(r)]=true;}
}
// PHOENIX_FIRST_LIGHT_V13: FP32 add/sub/mul in the bounded native ALU ABI.
pub(crate) fn binary(op:VectorBinary,l:&str,r:&str)->Result<String,&'static str>{
    if let Some(symbol)=match op {VectorBinary::AddF32=>Some("+"),VectorBinary::SubF32=>Some("-"),VectorBinary::MulF32=>Some("*"),_=>None} {
        return Ok(format!("as_type<uint>(as_type<float>({l}) {symbol} as_type<float>({r}))"));
    }
    if !matches!(op,VectorBinary::Add|VectorBinary::Sub|VectorBinary::Xnor|VectorBinary::MinSigned|VectorBinary::MinUnsigned|VectorBinary::MaxSigned|VectorBinary::MaxUnsigned|VectorBinary::MulUnsigned|VectorBinary::MulHiUnsigned|VectorBinary::MulHiSigned|VectorBinary::And|VectorBinary::Or|VectorBinary::Xor|VectorBinary::ShiftLeft|VectorBinary::ShiftRight|VectorBinary::ArithmeticShiftRight){return Err("native ALU binary outside integer subset");}
    Ok(super::vector_expression(op,l,r))
}
pub(crate) fn ternary(op:VectorTernary,a:&str,b:&str,c:&str)->Result<String,&'static str>{
    Ok(match op{
        VectorTernary::LshlAddU32=>format!("(({a}<<({b}&31u))+{c})"),
        VectorTernary::AddLshlU32=>format!("(({a}+{b})<<({c}&31u))"),
        VectorTernary::Add3U32=>format!("({a}+{b}+{c})"),
        VectorTernary::LshlOrB32=>format!("(({a}<<({b}&31u))|{c})"),
        VectorTernary::AndOrB32=>format!("(({a}&{b})|{c})"),
        VectorTernary::Or3B32=>format!("({a}|{b}|{c})"),
        _=>return Err("native ALU ternary outside integer subset"),
    })
}
/// Compiles decoded straight-line native RDNA2 integer ALU into executable MSL.
/// Refuses control flow, descriptor loads, exports, memory, and unknown inputs.
/// This path is deliberately separate from the existing authored Wave32 ABI.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ScalarRegion {pub guest_base:u64,pub input_word:u32,pub words:u32}
/// Explicit conformance ABI; the host must dispatch exactly the declared input
/// length and provide a buffer of that length. Not a guest descriptor resolver.
pub fn compile_alu(instructions:&[Instruction],abi:&AluAbi)->Result<String,&'static str>{
    compile_alu_bound(instructions,abi,&[],0)
}
pub fn compile_alu_bound(instructions:&[Instruction],abi:&AluAbi,regions:&[ScalarRegion],input_words:u32)->Result<String,&'static str>{
    if !regions.is_empty() && input_words==0{return Err("missing scalar memory extent");}
    for (i,r) in regions.iter().enumerate(){
        let end=r.guest_base.checked_add(u64::from(r.words)*4).ok_or("guest region overflow")?;
        if r.words==0 || r.guest_base%4!=0 || r.input_word.checked_add(r.words).is_none_or(|v|v>input_words){return Err("invalid scalar memory region");}
        for other in &regions[..i]{let other_end=other.guest_base.checked_add(u64::from(other.words)*4).ok_or("guest region overflow")?;if r.guest_base<other_end && other.guest_base<end{return Err("overlapping scalar memory regions");}}
    }
    if instructions.is_empty()||instructions.len()>4096{return Err("instruction count");}
    if abi.lane_vgpr==Some(abi.input_vgpr){return Err("input/lane alias");}
    let mut scalar:[Option<String>;108]=std::array::from_fn(|_|None);
    let mut pointer_words=[None;108];
    let mut pending:[Option<String>;108]=std::array::from_fn(|_|None);
    for &(r,v) in &abi.scalar_words{let slot=scalar.get_mut(usize::from(r)).ok_or("SGPR index")?;if slot.replace(format!("0x{v:08x}u")).is_some(){return Err("duplicate SGPR");}pointer_words[usize::from(r)]=Some(v);}
    let mut known=[false;256];let mut out=String::from("#include <metal_stdlib>\nusing namespace metal;\nkernel void phoenix_native_alu(device const uint* input [[buffer(0)]],device uint* output [[buffer(1)]],uint gid [[thread_position_in_grid]],uint lane [[thread_index_in_threadgroup]]) {\n");
    write_vgpr(&mut out,&mut known,abi.input_vgpr,"input[gid]");
    if let Some(r)=abi.lane_vgpr{write_vgpr(&mut out,&mut known,r,"lane");}
    let mut ended=false;
    let mut load_id=0u32;
    let mut wave_masked=false;
    let mut lane_read_id=0u32;
    let mut ds_pending:Option<(u8,String)>=None;
    // A whole 64-lane group is a caller obligation. All lanes execute all
    // barriers, including lanes whose EXEC bit was cleared by CMPX.
    let wave_ops=instructions.iter().any(|i|matches!(i,Instruction::DataShareSwizzle{..}|Instruction::NativeReadLane{..}|Instruction::NativeCmpxEqU32{..}|Instruction::NativeCndmaskImmediate{..} ) || matches!(i,Instruction::VectorCompare{op,src0:VectorSource::Immediate(0),..} if op.assembly_name()=="v_cmp_eq_u32_e32"));
    if wave_ops {
        let signature="uint lane [[thread_index_in_threadgroup]]) {";
        if !out.contains(signature){return Err("wave kernel signature");}
        out=out.replacen(signature,"uint lane [[thread_index_in_threadgroup]], uint phoenix_v16_group [[threads_per_threadgroup]]) {\nif(phoenix_v16_group!=64u) return;",1);
        out.push_str("threadgroup uint phoenix_v16_lanes[64]; bool phoenix_v16_exec=true;\n");
    }
    for &ins in instructions{
        if matches!(ins,Instruction::ScalarNop{..}|Instruction::VectorNop|Instruction::InstructionPrefetch{..}){continue;}
        if ended{return Err("instruction after end program");}
        if let Some((reg,name))=ds_pending.as_ref(){
            if matches!(ins,Instruction::WaitScalarLoad|Instruction::NativeWaitCounts{lgkm:0,..}){
                write_vgpr(&mut out,&mut known,*reg,name);ds_pending=None;
            }else{return Err("DS swizzle requires full LGKM wait before dependent execution");}
        }
        let (dst,expr)=match ins{
            Instruction::DataShareSwizzle{dst,data,pattern}=>{
                if wave_masked{return Err("masked DS swizzle requires inactive-lane semantics");}
                let value=source(VectorSource::Register(data),&known,&scalar)?;
                let target=phoenix_v29_swizzle_expr(pattern)?;
                let name=format!("phoenix_v29_ds_{lane_read_id}");lane_read_id+=1;
                writeln!(out,"phoenix_v16_lanes[lane]={value}; threadgroup_barrier(mem_flags::mem_threadgroup); uint {name}=phoenix_v16_lanes[{target}]; threadgroup_barrier(mem_flags::mem_threadgroup);").unwrap();
                ds_pending=Some((dst,name));continue;
            }

            Instruction::EndProgram=>{if pending.iter().any(Option::is_some){return Err("unretired scalar memory load");}ended=true;continue;}
            Instruction::ScalarPointerLoad{dst,base,offset,dwords}=>{
                let b=usize::from(base);let d=usize::from(dst);let n=usize::from(dwords);
                if !matches!(dwords,1|2|4|8|16)||base%2!=0||offset%4!=0||b+1>=106||d+n>106{return Err("invalid scalar load registers");}
                let address=(u64::from(pointer_words[b+1].ok_or("unbound pointer high")?)<<32)|u64::from(pointer_words[b].ok_or("unbound pointer low")?);
                let address=address.checked_add(u64::from(offset)).ok_or("scalar address overflow")?;
                if address%4!=0{return Err("unaligned scalar address");}
                let end=address.checked_add(u64::from(dwords)*4).ok_or("scalar load overflow")?;
                let region=regions.iter().find(|r|address>=r.guest_base && end<=r.guest_base+u64::from(r.words)*4).ok_or("unmapped scalar load")?;
                let word=region.input_word+((address-region.guest_base)/4) as u32;
                for i in 0..n {let r=d+i;if pending[r].is_some(){return Err("overlapping pending scalar load");}let name=format!("smem_{load_id}_{i}");writeln!(out,"uint {name}=input[{}u];",word+i as u32).unwrap();scalar[r]=None;pointer_words[r]=None;pending[r]=Some(name);}
                load_id+=1;continue;
            }
            // PHOENIX_FIRST_LIGHT_V14: this native ALU path issues no async
            // transactions. Loads are synchronous MSL buffer reads. Retiring
            // all prior SMEM on an LGKM wait is conservative (<= threshold).
            Instruction::NativeWaitCounts{lgkm,..}=>{if lgkm<63{for (slot,value) in scalar.iter_mut().zip(&mut pending){if let Some(v)=value.take(){*slot=Some(v);}}}continue;}
            Instruction::WaitScalarLoad=>{for (slot,value) in scalar.iter_mut().zip(&mut pending){if let Some(v)=value.take(){*slot=Some(v);}}continue;}
            Instruction::NativeScalarAddF32{dst,src0,src1}=>{
                let a=source(VectorSource::Scalar(src0),&known,&scalar)?;let b=source(VectorSource::Scalar(src1),&known,&scalar)?;
                (dst,binary(VectorBinary::AddF32,&a,&b)?)
            }
            Instruction::VectorCompare{op,src0:VectorSource::Immediate(0),src1:src} if op.assembly_name()=="v_cmp_eq_u32_e32"=>{
                let v=source(VectorSource::Register(src),&known,&scalar)?;
                let lo=format!("phoenix_v17_vcc_lo_{lane_read_id}");let hi=format!("phoenix_v17_vcc_hi_{lane_read_id}");lane_read_id+=1;
                writeln!(out,"phoenix_v16_lanes[lane]=(phoenix_v16_exec && ({v}==0u))?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); uint {lo}=0u; uint {hi}=0u; for(uint bit=0u;bit<32u;bit++) {{ {lo}|=phoenix_v16_lanes[bit]<<bit; {hi}|=phoenix_v16_lanes[bit+32u]<<bit; }} threadgroup_barrier(mem_flags::mem_threadgroup);").unwrap();
                scalar[106]=Some(lo);scalar[107]=Some(hi);pointer_words[106]=None;pointer_words[107]=None;continue;
            }
            Instruction::NativeCndmaskImmediate{dst,src0,src1}=>{
                // Explicit initial Wave64 VCC pair, never fabricate a mask.
                // Any unsupported compare/carry instruction still fails closed.
                let lo=scalar[106].as_ref().ok_or("unbound VCC low")?;let hi=scalar[107].as_ref().ok_or("unbound VCC high")?;
                (dst,format!("((((lane<32u?{lo}:{hi})>>(lane&31u))&1u)!=0u?{src1}u:{src0}u)"))
            }
            Instruction::NativeNullMove=>continue,
            Instruction::NativeReadLane{dst,src,lane}=>{
                if dst>105||lane>=64||pending[usize::from(dst)].is_some(){return Err("readlane operand or pending SGPR");}
                let value=source(VectorSource::Register(src),&known,&scalar)?;
                let name=format!("phoenix_v16_read_{lane_read_id}");lane_read_id+=1;
                writeln!(out,"phoenix_v16_lanes[lane]={value}; threadgroup_barrier(mem_flags::mem_threadgroup); uint {name}=phoenix_v16_lanes[{lane}u]; threadgroup_barrier(mem_flags::mem_threadgroup);").unwrap();
                scalar[usize::from(dst)]=Some(name);pointer_words[usize::from(dst)]=None;continue;
            }
            Instruction::NativeCmpxEqU32{src}=>{
                let value=source(VectorSource::Register(src),&known,&scalar)?;
                writeln!(out,"phoenix_v16_exec=phoenix_v16_exec && ({value}==0u);").unwrap();wave_masked=true;continue;
            }
            Instruction::NativeFmacF32{dst,src0,src1}=>{
                let a=source(src0,&known,&scalar)?;let b=source(VectorSource::Register(src1),&known,&scalar)?;let c=source(VectorSource::Register(dst),&known,&scalar)?;
                (dst,format!("as_type<uint>(fma(as_type<float>({a}),as_type<float>({b}),as_type<float>({c})))"))
            }
            Instruction::NativeFloatTriple{dst,sources,mode}=>{
                let a=source(VectorSource::Register(sources[0]),&known,&scalar)?;let b=source(VectorSource::Register(sources[1]),&known,&scalar)?;let c=source(VectorSource::Register(sources[2]),&known,&scalar)?;
                let a=format!("as_type<float>({a})");let b=format!("as_type<float>({b})");let c=format!("as_type<float>({c})");
                let expr=match mode{0=>format!("fmin(fmin({a},{b}),{c})"),1=>format!("fmax(fmax({a},{b}),{c})"),2=>format!("fmax(fmin({a},{b}),fmin(fmax({a},{b}),{c}))"),_=>return Err("float triple mode")};
                (dst,format!("as_type<uint>({expr})"))
            }
            Instruction::NativeExpF32{dst,src}=>{let a=source(src,&known,&scalar)?;(dst,format!("as_type<uint>(exp2(as_type<float>({a})))"))}
            Instruction::NativeLogF32{dst,src}=>{let a=source(src,&known,&scalar)?;(dst,format!("as_type<uint>(log2(as_type<float>({a})))"))}
            Instruction::VectorBinaryMixedVop3{op,dst,src0,src1}=>{
                let VectorLowering::Binary(b)=op.lowering() else{return Err("mixed VOP3 condition");};
                let a=source(src0,&known,&scalar)?;let c=source(src1,&known,&scalar)?;(dst,binary(b,&a,&c)?)
            }
            Instruction::VectorBinaryVop3{op,dst,src0,src1}=>{
                let VectorLowering::Binary(b)=op.lowering() else{return Err("VOP3 condition");};
                let a=source(VectorSource::Register(src0),&known,&scalar)?;let c=source(VectorSource::Register(src1),&known,&scalar)?;(dst,binary(b,&a,&c)?)
            }
            Instruction::MoveB32{dst,src}=>(dst,source(src,&known,&scalar)?),
            Instruction::VectorAlu{op,dst,src0,src1}=>{
                if op.writes_vcc(){return Err("VCC-writing arithmetic needs wave mask lowering");}
                let VectorLowering::Binary(b)=op.lowering() else{return Err("conditional vector operation");};
                let a=source(src0,&known,&scalar)?;let c=source(VectorSource::Register(src1),&known,&scalar)?;
                let (l,r)=if op.swaps_sources(){(&c,&a)}else{(&a,&c)};(dst,binary(b,l,r)?)
            }
            Instruction::VectorIntegerTernaryVop3{op,dst,src0,src1,src2}=>{
                let a=source(VectorSource::Register(src0),&known,&scalar)?;let b=source(VectorSource::Register(src1),&known,&scalar)?;let c=source(VectorSource::Register(src2),&known,&scalar)?;
                (dst,ternary(op.lowering(),&a,&b,&c)?)
            }
            Instruction::VectorIntegerMixedVop3{op,dst,src0,src1,src2}=>{
                let a=source(src0,&known,&scalar)?;let b=source(src1,&known,&scalar)?;let c=source(src2,&known,&scalar)?;(dst,ternary(op.lowering(),&a,&b,&c)?)
            }
            _=>return Err("native ALU instruction requires unimplemented ABI or execution semantics"),
        };
        if wave_masked {
            // Do not invent inactive values of previously undefined VGPRs.
            if !known[usize::from(dst)]{return Err("masked write to undefined VGPR");}
            writeln!(out,"if(phoenix_v16_exec) {{ v{dst}={expr}; }}").unwrap();
        }else{write_vgpr(&mut out,&mut known,dst,&expr);}
    }
    if !ended||!known[usize::from(abi.output_vgpr)]{return Err("missing end program or output register");}
    writeln!(out,"output[gid]=v{};\n}}",abi.output_vgpr).unwrap();Ok(out)
}
pub fn compile_alu_bytes(code:&[u8],abi:&AluAbi)->Result<String,&'static str>{
    if code.is_empty()||code.len()>16384{return Err("native ALU code size");}
    let d=xenora_decoder::decode(Architecture::Gfx1030,code).map_err(|_|"native instruction decode")?;
    let ins:Vec<_>=d.into_iter().map(|d|d.instruction).collect();compile_alu(&ins,abi)
}

/// Conservative CFG analysis: branch destinations must be instruction
/// boundaries. Post-dominator sets include a virtual exit. Regions with no
/// path to an exit are rejected rather than declared barrier safe.
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct ControlFlow {pub successors:Vec<Vec<usize>>,pub postdominators:Vec<Vec<usize>>}
pub fn control_flow(code:&[u8])->Result<ControlFlow,&'static str>{
    if code.is_empty()||code.len()>4096{return Err("CFG code bound");}
    let d=xenora_decoder::decode(Architecture::Gfx1030,code).map_err(|_|"CFG decode")?;
    let n=d.len();if n==0||n>1024{return Err("CFG node bound");}
    let mut succ=vec![Vec::new();n+1];
    for (i,x) in d.iter().enumerate(){
        if matches!(x.instruction,Instruction::EndProgram){succ[i].push(n);continue;}
        if let Some(t)=x.branch_target(){let j=d.binary_search_by_key(&t,|v|v.offset).map_err(|_|"branch boundary")?;succ[i].push(j);if !matches!(x.instruction,Instruction::Branch{..}){succ[i].push(i+1);}}
        else{succ[i].push(i+1);}
        if i+1==n && succ[i].contains(&n){return Err("unterminated fallthrough");}
    }
    let mut reaches=vec![false;n+1];reaches[n]=true;
    for _ in 0..n{let mut change=false;for i in 0..n{if !reaches[i]&&succ[i].iter().any(|&j|reaches[j]){reaches[i]=true;change=true;}}if !change{break;}}
    if reaches.iter().any(|&v|!v){return Err("CFG contains a region with no path to exit");}
    let mut pd=vec![vec![true;n+1];n+1];pd[n].fill(false);pd[n][n]=true;
    for _ in 0..=n {let mut changed=false;
        for i in (0..n).rev(){let mut next=vec![true;n+1];for &j in &succ[i]{for (x,b) in next.iter_mut().zip(&pd[j]){*x&=*b;}}next[i]=true;if pd[i]!=next{pd[i]=next;changed=true;}}
        if !changed{return Ok(ControlFlow{successors:succ,postdominators:pd.into_iter().map(|r|r.into_iter().enumerate().filter_map(|(i,b)|b.then_some(i)).collect()).collect()});}
    }Err("CFG did not converge")
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn phoenix_v11_wave64_masks_and_cross_half(){
        let mut w=Wave64::default();w.exec=Mask64::from_halves(0x80000000,1);
        let a=std::array::from_fn(|i|i as u32);assert_eq!(w.exec.first(),Some(31));
        assert_eq!(w.exec.count(),2);assert_eq!(w.reduce_add(&a),63);
        w.compare(&std::array::from_fn(|i|i>=32));assert_eq!(w.vcc.halves(),[0,1]);
        let b=w.exchange(&a,&std::array::from_fn(|i|(i^32) as u32),&[999;64]);
        assert_eq!(b[31],63);assert_eq!(b[32],0);assert_eq!(b[30],999);
        let mut dst=[0;64];w.masked_write(&mut dst,&a);assert_eq!(dst[31],31);assert_eq!(dst[32],32);assert_eq!(dst[33],0);
        assert_eq!(w.read_first_lane(&a),Some(31));w.exec=Mask64(0);assert_eq!(w.read_first_lane(&a),None);
    }
    #[test]fn phoenix_v11_wave64_alu_translation(){
        use xenora_decoder::VectorIntegerTernaryVop3Op as T;
        let abi=AluAbi{input_vgpr:0,lane_vgpr:Some(1),output_vgpr:2,scalar_words:vec![(3,7)]};
        let i=Instruction::VectorIntegerMixedVop3{op:T::LshlAddU32,dst:2,src0:VectorSource::Register(0),src1:VectorSource::Immediate(3),src2:VectorSource::Scalar(3)};
        let s=compile_alu(&[i,Instruction::EndProgram],&abi).unwrap();assert!(s.contains("v0<<(0x00000003u&31u)"));assert!(s.contains("0x00000007u"));
        assert!(compile_alu(&[Instruction::EndProgram],&abi).is_err());
        let mov=AluAbi{output_vgpr:1,lane_vgpr:None,..abi};
        let code:Vec<u8>=[0x7e020300u32,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
        assert!(compile_alu_bytes(&code,&mov).unwrap().contains("uint v1=v0;"));
    }
    #[test]fn phoenix_v11_cfg_postdom(){
        // SCC1: take end at +8, otherwise execute NOP at +4.
        let code:Vec<u8>=[0xbf850001u32,0xbf800000,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
        let cfg=control_flow(&code).unwrap();assert_eq!(cfg.successors[0],vec![2,1]);assert!(cfg.postdominators[0].contains(&2));assert!(!cfg.postdominators[0].contains(&1));
        assert!(control_flow(&0xbf82ffffu32.to_le_bytes()).is_err());
    }
}

pub fn compile_alu_bytes_bound(code:&[u8],abi:&AluAbi,regions:&[ScalarRegion],input_words:u32)->Result<String,&'static str>{
    if code.is_empty()||code.len()>16384{return Err("native ALU code size");}
    let d=xenora_decoder::decode(Architecture::Gfx1030,code).map_err(|_|"native instruction decode")?;
    let ins:Vec<_>=d.into_iter().map(|d|d.instruction).collect();compile_alu_bound(&ins,abi,regions,input_words)
}
#[cfg(test)]
#[test]
fn phoenix_v12_scalar_pointer_binding(){
    let abi=AluAbi{input_vgpr:0,lane_vgpr:None,output_vgpr:1,scalar_words:vec![(4,0x1000),(5,0)]};
    let region=ScalarRegion{guest_base:0x1000,input_word:0,words:32};
    let load=Instruction::ScalarPointerLoad{dst:8,base:4,offset:64,dwords:4};
    let mov=Instruction::MoveB32{dst:1,src:VectorSource::Scalar(8)};
    let code=[load,Instruction::WaitScalarLoad,mov,Instruction::EndProgram];
    let msl=compile_alu_bound(&code,&abi,&[region],128).unwrap();
    assert!(msl.contains("input[16u]"));assert!(msl.contains("v1=smem_0_0"));
    assert!(compile_alu_bound(&[load,mov,Instruction::EndProgram],&abi,&[region],128).is_err());
    assert!(compile_alu_bound(&code,&abi,&[region],16).is_err());
    assert!(compile_alu_bound(&code,&abi,&[],128).is_err());
    assert!(compile_alu_bound(&code,&abi,&[region,region],128).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v14_native_log_msl(){
    let abi=AluAbi{input_vgpr:3,lane_vgpr:None,output_vgpr:3,scalar_words:vec![]};
    let code:Vec<u8>=[0x7e064f03u32,0xbf8c3f71,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();
    let msl=compile_alu_bytes(&code,&abi).unwrap();assert!(msl.contains("log2(as_type<float>(v3))"));
}

// PHOENIX_FIRST_LIGHT_V15

#[cfg(test)]
#[test]
fn phoenix_v16_wave_read_and_exec(){
    let abi=AluAbi{input_vgpr:8,lane_vgpr:Some(4),output_vgpr:8,scalar_words:vec![]};
    let ins=[Instruction::NativeReadLane{dst:0,src:8,lane:63},Instruction::NativeCmpxEqU32{src:4},Instruction::MoveB32{dst:8,src:VectorSource::Scalar(0)},Instruction::NativeNullMove,Instruction::EndProgram];
    let msl=compile_alu(&ins,&abi).unwrap();assert!(msl.contains("uint phoenix_v16_group [[threads_per_threadgroup]]"));assert!(msl.contains("if(phoenix_v16_group!=64u) return;"));assert!(!msl.contains("uint3 phoenix_v16_group"));assert!(msl.contains("phoenix_v16_lanes[63u]"));assert!(msl.contains("if(phoenix_v16_exec) { v8=phoenix_v16_read_0; }"));assert_eq!(msl.matches("threadgroup_barrier").count(),2);
    let bad=[ins[1],Instruction::MoveB32{dst:9,src:VectorSource::Immediate(0)},Instruction::EndProgram];assert!(compile_alu(&bad,&abi).is_err());
}

// PHOENIX_FIRST_LIGHT_V16

#[cfg(test)]
#[test]
fn phoenix_v17_scalar_and_mask_codegen(){
    let abi=AluAbi{input_vgpr:8,lane_vgpr:None,output_vgpr:8,scalar_words:vec![(0,1.25f32.to_bits()),(1,2.5f32.to_bits()),(106,0x80000001),(107,1)]};
    let add=[Instruction::NativeScalarAddF32{dst:8,src0:0,src1:1},Instruction::EndProgram];
    assert!(compile_alu(&add,&abi).unwrap().contains("as_type<float>"));
    let mask=[Instruction::NativeCndmaskImmediate{dst:8,src0:0,src1:1},Instruction::EndProgram];
    assert!(compile_alu(&mask,&abi).unwrap().contains("lane<32u"));
    let mut bad=abi.clone();bad.scalar_words.pop();assert!(compile_alu(&mask,&bad).is_err());
    let bytes:Vec<u8>=[0x7d841080u32,0xd5010008,0x01a90280,0xbf810000].into_iter().flat_map(u32::to_le_bytes).collect();assert!(compile_alu_bytes(&bytes,&bad).unwrap().contains("phoenix_v17_vcc_hi_0"));
}

// PHOENIX_FIRST_LIGHT_V17

// PHOENIX_FIRST_LIGHT_V18

/// DS_SWIZZLE bit and quad patterns address one 32-lane half of a Wave64.
/// Rotate and FFT encodings are deliberately outside this first subset.
pub fn phoenix_v29_swizzle_lane(pattern:u16,lane:u32)->Result<u32,&'static str>{
    if lane>=64{return Err("lane out of bounds");}
    let lo=lane&31;let hi=lane&32;
    let target=match pattern{
        0..=0x7fff=>((lo&u32::from(pattern&31))|u32::from((pattern>>5)&31))^u32::from((pattern>>10)&31),
        0x8000..=0xbfff=>(lo&28)|((u32::from(pattern&255)>>(2*(lo&3)))&3),
        _=>return Err("unsupported DS swizzle mode"),
    };Ok(hi|target)
}
fn phoenix_v29_swizzle_expr(pattern:u16)->Result<String,&'static str>{
    match pattern{
        0..=0x7fff=>Ok(format!("((lane&32u)|((((lane&31u)&{}u)|{}u)^{}u))",pattern&31,(pattern>>5)&31,(pattern>>10)&31)),
        0x8000..=0xbfff=>Ok(format!("((lane&60u)|(({}u>>(2u*(lane&3u)))&3u))",pattern&255)),
        _=>Err("unsupported DS swizzle mode"),
    }
}
pub fn phoenix_v29_swizzle_witness()->Result<String,&'static str>{
    let abi=AluAbi{input_vgpr:8,lane_vgpr:None,output_vgpr:9,scalar_words:vec![]};
    compile_alu(&[Instruction::DataShareSwizzle{dst:9,data:8,pattern:0x041f},Instruction::WaitScalarLoad,Instruction::EndProgram],&abi)
}
#[cfg(test)]
#[test]
fn phoenix_v29_swizzle_codegen(){
    for lane in 0..64{assert_eq!(phoenix_v29_swizzle_lane(0x041f,lane).unwrap(),lane^1);assert_eq!(phoenix_v29_swizzle_lane(0x801b,lane).unwrap(),lane^3);}
    assert!(phoenix_v29_swizzle_lane(0xc000,0).is_err());
    let abi=AluAbi{input_vgpr:8,lane_vgpr:None,output_vgpr:9,scalar_words:vec![]};
    let ins=[Instruction::DataShareSwizzle{dst:9,data:8,pattern:0x041f},Instruction::WaitScalarLoad,Instruction::EndProgram];
    let msl=compile_alu(&ins,&abi).unwrap();assert!(msl.contains("phoenix_v16_group!=64u"));assert!(msl.contains("lane&32u"));assert_eq!(msl.matches("threadgroup_barrier").count(),2);
    assert!(compile_alu(&[ins[0],ins[2]],&abi).is_err());
    assert!(compile_alu(&[ins[0],Instruction::MoveB32{dst:10,src:VectorSource::Register(9)},ins[1],ins[2]],&abi).is_err());
    assert!(compile_alu(&[Instruction::NativeCmpxEqU32{src:8},ins[0],ins[1],ins[2]],&abi).is_err());
}

// PHOENIX_FIRST_LIGHT_V29
