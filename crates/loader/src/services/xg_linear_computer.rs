// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental native-name boundary for a single-mip, single-layer linear
//! 1D texture. No tiled formats, arbitrary resource layouts or GPU simulation.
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
    width: u64,
    element: u64,
    pitch: u64,
}
fn parse(d: &[u8; 56]) -> Result<Linear, u64> {
    let w = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
    let q = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().unwrap());
    let h = |o: usize| u16::from_le_bytes(d[o..o + 2].try_into().unwrap());
    let width = q(16);
    if width == 0 || width > 16384 {
        return Err(INVALID);
    }
    if w(0) != 2
        || w(24) != 1
        || h(28) != 1
        || h(30) != 1
        || !matches!(q(8), 0 | 65536)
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
    Ok(Linear {
        width,
        element,
        pitch,
    })
}
impl Linear {
    fn texel(self, plane: u32, mip: u32, x: u64, y: u64, slice: u64, sample: u64) -> Option<u64> {
        if plane != 0 || mip != 0 || x >= self.width || y != 0 || slice != 0 || sample != 0 {
            None
        } else {
            Some(x * self.element)
        }
    }
    // Serialize only the one-plane, one-level linear layout. This layout is
    // based on the reported public XCL interface, not a certified SDK ABI.
    fn layout(self) -> Vec<u8> {
        let mut b = vec![0; 0x1b40];
        fn q(b: &mut [u8], o: usize, n: u64) {
            b[o..o + 8].copy_from_slice(&n.to_le_bytes());
        }
        fn w(b: &mut [u8], o: usize, n: u32) {
            b[o..o + 4].copy_from_slice(&n.to_le_bytes());
        }
        q(&mut b, 0, self.pitch);
        q(&mut b, 8, 256);
        w(&mut b, 16, 1);
        w(&mut b, 20, 1);
        w(&mut b, 0x1b38, 2);
        let p = 0x18;
        w(&mut b, p, 1);
        q(&mut b, p + 8, self.pitch);
        q(&mut b, p + 0x10, self.pitch);
        q(&mut b, p + 0x20, 256);
        w(&mut b, p + 0x28, self.element as u32);
        w(&mut b, p + 0x2c, 1);
        let r = p + 0x38;
        let padded = (self.pitch / self.element) as u32;
        q(&mut b, r, self.pitch);
        q(&mut b, r + 0x10, self.pitch);
        for (o, v) in [
            (0x18, padded),
            (0x1c, self.pitch as u32),
            (0x20, 256),
            (0x24, padded),
            (0x28, 1),
            (0x2c, 1),
            (0x30, self.width as u32),
            (0x34, 1),
            (0x38, self.width as u32),
            (0x3c, 1),
            (0x40, 1),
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
                3 => Ok(c.layout.pitch),
                4 => Ok(256),
                5 => {
                    if a.rdx as u32 != 0 || a.r8 as u32 != 0 {
                        Err(LIMIT)
                    } else {
                        Ok(0)
                    }
                }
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
            let layout = match parse(&d) {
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
                width: 65,
                element: 4,
                pitch: 512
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
    fn wave34_reject_multi() {
        let mut d = desc();
        d[30..32].copy_from_slice(&2u16.to_le_bytes());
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
