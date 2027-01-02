// SPDX-License-Identifier: GPL-3.0-or-later
use super::{INVALID, Kind, Mutex, Objects, R, State, W45_UNSUPPORTED, check, count, disjoint};
use crate::{
    imports::Win64Args,
    memory::{GuestMemory, PROCESS_HEAP},
};
use xenora_metal::raytracing::{self, Geometry, Input};

const INFO: usize = 24;
const GEOMETRY: usize = 56;

struct Inputs {
    kind: u32,
    flags: u32,
    descriptors: u32,
    geometries: Vec<Geometry>,
}

// The native sizing descriptor needs primitive counts only. Buffer addresses,
// transforms and strides belong to build-time decoding and are never followed.
fn geometry(words: [u32; 14]) -> R<Geometry> {
    if words[1] & !3 != 0 {
        return Err(W45_UNSUPPORTED);
    }
    match words[0] {
        0 => {
            let indices = words[6];
            let vertices = words[7];
            let corners = match words[4] {
                0 if indices == 0 => vertices,
                42 | 57 => indices,
                _ => return Err(W45_UNSUPPORTED),
            };
            if vertices == 0 || corners == 0 || !corners.is_multiple_of(3) {
                return Err(INVALID);
            }
            Ok(Geometry::Triangles(corners / 3))
        }
        1 if words[2] != 0 && words[3] == 0 => Ok(Geometry::Aabbs(words[2])),
        _ => Err(W45_UNSUPPORTED),
    }
}

fn decode(m: &GuestMemory, a: &Win64Args) -> R<Inputs> {
    if a.r8 != 0 {
        return Err(W45_UNSUPPORTED);
    }
    let p = a.rdx;
    check(m, p, 24, "read")?;
    if !disjoint(p, 24, a.r9, INFO) {
        return Err(INVALID);
    }
    let word = |addr| m.read_u32(addr).map_err(|_| INVALID);
    let kind = word(p)?;
    let flags = word(p + 4)?;
    let descriptors = word(p + 8)?;
    let layout = word(p + 12)?;
    if kind > 1 || layout != 0 || flags & !0x3f != 0 || flags & 0xc == 0xc {
        eprintln!(
            "BVH unsupported inputs kind={kind} layout={layout} flags={flags:#x} count={descriptors}"
        );
        return Err(W45_UNSUPPORTED);
    }
    let mut geometries = Vec::new();
    // Top-level instance data is a GPU address; only the instance count is needed.
    if kind == 1 && descriptors != 0 {
        let n = count(u64::from(descriptors))?;
        let base = m.read_u64(p + 16).map_err(|_| INVALID)?;
        let bytes = n.checked_mul(GEOMETRY).ok_or(INVALID)?;
        check(m, base, bytes, "read")?;
        if !disjoint(base, bytes, a.r9, INFO) {
            return Err(INVALID);
        }
        geometries.reserve_exact(n);
        for i in 0..n {
            let mut words = [0; 14];
            for (j, value) in words.iter_mut().enumerate() {
                *value = word(base + (i * GEOMETRY + j * 4) as u64)?;
            }
            geometries.push(geometry(words).inspect_err(|_| {
                eprintln!(
                    "BVH rejected geometry {i}: type={} flags={:#x} index_format={} counts={}/{}",
                    words[0], words[1], words[4], words[6], words[7]
                );
            })?);
        }
    }
    Ok(Inputs {
        kind,
        flags,
        descriptors,
        geometries,
    })
}

fn write_info(m: &mut GuestMemory, out: u64, sizes: [u64; 3]) -> R<u64> {
    if sizes[0] == 0 {
        return Err(W45_UNSUPPORTED);
    }
    let mut bytes = [0; INFO];
    for (dst, size) in bytes.chunks_exact_mut(8).zip(sizes) {
        dst.copy_from_slice(&size.to_le_bytes());
    }
    m.write_bytes(out, &bytes).map_err(|_| INVALID)?;
    Ok(0)
}

