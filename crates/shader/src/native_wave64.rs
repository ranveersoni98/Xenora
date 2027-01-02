// SPDX-License-Identifier: GPL-3.0-or-later
//! PHOENIX_FIRST_LIGHT_V11: bounded wave64 execution primitives.
//! One logical 64-lane wave is one 64-thread Metal workgroup. The exchange
//! uses threadgroup memory rather than assuming adjacent hardware SIMDgroups.
//! The native ALU subset uses an explicitly supplied test ABI, not an inferred
//! console binding. A successful test is not title execution.
use crate::{Architecture, Instruction, VectorBinary, VectorLowering, VectorSource, VectorTernary};
use std::fmt::Write;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mask64(pub u64);
impl Mask64 {
    pub const FULL: Self = Self(u64::MAX);
    pub fn active(self, lane: usize) -> bool {
        lane < 64 && self.0 & (1u64 << lane) != 0
    }
    pub fn first(self) -> Option<usize> {
        (self.0 != 0).then(|| self.0.trailing_zeros() as usize)
    }
    pub fn halves(self) -> [u32; 2] {
        [self.0 as u32, (self.0 >> 32) as u32]
    }
    pub fn from_halves(low: u32, high: u32) -> Self {
        Self(u64::from(low) | (u64::from(high) << 32))
    }
    pub fn count(self) -> u32 {
        self.0.count_ones()
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wave64 {
    pub exec: Mask64,
    pub vcc: Mask64,
}
impl Default for Wave64 {
    fn default() -> Self {
        Self {
            exec: Mask64::FULL,
            vcc: Mask64(0),
        }
    }
}
impl Wave64 {
    pub fn ballot(&self, predicate: &[bool; 64]) -> Mask64 {
        Mask64(predicate.iter().enumerate().fold(0u64, |m, (i, &p)| {
            if p && self.exec.active(i) {
                m | (1u64 << i)
            } else {
                m
            }
        }))
    }
    pub fn compare(&mut self, predicate: &[bool; 64]) {
        self.vcc = self.ballot(predicate);
    }
    pub fn masked_write(&self, dest: &mut [u32; 64], value: &[u32; 64]) {
        for i in 0..64 {
            if self.exec.active(i) {
                dest[i] = value[i];
            }
        }
    }
    pub fn read_lane(&self, values: &[u32; 64], lane: u32) -> u32 {
        values[(lane & 63) as usize]
    }
    pub fn read_first_lane(&self, values: &[u32; 64]) -> Option<u32> {
        self.exec.first().map(|i| values[i])
    }
    pub fn reduce_add(&self, values: &[u32; 64]) -> u32 {
        values
            .iter()
            .enumerate()
            .filter(|(i, _)| self.exec.active(*i))
            .fold(0u32, |a, (_, v)| a.wrapping_add(*v))
    }
    pub fn exchange(
        &self,
        values: &[u32; 64],
        selectors: &[u32; 64],
        old: &[u32; 64],
    ) -> [u32; 64] {
        let mut result = *old;
        for i in 0..64 {
            if self.exec.active(i) {
                result[i] = self.read_lane(values, selectors[i]);
            }
        }
        result
    }
}

/// These operations are group-uniform and must be called by all 64 threads.
/// Barriers before and after each exchange protect scratch reuse. Logical
/// lanes are explicitly indexed; the hardware SIMD scheduling is irrelevant.
pub const EXCHANGE_MSL: &str = r#"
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
pub fn exchange_witness_msl() -> String {
    format!(
        "#include <metal_stdlib>\nusing namespace metal;\n{EXCHANGE_MSL}\n{}",
        r#"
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
"#
    )
}
pub fn exchange_witness_reference(input: &[u32]) -> Result<Vec<u32>, &'static str> {
    if input.is_empty() || !input.len().is_multiple_of(64) {
        return Err("wave64 grid must contain complete groups");
    }
    let mut result = Vec::with_capacity(input.len());
    let wave = Wave64 {
        exec: Mask64::from_halves(0x55555555, 0xaaaaaaaa),
        vcc: Mask64(0),
    };
    for chunk in input.chunks_exact(64) {
        let values: &[u32; 64] = chunk.try_into().map_err(|_| "group")?;
        let mask = wave
            .ballot(&std::array::from_fn(|i| values[i] & 1 != 0))
            .halves();
        let sum = wave.reduce_add(values);
        let first = wave.read_first_lane(values).ok_or("empty EXEC")?;
        for i in 0..64 {
            result.push(if wave.exec.active(i) {
                values[i ^ 32] ^ sum ^ first ^ mask[0] ^ mask[1]
            } else {
                values[i]
            });
        }
    }
    Ok(result)
}

/// Explicit, small, checked register-only ABI for the native ALU compiler.
/// Guest CBV/SRV/UAV metadata must not be converted into this ABI implicitly.
#[derive(Clone, Debug)]
pub struct AluAbi {
    pub input_vgpr: u8,
    pub lane_vgpr: Option<u8>,
    pub output_vgpr: u8,
    pub scalar_words: Vec<(u8, u32)>,
}
// PHOENIX_FIRST_LIGHT_V12: scalar state holds MSL expressions; raw pointer
// loads are admitted only through an explicitly validated immutable region.
fn source(
    src: VectorSource,
    known: &[bool; 256],
    scalar: &[Option<String>; 108],
) -> Result<String, &'static str> {
    match src {
        VectorSource::Register(r) if known[usize::from(r)] => Ok(format!("v{r}")),
        VectorSource::Register(_) => Err("uninitialized VGPR"),
        VectorSource::Scalar(r) => scalar
            .get(usize::from(r))
            .and_then(|v| v.clone())
            .ok_or("uninitialized SGPR"),
        VectorSource::Immediate(v) => Ok(format!("0x{v:08x}u")),
        VectorSource::Dpp(_) => Err("DPP requires stage-specific lane execution"),
    }
}
fn write_vgpr(out: &mut String, known: &mut [bool; 256], r: u8, expr: &str) {
    if known[usize::from(r)] {
        writeln!(out, "v{r}={expr};").unwrap();
    } else {
        writeln!(out, "uint v{r}={expr};").unwrap();
        known[usize::from(r)] = true;
    }
}
// PHOENIX_FIRST_LIGHT_V13: FP32 add/sub/mul in the bounded native ALU ABI.
// PHOENIX_FIRST_LIGHT_V31: reuse the audited dword expression lowering.
fn phoenix_v31_unary(op: crate::VectorUnary, src: &str) -> Result<String, &'static str> {
    Ok(super::unary_expression(op, &format!("({src})")))
}

// PHOENIX_FIRST_LIGHT_V32
pub(crate) fn phoenix_v32_helpers(out: &str) -> String {
    let mut h = String::new();
    if out.contains("xenora_f32_key(")
        || out.contains("xenora_f32_nan(")
        || out.contains("xenora_med3_f32(")
    {
        h.push_str(super::MED3_F32_HELPERS);
    }
    let half_arithmetic = [
        "xenora_f16_add(",
        "xenora_f16_mul(",
        "xenora_f16_min(",
        "xenora_f16_max(",
        "xenora_f16_fma(",
        "xenora_f16_med3(",
    ]
    .iter()
    .any(|s| out.contains(*s));
    let half_fract = ["xenora_f16_fract(", "xenora_f16_frexp_"]
        .iter()
        .any(|s| out.contains(*s));
    let integer_to_half = ["xenora_u16_to_f16(", "xenora_i16_to_f16("]
        .iter()
        .any(|s| out.contains(*s));
    let ldexp = out.contains("xenora_f16_ldexp(");
    if half_arithmetic || half_fract || integer_to_half || ldexp {
        h.push_str(super::F16_CLASSIFY_HELPERS);
    }
    if half_arithmetic {
        h.push_str(super::F16_ARITHMETIC_HELPERS);
    }
    if ldexp {
        h.push_str(super::F16_LDEXP_HELPERS);
    }
    if out.contains("xenora_f16_med3(") {
        h.push_str(super::F16_MED3_HELPERS);
    }
    if integer_to_half {
        h.push_str(super::F16_INTEGER_HELPERS);
    }
    if [
        "xenora_f16_to_f32(",
        "xenora_f32_to_f16(",
        "xenora_f16_to_u16(",
        "xenora_f16_to_i16(",
    ]
    .iter()
    .any(|s| out.contains(*s))
    {
        h.push_str(super::F16_CONVERSION_HELPERS);
    }
    if out.contains("xenora_f16_integral(") {
        h.push_str(super::F16_ROUNDING_HELPERS);
    }
    if half_fract {
        h.push_str(super::F16_FRACT_HELPERS);
    }
    if out.contains("xenora_pkrtz_f16(") {
        h.push_str(super::PKRTZ_HELPERS);
    }
    if out.contains("xenora_f32_fract(") || out.contains("xenora_f32_frexp_") {
        h.push_str(super::F32_FRACT_HELPERS);
    }
    if [
        "xenora_f32_to_i32(",
        "xenora_f32_to_u32(",
        "xenora_i4_to_f32(",
    ]
    .iter()
    .any(|s| out.contains(*s))
    {
        h.push_str(super::FLOAT_INT_HELPERS);
    }
    h
}

