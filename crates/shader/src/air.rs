// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental AIR 2.7 compute emitter. Dispatch one thread per word in a
//! one-dimensional grid, distinct input/output buffers, groups of at most 64.
//! The caller must probe library and pipeline creation before enabling this path.

pub(crate) mod bitcode;
pub use crate::graphics::direct as graphics;
pub mod half;
pub mod prebuild;
pub(crate) mod words;

use super::{
    Architecture, Binary, BufferLoadWidth, BufferStoreWidth, CompileError, CompileOptions,
    CompiledShader, ENTRY_POINT, Op, VectorBinary,
};
use sha2::{Digest, Sha256};

/// Runtime observations from the Metal device owner. Family alone never enables AIR.
#[derive(Clone, Copy, Debug, Default)]
pub struct Target {
    pub apple_family: u32,
    pub air27_compute_probe_passed: bool,
    /// Set only for the exact device + OS after `half::verify` completes.
    pub half_conversion_probe_passed: bool,
}

#[derive(Debug)]
pub enum Error {
    UnprobedTarget,
    UnprobedHalf { offset: usize },
    Frontend(CompileError),
    Unsupported { offset: usize },
}

#[derive(Debug)]
pub struct Kernel {
    pub reference: CompiledShader,
    pub metallib: Vec<u8>,
    pub cache_key: [u8; 32],
}

/// Bootstrap the probe without admitting arbitrary guest programs. Load
/// `xenora_compute` and compare readback to input + 0x12345678 (wrapping)
/// on a separate output buffer before setting `air27_compute_probe_passed`.
/// This tests baseline library support only, not all feature families.
pub fn probe_library() -> Result<Vec<u8>, Error> {
    let code = include_bytes!("../../../fixtures/rdna2/add.bin");
    let decoded = super::decode_fixture(Architecture::Gfx1030, code).map_err(Error::Frontend)?;
    let ops = super::verified_operations(&decoded, code.len(), CompileOptions::default())
        .map_err(Error::Frontend)?;
    Ok(wrap(&bitcode::write(&ops)?))
}

impl Target {
    /// Translation identity only. Device pipeline caches must also include
    /// their own registry ID, driver/OS version and pipeline descriptor.
    pub fn cache_key(self, arch: Architecture, bytes: &[u8]) -> Result<[u8; 32], Error> {
        if !self.air27_compute_probe_passed || self.apple_family < 7 {
            return Err(Error::UnprobedTarget);
        }
        let mut hash = Sha256::new();
        hash.update(b"xenora/air27/mtlb28/word-v4");
        hash.update([u8::from(self.half_conversion_probe_passed)]);
        hash.update(self.apple_family.to_le_bytes());
        hash.update(super::translation_architecture_tag(arch));
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
        super::push_translation_cache_env(&mut hash);
        Ok(hash.finalize().into())
    }

    pub fn compile(self, arch: Architecture, bytes: &[u8]) -> Result<Kernel, Error> {
        let cache_key = self.cache_key(arch, bytes)?;
        let decoded = super::decode_fixture(arch, bytes).map_err(Error::Frontend)?;
        let mut ops = super::verified_operations(&decoded, bytes.len(), CompileOptions::default())
            .map_err(Error::Frontend)?;
        let reference = super::emit_compute(&decoded, &ops).map_err(Error::Frontend)?;
        // Check before folding: even dead instructions must be supported.
        for &(offset, op) in &ops {
            match op {
                // The lifter has already followed these static branches.
                Op::ScalarBranch { .. }
                | Op::Constant(_)
                | Op::MergeLanes { .. }
                | Op::LaneIndex
                | Op::Load(
                    BufferLoadWidth::Dword
                    | BufferLoadWidth::U8
                    | BufferLoadWidth::S8
                    | BufferLoadWidth::U16
                    | BufferLoadWidth::S16,
                )
                | Op::Store {
                    width:
                        BufferStoreWidth::Dword | BufferStoreWidth::Byte | BufferStoreWidth::Short,
                    ..
                }
                | Op::Reuse(_) => {}
                Op::Unary(kind, _) if words::supports_unary(kind) => {}
                Op::Unary(kind, _) if half::conversion(kind) => {
                    if !self.half_conversion_probe_passed {
                        return Err(Error::UnprobedHalf { offset });
                    }
                }
                Op::Binary(Binary::Vector(kind), ..) if words::supports_binary(kind) => {}
                Op::Ternary(kind, ..) if words::supports_ternary(kind) => {}
                _ => return Err(Error::Unsupported { offset }),
            }
        }
        super::fold_constant_ops(&mut ops);
        super::eliminate_common_subexpressions(&mut ops);
        let metallib = wrap(&bitcode::write(&ops)?);
        Ok(Kernel {
            reference,
            metallib,
            cache_key,
        })
    }
}

// LLVM BitCodes::BinaryOpcodes. No nsw/nuw flags: word arithmetic wraps.
fn opcode(kind: VectorBinary) -> Option<u64> {
    Some(match kind {
        VectorBinary::Add => 0,
        VectorBinary::Sub => 1,
        VectorBinary::MulUnsigned => 2,
        VectorBinary::ShiftLeft => 7,
        VectorBinary::ShiftRight => 8,
        VectorBinary::ArithmeticShiftRight => 9,
        VectorBinary::And => 10,
        VectorBinary::Or => 11,
        VectorBinary::Xor => 12,
        _ => return None,
    })
}

fn wrap(raw: &[u8]) -> Vec<u8> {
    wrap_stage(raw, ENTRY_POINT, 2)
}

pub(crate) fn wrap_stage(raw: &[u8], entry: &str, stage: u8) -> Vec<u8> {
    // Single function, no public/private reflection payloads. The hash covers
    // the LLVM wrapper and all alignment padding, unlike the raw size field.
    let mut body = Vec::new();
    for word in [0x0b17_c0de, 0, 20, raw.len() as u32, u32::MAX] {
        body.extend(word.to_le_bytes());
    }
    body.extend(raw);
    body.resize(body.len().next_multiple_of(16), 0);
    let size = body.len() as u64;
    let mut tags = Vec::new();
    let mut tag = |name: &[u8; 4], data: &[u8]| {
        tags.extend_from_slice(name);
        tags.extend((data.len() as u16).to_le_bytes());
        tags.extend_from_slice(data);
    };
    tag(b"NAME", format!("{entry}\0").as_bytes());
    tag(b"TYPE", &[stage]);
    tag(b"HASH", &Sha256::digest(&body));
    tag(b"MDSZ", &size.to_le_bytes());
    tag(b"OFFT", &[0; 24]);
    tag(b"VERS", &[2, 0, 7, 0, 3, 0, 2, 0]);
    tags.extend(b"ENDT");
    let entry_size = 4 + tags.len() as u64;
    let public = 88 + 4 + entry_size + 4;
    let private = public + 8;
    let payload = private + 8;
    let mut out = b"MTLB".to_vec();
    for field in [0x8001u16, 2, 8, 0x8100] {
        out.extend(field.to_le_bytes());
    }
    out.extend(15u32.to_le_bytes());
    for field in [
        payload + size,
        88,
        entry_size,
        public,
        8,
        private,
        8,
        payload,
        size,
    ] {
        out.extend(field.to_le_bytes());
    }
    out.extend(1u32.to_le_bytes());
    out.extend((entry_size as u32).to_le_bytes());
    out.extend(tags);
    out.extend(b"ENDT");
    for _ in 0..2 {
        out.extend(4u32.to_le_bytes());
        out.extend(b"ENDT");
    }
    out.extend(body);
    out
}
