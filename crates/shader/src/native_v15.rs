// SPDX-License-Identifier: GPL-3.0-or-later
//! V15: bounded executable compute kernel with explicit host resource ABI.
//! No title descriptor guesses; the caller owns resource lifetimes and dispatch.
use crate::VectorLowering;
use crate::native_wave64::{binary, ternary};
use std::fmt::Write;
use xenora_decoder::{Architecture, Instruction, VectorSource};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Buffer {
    pub sgpr: u8,
    pub slot: u8,
    pub bytes: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageImage {
    pub sgpr: u8,
    pub slot: u8,
    pub array: bool,
}
#[derive(Clone, Debug, Default)]
pub struct KernelAbi {
    pub buffers: Vec<Buffer>,
    pub images: Vec<StorageImage>,
    pub scalar_words: Vec<(u8, u32)>,
    // Values initialized from the global thread ID, or uniform literal bits.
    pub thread_id: Option<u8>,
    pub initial: Vec<(u8, u32)>,
}
fn read(known: &[bool; 256], r: u8) -> Result<String, &'static str> {
    if known[usize::from(r)] {
        Ok(format!("v[{r}]"))
    } else {
        Err("uninitialized VGPR")
    }
}
fn source(
    known: &[bool; 256],
    s: &[Option<u32>; 106],
    src: VectorSource,
) -> Result<String, &'static str> {
    match src {
        VectorSource::Register(r) => read(known, r),
        VectorSource::Scalar(r) => s
            .get(usize::from(r))
            .copied()
            .flatten()
            .map(|x| format!("{x}u"))
            .ok_or("unbound SGPR"),
        VectorSource::Immediate(x) => Ok(format!("{x}u")),
        _ => Err("cross-lane source requires wave lowering"),
    }
}
/// Produces one native Metal entry point. Buffer slot 0 is an explicit fault
/// buffer with one uint per thread. Dispatch count and all resource extents are
/// caller obligations. Reject dynamic control flow, uninitialized values and
/// partial image writes rather than erasing their semantics.
pub fn compile(code: &[u8], abi: &KernelAbi) -> Result<String, &'static str> {
    if code.is_empty() || code.len() > 16384 {
        return Err("kernel code length");
    }
    let mut code = code;
    while code.ends_with(&0xbf9f0000u32.to_le_bytes()) {
        code = &code[..code.len() - 4];
    }
    let decoded =
        xenora_decoder::decode(Architecture::Gfx1030, code).map_err(|_| "native decode")?;
    let mut args = vec!["device uint* faults [[buffer(0)]]".to_string()];
    for (i, b) in abi.buffers.iter().enumerate() {
        if b.slot == 0
            || b.slot >= 31
            || b.sgpr % 4 != 0
            || b.sgpr > 102
            || b.bytes < 16
            || b.bytes % 4 != 0
            || abi.buffers[..i]
                .iter()
                .any(|x| x.slot == b.slot || x.sgpr == b.sgpr)
        {
            return Err("buffer ABI");
        }
        args.push(format!(
            "device const uint* b{} [[buffer({})]]",
            b.slot, b.slot
        ));
    }
    for (i, t) in abi.images.iter().enumerate() {
        if t.slot >= 31
            || t.sgpr % 4 != 0
            || t.sgpr > 98
            || abi.images[..i]
                .iter()
                .any(|x| x.slot == t.slot || x.sgpr == t.sgpr)
        {
            return Err("image ABI");
        }
        let ty = if t.array {
            "texture2d_array<float, access::write>"
        } else {
            "texture2d<float, access::write>"
        };
        args.push(format!("{ty} t{} [[texture({})]]", t.slot, t.slot));
    }
    let mut scalar = [None; 106];
    for &(r, w) in &abi.scalar_words {
        if scalar
            .get_mut(usize::from(r))
            .ok_or("SGPR span")?
            .replace(w)
            .is_some()
        {
            return Err("duplicate SGPR");
        }
    }
    let mut known = [false; 256];
    let mut out = format!(
        "#include <metal_stdlib>\nusing namespace metal;\nkernel void phoenix_native_resources_v15({}, uint gid [[thread_position_in_grid]]) {{\nuint v[256]; bool fault=false;\n",
        args.join(", ")
    );
    for &(r, w) in &abi.initial {
        if known[usize::from(r)] {
            return Err("duplicate VGPR");
        }
        known[usize::from(r)] = true;
        writeln!(out, "v[{r}]={w}u;").unwrap();
    }
    if let Some(r) = abi.thread_id {
        if known[usize::from(r)] {
            return Err("thread ID alias");
        }
        known[usize::from(r)] = true;
        writeln!(out, "v[{r}]=gid;").unwrap();
    }
    let mut ended = false;
    let mut stores = 0;
    for item in decoded {
        if ended {
            return Err("instruction after end");
        }
        match item.instruction {
            Instruction::EndProgram => {
                ended = true;
            }
            Instruction::NativeNullMove
            | Instruction::ScalarNop { .. }
            | Instruction::VectorNop
            | Instruction::InstructionPrefetch { .. }
            | Instruction::NativeWaitCounts { .. }
            | Instruction::WaitScalarLoad => {}
            Instruction::MoveB32 { dst, src } => {
                let e = source(&known, &scalar, src)?;
                known[usize::from(dst)] = true;
                writeln!(out, "v[{dst}]={e};").unwrap();
            }
            Instruction::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } => {
                if op.writes_vcc() {
                    return Err("VCC-writing arithmetic requires wave masks");
                }
                let VectorLowering::Binary(b) = op.lowering() else {
                    return Err("conditional vector operation");
                };
                let x = source(&known, &scalar, src0)?;
                let y = read(&known, src1)?;
                let e = if op.swaps_sources() {
                    binary(b, &y, &x)?
                } else {
                    binary(b, &x, &y)?
                };
                known[usize::from(dst)] = true;
                writeln!(out, "v[{dst}]={e};").unwrap();
            }
            Instruction::VectorBinaryMixedVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                let VectorLowering::Binary(b) = op.lowering() else {
                    return Err("conditional VOP3");
                };
                let x = source(&known, &scalar, src0)?;
                let y = source(&known, &scalar, src1)?;
                let e = binary(b, &x, &y)?;
                known[usize::from(dst)] = true;
                writeln!(out, "v[{dst}]={e};").unwrap();
            }
            Instruction::VectorBinaryVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                let VectorLowering::Binary(b) = op.lowering() else {
                    return Err("conditional VOP3");
                };
                let x = read(&known, src0)?;
                let y = read(&known, src1)?;
                let e = binary(b, &x, &y)?;
                known[usize::from(dst)] = true;
                writeln!(out, "v[{dst}]={e};").unwrap();
            }
            Instruction::VectorIntegerMixedVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } => {
                let x = source(&known, &scalar, src0)?;
                let y = source(&known, &scalar, src1)?;
                let z = source(&known, &scalar, src2)?;
                let e = ternary(op.lowering(), &x, &y, &z)?;
                known[usize::from(dst)] = true;
                writeln!(out, "v[{dst}]={e};").unwrap();
            }
            Instruction::VectorIntegerTernaryVop3 {
                op,
                dst,
                src0,
                src1,
                src2,
            } => {
                let x = read(&known, src0)?;
                let y = read(&known, src1)?;
                let z = read(&known, src2)?;
                let e = ternary(op.lowering(), &x, &y, &z)?;
                known[usize::from(dst)] = true;
                writeln!(out, "v[{dst}]={e};").unwrap();
            }
            Instruction::NativeScalarAddF32 { dst, src0, src1 } => {
                let a = source(&known, &scalar, VectorSource::Scalar(src0))?;
                let b = source(&known, &scalar, VectorSource::Scalar(src1))?;
                known[usize::from(dst)] = true;
                writeln!(
                    out,
                    "v[{dst}]=as_type<uint>(as_type<float>({a})+as_type<float>({b}));"
                )
                .unwrap();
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
                let mut a = source(&known, &scalar, src0)?;
                let mut b = source(&known, &scalar, src1)?;
                let mut c = read(&known, dst)?;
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
                writeln!(out, "v[{dst}]=as_type<uint>({e}); ").unwrap();
            }
            Instruction::NativeFloatTriple { dst, sources, mode } => {
                let a = read(&known, sources[0])?;
                let b = read(&known, sources[1])?;
                let c = read(&known, sources[2])?;
                let a = format!("as_type<float>({a})");
                let b = format!("as_type<float>({b})");
                let c = format!("as_type<float>({c})");
                let expression = match mode {
                    0 => format!("fmin(fmin({a},{b}),{c})"),
                    1 => format!("fmax(fmax({a},{b}),{c})"),
                    2 => format!("fmax(fmin({a},{b}),fmin(fmax({a},{b}),{c}))"),
                    _ => return Err("float triple mode"),
                };
                known[usize::from(dst)] = true;
                writeln!(out, "v[{dst}]=as_type<uint>({expression});").unwrap();
            }
            Instruction::NativeRcpF32 { dst, src } => {
                let e = source(&known, &scalar, src)?;
                known[usize::from(dst)] = true;
                writeln!(out, "v[{dst}]=as_type<uint>(1.0f / as_type<float>({e})); ").unwrap();
            }
            Instruction::NativeExpF32 { dst, src } | Instruction::NativeLogF32 { dst, src } => {
                let e = source(&known, &scalar, src)?;
                let op = if matches!(item.instruction, Instruction::NativeExpF32 { .. }) {
                    "exp2"
                } else {
                    "log2"
                };
                known[usize::from(dst)] = true;
                writeln!(out, "v[{dst}]=as_type<uint>({op}(as_type<float>({e}))); ").unwrap();
            }
            Instruction::NativeBufferLoad4Offset {
                dst,
                address,
                resource,
            }
            | Instruction::NativeBufferLoad3 {
                dst,
                address,
                resource,
            } => {
                let n = if matches!(
                    item.instruction,
                    Instruction::NativeBufferLoad4Offset { .. }
                ) {
                    4u16
                } else {
                    3
                };
                let b = abi
                    .buffers
                    .iter()
                    .find(|b| b.sgpr == resource)
                    .ok_or("unbound buffer")?;
                let addr = read(&known, address)?;
                if u16::from(dst) + n > 256 {
                    return Err("load register span");
                }
                writeln!(
                    out,
                    "{{ uint off={addr}; if ((off&3u)!=0u || off>{}u) {{ fault=true; }} else {{",
                    b.bytes - u32::from(n) * 4
                )
                .unwrap();
                for j in 0..n {
                    let r = u16::from(dst) + j;
                    known[usize::from(r)] = true;
                    writeln!(out, "v[{r}]=b{}[off/4u+{j}u];", b.slot).unwrap();
                }
                out.push_str("} }\nif(fault){faults[gid]=1u;return;}\n");
            }
            Instruction::NativeImageStore {
                data,
                coords,
                array,
                resource,
                dmask,
            } => {
                if dmask != 15 || data > 252 {
                    return Err("partial image store needs preservation semantics");
                }
                let t = abi
                    .images
                    .iter()
                    .find(|x| x.sgpr == resource && x.array == array)
                    .ok_or("unbound writable image")?;
                let x = read(&known, coords[0])?;
                let y = read(&known, coords[1])?;
                let vals = (0..4)
                    .map(|j| read(&known, data + j).map(|e| format!("as_type<float>({e})")))
                    .collect::<Result<Vec<_>, _>>()?
                    .join(",");
                let z = if array {
                    Some(read(&known, coords[2])?)
                } else {
                    None
                };
                writeln!(out,"{{ uint2 xy=uint2({x},{y}); if(xy.x>=t{}.get_width()||xy.y>=t{}.get_height()){{faults[gid]=1u;return;}}",t.slot,t.slot).unwrap();
                if let Some(z) = z {
                    writeln!(out,"uint slice={z}; if(slice>=t{}.get_array_size()){{faults[gid]=1u;return;}} t{}.write(float4({vals}),xy,slice); }}",t.slot,t.slot).unwrap();
                } else {
                    writeln!(out, "t{}.write(float4({vals}),xy); }}", t.slot).unwrap();
                }
                stores += 1;
            }
            _ => return Err("instruction not implemented by V15 resource kernel"),
        }
    }
    if !ended || stores == 0 {
        return Err("missing termination or image output");
    }
    out.push_str("faults[gid]=0u;\n}\n");
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn phoenix_v15_resource_kernel() {
        let abi = KernelAbi {
            buffers: vec![Buffer {
                sgpr: 0,
                slot: 1,
                bytes: 64,
            }],
            images: vec![StorageImage {
                sgpr: 8,
                slot: 0,
                array: true,
            }],
            initial: vec![(0, 0), (1, 0), (2, 0), (3, 0)],
            ..Default::default()
        };
        let words = [
            0xe0381000u32,
            0x80000400,
            0xf0201f28,
            0x00020400,
            0xbf810000,
        ];
        let code: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        let msl = compile(&code, &abi).unwrap();
        assert!(msl.contains("texture2d_array<float, access::write>"));
        assert!(msl.contains("b1[off/4u+3u]"));
        assert!(msl.contains("t0.write"));
        assert!(compile(&code, &KernelAbi::default()).is_err());
        let mut a = abi;
        a.images[0].array = false;
        assert!(compile(&code, &a).is_err());
    }
}