// Floating compares use ordered binary32 keys with explicit NaN handling.
// 64-bit pairs require a separate operand-span lowering and stay rejected.
pub(crate) fn phoenix_v32_compare(
    op: xenora_decoder::VectorCompareOp,
    a: &str,
    b: &str,
) -> Result<String, &'static str> {
    use xenora_decoder::VectorCompareOp::*;
    if matches!(
        op,
        CmpFF32
            | CmpLtF32
            | CmpEqF32
            | CmpLeF32
            | CmpGtF32
            | CmpLgF32
            | CmpGeF32
            | CmpOF32
            | CmpUF32
            | CmpNgeF32
            | CmpNlgF32
            | CmpNgtF32
            | CmpNleF32
            | CmpNeqF32
            | CmpNltF32
            | CmpTruF32
    ) {
        let ordered = format!("(!xenora_f32_nan({a}) && !xenora_f32_nan({b}))");
        let ka = format!("xenora_f32_key({a})");
        let kb = format!("xenora_f32_key({b})");
        // Ordered comparisons use bit keys (signed zeros share a key), so
        // subnormal comparisons are not affected by Metal's float mode.
        let test = |rel: &str| format!("({ordered} && ({ka} {rel} {kb}))");
        return Ok(match op {
            CmpFF32 => "false".into(),
            CmpTruF32 => "true".into(),
            CmpOF32 => ordered.clone(),
            CmpUF32 => format!("!{ordered}"),
            CmpLtF32 => test("<"),
            CmpEqF32 => test("=="),
            CmpLeF32 => test("<="),
            CmpGtF32 => test(">"),
            CmpLgF32 => test("!="),
            CmpGeF32 => test(">="),
            CmpNgeF32 => format!("!{}", test(">=")),
            CmpNlgF32 => format!("!{}", test("!=")),
            CmpNgtF32 => format!("!{}", test(">")),
            CmpNleF32 => format!("!{}", test("<=")),
            CmpNeqF32 => format!("!{}", test("==")),
            CmpNltF32 => format!("!{}", test("<")),
            _ => unreachable!(),
        });
    }
    let (a, b) = match op {
        CmpLtI32 | CmpEqI32 | CmpLeI32 | CmpGtI32 | CmpNeI32 | CmpGeI32 => {
            (format!("as_type<int>({a})"), format!("as_type<int>({b})"))
        }
        CmpLtI16 | CmpEqI16 | CmpLeI16 | CmpGtI16 | CmpNeI16 | CmpGeI16 => (
            format!("as_type<short>(ushort({a}))"),
            format!("as_type<short>(ushort({b}))"),
        ),
        CmpLtU16 | CmpEqU16 | CmpLeU16 | CmpGtU16 | CmpNeU16 | CmpGeU16 => {
            (format!("ushort({a})"), format!("ushort({b})"))
        }
        CmpLtU32 | CmpEqU32 | CmpLeU32 | CmpGtU32 | CmpNeU32 | CmpGeU32 => {
            (a.to_owned(), b.to_owned())
        }
        CmpFI32 | CmpFU32 => return Ok("false".into()),
        CmpTI32 | CmpTU32 => return Ok("true".into()),
        _ => return Err("V32 comparison requires a distinct width or floating ABI"),
    };
    let relation = match op {
        CmpLtI32 | CmpLtU32 | CmpLtI16 | CmpLtU16 => "<",
        CmpEqI32 | CmpEqU32 | CmpEqI16 | CmpEqU16 => "==",
        CmpLeI32 | CmpLeU32 | CmpLeI16 | CmpLeU16 => "<=",
        CmpGtI32 | CmpGtU32 | CmpGtI16 | CmpGtU16 => ">",
        CmpNeI32 | CmpNeU32 | CmpNeI16 | CmpNeU16 => "!=",
        CmpGeI32 | CmpGeU32 | CmpGeI16 | CmpGeU16 => ">=",
        _ => return Err("V32 comparison relation"),
    };
    Ok(format!("({a} {relation} {b})"))
}
fn phoenix_v32_scalar_constant(
    src: xenora_decoder::ScalarSource,
    words: &[Option<u32>; 108],
) -> Result<u32, &'static str> {
    match src {
        xenora_decoder::ScalarSource::Immediate(v) => Ok(v),
        xenora_decoder::ScalarSource::Register(r) => words
            .get(usize::from(r))
            .copied()
            .flatten()
            .ok_or("V32 scalar source is not a known uniform constant"),
    }
}
fn phoenix_v32_scalar_write(
    dst: u8,
    value: u32,
    scalar: &mut [Option<String>; 108],
    words: &mut [Option<u32>; 108],
    pending: &[Option<String>; 108],
) -> Result<(), &'static str> {
    let d = usize::from(dst);
    if d >= 106 || pending[d].is_some() {
        return Err("V32 scalar destination special or pending");
    }
    scalar[d] = Some(format!("0x{value:08x}u"));
    words[d] = Some(value);
    Ok(())
}

pub(crate) fn binary(op: VectorBinary, l: &str, r: &str) -> Result<String, &'static str> {
    if let Some(symbol) = match op {
        VectorBinary::AddF32 => Some("+"),
        VectorBinary::SubF32 => Some("-"),
        VectorBinary::MulF32 => Some("*"),
        _ => None,
    } {
        return Ok(format!(
            "as_type<uint>(as_type<float>({l}) {symbol} as_type<float>({r}))"
        ));
    }
    if !matches!(
        op,
        VectorBinary::Add
            | VectorBinary::Sub
            | VectorBinary::Xnor
            | VectorBinary::MinSigned
            | VectorBinary::MinUnsigned
            | VectorBinary::MaxSigned
            | VectorBinary::MaxUnsigned
            | VectorBinary::MulUnsigned
            | VectorBinary::MulHiUnsigned
            | VectorBinary::MulHiSigned
            | VectorBinary::And
            | VectorBinary::Or
            | VectorBinary::Xor
            | VectorBinary::ShiftLeft
            | VectorBinary::ShiftRight
            | VectorBinary::ArithmeticShiftRight
            | VectorBinary::Mul24Signed
            | VectorBinary::Mul24Unsigned
            | VectorBinary::MulHi24Signed
            | VectorBinary::MulHi24Unsigned
            | VectorBinary::MulLegacyF32
            | VectorBinary::MinF32
            | VectorBinary::MaxF32
            | VectorBinary::PackB32F16
            | VectorBinary::AddF16
            | VectorBinary::SubF16
            | VectorBinary::MulF16
            | VectorBinary::MinF16
            | VectorBinary::MaxF16
            | VectorBinary::CvtPkrtzF16F32
            | VectorBinary::LdexpF16
    ) {
        return Err("native ALU binary outside bounded subset");
    }
    Ok(super::vector_expression(op, l, r))
}
pub(crate) fn ternary(
    op: VectorTernary,
    a: &str,
    b: &str,
    c: &str,
) -> Result<String, &'static str> {
    Ok(match op {
        VectorTernary::LshlAddU32 => format!("(({a}<<({b}&31u))+{c})"),
        VectorTernary::AddLshlU32 => format!("(({a}+{b})<<({c}&31u))"),
        VectorTernary::Add3U32 => format!("({a}+{b}+{c})"),
        VectorTernary::LshlOrB32 => format!("(({a}<<({b}&31u))|{c})"),
        VectorTernary::AndOrB32 => format!("(({a}&{b})|{c})"),
        VectorTernary::Or3B32 => format!("({a}|{b}|{c})"),
        VectorTernary::BfeU32 => format!("(({a} >> ({b}&31u)) & ((1u<<({c}&31u))-1u))"),
        VectorTernary::BfeI32 => {
            let w = format!("({c}&31u)");
            let extracted =
                format!("(as_type<uint>(as_type<int>({a}) >> ({b}&31u)) & ((1u<<{w})-1u))");
            let sign = format!("(1u<<(({w}+31u)&31u))");
            format!("({w}==0u ? 0u : (({extracted}^{sign})-{sign}))")
        }
        VectorTernary::BfiB32 => format!("(({a}&{b})|(~{a}&{c}))"),
        VectorTernary::AlignBitB32 => format!("uint(((ulong({a})<<32u)|ulong({b}))>>({c}&31u))"),
        VectorTernary::AlignByteB32 => {
            format!("(({c}&31u)>=8u ? 0u : uint(((ulong({a})<<32u)|ulong({b}))>>(({c}&7u)*8u)))")
        }
        VectorTernary::Min3I32 => format!(
            "as_type<uint>(min(min(as_type<int>({a}),as_type<int>({b})),as_type<int>({c})))"
        ),
        VectorTernary::Min3U32 => format!("min(min({a},{b}),{c})"),
        VectorTernary::Max3I32 => format!(
            "as_type<uint>(max(max(as_type<int>({a}),as_type<int>({b})),as_type<int>({c})))"
        ),
        VectorTernary::Max3U32 => format!("max(max({a},{b}),{c})"),
        VectorTernary::Med3I32 => format!(
            "as_type<uint>(max(min(as_type<int>({a}),as_type<int>({b})),min(max(as_type<int>({a}),as_type<int>({b})),as_type<int>({c}))))"
        ),
        VectorTernary::Med3U32 => format!("max(min({a},{b}),min(max({a},{b}),{c}))"),
        VectorTernary::FmaF16 => {
            format!("xenora_f16_fma(({a})&0xffffu,({b})&0xffffu,({c})&0xffffu)")
        }
        VectorTernary::Min3F16 => {
            format!("xenora_f16_min(xenora_f16_min(({a})&0xffffu,({b})&0xffffu),({c})&0xffffu)")
        }
        VectorTernary::Max3F16 => {
            format!("xenora_f16_max(xenora_f16_max(({a})&0xffffu,({b})&0xffffu),({c})&0xffffu)")
        }
        VectorTernary::Med3F16 => {
            format!("xenora_f16_med3(({a})&0xffffu,({b})&0xffffu,({c})&0xffffu)")
        }
        _ => return Err("native ALU ternary outside bounded subset"),
    })
}
/// Compiles decoded straight-line native RDNA2 integer ALU into executable MSL.
/// Refuses control flow, descriptor loads, exports, memory, and unknown inputs.
/// This path is deliberately separate from the existing authored Wave32 ABI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalarRegion {
    pub guest_base: u64,
    pub input_word: u32,
    pub words: u32,
}
/// Explicit conformance ABI; the host must dispatch exactly the declared input
/// length and provide a buffer of that length. Not a guest descriptor resolver.
pub fn compile_alu(instructions: &[Instruction], abi: &AluAbi) -> Result<String, &'static str> {
    compile_alu_bound(instructions, abi, &[], 0)
}
pub fn compile_alu_bound(
    instructions: &[Instruction],
    abi: &AluAbi,
    regions: &[ScalarRegion],
    input_words: u32,
) -> Result<String, &'static str> {
    compile_alu_with_exchange(
        instructions,
        abi,
        regions,
        input_words,
        FirstLaneExchange::Reference,
    )
}

/// Include this selection in the pipeline key when caching by guest code.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum FirstLaneExchange {
    Reference,
    /// Publish the active bit and the word together. Requires up to 1024
    /// additional bytes of static threadgroup storage and a full Wave64 group.
    Paired,
}

