// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental native-name boundary for bounded explicit linear 1D/2D
//! textures. No tiled formats, arbitrary resource layouts or GPU simulation.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::PROCESS_HEAP;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
const DLL: &str = "xg_xs.dll";
const PRIVATE: &str = "xenora_xg_linear_computer.dll";
const INVALID: u64 = 0x80070057;
const POINTER: u64 = 0x80004003;
const UNSUPPORTED: u64 = 0x80004001;
const OOM: u64 = 0x8007000e;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
const SLOTS: [&str; 12] = [
    "AddRef",
    "Release",
    "GetResourceLayout",
    "GetSize",
    "GetAlignment",
    "GetMipOffset",
    "GetTexelOffset",
    "Reserved7",
    "CopyInto",
    "CopyFrom",
    "GetResourceTiling",
    "Reserved11",
];
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Linear {
    dim: u32,
    width: u64,
    height: u32,
    layers: u16,
    mips: u16,
    element: u64,
    pitch: u64,
    layer_bytes: u64,
    total_bytes: u64,
}

fn parse(d: &[u8; 56]) -> Result<Linear, u64> {
    let w = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
    let q = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().unwrap());
    let h = |o: usize| u16::from_le_bytes(d[o..o + 2].try_into().unwrap());
    let dim = w(0);
    let width = q(16);
    let height = w(24);
    let layers = h(28);
    let mips = h(30);
    if !matches!(dim, 2 | 3) {
        return Err(UNSUPPORTED);
    }
    if width == 0
        || width > 16384
        || height == 0
        || (dim == 2 && height != 1)
        || (dim == 3 && height > 16384)
        || layers == 0
        || layers > 2048
        || mips == 0
    {
        return Err(INVALID);
    }
    let max_dim = width.max(u64::from(height));
    if u32::from(mips) > 64 - max_dim.leading_zeros() {
        return Err(INVALID);
    }
    if !matches!(q(8), 0 | 65536)
        || w(36) != 1
        || w(40) != 0
        || !matches!(w(44), 1 | 0x100)
        || w(48) != 0
    {
        return Err(UNSUPPORTED);
    }
    let element = match w(32) {
        2 => 16,
        10 => 8,
        28 | 29 | 41 | 87 | 91 => 4,
        49 | 54 | 56 => 2,
        61 | 65 => 1,
        _ => return Err(UNSUPPORTED),
    };
    let pitch = (width * element + 255) & !255;
    let mut layer_bytes = 0u64;
    for mip in 0..mips {
        let mw = (width >> mip).max(1);
        let mh = if dim == 3 {
            u64::from((height >> mip).max(1))
        } else {
            1
        };
        let row_pitch = (mw * element + 255) & !255;
        let level_bytes = row_pitch.checked_mul(mh).ok_or(INVALID)?;
        layer_bytes = layer_bytes.checked_add(level_bytes).ok_or(INVALID)?;
    }
    let total_bytes = layer_bytes.checked_mul(u64::from(layers)).ok_or(INVALID)?;
    Ok(Linear {
        dim,
        width,
        height,
        layers,
        mips,
        element,
        pitch,
        layer_bytes,
        total_bytes,
    })
}

// Shared admission for the authored explicit-linear service subset.
pub(super) fn validate_explicit_linear(d: &[u8; 56]) -> Result<(), u64> {
    parse(d).map(|_| ())
}

impl Linear {
    fn mip_layout(self, mip: u32) -> Option<(u64, u64, u32, u64)> {
        if mip >= u32::from(self.mips) {
            return None;
        }
        let mut offset = 0u64;
        for level in 0..mip {
            let lw = (self.width >> level).max(1);
            let lh = if self.dim == 3 {
                u64::from((self.height >> level).max(1))
            } else {
                1
            };
            let row_pitch = (lw * self.element + 255) & !255;
            offset = offset.checked_add(row_pitch * lh)?;
        }
        let mw = (self.width >> mip).max(1);
        let mh = if self.dim == 3 {
            (self.height >> mip).max(1)
        } else {
            1
        };
        let row_pitch = (mw * self.element + 255) & !255;
        Some((offset, mw, mh, row_pitch))
    }