// PHOENIX_FIRST_LIGHT_V16

// PHOENIX_FIRST_LIGHT_V17

/// A lane-independent resource program may run with the console's full Wave64
/// group width. Any cross-lane or control-flow operation is still rejected by
/// compile(); this is not general EXEC/VCC lowering.
pub fn compile_wave64(code: &[u8], abi: &KernelAbi) -> Result<String, &'static str> {
    let src = compile(code, abi)?;
    let sig = "uint gid [[thread_position_in_grid]]) {";
    if !src.contains(sig) {
        return Err("resource kernel signature");
    }
    Ok(src.replacen(sig,"uint gid [[thread_position_in_grid]], uint group_width [[threads_per_threadgroup]]) {\nif(group_width!=64u){faults[gid]=1u;return;}",1))
}
#[cfg(test)]
#[test]
fn phoenix_v18_resource_wave64_codegen() {
    let abi = KernelAbi {
        buffers: vec![Buffer {
            sgpr: 0,
            slot: 1,
            bytes: 64,
        }],
        images: vec![StorageImage {
            sgpr: 8,
            slot: 0,
            array: false,
        }],
        initial: vec![(0, 0), (2, 0)],
        thread_id: Some(1),
        ..Default::default()
    };
    let code: Vec<u8> = [
        0xe0381000u32,
        0x80000400,
        0xf0201f0a,
        0x00020401,
        2,
        0xbf810000,
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    let msl = compile_wave64(&code, &abi).unwrap();
    assert!(msl.contains("group_width!=64u"));
    assert!(msl.contains("t0.write"));
}

// PHOENIX_FIRST_LIGHT_V18