/// The paired path is opt-in pending device differential readback.
pub fn compile_alu_with_exchange(
    instructions: &[Instruction],
    abi: &AluAbi,
    regions: &[ScalarRegion],
    input_words: u32,
    exchange: FirstLaneExchange,
) -> Result<String, &'static str> {
    if !regions.is_empty() && input_words == 0 {
        return Err("missing scalar memory extent");
    }
    for (i, r) in regions.iter().enumerate() {
        let end = r
            .guest_base
            .checked_add(u64::from(r.words) * 4)
            .ok_or("guest region overflow")?;
        if r.words == 0
            || r.guest_base % 4 != 0
            || r.input_word
                .checked_add(r.words)
                .is_none_or(|v| v > input_words)
        {
            return Err("invalid scalar memory region");
        }
        for other in &regions[..i] {
            let other_end = other
                .guest_base
                .checked_add(u64::from(other.words) * 4)
                .ok_or("guest region overflow")?;
            if r.guest_base < other_end && other.guest_base < end {
                return Err("overlapping scalar memory regions");
            }
        }
    }
    if instructions.is_empty() || instructions.len() > 4096 {
        return Err("instruction count");
    }
    if abi.lane_vgpr == Some(abi.input_vgpr) {
        return Err("input/lane alias");
    }
    let mut scalar: [Option<String>; 108] = std::array::from_fn(|_| None);
    let mut pointer_words = [None; 108];
    let mut scc: Option<bool> = None;
    let mut pending: [Option<String>; 108] = std::array::from_fn(|_| None);
    for &(r, v) in &abi.scalar_words {
        let slot = scalar.get_mut(usize::from(r)).ok_or("SGPR index")?;
        if slot.replace(format!("0x{v:08x}u")).is_some() {
            return Err("duplicate SGPR");
        }
        pointer_words[usize::from(r)] = Some(v);
    }
    let mut known = [false; 256];
    let mut out = String::from(
        "#include <metal_stdlib>\nusing namespace metal;\nkernel void phoenix_native_alu(device const uint* input [[buffer(0)]],device uint* output [[buffer(1)]],uint gid [[thread_position_in_grid]],uint lane [[thread_index_in_threadgroup]]) {\n",
    );
    write_vgpr(&mut out, &mut known, abi.input_vgpr, "input[gid]");
    if let Some(r) = abi.lane_vgpr {
        write_vgpr(&mut out, &mut known, r, "lane");
    }
    let mut ended = false;
    let mut load_id = 0u32;
    let mut wave_masked = false;
    let mut lane_read_id = 0u32;
    let mut first_lane_bank = 0;
    let mut ds_pending: Option<(u8, String)> = None;
    // A whole 64-lane group is a caller obligation. All lanes execute all
    // barriers, including lanes whose EXEC bit was cleared by CMPX.
    let wave_ops = instructions.iter().any(|i| {
        matches!(
            i,
            Instruction::DataShareSwizzle { .. }
                | Instruction::NativeReadLane { .. }
                | Instruction::NativeReadFirstLane { .. }
                | Instruction::NativeCmpxEqU32 { .. }
                | Instruction::NativeCndmaskImmediate { .. }
        ) || matches!(
            i,
            Instruction::VectorCompare { .. }
                | Instruction::VectorAlu {
                    op: xenora_decoder::VectorAluOp::CndmaskB32,
                    ..
                }
        )
    });
    if wave_ops {
        let signature = "uint lane [[thread_index_in_threadgroup]]) {";
        if !out.contains(signature) {
            return Err("wave kernel signature");
        }
        out=out.replacen(signature,"uint lane [[thread_index_in_threadgroup]], uint phoenix_v16_group [[threads_per_threadgroup]]) {\nif(phoenix_v16_group!=64u) return;",1);
        out.push_str("threadgroup uint phoenix_v16_lanes[64]; bool phoenix_v16_exec=true;\n");
        if exchange == FirstLaneExchange::Paired {
            let sites = instructions
                .iter()
                .filter(|i| matches!(i, Instruction::NativeReadFirstLane { .. }))
                .take(2)
                .count();
            if sites != 0 {
                writeln!(out, "threadgroup uint2 first_lane_words[{sites}][64];").unwrap();
            }
        }
    }
    for &ins in instructions {
        if matches!(
            ins,
            Instruction::ScalarNop { .. }
                | Instruction::VectorNop
                | Instruction::InstructionPrefetch { .. }
        ) {
            continue;
        }
        if ended {
            return Err("instruction after end program");
        }
        if let Some((reg, name)) = ds_pending.as_ref() {
            if matches!(
                ins,
                Instruction::WaitScalarLoad | Instruction::NativeWaitCounts { lgkm: 0, .. }
            ) {
                write_vgpr(&mut out, &mut known, *reg, name);
                ds_pending = None;
            } else {
                return Err("DS swizzle requires full LGKM wait before dependent execution");
            }
        }
        let (dst, expr) = match ins {
            Instruction::DataShareSwizzle { dst, data, pattern } => {
                if wave_masked {
                    return Err("masked DS swizzle requires inactive-lane semantics");
                }
                let value = source(VectorSource::Register(data), &known, &scalar)?;
                let target = phoenix_v29_swizzle_expr(pattern)?;
                let name = format!("phoenix_v29_ds_{lane_read_id}");
                lane_read_id += 1;
                // The wave_masked rejection above means every lane is active
                // here and contributes its current VGPR, exactly as the
                // scratch store did. Admitted patterns provably keep the
                // source lane in the destination's 32-lane half, so the
                // in-simdgroup id is target&31 for the 1D 64-wide dispatch.
                if phoenix_v29_swizzle_within_simdgroup(pattern) {
                    writeln!(
                        out,
                        "uint {name}=simd_shuffle({value},ushort(({target})&31u));"
                    )
                    .unwrap();
                } else {
                    writeln!(out,"phoenix_v16_lanes[lane]={value}; threadgroup_barrier(mem_flags::mem_threadgroup); uint {name}=phoenix_v16_lanes[{target}]; threadgroup_barrier(mem_flags::mem_threadgroup);").unwrap();
                }
                ds_pending = Some((dst, name));
                continue;
            }

            Instruction::EndProgram => {
                if pending.iter().any(Option::is_some) {
                    return Err("unretired scalar memory load");
                }
                ended = true;
                continue;
            }
            Instruction::ScalarPointerLoad {
                dst,
                base,
                offset,
                dwords,
            } => {
                let b = usize::from(base);
                let d = usize::from(dst);
                let n = usize::from(dwords);
                if !matches!(dwords, 1 | 2 | 4 | 8 | 16)
                    || base % 2 != 0
                    || offset % 4 != 0
                    || b + 1 >= 106
                    || d + n > 106
                {
                    return Err("invalid scalar load registers");
                }
                let address = (u64::from(pointer_words[b + 1].ok_or("unbound pointer high")?)
                    << 32)
                    | u64::from(pointer_words[b].ok_or("unbound pointer low")?);
                let address = address
                    .checked_add(u64::from(offset))
                    .ok_or("scalar address overflow")?;
                if address % 4 != 0 {
                    return Err("unaligned scalar address");
                }
                let end = address
                    .checked_add(u64::from(dwords) * 4)
                    .ok_or("scalar load overflow")?;
                let region = regions
                    .iter()
                    .find(|r| {
                        address >= r.guest_base && end <= r.guest_base + u64::from(r.words) * 4
                    })
                    .ok_or("unmapped scalar load")?;
                let word = region.input_word + ((address - region.guest_base) / 4) as u32;
                for i in 0..n {
                    let r = d + i;
                    if pending[r].is_some() {
                        return Err("overlapping pending scalar load");
                    }
                    let name = format!("smem_{load_id}_{i}");
                    writeln!(out, "uint {name}=input[{}u];", word + i as u32).unwrap();
                    scalar[r] = None;
                    pointer_words[r] = None;
                    pending[r] = Some(name);
                }
                load_id += 1;
                continue;
            }
            // PHOENIX_FIRST_LIGHT_V14: this native ALU path issues no async
            // transactions. Loads are synchronous MSL buffer reads. Retiring
            // all prior SMEM on an LGKM wait is conservative (<= threshold).
            Instruction::NativeWaitCounts { lgkm, .. } => {
                if lgkm < 63 {
                    for (slot, value) in scalar.iter_mut().zip(&mut pending) {
                        if let Some(v) = value.take() {
                            *slot = Some(v);
                        }
                    }
                }
                continue;
            }
            Instruction::WaitScalarLoad => {
                for (slot, value) in scalar.iter_mut().zip(&mut pending) {
                    if let Some(v) = value.take() {
                        *slot = Some(v);
                    }
                }
                continue;
            }
            Instruction::NativeScalarAddF32 { dst, src0, src1 } => {
                let a = source(VectorSource::Scalar(src0), &known, &scalar)?;
                let b = source(VectorSource::Scalar(src1), &known, &scalar)?;
                (dst, binary(VectorBinary::AddF32, &a, &b)?)
            }
            Instruction::VectorCompare {
                op,
                src0: VectorSource::Immediate(0),
                src1: src,
            } if op.assembly_name() == "v_cmp_eq_u32_e32" => {
                let v = source(VectorSource::Register(src), &known, &scalar)?;
                let lo = format!("phoenix_v17_vcc_lo_{lane_read_id}");
                let hi = format!("phoenix_v17_vcc_hi_{lane_read_id}");
                lane_read_id += 1;
                writeln!(out,"phoenix_v16_lanes[lane]=(phoenix_v16_exec && ({v}==0u))?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); uint {lo}=0u; uint {hi}=0u; for(uint bit=0u;bit<32u;bit++) {{ {lo}|=phoenix_v16_lanes[bit]<<bit; {hi}|=phoenix_v16_lanes[bit+32u]<<bit; }} threadgroup_barrier(mem_flags::mem_threadgroup);").unwrap();
                scalar[106] = Some(lo);
                scalar[107] = Some(hi);
                pointer_words[106] = None;
                pointer_words[107] = None;
                continue;
            }
            Instruction::NativeCndmaskImmediate { dst, src0, src1 } => {
                // Explicit initial Wave64 VCC pair, never fabricate a mask.
                // Any unsupported compare/carry instruction still fails closed.
                let lo = scalar[106].as_ref().ok_or("unbound VCC low")?;
                let hi = scalar[107].as_ref().ok_or("unbound VCC high")?;
                (
                    dst,
                    format!("((((lane<32u?{lo}:{hi})>>(lane&31u))&1u)!=0u?{src1}u:{src0}u)"),
                )
            }

            Instruction::ScalarAlu {
                op,
                dst,
                src0,
                src1,
            } => {
                let a = phoenix_v32_scalar_constant(src0, &pointer_words)?;
                let b = phoenix_v32_scalar_constant(src1, &pointer_words)?;
                let carry = if op.reads_scc() {
                    scc.ok_or("V32 SCC input is uninitialized")?
                } else {
                    false
                };
                let (v, flag) = op.evaluate(a, b, carry);
                phoenix_v32_scalar_write(dst, v, &mut scalar, &mut pointer_words, &pending)?;
                if let Some(v) = flag {
                    scc = Some(v);
                }
                continue;
            }
            Instruction::ScalarUnary { op, dst, src } => {
                if op.writes_exec() {
                    return Err("V32 scalar EXEC update requires structured Wave64 control");
                }
                let a = phoenix_v32_scalar_constant(src, &pointer_words)?;
                let (v, _, flag) = op.evaluate(a, 0);
                phoenix_v32_scalar_write(dst, v, &mut scalar, &mut pointer_words, &pending)?;
                if let Some(v) = flag {
                    scc = Some(v);
                }
                continue;
            }
            Instruction::ScalarCompare { op, src0, src1 } => {
                if op.width() != 32 {
                    return Err("V32 scalar 64-bit pair comparison not admitted");
                }
                let a = phoenix_v32_scalar_constant(src0, &pointer_words)?;
                let b = phoenix_v32_scalar_constant(src1, &pointer_words)?;
                scc = Some(op.test_bits(u64::from(a), u64::from(b)));
                continue;
            }
            Instruction::VectorCompare { op, src0, src1 } => {
                let a = source(src0, &known, &scalar)?;
                let b = source(VectorSource::Register(src1), &known, &scalar)?;
                let predicate = phoenix_v32_compare(op, &a, &b)?;
                let lo = format!("phoenix_v32_vcc_lo_{lane_read_id}");
                let hi = format!("phoenix_v32_vcc_hi_{lane_read_id}");
                lane_read_id += 1;
                writeln!(out,"phoenix_v16_lanes[lane]=(phoenix_v16_exec && ({predicate}))?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); uint {lo}=0u; uint {hi}=0u; for(uint bit=0u;bit<32u;bit++) {{ {lo}|=phoenix_v16_lanes[bit]<<bit; {hi}|=phoenix_v16_lanes[bit+32u]<<bit; }} threadgroup_barrier(mem_flags::mem_threadgroup);").unwrap();
                scalar[106] = Some(lo);
                scalar[107] = Some(hi);
                pointer_words[106] = None;
                pointer_words[107] = None;
                continue;
            }
            Instruction::VectorAlu {
                op: xenora_decoder::VectorAluOp::CndmaskB32,
                dst,
                src0,
                src1,
            } => {
                let a = source(src0, &known, &scalar)?;
                let b = source(VectorSource::Register(src1), &known, &scalar)?;
                let lo = scalar[106].as_ref().ok_or("V32 unbound VCC low")?;
                let hi = scalar[107].as_ref().ok_or("V32 unbound VCC high")?;
                (
                    dst,
                    format!("((((lane<32u?{lo}:{hi})>>(lane&31u))&1u)!=0u?{b}:{a})"),
                )
            }
            Instruction::VectorAluVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                let op = op.base();
                let a = source(VectorSource::Register(src0), &known, &scalar)?;
                let b = source(VectorSource::Register(src1), &known, &scalar)?;
                if op.writes_vcc() {
                    return Err("V32 VOP3 carry requires mask write");
                }
                let VectorLowering::Binary(kind) = op.lowering() else {
                    return Err("V32 VOP3 condition");
                };
                let (a, b) = if op.swaps_sources() {
                    (&b, &a)
                } else {
                    (&a, &b)
                };
                (dst, binary(kind, a, b)?)
            }
            Instruction::VectorF16AluVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                let a = source(src0, &known, &scalar)?;
                let b = source(src1, &known, &scalar)?;
                let op = op.base();
                let (a, b) = if op.swaps_sources() {
                    (&b, &a)
                } else {
                    (&a, &b)
                };
                let VectorLowering::Binary(kind) = op.lowering() else {
                    return Err("V32 half condition");
                };
                if kind.is_accumulator() {
                    let c = source(VectorSource::Register(dst), &known, &scalar)?;
                    (dst, ternary(VectorTernary::FmaF16, a, b, &c)?)
                } else {
                    (dst, binary(kind, a, b)?)
                }
            }
            Instruction::VectorLdexpF16Vop3 {
                dst, src0, src1, ..
            } => {
                let a = source(src0, &known, &scalar)?;
                let b = source(src1, &known, &scalar)?;
                (dst, binary(VectorBinary::LdexpF16, &a, &b)?)
            }
            Instruction::VectorF16TernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } => {
                use xenora_decoder::VectorF16TernaryVop3Op as T;
                let a = source(src0, &known, &scalar)?;
                let b = source(src1, &known, &scalar)?;
                let c = source(src2, &known, &scalar)?;
                let kind = match op {
                    T::FmaF16 => VectorTernary::FmaF16,
                    T::Min3F16 => VectorTernary::Min3F16,
                    T::Max3F16 => VectorTernary::Max3F16,
                    T::Med3F16 => VectorTernary::Med3F16,
                };
                (dst, ternary(kind, &a, &b, &c)?)
            }
            Instruction::NativeNullMove => continue,
            Instruction::NativeReadLane { dst, src, lane } => {
                if dst > 105 || lane >= 64 || pending[usize::from(dst)].is_some() {
                    return Err("readlane operand or pending SGPR");
                }
                let value = source(VectorSource::Register(src), &known, &scalar)?;
                let name = format!("phoenix_v16_read_{lane_read_id}");
                lane_read_id += 1;
                writeln!(out,"phoenix_v16_lanes[lane]={value}; threadgroup_barrier(mem_flags::mem_threadgroup); uint {name}=phoenix_v16_lanes[{lane}u]; threadgroup_barrier(mem_flags::mem_threadgroup);").unwrap();
                scalar[usize::from(dst)] = Some(name);
                pointer_words[usize::from(dst)] = None;
                continue;
            }
            // PHOENIX_V70_READFIRSTLANE: V_READFIRSTLANE_B32 reads the
            // lowest EXEC-active lane (FindFirst1fromLSB(exec), lane 0 when
            // EXEC is empty), not this lane's own 32-lane half. The Rust
            // model (`Wave64::read_first_lane`) and the exchange helper
            // (`x_readfirst64`) already implement that; this emitter used to
            // read slot 0 unconditionally, which is wrong under divergence.
            Instruction::NativeReadFirstLane { dst, src } => {
                if dst > 105 || pending[usize::from(dst)].is_some() {
                    return Err("readfirstlane operand or pending SGPR");
                }
                let value = source(src, &known, &scalar)?;
                let name = format!("phoenix_v70_rfl_{lane_read_id}");
                let first = format!("phoenix_v70_first_{lane_read_id}");
                lane_read_id += 1;
                match exchange {
                    FirstLaneExchange::Reference => {
                        writeln!(out,"phoenix_v16_lanes[lane]=phoenix_v16_exec?1u:0u; threadgroup_barrier(mem_flags::mem_threadgroup); uint {first}=64u; for(uint i=0u;i<64u;i++){{ if(phoenix_v16_lanes[i]!=0u){{ {first}=i; break; }} }} threadgroup_barrier(mem_flags::mem_threadgroup); phoenix_v16_lanes[lane]={value}; threadgroup_barrier(mem_flags::mem_threadgroup); {first}=({first}==64u)?0u:{first}; uint {name}=phoenix_v16_lanes[{first}]; threadgroup_barrier(mem_flags::mem_threadgroup);").unwrap();
                    }
                    FirstLaneExchange::Paired => {
                        // The next site's barrier completes all reads of this
                        // bank before the following site can overwrite it.
                        // No assumption about lockstep between SIMD groups.
                        let bank = first_lane_bank;
                        first_lane_bank ^= 1;
                        writeln!(out, "first_lane_words[{bank}][lane]=uint2(uint({value}),uint(phoenix_v16_exec));
threadgroup_barrier(mem_flags::mem_threadgroup);
uint {first}=0u;
for(uint i=0u;i<64u;i++) {{
    if(first_lane_words[{bank}][i].y!=0u) {{ {first}=i; break; }}
}}
uint {name}=first_lane_words[{bank}][{first}].x;").unwrap();
                    }
                }
                scalar[usize::from(dst)] = Some(name);
                pointer_words[usize::from(dst)] = None;
                continue;
            }
            Instruction::NativeCmpxEqU32 { src } => {
                let value = source(VectorSource::Register(src), &known, &scalar)?;
                writeln!(out, "phoenix_v16_exec=phoenix_v16_exec && ({value}==0u);").unwrap();
                wave_masked = true;
                continue;
            }
            // PHOENIX_V50_SHADER_RESOURCE_RECOVERY
            Instruction::NativeFmaF32 {
                dst,
                sources,
                abs,
                neg,
                omod,
                clamp,
            } => {
                let mut args = Vec::with_capacity(3);
                for (i, src) in sources.into_iter().enumerate() {
                    let mut a = source(src, &known, &scalar)?;
                    if abs & (1 << i) != 0 {
                        a = format!("({a}&0x7fffffffu)");
                    }
                    if neg & (1 << i) != 0 {
                        a = format!("({a}^0x80000000u)");
                    }
                    args.push(format!("as_type<float>({a})"));
                }
                let mut e = format!("fma({},{},{})", args[0], args[1], args[2]);
                if omod != 0 {
                    e = format!("({e} * {}f)", [0.0f32, 2.0, 4.0, 0.5][omod as usize]);
                }
                if clamp {
                    e = format!("(isnan({e}) ? 0.0f : clamp({e}, 0.0f, 1.0f))");
                }
                (dst, format!("as_type<uint>({e})"))
            }
            Instruction::NativeFmacF32 {
                dst,
                src0,
                src1,
                abs,
                neg,
                omod,
                clamp,
            } => {
                let mut a = source(src0, &known, &scalar)?;
                let mut b = source(src1, &known, &scalar)?;
                let mut c = source(VectorSource::Register(dst), &known, &scalar)?;
                if abs & 1 != 0 {
                    a = format!("({a}&0x7fffffffu)");
                }
                if neg & 1 != 0 {
                    a = format!("({a}^0x80000000u)");
                }
                if abs & 2 != 0 {
                    b = format!("({b}&0x7fffffffu)");
                }
                if neg & 2 != 0 {
                    b = format!("({b}^0x80000000u)");
                }
                if abs & 4 != 0 {
                    c = format!("({c}&0x7fffffffu)");
                }
                if neg & 4 != 0 {
                    c = format!("({c}^0x80000000u)");
                }
                let mut e =
                    format!("fma(as_type<float>({a}),as_type<float>({b}),as_type<float>({c}))");
                if omod != 0 {
                    e = format!("({e} * {}f)", [0.0f32, 2.0, 4.0, 0.5][omod as usize]);
                }
                if clamp {
                    e = format!("(isnan({e}) ? 0.0f : clamp({e}, 0.0f, 1.0f))");
                }
                (dst, format!("as_type<uint>({e})"))
            }
            Instruction::NativeFloatTriple { dst, sources, mode } => {
                let a = source(VectorSource::Register(sources[0]), &known, &scalar)?;
                let b = source(VectorSource::Register(sources[1]), &known, &scalar)?;
                let c = source(VectorSource::Register(sources[2]), &known, &scalar)?;
                let a = format!("as_type<float>({a})");
                let b = format!("as_type<float>({b})");
                let c = format!("as_type<float>({c})");
                let expr = match mode {
                    0 => format!("fmin(fmin({a},{b}),{c})"),
                    1 => format!("fmax(fmax({a},{b}),{c})"),
                    2 => format!("fmax(fmin({a},{b}),fmin(fmax({a},{b}),{c}))"),
                    _ => return Err("float triple mode"),
                };
                (dst, format!("as_type<uint>({expr})"))
            }
            Instruction::NativeExpF32 { dst, src } => {
                let a = source(src, &known, &scalar)?;
                (dst, format!("as_type<uint>(exp2(as_type<float>({a})))"))
            }
            Instruction::NativeLogF32 { dst, src } => {
                let a = source(src, &known, &scalar)?;
                (dst, format!("as_type<uint>(log2(as_type<float>({a})))"))
            }
            Instruction::NativeRcpF32 { dst, src } => {
                let a = source(src, &known, &scalar)?;
                (dst, format!("as_type<uint>(1.0f / as_type<float>({a}))"))
            }
            Instruction::VectorBinaryMixedVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                let VectorLowering::Binary(b) = op.lowering() else {
                    return Err("mixed VOP3 condition");
                };
                let a = source(src0, &known, &scalar)?;
                let c = source(src1, &known, &scalar)?;
                (dst, binary(b, &a, &c)?)
            }
            Instruction::VectorBinaryVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                let VectorLowering::Binary(b) = op.lowering() else {
                    return Err("VOP3 condition");
                };
                let a = source(VectorSource::Register(src0), &known, &scalar)?;
                let c = source(VectorSource::Register(src1), &known, &scalar)?;
                (dst, binary(b, &a, &c)?)
            }
            Instruction::VectorUnary { op, dst, src } => {
                let value = source(src, &known, &scalar)?;
                (dst, phoenix_v31_unary(op.lowering(), &value)?)
            }
            Instruction::VectorUnaryVop3 { op, dst, src } => {
                let value = source(VectorSource::Register(src), &known, &scalar)?;
                (dst, phoenix_v31_unary(op.base().lowering(), &value)?)
            }
            Instruction::VectorPackF16Vop3 {
                dst, src0, src1, ..
            } => {
                let a = source(src0, &known, &scalar)?;
                let b = source(src1, &known, &scalar)?;
                (dst, binary(VectorBinary::PackB32F16, &a, &b)?)
            }
            Instruction::VectorSwap { dst, src, .. } => {
                let a = source(VectorSource::Register(dst), &known, &scalar)?;
                let b = source(VectorSource::Register(src), &known, &scalar)?;
                if dst != src {
                    let tmp = format!("phoenix_v31_swap_{lane_read_id}");
                    lane_read_id += 1;
                    if wave_masked {
                        writeln!(
                            out,
                            "if(phoenix_v16_exec) {{ uint {tmp}={a}; v{dst}={b}; v{src}={tmp}; }}"
                        )
                        .unwrap();
                    } else {
                        writeln!(out, "uint {tmp}={a}; v{dst}={b}; v{src}={tmp};").unwrap();
                    }
                }
                continue;
            }
            Instruction::MoveB32 { dst, src } => (dst, source(src, &known, &scalar)?),
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } => {
                if op.writes_vcc() {
                    return Err("VCC-writing arithmetic needs wave mask lowering");
                }
                let VectorLowering::Binary(b) = op.lowering() else {
                    return Err("conditional vector operation");
                };
                let a = source(src0, &known, &scalar)?;
                let c = source(VectorSource::Register(src1), &known, &scalar)?;
                let (l, r) = if op.swaps_sources() {
                    (&c, &a)
                } else {
                    (&a, &c)
                };
                if b.is_accumulator() {
                    let old = source(VectorSource::Register(dst), &known, &scalar)?;
                    (dst, ternary(VectorTernary::FmaF16, l, r, &old)?)
                } else {
                    (dst, binary(b, l, r)?)
                }
            }
            Instruction::VectorIntegerTernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } => {
                let a = source(VectorSource::Register(src0), &known, &scalar)?;
                let b = source(VectorSource::Register(src1), &known, &scalar)?;
                let c = source(VectorSource::Register(src2), &known, &scalar)?;
                (dst, ternary(op.lowering(), &a, &b, &c)?)
            }
            Instruction::VectorIntegerMixedVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } => {
                let a = source(src0, &known, &scalar)?;
                let b = source(src1, &known, &scalar)?;
                let c = source(src2, &known, &scalar)?;
                (dst, ternary(op.lowering(), &a, &b, &c)?)
            }
            _ => {
                return Err(
                    "native ALU instruction requires unimplemented ABI or execution semantics",
                );
            }
        };
        if wave_masked {
            // Do not invent inactive values of previously undefined VGPRs.
            if !known[usize::from(dst)] {
                return Err("masked write to undefined VGPR");
            }
            writeln!(out, "if(phoenix_v16_exec) {{ v{dst}={expr}; }}").unwrap();
        } else {
            write_vgpr(&mut out, &mut known, dst, &expr);
        }
    }
    if !ended || !known[usize::from(abi.output_vgpr)] {
        return Err("missing end program or output register");
    }
    writeln!(out, "output[gid]=v{};\n}}", abi.output_vgpr).unwrap();
    let helpers = phoenix_v32_helpers(&out);
    if !helpers.is_empty() {
        let at = out
            .find("kernel void phoenix_native_alu")
            .ok_or("V32 kernel signature")?;
        out.insert_str(at, &helpers);
    }
    Ok(out)
}
pub fn compile_alu_bytes(code: &[u8], abi: &AluAbi) -> Result<String, &'static str> {
    if code.is_empty() || code.len() > 16384 {
        return Err("native ALU code size");
    }
    let d = xenora_decoder::decode(Architecture::Gfx1030, code)
        .map_err(|_| "native instruction decode")?;
    let ins: Vec<_> = d.into_iter().map(|d| d.instruction).collect();
    compile_alu(&ins, abi)
}