    fn mip_offset(self, plane: u32, mip: u32) -> Option<u64> {
        if plane != 0 {
            return None;
        }
        self.mip_layout(mip).map(|(offset, _, _, _)| offset)
    }

    fn texel(self, plane: u32, mip: u32, x: u64, y: u64, slice: u64, sample: u64) -> Option<u64> {
        if plane != 0 || slice >= u64::from(self.layers) || sample != 0 {
            return None;
        }
        let (mip_off, mw, mh, row_pitch) = self.mip_layout(mip)?;
        if x >= mw || y >= u64::from(mh) {
            return None;
        }
        let element = xenora_texture::ElementLayout::from_bytes(self.element as usize).ok()?;
        let surface = xenora_texture::TiledSurfaceLayout::new(xenora_texture::TiledSurfaceDesc {
            width: (row_pitch / self.element) as usize,
            height: mh as usize,
            element,
            swizzle: xenora_texture::SwizzleMode::Linear,
            pipe_bank_xor: 0,
        })
        .ok()?;
        let in_mip = surface.element_offset(x as usize, y as usize).ok()? as u64;
        let slice_off = slice.checked_mul(self.layer_bytes)?;
        slice_off.checked_add(mip_off)?.checked_add(in_mip)
    }

    // Serialize the bounded linear layout. This layout is based on the reported
    // public XCL interface, not a certified SDK ABI.
    fn layout(self) -> Vec<u8> {
        let mut b = vec![0; 0x1b40];
        fn q(b: &mut [u8], o: usize, n: u64) {
            b[o..o + 8].copy_from_slice(&n.to_le_bytes());
        }
        fn w(b: &mut [u8], o: usize, n: u32) {
            b[o..o + 4].copy_from_slice(&n.to_le_bytes());
        }
        q(&mut b, 0, self.total_bytes);
        q(&mut b, 8, 256);
        w(&mut b, 16, 1);
        w(&mut b, 20, u32::from(self.mips));
        w(&mut b, 0x1b38, self.dim);
        let p = 0x18;
        w(&mut b, p, 1);
        q(&mut b, p + 8, self.total_bytes);
        q(&mut b, p + 0x10, self.total_bytes);
        q(&mut b, p + 0x20, 256);
        w(&mut b, p + 0x28, self.element as u32);
        w(&mut b, p + 0x2c, 1);
        let r = p + 0x38;
        let padded = (self.pitch / self.element) as u32;
        q(&mut b, r, self.total_bytes);
        q(&mut b, r + 0x10, self.layer_bytes);
        for (o, v) in [
            (0x18, padded),
            (0x1c, self.pitch as u32),
            (0x20, 256),
            (0x24, padded),
            (0x28, self.height),
            (0x2c, 1),
            (0x30, self.width as u32),
            (0x34, self.height),
            (0x38, self.width as u32),
            (0x3c, self.height),
            (0x40, u32::from(self.layers)),
            (0x44, 1),
            (0x60, 1),
        ] {
            w(&mut b, r + o, v);
        }
        b
    }
}
struct Computer {
    refs: u32,
    layout: Linear,
}
fn fault(e: crate::memory::MemoryError) -> ExitReason {
    ExitReason::MemoryFault(e)
}
fn disjoint(a: u64, n: u64, b: u64, m: u64) -> bool {
    match (a.checked_add(n), b.checked_add(m)) {
        (Some(ae), Some(be)) => ae <= b || be <= a,
        _ => false,
    }
}
pub(super) fn register(registry: &mut ImportRegistry) {
    // If a preceding wave has already added the export, retain that owner.
    if registry
        .service_index(DLL, "XGCreateTextureComputer")
        .is_some()
    {
        return;
    }
    let shared = Arc::new(Mutex::new(BTreeMap::<u64, Computer>::new()));
    for (slot, name) in SLOTS.into_iter().enumerate() {
        let shared = Arc::clone(&shared);
        registry.register_with_status(PRIVATE, name, ServiceStatus::Partial, move |a, _, m| {
            let mut st = shared.lock().expect("XG computer state");
            let c = st.get_mut(&a.rcx).ok_or(LIMIT)?;
            match slot {
                0 => {
                    c.refs = c.refs.checked_add(1).ok_or(LIMIT)?;
                    Ok(u64::from(c.refs))
                }
                1 => {
                    c.refs -= 1;
                    let n = c.refs;
                    if n == 0 {
                        st.remove(&a.rcx);
                        if !m.release_heap_allocation(PROCESS_HEAP, a.rcx) {
                            return Err(LIMIT);
                        }
                    }
                    Ok(u64::from(n))
                }
                2 => {
                    if a.rdx == 0 {
                        return Ok(POINTER);
                    }
                    let b = c.layout.layout();
                    if m.validate_access(a.rdx, b.len(), "write").is_err()
                        || !disjoint(a.rcx, 104, a.rdx, b.len() as u64)
                    {
                        return Ok(INVALID);
                    }
                    m.write_bytes(a.rdx, &b).map_err(fault)?;
                    Ok(0)
                }
                3 => Ok(c.layout.total_bytes),
                4 => Ok(256),
                5 => c.layout.mip_offset(a.rdx as u32, a.r8 as u32).ok_or(LIMIT),
                6 => {
                    let y = a.get(4, m).map_err(fault)?;
                    let slice = a.get(5, m).map_err(fault)?;
                    let sample = a.get(6, m).map_err(fault)?;
                    let bit = a.get(7, m).map_err(fault)?;
                    let offset = c
                        .layout
                        .texel(a.rdx as u32, a.r8 as u32, a.r9, y, slice, sample)
                        .ok_or(LIMIT)?;
                    if bit != 0 {
                        if !disjoint(a.rcx, 104, bit, 4) {
                            return Err(LIMIT);
                        }
                        m.write_u32(bit, 0).map_err(fault)?;
                    }
                    Ok(offset)
                }
                // These slots have insufficient ABI evidence. Do not report
                // successful copying, tiling, or unknown scalar returns.
                8..=10 => Ok(UNSUPPORTED),
                _ => Err(LIMIT),
            }
        });
    }
    let entries = SLOTS.map(|name| {
        registry
            .dynamic_trampolines()
            .expose(registry.service_index(PRIVATE, name).expect("XG vtable"))
    });
    registry.register_with_status(
        DLL,
        "XGCreateTextureComputer",
        ServiceStatus::Partial,
        move |a, _, m| {
            if a.rcx == 0 || a.rdx == 0 {
                return Ok(POINTER);
            }
            if !disjoint(a.rcx, 56, a.rdx, 8) || m.validate_access(a.rdx, 8, "write").is_err() {
                return Ok(INVALID);
            }
            let mut d = [0; 56];
            if m.read_bytes(a.rcx, &mut d).is_err() {
                return Ok(INVALID);
            }
            m.write_u64(a.rdx, 0).map_err(fault)?;
            let parsed = parse(&d);
            if std::env::var_os("XENORA_XG_TRACE").is_some() {
                let w = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
                let q = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().unwrap());
                let h = |o: usize| u16::from_le_bytes(d[o..o + 2].try_into().unwrap());
                eprintln!(
                    "[XG] XGCreateTextureComputer dim={} align={} w={} h={} layers={} mips={} fmt={} samples={} layout={:#x} flags={:#x} result={:x?}",
                    w(0), q(8), q(16), w(24), h(28), h(30), w(32), w(36), w(44), w(48),
                    parsed.as_ref().map(|l| l.total_bytes)
                );
            }
            let layout = match parsed {
                Ok(v) => v,
                Err(e) => return Ok(e),
            };
            let mut st = shared.lock().expect("XG computer state");
            if st.len() >= 128 {
                return Ok(OOM);
            }
            let object = match m.map_heap_allocation(PROCESS_HEAP, 104) {
                Ok(p) => p,
                Err(_) => return Ok(OOM),
            };
            let mut b = Vec::with_capacity(104);
            b.extend_from_slice(&(object + 8).to_le_bytes());
            for e in entries {
                b.extend_from_slice(&e.to_le_bytes());
            }
            if let Err(e) = m.write_bytes(object, &b) {
                m.release_heap_allocation(PROCESS_HEAP, object);
                return Err(fault(e));
            }
            if let Err(e) = m.write_u64(a.rdx, object) {
                m.release_heap_allocation(PROCESS_HEAP, object);
                return Err(fault(e));
            }
            st.insert(object, Computer { refs: 1, layout });
            Ok(0)
        },
    );
}
#[cfg(test)]
mod tests {
    use super::*;
    fn desc() -> [u8; 56] {
        let mut d = [0; 56];
        d[..4].copy_from_slice(&2u32.to_le_bytes());
        d[16..24].copy_from_slice(&65u64.to_le_bytes());
        d[24..28].copy_from_slice(&1u32.to_le_bytes());
        d[28..30].copy_from_slice(&1u16.to_le_bytes());
        d[30..32].copy_from_slice(&1u16.to_le_bytes());
        d[32..36].copy_from_slice(&28u32.to_le_bytes());
        d[36..40].copy_from_slice(&1u32.to_le_bytes());
        d[44..48].copy_from_slice(&0x100u32.to_le_bytes());
        d
    }
    #[test]
    fn wave34_pitch() {
        assert_eq!(
            parse(&desc()),
            Ok(Linear {
                dim: 2,
                width: 65,
                height: 1,
                layers: 1,
                mips: 1,
                element: 4,
                pitch: 512,
                layer_bytes: 512,
                total_bytes: 512,
            })
        );
    }
    #[test]
    fn wave34_reject_tiling() {
        let mut d = desc();
        d[44..48].copy_from_slice(&0x105u32.to_le_bytes());
        assert_eq!(parse(&d), Err(UNSUPPORTED));
    }
    #[test]
    fn wave34_linear_2d_multi_mip_and_unknown_layout_rejected() {
        let mut d = desc();
        d[..4].copy_from_slice(&3u32.to_le_bytes()); // TEXTURE2D
        d[16..24].copy_from_slice(&64u64.to_le_bytes()); // width = 64
        d[24..28].copy_from_slice(&4u32.to_le_bytes()); // height = 4
        d[30..32].copy_from_slice(&2u16.to_le_bytes()); // mips = 2
        let parsed = parse(&d).unwrap();
        // mip 0: 64*4 = 256 pitch * 4 rows = 1024
        // mip 1: 32*4 = 128 -> aligned 256 pitch * 2 rows = 512
        assert_eq!(parsed.total_bytes, 1536);
        assert_eq!(parsed.mip_offset(0, 0), Some(0));
        assert_eq!(parsed.mip_offset(0, 1), Some(1024));
        assert_eq!(parsed.texel(0, 1, 1, 1, 0, 0), Some(1024 + 256 + 4));

        // Layout == 0 (UNKNOWN) on TEXTURE2D remains unsupported.
        d[44..48].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse(&d), Err(UNSUPPORTED));
    }
    #[test]
    fn wave34_texel() {
        let l = parse(&desc()).unwrap();
        assert_eq!(l.texel(0, 0, 64, 0, 0, 0), Some(256));
        assert_eq!(l.texel(0, 0, 65, 0, 0, 0), None);
        assert_eq!(l.texel(0, 0, 0, 1, 0, 0), None);
    }
    #[test]
    fn wave34_layout() {
        let b = parse(&desc()).unwrap().layout();
        assert_eq!(b.len(), 0x1b40);
        assert_eq!(u64::from_le_bytes(b[..8].try_into().unwrap()), 512);
        assert_eq!(u32::from_le_bytes(b[0x1b38..0x1b3c].try_into().unwrap()), 2);
    }
    #[test]
    fn wave34_ranges() {
        assert!(disjoint(10, 10, 20, 8));
        assert!(!disjoint(10, 10, 19, 8));
        assert!(!disjoint(u64::MAX, 1, 0, 1));
    }
}
