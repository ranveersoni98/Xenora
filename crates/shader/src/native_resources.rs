// SPDX-License-Identifier: GPL-3.0-or-later
//! PHOENIX_FIRST_LIGHT_V14: native resource-operation lowering with explicit ABI.
//! Produces MSL statements for a caller's register array and typed resources.
//! These are not automatically a guest PSO or a replacement for descriptor mapping.
use std::fmt::Write;
use xenora_decoder::Instruction;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageKind {
    D2,
    D2Array,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageBinding {
    pub sgpr: u8,
    pub slot: u8,
    pub kind: ImageKind,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SamplerBinding {
    pub sgpr: u8,
    pub slot: u8,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferBinding {
    pub sgpr: u8,
    pub slot: u8,
    pub bytes: u32,
}
#[derive(Clone, Debug, Default)]
pub struct ResourceAbi {
    pub images: Vec<ImageBinding>,
    pub samplers: Vec<SamplerBinding>,
    pub buffers: Vec<BufferBinding>,
}
impl ResourceAbi {
    pub fn validate(&self) -> Result<(), &'static str> {
        for (i, b) in self.images.iter().enumerate() {
            if b.slot >= 31
                || b.sgpr % 4 != 0
                || b.sgpr > 98
                || self.images[..i]
                    .iter()
                    .any(|q| q.sgpr == b.sgpr || q.slot == b.slot)
            {
                return Err("image binding");
            }
        }
        for (i, b) in self.samplers.iter().enumerate() {
            if b.slot >= 16
                || b.sgpr % 4 != 0
                || b.sgpr > 102
                || self.samplers[..i]
                    .iter()
                    .any(|q| q.sgpr == b.sgpr || q.slot == b.slot)
            {
                return Err("sampler binding");
            }
        }
        for (i, b) in self.buffers.iter().enumerate() {
            if b.slot >= 31
                || b.sgpr % 4 != 0
                || b.sgpr > 102
                || b.bytes % 4 != 0
                || b.bytes < 12
                || self.buffers[..i]
                    .iter()
                    .any(|q| q.sgpr == b.sgpr || q.slot == b.slot)
            {
                return Err("buffer binding");
            }
        }
        Ok(())
    }
    /// Resource declarations for an MSL caller. Slot numbers must not collide
    /// with the caller's unrelated buffer arguments.
    pub fn declarations(&self) -> Result<Vec<String>, &'static str> {
        self.validate()?;
        let mut out = Vec::new();
        for b in &self.images {
            let ty = match b.kind {
                ImageKind::D2 => "texture2d<float>",
                ImageKind::D2Array => "texture2d_array<float>",
            };
            out.push(format!("{ty} tex{} [[texture({})]]", b.slot, b.slot));
        }
        for b in &self.samplers {
            out.push(format!("sampler smp{} [[sampler({})]]", b.slot, b.slot));
        }
        for b in &self.buffers {
            out.push(format!(
                "device const uint* buf{} [[buffer({})]]",
                b.slot, b.slot
            ));
        }
        Ok(out)
    }
    /// Emit a single resource instruction. `v` must be a uint[256] register
    /// bank; `active` is the current lane's EXEC bit; `fault` is a thread-local
    /// flag that the dispatch owner must check before accepting results.
    /// Input coordinates are captured before writing overlapping destinations.
    pub fn lower(&self, ins: Instruction) -> Result<String, &'static str> {
        self.validate()?;
        let mut out = String::from("if (active) {\n");
        match ins {
            Instruction::NativeSampleArrayL {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            }
            | Instruction::NativeGather4Lz {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } => {
                let gather = matches!(ins, Instruction::NativeGather4Lz { .. });
                let kind = if gather {
                    ImageKind::D2
                } else {
                    ImageKind::D2Array
                };
                let t = self
                    .images
                    .iter()
                    .find(|b| b.sgpr == resource && b.kind == kind)
                    .ok_or("missing typed image binding")?;
                let s = self
                    .samplers
                    .iter()
                    .find(|b| b.sgpr == sampler)
                    .ok_or("missing sampler binding")?;
                if dmask == 0 || dmask > 15 || (gather && !dmask.is_power_of_two()) {
                    return Err("image mask");
                }
                let n = if gather { 4 } else { dmask.count_ones() as u16 };
                let c = u16::from(coord);
                let d = u16::from(dst);
                if d + n > 256 || c + if gather { 2 } else { 4 } > 256 {
                    return Err("image register span");
                }
                // AMD SAMPLE_L address tuple is LOD then x,y,array slice.
                // Explicit LOD avoids derivative-dependent compute sampling.
                if gather {
                    let component = ["x", "y", "z", "w"][dmask.trailing_zeros() as usize];
                    writeln!(
                        out,
                        "float2 uv=float2(as_type<float>(v[{c}]),as_type<float>(v[{}]));",
                        c + 1
                    )
                    .unwrap();
                    // MSL gather uses base level for compute where no implicit derivatives exist.
                    writeln!(
                        out,
                        "float4 result=tex{}.gather(smp{},uv, int2(0), component::{});",
                        t.slot, s.slot, component
                    )
                    .unwrap();
                    // The native ordering still needs a Metal-vs-RDNA footprint witness.
                    // Refuse this path rather than claiming a verified ordering.
                    return Err("gather footprint ordering requires hardware witness");
                } else {
                    writeln!(out,"float lod=as_type<float>(v[{c}]); float2 uv=float2(as_type<float>(v[{}]),as_type<float>(v[{}])); float layer=as_type<float>(v[{}]);",c+1,c+2,c+3).unwrap();
                    writeln!(out,"if (!isfinite(layer) || layer<0.0f || layer>=float(tex{}.get_array_size()) || layer!=floor(layer)) {{ fault=true; }} else {{",t.slot).unwrap();
                    writeln!(
                        out,
                        "float4 result=tex{}.sample(smp{},uv,uint(layer),level(lod));",
                        t.slot, s.slot
                    )
                    .unwrap();
                    let mut j = d;
                    for i in 0..4 {
                        if dmask & (1 << i) != 0 {
                            writeln!(out, "v[{j}]=as_type<uint>(result[{i}]);").unwrap();
                            j += 1;
                        }
                    }
                    out.push_str("}\n");
                }
            }
            Instruction::NativeBufferLoad3 {
                dst,
                address,
                resource,
            } => {
                let b = self
                    .buffers
                    .iter()
                    .find(|b| b.sgpr == resource)
                    .ok_or("missing buffer binding")?;
                if dst > 253 {
                    return Err("buffer destination span");
                }
                let d = u16::from(dst);
                writeln!(out,"uint offset=v[{address}]; if ((offset&3u)!=0u || offset>{}u) {{ fault=true; }} else {{ uint word=offset/4u;",b.bytes-12).unwrap();
                writeln!(out,"uint a=buf{}[word], b=buf{}[word+1u], c=buf{}[word+2u]; v[{d}]=a; v[{}]=b; v[{}]=c; }}",b.slot,b.slot,b.slot,d+1,d+2).unwrap();
            }
            _ => return Err("not a native resource instruction"),
        }
        out.push_str("}\n");
        Ok(out)
    }
}
/// Compressed EXP transports two packed FP16 words. This helper does not
/// decide the final render-target format or color conversion.
pub fn unpack_export_msl(ins: Instruction) -> Result<String, &'static str> {
    let Instruction::NativeCompressedExport {
        target,
        sources,
        done,
        valid_mask,
    } = ins
    else {
        return Err("not compressed export");
    };
    if target > 7 || !done || !valid_mask {
        return Err("unsupported compressed export state");
    }
    Ok(format!(
        "float4(float2(as_type<half2>(v[{}])),float2(as_type<half2>(v[{}])))",
        sources[0], sources[1]
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn phoenix_v14_buffer3_checks() {
        let abi = ResourceAbi {
            buffers: vec![BufferBinding {
                sgpr: 0,
                slot: 2,
                bytes: 64,
            }],
            ..Default::default()
        };
        let s = abi
            .lower(Instruction::NativeBufferLoad3 {
                dst: 1,
                address: 1,
                resource: 0,
            })
            .unwrap();
        assert!(s.contains("offset>52u"));
        assert!(s.contains("v[3]=c"));
        assert!(
            abi.lower(Instruction::NativeBufferLoad3 {
                dst: 254,
                address: 1,
                resource: 0
            })
            .is_err()
        );
    }
    #[test]
    fn phoenix_v14_image_array_checks() {
        let abi = ResourceAbi {
            images: vec![ImageBinding {
                sgpr: 8,
                slot: 3,
                kind: ImageKind::D2Array,
            }],
            samplers: vec![SamplerBinding { sgpr: 0, slot: 0 }],
            ..Default::default()
        };
        let s = abi
            .lower(Instruction::NativeSampleArrayL {
                dst: 0,
                coord: 0,
                resource: 8,
                sampler: 0,
                dmask: 5,
            })
            .unwrap();
        assert!(s.contains("tex3.sample(smp0,uv,uint(layer),level(lod))"));
        assert!(s.contains("v[1]=as_type<uint>(result[2])"));
        assert!(
            abi.lower(Instruction::NativeSampleArrayL {
                dst: 0,
                coord: 253,
                resource: 8,
                sampler: 0,
                dmask: 5
            })
            .is_err()
        );
    }
    #[test]
    fn phoenix_v14_export_unpack() {
        let s = unpack_export_msl(Instruction::NativeCompressedExport {
            target: 0,
            sources: [0, 1],
            done: true,
            valid_mask: true,
        })
        .unwrap();
        assert!(s.contains("half2"));
        let unpack = |target| {
            unpack_export_msl(Instruction::NativeCompressedExport {
                target,
                sources: [0, 1],
                done: true,
                valid_mask: true,
            })
        };
        assert_eq!(unpack(7).unwrap(), s);
        assert!(unpack(8).is_err());
    }
}