/// Conservative CFG analysis: branch destinations must be instruction
/// boundaries. Post-dominator sets include a virtual exit. Regions with no
/// path to an exit are rejected rather than declared barrier safe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlFlow {
    pub successors: Vec<Vec<usize>>,
    pub postdominators: Vec<Vec<usize>>,
}
pub fn control_flow(code: &[u8]) -> Result<ControlFlow, &'static str> {
    if code.is_empty() || code.len() > 4096 {
        return Err("CFG code bound");
    }
    let d = xenora_decoder::decode(Architecture::Gfx1030, code).map_err(|_| "CFG decode")?;
    let n = d.len();
    if n == 0 || n > 1024 {
        return Err("CFG node bound");
    }
    let mut succ = vec![Vec::new(); n + 1];
    for (i, x) in d.iter().enumerate() {
        if matches!(x.instruction, Instruction::EndProgram) {
            succ[i].push(n);
            continue;
        }
        if let Some(t) = x.branch_target() {
            let j = d
                .binary_search_by_key(&t, |v| v.offset)
                .map_err(|_| "branch boundary")?;
            succ[i].push(j);
            if !matches!(x.instruction, Instruction::Branch { .. }) {
                succ[i].push(i + 1);
            }
        } else {
            succ[i].push(i + 1);
        }
        if i + 1 == n && succ[i].contains(&n) {
            return Err("unterminated fallthrough");
        }
    }
    let mut reaches = vec![false; n + 1];
    reaches[n] = true;
    for _ in 0..n {
        let mut change = false;
        for i in 0..n {
            if !reaches[i] && succ[i].iter().any(|&j| reaches[j]) {
                reaches[i] = true;
                change = true;
            }
        }
        if !change {
            break;
        }
    }
    if reaches.iter().any(|&v| !v) {
        return Err("CFG contains a region with no path to exit");
    }
    let mut pd = vec![vec![true; n + 1]; n + 1];
    pd[n].fill(false);
    pd[n][n] = true;
    for _ in 0..=n {
        let mut changed = false;
        for i in (0..n).rev() {
            let mut next = vec![true; n + 1];
            for &j in &succ[i] {
                for (x, b) in next.iter_mut().zip(&pd[j]) {
                    *x &= *b;
                }
            }
            next[i] = true;
            if pd[i] != next {
                pd[i] = next;
                changed = true;
            }
        }
        if !changed {
            return Ok(ControlFlow {
                successors: succ,
                postdominators: pd
                    .into_iter()
                    .map(|r| {
                        r.into_iter()
                            .enumerate()
                            .filter_map(|(i, b)| b.then_some(i))
                            .collect()
                    })
                    .collect(),
            });
        }
    }
    Err("CFG did not converge")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn phoenix_v11_wave64_masks_and_cross_half() {
        let mut w = Wave64::default();
        w.exec = Mask64::from_halves(0x80000000, 1);
        let a = std::array::from_fn(|i| i as u32);
        assert_eq!(w.exec.first(), Some(31));
        assert_eq!(w.exec.count(), 2);
        assert_eq!(w.reduce_add(&a), 63);
        w.compare(&std::array::from_fn(|i| i >= 32));
        assert_eq!(w.vcc.halves(), [0, 1]);
        let b = w.exchange(&a, &std::array::from_fn(|i| (i ^ 32) as u32), &[999; 64]);
        assert_eq!(b[31], 63);
        assert_eq!(b[32], 0);
        assert_eq!(b[30], 999);
        let mut dst = [0; 64];
        w.masked_write(&mut dst, &a);
        assert_eq!(dst[31], 31);
        assert_eq!(dst[32], 32);
        assert_eq!(dst[33], 0);
        assert_eq!(w.read_first_lane(&a), Some(31));
        w.exec = Mask64(0);
        assert_eq!(w.read_first_lane(&a), None);
    }
    #[test]
    fn phoenix_v11_wave64_alu_translation() {
        use xenora_decoder::VectorIntegerTernaryVop3Op as T;
        let abi = AluAbi {
            input_vgpr: 0,
            lane_vgpr: Some(1),
            output_vgpr: 2,
            scalar_words: vec![(3, 7)],
        };
        let i = Instruction::VectorIntegerMixedVop3 {
            op: T::LshlAddU32,
            dst: 2,
            src0: VectorSource::Register(0),
            src1: VectorSource::Immediate(3),
            src2: VectorSource::Scalar(3),
        };
        let s = compile_alu(&[i, Instruction::EndProgram], &abi).unwrap();
        assert!(s.contains("v0<<(0x00000003u&31u)"));
        assert!(s.contains("0x00000007u"));
        assert!(compile_alu(&[Instruction::EndProgram], &abi).is_err());
        let mov = AluAbi {
            output_vgpr: 1,
            lane_vgpr: None,
            ..abi
        };
        let code: Vec<u8> = [0x7e020300u32, 0xbf810000]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        assert!(
            compile_alu_bytes(&code, &mov)
                .unwrap()
                .contains("uint v1=v0;")
        );
    }
    #[test]
    fn phoenix_v11_cfg_postdom() {
        // SCC1: take end at +8, otherwise execute NOP at +4.
        let code: Vec<u8> = [0xbf850001u32, 0xbf800000, 0xbf810000]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let cfg = control_flow(&code).unwrap();
        assert_eq!(cfg.successors[0], vec![2, 1]);
        assert!(cfg.postdominators[0].contains(&2));
        assert!(!cfg.postdominators[0].contains(&1));
        assert!(control_flow(&0xbf82ffffu32.to_le_bytes()).is_err());
    }
}