impl State {
    pub(super) fn guest_prebuild(
        &self,
        m: &mut GuestMemory,
        a: &Win64Args,
        devices: &Mutex<Objects>,
    ) -> R<u64> {
        let builder = self.clxix_devices.get(&a.rcx).ok_or(INVALID)?;
        check(m, a.rcx, 8, "write")?;
        self.w45_output(m, a.r9, INFO)?;
        {
            let live = devices.lock().map_err(|_| INVALID)?;
            if !live
                .0
                .get(&builder.device)
                .is_some_and(|o| o.kind == Kind::Device)
            {
                return Err(INVALID);
            }
            for &base in live.0.keys() {
                let len = m.heap_allocation_size(PROCESS_HEAP, base).ok_or(INVALID)?;
                if !disjoint(base, len, a.r9, INFO) {
                    return Err(INVALID);
                }
            }
        }
        let input = decode(m, a)?;
        let descriptor = if input.kind == 0 {
            Input::Instances(input.descriptors)
        } else {
            Input::Primitives(&input.geometries)
        };
        let sizes = raytracing::prebuild(descriptor, input.flags & 1 != 0).map_err(|err| {
            eprintln!(
                "BVH prebuild kind={} flags={:#x} count={} failed: {err}",
                input.kind, input.flags, input.descriptors
            );
            W45_UNSUPPORTED
        })?;
        let status = write_info(m, a.r9, [sizes.result, sizes.scratch, sizes.update_scratch])?;
        static FIRST_QUERY: std::sync::Once = std::sync::Once::new();
        FIRST_QUERY.call_once(|| {
            eprintln!(
                "[BVH] guest prebuild delivered kind={} count={} result={} scratch={} update={}",
                input.kind, input.descriptors, sizes.result, sizes.scratch, sizes.update_scratch
            );
        });
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    fn setup() -> (GuestMemory, Win64Args) {
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        let a = Win64Args {
            rcx: 0x10000,
            rdx: 0x10020,
            r8: 0,
            r9: 0x10040,
            rsp: 0,
        };
        m.write_u32(a.rdx + 8, 2).unwrap();
        m.write_u64(a.rdx + 16, u64::MAX).unwrap();
        (m, a)
    }

    #[test]
    fn instance_address_is_opaque_but_geometry_array_must_be_readable() {
        let (mut m, a) = setup();
        let top = decode(&m, &a).unwrap();
        assert_eq!(top.descriptors, 2);
        assert!(top.geometries.is_empty());
        m.write_u32(a.rdx, 1).unwrap();
        assert!(decode(&m, &a).is_err());
        m.write_u64(a.rdx + 16, 0x10100).unwrap();
        m.write_u32(0x10100 + 16, 57).unwrap();
        m.write_u32(0x10100 + 24, 6).unwrap();
        m.write_u32(0x10100 + 28, 4).unwrap();
        m.write_u32(0x10100 + 56 + 28, 93).unwrap();
        assert!(matches!(
            decode(&m, &a).unwrap().geometries.as_slice(),
            [Geometry::Triangles(2), Geometry::Triangles(31)]
        ));
        m.write_u64(a.rdx + 16, a.r9).unwrap();
        assert!(decode(&m, &a).is_err());
    }

    #[test]
    fn box_count_is_a_checked_u64() {
        let mut words = [0; 14];
        words[0] = 1;
        words[2] = 39;
        assert!(matches!(geometry(words), Ok(Geometry::Aabbs(39))));
        words[3] = 1;
        assert!(geometry(words).is_err());
    }

    #[test]
    fn rejects_stream_layout_and_oversized_geometry_list() {
        let (mut m, mut a) = setup();
        a.r8 = 1;
        assert!(decode(&m, &a).is_err());
        a.r8 = 0;
        m.write_u32(a.rdx + 12, 1).unwrap();
        assert!(decode(&m, &a).is_err());
        m.write_u32(a.rdx + 12, 0).unwrap();
        m.write_u32(a.rdx, 1).unwrap();
        m.write_u32(a.rdx + 8, u32::MAX).unwrap();
        assert!(decode(&m, &a).is_err());
    }

    #[test]
    fn output_is_three_little_endian_u64s() {
        let (mut m, a) = setup();
        m.write_bytes(a.r9, &[0xcc; 25]).unwrap();
        assert!(write_info(&mut m, a.r9, [0; 3]).is_err());
        assert_eq!(m.read_u64(a.r9).unwrap(), 0xcccccccccccccccc);
        write_info(&mut m, a.r9, [1 << 33, 512, 0]).unwrap();
        assert_eq!(m.read_u64(a.r9).unwrap(), 1 << 33);
        assert_eq!(m.read_u64(a.r9 + 8).unwrap(), 512);
        assert_eq!(m.read_u64(a.r9 + 16).unwrap(), 0);
        assert_eq!(m.read_u8(a.r9 + 24).unwrap(), 0xcc);
    }
}