pub fn compile_alu_bytes_bound(
    code: &[u8],
    abi: &AluAbi,
    regions: &[ScalarRegion],
    input_words: u32,
) -> Result<String, &'static str> {
    if code.is_empty() || code.len() > 16384 {
        return Err("native ALU code size");
    }
    let d = xenora_decoder::decode(Architecture::Gfx1030, code)
        .map_err(|_| "native instruction decode")?;
    let ins: Vec<_> = d.into_iter().map(|d| d.instruction).collect();
    compile_alu_bound(&ins, abi, regions, input_words)
}
#[cfg(test)]
#[test]
fn phoenix_v12_scalar_pointer_binding() {
    let abi = AluAbi {
        input_vgpr: 0,
        lane_vgpr: None,
        output_vgpr: 1,
        scalar_words: vec![(4, 0x1000), (5, 0)],
    };
    let region = ScalarRegion {
        guest_base: 0x1000,
        input_word: 0,
        words: 32,
    };
    let load = Instruction::ScalarPointerLoad {
        dst: 8,
        base: 4,
        offset: 64,
        dwords: 4,
    };
    let mov = Instruction::MoveB32 {
        dst: 1,
        src: VectorSource::Scalar(8),
    };
    let code = [
        load,
        Instruction::WaitScalarLoad,
        mov,
        Instruction::EndProgram,
    ];
    let msl = compile_alu_bound(&code, &abi, &[region], 128).unwrap();
    assert!(msl.contains("input[16u]"));
    assert!(msl.contains("v1=smem_0_0"));
    assert!(
        compile_alu_bound(&[load, mov, Instruction::EndProgram], &abi, &[region], 128).is_err()
    );
    assert!(compile_alu_bound(&code, &abi, &[region], 16).is_err());
    assert!(compile_alu_bound(&code, &abi, &[], 128).is_err());
    assert!(compile_alu_bound(&code, &abi, &[region, region], 128).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v14_native_log_msl() {
    let abi = AluAbi {
        input_vgpr: 3,
        lane_vgpr: None,
        output_vgpr: 3,
        scalar_words: vec![],
    };
    let code: Vec<u8> = [0x7e064f03u32, 0xbf8c3f71, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let msl = compile_alu_bytes(&code, &abi).unwrap();
    assert!(msl.contains("log2(as_type<float>(v3))"));
}

// PHOENIX_FIRST_LIGHT_V15

#[cfg(test)]
#[test]
fn phoenix_v16_wave_read_and_exec() {
    let abi = AluAbi {
        input_vgpr: 8,
        lane_vgpr: Some(4),
        output_vgpr: 8,
        scalar_words: vec![],
    };
    let ins = [
        Instruction::NativeReadLane {
            dst: 0,
            src: 8,
            lane: 63,
        },
        Instruction::NativeCmpxEqU32 { src: 4 },
        Instruction::MoveB32 {
            dst: 8,
            src: VectorSource::Scalar(0),
        },
        Instruction::NativeNullMove,
        Instruction::EndProgram,
    ];
    let msl = compile_alu(&ins, &abi).unwrap();
    assert!(msl.contains("uint phoenix_v16_group [[threads_per_threadgroup]]"));
    assert!(msl.contains("if(phoenix_v16_group!=64u) return;"));
    assert!(!msl.contains("uint3 phoenix_v16_group"));
    assert!(msl.contains("phoenix_v16_lanes[63u]"));
    assert!(msl.contains("if(phoenix_v16_exec) { v8=phoenix_v16_read_0; }"));
    assert_eq!(msl.matches("threadgroup_barrier").count(), 2);
    let bad = [
        ins[1],
        Instruction::MoveB32 {
            dst: 9,
            src: VectorSource::Immediate(0),
        },
        Instruction::EndProgram,
    ];
    assert!(compile_alu(&bad, &abi).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v70_readfirstlane_uses_the_first_active_lane() {
    let abi = AluAbi {
        input_vgpr: 8,
        lane_vgpr: None,
        output_vgpr: 8,
        scalar_words: vec![],
    };
    let ins = [
        Instruction::NativeCmpxEqU32 { src: 8 },
        Instruction::NativeReadFirstLane {
            dst: 0,
            src: VectorSource::Register(8),
        },
        Instruction::MoveB32 {
            dst: 8,
            src: VectorSource::Scalar(0),
        },
        Instruction::EndProgram,
    ];
    let msl = compile_alu(&ins, &abi).unwrap();
    // The value exchange is indexed by the lowest EXEC-active lane, with
    // lane 0 only for an empty mask; never by an unconditional slot 0.
    assert!(msl.contains("phoenix_v70_first_0=64u"));
    assert!(msl.contains("phoenix_v70_first_0=(phoenix_v70_first_0==64u)?0u:phoenix_v70_first_0"));
    assert!(msl.contains("phoenix_v16_lanes[phoenix_v70_first_0]"));
    assert!(!msl.contains("phoenix_v16_lanes[0u]"));
    assert_eq!(msl.matches("threadgroup_barrier").count(), 4);
    let paired = compile_alu_with_exchange(&ins, &abi, &[], 0, FirstLaneExchange::Paired).unwrap();
    assert_eq!(paired.matches("threadgroup_barrier").count(), 1);
    assert!(paired.contains("threadgroup uint2 first_lane_words[1][64]"));
    assert!(paired.contains("uint(phoenix_v16_exec)"));
    assert!(paired.contains("uint phoenix_v70_first_0=0u;"));
    assert!(paired.contains("first_lane_words[0][phoenix_v70_first_0].x"));
    let repeated = [ins[0], ins[1], ins[1], ins[1], ins[2], ins[3]];
    let paired =
        compile_alu_with_exchange(&repeated, &abi, &[], 0, FirstLaneExchange::Paired).unwrap();
    assert_eq!(paired.matches("threadgroup_barrier").count(), 3);
    assert!(paired.contains("threadgroup uint2 first_lane_words[2][64]"));
    assert!(paired.contains("first_lane_words[1][phoenix_v70_first_1].x"));
    assert!(paired.contains("first_lane_words[0][phoenix_v70_first_2].x"));
}

// PHOENIX_FIRST_LIGHT_V16

#[cfg(test)]
#[test]
fn phoenix_v17_scalar_and_mask_codegen() {
    let abi = AluAbi {
        input_vgpr: 8,
        lane_vgpr: None,
        output_vgpr: 8,
        scalar_words: vec![
            (0, 1.25f32.to_bits()),
            (1, 2.5f32.to_bits()),
            (106, 0x80000001),
            (107, 1),
        ],
    };
    let add = [
        Instruction::NativeScalarAddF32 {
            dst: 8,
            src0: 0,
            src1: 1,
        },
        Instruction::EndProgram,
    ];
    assert!(compile_alu(&add, &abi).unwrap().contains("as_type<float>"));
    let mask = [
        Instruction::NativeCndmaskImmediate {
            dst: 8,
            src0: 0,
            src1: 1,
        },
        Instruction::EndProgram,
    ];
    assert!(compile_alu(&mask, &abi).unwrap().contains("lane<32u"));
    let mut bad = abi.clone();
    bad.scalar_words.pop();
    assert!(compile_alu(&mask, &bad).is_err());
    let bytes: Vec<u8> = [0x7d841080u32, 0xd5010008, 0x01a90280, 0xbf810000]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(
        compile_alu_bytes(&bytes, &bad)
            .unwrap()
            .contains("phoenix_v17_vcc_hi_0")
    );
}

// PHOENIX_FIRST_LIGHT_V17

// PHOENIX_FIRST_LIGHT_V18

/// DS_SWIZZLE bit and quad patterns address one 32-lane half of a Wave64.
/// Rotate and FFT encodings are deliberately outside this first subset.
pub fn phoenix_v29_swizzle_lane(pattern: u16, lane: u32) -> Result<u32, &'static str> {
    if lane >= 64 {
        return Err("lane out of bounds");
    }
    let lo = lane & 31;
    let hi = lane & 32;
    let target = match pattern {
        0..=0x7fff => {
            ((lo & u32::from(pattern & 31)) | u32::from((pattern >> 5) & 31))
                ^ u32::from((pattern >> 10) & 31)
        }
        0x8000..=0xbfff => (lo & 28) | ((u32::from(pattern & 255) >> (2 * (lo & 3))) & 3),
        _ => return Err("unsupported DS swizzle mode"),
    };
    Ok(hi | target)
}
/// Emit-time proof over the static pattern: the source lane stays in the
/// destination lane's 32-lane half for all 64 lanes (unsupported patterns
/// return false and keep the scratch path).
fn phoenix_v29_swizzle_within_simdgroup(pattern: u16) -> bool {
    (0..64u32).all(|lane| {
        phoenix_v29_swizzle_lane(pattern, lane).is_ok_and(|t| t & !31u32 == lane & !31u32)
    })
}
fn phoenix_v29_swizzle_expr(pattern: u16) -> Result<String, &'static str> {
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
        _ => Err("unsupported DS swizzle mode"),
    }
}
pub fn phoenix_v29_swizzle_witness() -> Result<String, &'static str> {
    let abi = AluAbi {
        input_vgpr: 8,
        lane_vgpr: None,
        output_vgpr: 9,
        scalar_words: vec![],
    };
    compile_alu(
        &[
            Instruction::DataShareSwizzle {
                dst: 9,
                data: 8,
                pattern: 0x041f,
            },
            Instruction::WaitScalarLoad,
            Instruction::EndProgram,
        ],
        &abi,
    )
}
#[cfg(test)]
#[test]
fn phoenix_v29_swizzle_codegen() {
    for lane in 0..64 {
        assert_eq!(phoenix_v29_swizzle_lane(0x041f, lane).unwrap(), lane ^ 1);
        assert_eq!(phoenix_v29_swizzle_lane(0x801b, lane).unwrap(), lane ^ 3);
    }
    assert!(phoenix_v29_swizzle_lane(0xc000, 0).is_err());
    let abi = AluAbi {
        input_vgpr: 8,
        lane_vgpr: None,
        output_vgpr: 9,
        scalar_words: vec![],
    };
    let ins = [
        Instruction::DataShareSwizzle {
            dst: 9,
            data: 8,
            pattern: 0x041f,
        },
        Instruction::WaitScalarLoad,
        Instruction::EndProgram,
    ];
    let msl = compile_alu(&ins, &abi).unwrap();
    assert!(msl.contains("phoenix_v16_group!=64u"));
    assert!(msl.contains("simd_shuffle(v8,ushort("));
    assert!(msl.contains("&31u)"));
    assert_eq!(msl.matches("threadgroup_barrier").count(), 0);
    assert!(compile_alu(&[ins[0], ins[2]], &abi).is_err());
    assert!(
        compile_alu(
            &[
                ins[0],
                Instruction::MoveB32 {
                    dst: 10,
                    src: VectorSource::Register(9)
                },
                ins[1],
                ins[2]
            ],
            &abi
        )
        .is_err()
    );
    assert!(
        compile_alu(
            &[
                Instruction::NativeCmpxEqU32 { src: 8 },
                ins[0],
                ins[1],
                ins[2]
            ],
            &abi
        )
        .is_err()
    );
}

#[cfg(test)]
#[test]
fn phoenix_v29_swizzle_shuffle_fast_path() {
    // Every admitted pattern keeps the source in the destination's own
    // 32-lane half; unsupported encodings keep the scratch fallback.
    for pattern in 0..0xc000u16 {
        assert!(
            phoenix_v29_swizzle_within_simdgroup(pattern),
            "{pattern:#x}"
        );
    }
    assert!(!phoenix_v29_swizzle_within_simdgroup(0xc000));
    let abi = AluAbi {
        input_vgpr: 8,
        lane_vgpr: None,
        output_vgpr: 9,
        scalar_words: vec![],
    };
    for pattern in [0x041fu16, 0x801b] {
        let ins = [
            Instruction::DataShareSwizzle {
                dst: 9,
                data: 8,
                pattern,
            },
            Instruction::WaitScalarLoad,
            Instruction::EndProgram,
        ];
        let msl = compile_alu(&ins, &abi).unwrap();
        assert!(msl.contains("simd_shuffle(v8,ushort("), "{pattern:#x}");
        assert_eq!(
            msl.matches("threadgroup_barrier").count(),
            0,
            "{pattern:#x}"
        );
        assert!(msl.contains("v9=phoenix_v29_ds_0;"), "{pattern:#x}");
    }
    assert!(
        compile_alu(
            &[
                Instruction::DataShareSwizzle {
                    dst: 9,
                    data: 8,
                    pattern: 0xc000
                },
                Instruction::WaitScalarLoad,
                Instruction::EndProgram
            ],
            &abi
        )
        .is_err()
    );
    // Uniform-broadcast readlane is cross-half for one destination half, so
    // it never qualifies and keeps the scratch exchange.
    let read_abi = AluAbi {
        output_vgpr: 8,
        ..abi
    };
    let read = [
        Instruction::NativeReadLane {
            dst: 0,
            src: 8,
            lane: 5,
        },
        Instruction::MoveB32 {
            dst: 8,
            src: VectorSource::Scalar(0),
        },
        Instruction::EndProgram,
    ];
    let msl = compile_alu(&read, &read_abi).unwrap();
    assert!(!msl.contains("simd_shuffle"));
    assert_eq!(msl.matches("threadgroup_barrier").count(), 2);
}

// PHOENIX_FIRST_LIGHT_V29

// PHOENIX_FIRST_LIGHT_V31: decoded-instruction witnesses, not guest programs.
pub fn phoenix_v31_witnesses(
    input: &[u32],
) -> Result<Vec<(&'static str, String, Vec<u32>)>, &'static str> {
    use xenora_decoder::{VectorIntegerTernaryVop3Op as T, VectorUnaryOp as U};
    let abi = AluAbi {
        input_vgpr: 0,
        lane_vgpr: None,
        output_vgpr: 1,
        scalar_words: vec![],
    };
    let unary: [(&str, U, fn(u32) -> u32); 15] = [
        ("not", U::NotB32, |v| !v),
        ("reverse", U::BfrevB32, |v| v.reverse_bits()),
        ("ffbh-u", U::FfbhU32, |v| {
            if v == 0 { u32::MAX } else { v.leading_zeros() }
        }),
        ("ffbl", U::FfblB32, |v| {
            if v == 0 { u32::MAX } else { v.trailing_zeros() }
        }),
        ("ffbh-i", U::FfbhI32, |v| {
            let n = if v >> 31 == 1 { !v } else { v };
            if n == 0 { u32::MAX } else { n.leading_zeros() }
        }),
        ("trunc", U::TruncF32, |v| {
            let f = f32::from_bits(v);
            if !f.is_finite() {
                v
            } else {
                f.trunc().to_bits()
            }
        }),
        ("ceil", U::CeilF32, |v| {
            let f = f32::from_bits(v);
            if !f.is_finite() {
                v
            } else {
                f.ceil().to_bits()
            }
        }),
        ("round-even", U::RndneF32, |v| {
            let f = f32::from_bits(v);
            if !f.is_finite() {
                v
            } else {
                f.round_ties_even().to_bits()
            }
        }),
        ("floor", U::FloorF32, |v| {
            let f = f32::from_bits(v);
            if !f.is_finite() {
                v
            } else {
                f.floor().to_bits()
            }
        }),
        ("i32-f32", U::CvtF32I32, |v| (v as i32 as f32).to_bits()),
        ("u32-f32", U::CvtF32U32, |v| (v as f32).to_bits()),
        ("byte0-f32", U::CvtF32Ubyte0, |v| {
            ((v & 255) as f32).to_bits()
        }),
        ("byte1-f32", U::CvtF32Ubyte1, |v| {
            (((v >> 8) & 255) as f32).to_bits()
        }),
        ("byte2-f32", U::CvtF32Ubyte2, |v| {
            (((v >> 16) & 255) as f32).to_bits()
        }),
        ("byte3-f32", U::CvtF32Ubyte3, |v| {
            ((v >> 24) as f32).to_bits()
        }),
    ];
    let ternary: [(&str, T, u32, u32, fn(u32, u32, u32) -> u32); 11] = [
        ("bfe-u", T::BfeU32, 5, 11, |v, b, c| {
            (v >> (b & 31)) & ((1u32 << (c & 31)) - 1)
        }),
        ("bfe-i", T::BfeI32, 5, 11, |v, b, c| {
            let w = c & 31;
            if w == 0 {
                0
            } else {
                let n = ((v as i32 >> (b & 31)) as u32) & ((1u32 << w) - 1);
                ((n << (32 - w)) as i32 >> (32 - w)) as u32
            }
        }),
        ("bfi", T::BfiB32, 0x12345678, 0xaabbccdd, |v, b, c| {
            (v & b) | (!v & c)
        }),
        ("align-bit", T::AlignBitB32, 0x12345678, 17, |v, b, c| {
            (((u64::from(v) << 32) | u64::from(b)) >> (c & 31)) as u32
        }),
        ("align-byte", T::AlignByteB32, 0x12345678, 5, |v, b, c| {
            (((u64::from(v) << 32) | u64::from(b))
                .checked_shr((c & 31) * 8)
                .unwrap_or(0)) as u32
        }),
        ("min3-i", T::Min3I32, 3, 0xfffffff0, |v, b, c| {
            (v as i32).min(b as i32).min(c as i32) as u32
        }),
        ("min3-u", T::Min3U32, 3, 0xfffffff0, |v, b, c| {
            v.min(b).min(c)
        }),
        ("max3-i", T::Max3I32, 3, 0xfffffff0, |v, b, c| {
            (v as i32).max(b as i32).max(c as i32) as u32
        }),
        ("max3-u", T::Max3U32, 3, 0xfffffff0, |v, b, c| {
            v.max(b).max(c)
        }),
        ("med3-i", T::Med3I32, 3, 0xfffffff0, |v, b, c| {
            let mut a = [v as i32, b as i32, c as i32];
            a.sort_unstable();
            a[1] as u32
        }),
        ("med3-u", T::Med3U32, 3, 0xfffffff0, |v, b, c| {
            let mut a = [v, b, c];
            a.sort_unstable();
            a[1]
        }),
    ];
    let mut cases = Vec::new();
    for (name, op, reference) in unary {
        let ins = Instruction::VectorUnary {
            op,
            dst: 1,
            src: VectorSource::Register(0),
        };
        cases.push((
            name,
            compile_alu(&[ins, Instruction::EndProgram], &abi)?,
            input.iter().map(|&v| reference(v)).collect(),
        ));
    }
    for (name, op, b, c, reference) in ternary {
        let ins = Instruction::VectorIntegerMixedVop3 {
            op,
            dst: 1,
            src0: VectorSource::Register(0),
            src1: VectorSource::Immediate(b),
            src2: VectorSource::Immediate(c),
        };
        cases.push((
            name,
            compile_alu(&[ins, Instruction::EndProgram], &abi)?,
            input.iter().map(|&v| reference(v, b, c)).collect(),
        ));
    }
    use xenora_decoder::{VectorAluOp as B, VectorPackF16Vop3Op};
    // Four multiply24 variants, legacy zero semantics, FP32 min/max, and
    // raw FP16 packing. Each exercises the actual native lowering path.
    let binary: [(&str, B, u32, fn(u32, u32) -> u32); 7] = [
        ("mul-i24", B::MulI32I24, 0x00f12345, |a, b| {
            let a = ((a << 8) as i32 >> 8) as i64;
            let b = ((b << 8) as i32 >> 8) as i64;
            (a * b) as u32
        }),
        ("mul-hi-i24", B::MulHiI32I24, 0x00f12345, |a, b| {
            let a = ((a << 8) as i32 >> 8) as i64;
            let b = ((b << 8) as i32 >> 8) as i64;
            ((a * b) >> 32) as u32
        }),
        ("mul-u24", B::MulU32U24, 0x00f12345, |a, b| {
            (a & 0xffffff).wrapping_mul(b & 0xffffff)
        }),
        ("mul-hi-u24", B::MulHiU32U24, 0x00f12345, |a, b| {
            ((u64::from(a & 0xffffff) * u64::from(b & 0xffffff)) >> 32) as u32
        }),
        ("mul-legacy-zero", B::MulLegacyF32, 0, |a, b| {
            (a ^ b) & 0x80000000
        }),
        ("min-f32", B::MinF32, 0x3f800000, |a, b| {
            let x = f32::from_bits(a);
            if x.is_nan() || x > f32::from_bits(b) {
                b
            } else {
                a
            }
        }),
        ("max-f32", B::MaxF32, 0x3f800000, |a, b| {
            let x = f32::from_bits(a);
            if x.is_nan() || x < f32::from_bits(b) {
                b
            } else {
                a
            }
        }),
    ];
    for (name, op, c, reference) in binary {
        let ins = Instruction::VectorAlu {
            op,
            dst: 1,
            src0: VectorSource::Immediate(c),
            src1: 0,
        };
        cases.push((
            name,
            compile_alu(&[ins, Instruction::EndProgram], &abi)?,
            input.iter().map(|&v| reference(v, c)).collect(),
        ));
    }
    let ins = Instruction::VectorPackF16Vop3 {
        op: VectorPackF16Vop3Op::PackB32F16,
        dst: 1,
        src0: VectorSource::Register(0),
        src1: VectorSource::Immediate(0x12345678),
    };
    cases.push((
        "pack-f16",
        compile_alu(&[ins, Instruction::EndProgram], &abi)?,
        input.iter().map(|v| (v & 0xffff) | 0x56780000).collect(),
    ));
    Ok(cases)
}
#[cfg(test)]
#[test]
fn phoenix_v31_alu_witness_codegen() {
    let cases =
        phoenix_v31_witnesses(&[0, 1, u32::MAX, 0x80000000, 0x3fc00000, 0xbfc00000]).unwrap();
    assert_eq!(cases.len(), 34);
    for (name, msl, expected) in cases {
        assert!(msl.contains("uint v1="), "{name}");
        assert_eq!(expected.len(), 6);
    }
    use xenora_decoder::VectorUnaryOp;
    let abi = AluAbi {
        input_vgpr: 0,
        lane_vgpr: None,
        output_vgpr: 1,
        scalar_words: vec![],
    };
    assert!(
        compile_alu(
            &[
                Instruction::VectorUnary {
                    op: VectorUnaryOp::NotB32,
                    dst: 1,
                    src: VectorSource::Register(9)
                },
                Instruction::EndProgram
            ],
            &abi
        )
        .is_err()
    );
}

// PHOENIX_FIRST_LIGHT_V32: bounded comparison and numeric witnesses.
pub fn phoenix_v32_witnesses(
    input: &[u32],
) -> Result<Vec<(&'static str, String, Vec<u32>)>, &'static str> {
    use xenora_decoder::{
        ScalarAluOp as S, ScalarSource as SS, VectorAluOp as B, VectorCompareOp as C,
        VectorUnaryOp as U,
    };
    let abi = AluAbi {
        input_vgpr: 0,
        lane_vgpr: None,
        output_vgpr: 1,
        scalar_words: vec![],
    };
    let mut out = Vec::new();
    let cmp: [(&str, C, fn(u32, u32) -> bool); 16] = [
        ("lt-i32", C::CmpLtI32, |a, b| (a as i32) < (b as i32)),
        ("eq-i32", C::CmpEqI32, |a, b| a == b),
        ("le-i32", C::CmpLeI32, |a, b| (a as i32) <= (b as i32)),
        ("gt-i32", C::CmpGtI32, |a, b| (a as i32) > (b as i32)),
        ("ne-i32", C::CmpNeI32, |a, b| a != b),
        ("ge-i32", C::CmpGeI32, |a, b| (a as i32) >= (b as i32)),
        ("lt-u32", C::CmpLtU32, |a, b| a < b),
        ("eq-u32", C::CmpEqU32, |a, b| a == b),
        ("le-u32", C::CmpLeU32, |a, b| a <= b),
        ("gt-u32", C::CmpGtU32, |a, b| a > b),
        ("ne-u32", C::CmpNeU32, |a, b| a != b),
        ("ge-u32", C::CmpGeU32, |a, b| a >= b),
        ("lt-i16", C::CmpLtI16, |a, b| (a as i16) < (b as i16)),
        ("gt-i16", C::CmpGtI16, |a, b| (a as i16) > (b as i16)),
        ("lt-u16", C::CmpLtU16, |a, b| (a as u16) < (b as u16)),
        ("gt-u16", C::CmpGtU16, |a, b| (a as u16) > (b as u16)),
    ];
    let a = 0x80000001u32;
    for (name, op, test) in cmp {
        let p = [
            Instruction::VectorCompare {
                op,
                src0: VectorSource::Immediate(a),
                src1: 0,
            },
            Instruction::NativeCndmaskImmediate {
                dst: 1,
                src0: 0,
                src1: 1,
            },
            Instruction::EndProgram,
        ];
        out.push((
            name,
            compile_alu(&p, &abi)?,
            input.iter().map(|&b| u32::from(test(a, b))).collect(),
        ));
    }
    let floats: [(&str, C, fn(f32, f32) -> bool); 16] = [
        ("f-f32", C::CmpFF32, |_, _| false),
        ("t-f32", C::CmpTruF32, |_, _| true),
        ("lt-f32", C::CmpLtF32, |a, b| a < b),
        ("eq-f32", C::CmpEqF32, |a, b| a == b),
        ("le-f32", C::CmpLeF32, |a, b| a <= b),
        ("gt-f32", C::CmpGtF32, |a, b| a > b),
        ("lg-f32", C::CmpLgF32, |a, b| {
            !a.is_nan() && !b.is_nan() && a != b
        }),
        ("ge-f32", C::CmpGeF32, |a, b| a >= b),
        ("o-f32", C::CmpOF32, |a, b| !a.is_nan() && !b.is_nan()),
        ("u-f32", C::CmpUF32, |a, b| a.is_nan() || b.is_nan()),
        ("nge-f32", C::CmpNgeF32, |a, b| !(a >= b)),
        ("nlg-f32", C::CmpNlgF32, |a, b| {
            a.is_nan() || b.is_nan() || a == b
        }),
        ("ngt-f32", C::CmpNgtF32, |a, b| !(a > b)),
        ("nle-f32", C::CmpNleF32, |a, b| !(a <= b)),
        ("neq-f32", C::CmpNeqF32, |a, b| a != b),
        ("nlt-f32", C::CmpNltF32, |a, b| !(a < b)),
    ];
    for (name, op, test) in floats {
        // Both +0/-0 and NaN cases in the input matrix; left is -0.
        let bits = 0x80000000u32;
        let p = [
            Instruction::VectorCompare {
                op,
                src0: VectorSource::Immediate(bits),
                src1: 0,
            },
            Instruction::NativeCndmaskImmediate {
                dst: 1,
                src0: 0,
                src1: 1,
            },
            Instruction::EndProgram,
        ];
        out.push((
            name,
            compile_alu(&p, &abi)?,
            input
                .iter()
                .map(|&v| u32::from(test(f32::from_bits(bits), f32::from_bits(v))))
                .collect(),
        ));
    }
    let conversions: [(&str, U, fn(u32) -> u32); 5] = [
        ("f32-i32", U::ConvertF32ToI32, |a| {
            f32::from_bits(a) as i32 as u32
        }),
        ("f32-u32", U::ConvertF32ToU32, |a| f32::from_bits(a) as u32),
        ("i4-f32", U::ConvertI4ToF32, |a| {
            ((((a << 28) as i32 >> 28) as f32) / 16.0).to_bits()
        }),
        ("u16-f16-zero", U::ConvertU16ToF16, |_| 0),
        ("f16-f32-zero", U::ConvertF16ToF32, |_| 0),
    ];
    for (i, (name, op, reference)) in conversions.into_iter().enumerate() {
        let src = if i >= 3 {
            VectorSource::Immediate(0)
        } else {
            VectorSource::Register(0)
        };
        let p = [
            Instruction::VectorUnary { op, dst: 1, src },
            Instruction::EndProgram,
        ];
        out.push((
            name,
            compile_alu(&p, &abi)?,
            input.iter().map(|&v| reference(v)).collect(),
        ));
    }
    // Exact binary16 values: 1.5 (0x3e00), 2 (0x4000), 0.5 (0x3800).
    // All input bits are explicit and output does not depend on float mode.
    let half = [
        ("half-add", B::AddF16, 0x4300u32),
        ("half-sub", B::SubF16, 0xb800),
        ("half-mul", B::MulF16, 0x4200),
        ("half-min", B::MinF16, 0x3e00),
        ("half-max", B::MaxF16, 0x4000),
    ];
    for (name, op, expected) in half {
        let p = [
            Instruction::MoveB32 {
                dst: 2,
                src: VectorSource::Immediate(0x4000),
            },
            Instruction::VectorAlu {
                op,
                dst: 1,
                src0: VectorSource::Immediate(0x3e00),
                src1: 2,
            },
            Instruction::EndProgram,
        ];
        out.push((name, compile_alu(&p, &abi)?, vec![expected; input.len()]));
    }
    let p = [
        Instruction::ScalarAlu {
            op: S::AddU32,
            dst: 4,
            src0: SS::Immediate(u32::MAX),
            src1: SS::Immediate(2),
        },
        Instruction::ScalarAlu {
            op: S::AddcU32,
            dst: 5,
            src0: SS::Register(4),
            src1: SS::Immediate(9),
        },
        Instruction::MoveB32 {
            dst: 1,
            src: VectorSource::Scalar(5),
        },
        Instruction::EndProgram,
    ];
    out.push((
        "scalar-carry",
        compile_alu(&p, &abi)?,
        vec![11; input.len()],
    ));
    let p = [
        Instruction::VectorCompare {
            op: C::CmpLtU32,
            src0: VectorSource::Immediate(a),
            src1: 0,
        },
        Instruction::VectorAlu {
            op: B::CndmaskB32,
            dst: 1,
            src0: VectorSource::Immediate(123),
            src1: 0,
        },
        Instruction::EndProgram,
    ];
    out.push((
        "cndmask-register",
        compile_alu(&p, &abi)?,
        input.iter().map(|&v| if a < v { v } else { 123 }).collect(),
    ));
    Ok(out)
}
#[cfg(test)]
#[test]
fn phoenix_v32_numeric_comparison_codegen() {
    let input = [0, 1, 0x80000000, 0x7fffffff, 0xffffffff, 0x3fc00000];
    let cases = phoenix_v32_witnesses(&input).unwrap();
    assert_eq!(cases.len(), 44);
    for (name, msl, expected) in cases {
        assert!(msl.contains("kernel void phoenix_native_alu"), "{name}");
        assert_eq!(expected.len(), input.len());
    }
    use xenora_decoder::{ScalarAluOp, ScalarSource, VectorCompareOp};
    let abi = AluAbi {
        input_vgpr: 0,
        lane_vgpr: None,
        output_vgpr: 0,
        scalar_words: vec![],
    };
    assert!(
        compile_alu(
            &[
                Instruction::VectorCompare {
                    op: VectorCompareOp::CmpEqU64,
                    src0: VectorSource::Register(0),
                    src1: 0
                },
                Instruction::EndProgram
            ],
            &abi
        )
        .is_err()
    );
    assert!(
        compile_alu(
            &[
                Instruction::ScalarAlu {
                    op: ScalarAluOp::AddcU32,
                    dst: 5,
                    src0: ScalarSource::Immediate(1),
                    src1: ScalarSource::Immediate(2)
                },
                Instruction::EndProgram
            ],
            &abi
        )
        .is_err()
    );
}
