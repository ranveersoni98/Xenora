// SPDX-License-Identifier: GPL-3.0-or-later
//! Public desktop D3D12 serializer subset. Root signatures only, no shader signing.
//! Format references: LLVM DXContainer documentation, RFC 1321 compression,
//! and Microsoft's public DxilHash retail padding format.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use crate::root_signature_codec::RootSignature;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
const DLL: &str = "d3d12.dll";
const PRIV: &str = "xenora_d3d_blob.dll";
const POINTER: u64 = 0x80004003;
const INVALID: u64 = 0x80070057;
const OOM: u64 = 0x8007000e;
const NOINTERFACE: u64 = 0x80004002;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
const IUNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const IBLOB: [u8; 16] = [
    0x08, 0xfb, 0xa5, 0x8b, 0x95, 0x51, 0xe2, 0x40, 0xac, 0x58, 0x0d, 0x98, 0x9c, 0x3a, 0x01, 0x02,
];
const K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x2441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x4881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];
fn compress(state: &mut [u32; 4], block: &[u8]) {
    let mut x = [0u32; 16];
    for (i, w) in block.as_chunks::<4>().0.iter().enumerate() {
        x[i] = u32::from_le_bytes(*w);
    }
    let [mut a, mut b, mut c, mut d] = *state;
    let rotations = [
        [7, 12, 17, 22],
        [5, 9, 14, 20],
        [4, 11, 16, 23],
        [6, 10, 15, 21],
    ];
    for i in 0..64 {
        let (f, g) = match i / 16 {
            0 => ((b & c) | (!b & d), i),
            1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
            2 => (b ^ c ^ d, (3 * i + 5) % 16),
            _ => (c ^ (b | !d), (7 * i) % 16),
        };
        let n = b.wrapping_add(
            a.wrapping_add(f)
                .wrapping_add(K[i])
                .wrapping_add(x[g])
                .rotate_left(rotations[i / 16][i % 4]),
        );
        (a, b, c, d) = (d, n, b, c);
    }
    for (s, v) in state.iter_mut().zip([a, b, c, d]) {
        *s = s.wrapping_add(v);
    }
}
fn digest(bytes: &[u8]) -> [u8; 16] {
    let mut state = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    let (blocks, tail) = bytes.as_chunks::<64>();
    for block in blocks {
        compress(&mut state, block);
    }
    let len = bytes.len() as u32;
    let mut end = [0u8; 64];
    if tail.len() >= 56 {
        end[..tail.len()].copy_from_slice(tail);
        end[tail.len()] = 0x80;
        compress(&mut state, &end);
        end = [0; 64];
    } else {
        end[4..4 + tail.len()].copy_from_slice(tail);
        end[4 + tail.len()] = 0x80;
    }
    end[..4].copy_from_slice(&(len << 3).to_le_bytes());
    end[60..].copy_from_slice(&((len << 1) | 1).to_le_bytes());
    compress(&mut state, &end);
    let mut out = [0u8; 16];
    for (dst, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *dst = word.to_le_bytes();
    }
    out
}
pub(super) fn container(
    root: &RootSignature,
) -> Result<Vec<u8>, crate::root_signature_codec::RootError> {
    let payload = root.encode_rts0()?;
    let size = 44 + payload.len();
    let mut data = Vec::with_capacity(size);
    data.extend_from_slice(b"DXBC");
    data.extend_from_slice(&[0; 16]);
    for v in [1u32, size as u32, 1, 36] {
        data.extend_from_slice(&v.to_le_bytes());
    }
    data.extend_from_slice(b"RTS0");
    data.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    data.extend_from_slice(&payload);
    let hash = digest(&data[20..]);
    data[4..20].copy_from_slice(&hash);
    Ok(data)
}
struct Blob {
    refs: u32,
    data: u64,
    len: u64,
}
#[derive(Default)]
struct State {
    blobs: BTreeMap<u64, Blob>,
}
fn write(m: &mut GuestMemory, p: u64, v: u64) -> Result<(), ExitReason> {
    m.write_u64(p, v).map_err(ExitReason::MemoryFault)
}
fn allocate(
    m: &mut GuestMemory,
    s: &mut State,
    entries: [u64; 5],
    bytes: &[u8],
) -> Result<Option<u64>, ExitReason> {
    if s.blobs.len() >= 128 || bytes.len() > 65536 + 44 {
        return Ok(None);
    }
    let obj = match m.map_heap_allocation(PROCESS_HEAP, 48) {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };
    let data = match m.map_heap_allocation(PROCESS_HEAP, bytes.len().max(1)) {
        Ok(p) => p,
        Err(_) => {
            m.release_heap_allocation(PROCESS_HEAP, obj);
            return Ok(None);
        }
    };
    let init = (|| {
        write(m, obj, obj + 8)?;
        for (i, e) in entries.iter().enumerate() {
            write(m, obj + 8 + i as u64 * 8, *e)?;
        }
        m.write_bytes(data, bytes).map_err(ExitReason::MemoryFault)
    })();
    if let Err(e) = init {
        m.release_heap_allocation(PROCESS_HEAP, data);
        m.release_heap_allocation(PROCESS_HEAP, obj);
        return Err(e);
    }
    s.blobs.insert(
        obj,
        Blob {
            refs: 1,
            data,
            len: bytes.len() as u64,
        },
    );
    Ok(Some(obj))
}
pub(super) fn register(registry: &mut ImportRegistry) {
    let shared = Arc::new(Mutex::new(State::default()));
    let s = Arc::clone(&shared);
    registry.register_with_status(
        PRIV,
        "BlobQueryInterface",
        ServiceStatus::Partial,
        move |a, _, m| {
            if a.r8 == 0 {
                return Ok(POINTER);
            };
            write(m, a.r8, 0)?;
            if a.rdx == 0 {
                return Ok(POINTER);
            };
            let mut iid = [0; 16];
            m.read_bytes(a.rdx, &mut iid)
                .map_err(ExitReason::MemoryFault)?;
            let mut st = s.lock().expect("blob state");
            let b = st.blobs.get_mut(&a.rcx).ok_or(LIMIT)?;
            if iid != IUNKNOWN && iid != IBLOB {
                return Ok(NOINTERFACE);
            };
            let next = b.refs.checked_add(1).ok_or(LIMIT)?;
            write(m, a.r8, a.rcx)?;
            b.refs = next;
            Ok(0)
        },
    );
    let s = Arc::clone(&shared);
    registry.register_with_status(
        PRIV,
        "BlobAddRef",
        ServiceStatus::Partial,
        move |a, _, _| {
            let mut st = s.lock().expect("blob state");
            let b = st.blobs.get_mut(&a.rcx).ok_or(LIMIT)?;
            b.refs = b.refs.checked_add(1).ok_or(LIMIT)?;
            Ok(u64::from(b.refs))
        },
    );
    let s = Arc::clone(&shared);
    registry.register_with_status(
        PRIV,
        "BlobRelease",
        ServiceStatus::Partial,
        move |a, _, m| {
            let mut st = s.lock().expect("blob state");
            let b = st.blobs.get_mut(&a.rcx).ok_or(LIMIT)?;
            b.refs -= 1;
            let n = b.refs;
            if n == 0 {
                let b = st.blobs.remove(&a.rcx).ok_or(LIMIT)?;
                let data = m.release_heap_allocation(PROCESS_HEAP, b.data);
                let obj = m.release_heap_allocation(PROCESS_HEAP, a.rcx);
                if !data || !obj {
                    return Err(LIMIT);
                }
            }
            Ok(u64::from(n))
        },
    );
    for (name, size) in [("BlobGetBufferPointer", false), ("BlobGetBufferSize", true)] {
        let s = Arc::clone(&shared);
        registry.register_with_status(PRIV, name, ServiceStatus::Partial, move |a, _, _| {
            let st = s.lock().expect("blob state");
            let b = st.blobs.get(&a.rcx).ok_or(LIMIT)?;
            Ok(if size { b.len } else { b.data })
        });
    }
    let entries = [
        "BlobQueryInterface",
        "BlobAddRef",
        "BlobRelease",
        "BlobGetBufferPointer",
        "BlobGetBufferSize",
    ]
    .map(|n| {
        registry
            .dynamic_trampolines()
            .expose(registry.service_index(PRIV, n).expect("blob slot"))
    });
    registry.register_with_status(
        DLL,
        "D3D12SerializeVersionedRootSignature",
        ServiceStatus::Partial,
        move |a, _, m| {
            if a.rdx == 0 {
                return Ok(POINTER);
            };
            if a.r8 == a.rdx {
                return Ok(INVALID);
            };
            m.validate_access(a.rdx, 8, "write")
                .map_err(ExitReason::MemoryFault)?;
            if a.r8 != 0 {
                m.validate_access(a.r8, 8, "write")
                    .map_err(ExitReason::MemoryFault)?;
            }
            write(m, a.rdx, 0)?;
            if a.r8 != 0 {
                write(m, a.r8, 0)?;
            }
            let result = RootSignature::from_guest(m, a.rcx).and_then(|r| container(&r));
            let mut st = shared.lock().expect("blob state");
            match result {
                Ok(bytes) => match allocate(m, &mut st, entries, &bytes)? {
                    Some(p) => {
                        write(m, a.rdx, p)?;
                        Ok(0)
                    }
                    None => Ok(OOM),
                },
                Err(error) => {
                    // A caller can omit the error blob. Keep one header for that
                    // case even when detailed descriptor tracing is disabled.
                    static FIRST_FAILURE: std::sync::Once = std::sync::Once::new();
                    let trace = std::env::var_os("XENORA_ROOT_SIGNATURE_TRACE").is_some();
                    if !trace && a.r8 == 0 {
                        FIRST_FAILURE.call_once(|| {
                            let word = |off: u64| a.rcx.checked_add(off).and_then(|p| m.read_u32(p).ok());
                            eprintln!("[ROOT-SERIALIZE] desc={:#x} error={error:?} version={:?} count={:?} samplers={:?} flags={:08x?}", a.rcx, word(0), word(8), word(24), word(40));
                        });
                    }
                    if trace {
                        let word = |off: u64| a.rcx.checked_add(off).and_then(|p| m.read_u32(p).ok());
                        let ptr = |off: u64| a.rcx.checked_add(off).and_then(|p| m.read_u64(p).ok());
                        let version = word(0);
                        let count = word(8);
                        let params = ptr(16);
                        eprintln!("[ROOT-V3] error={error:?} version={version:?} count={count:?} samplers={:?} flags={:?}",word(24),word(40));
                        // PHOENIX_GRAPHICS_BATCH_V6: bounded public-layout sampler witness.
                        if let (Some(n), Some(base)) = (word(24), ptr(32)) {
                            if n <= 64 && base != 0 {
                                for i in 0..n {
                                    if let Some(at) = base.checked_add(u64::from(i) * 52) {
                                        let fields: Option<Vec<u32>> = (0..13u64)
                                            .map(|j| at.checked_add(j * 4).and_then(|p| m.read_u32(p).ok()))
                                            .collect();
                                        eprintln!("[ROOT-V6-SAMPLER] index={i} fields={fields:08x?}");
                                    }
                                }
                            }
                        }
                        if let (Some(n),Some(base)) = (count,params) {
                            for i in 0..n.min(64) {
                                if let Some(p) = base.checked_add(u64::from(i)*32) {
                                    let w = |off: u64| p.checked_add(off).and_then(|v| m.read_u32(v).ok());
                                    eprintln!("[ROOT-V3] param={i} kind={:?} union0={:?} union1={:?} union2={:?} visibility={:?}",w(0),w(8),w(12),w(16),w(24));
                                    if w(0) == Some(0)
                                        && let Some(v @ (1 | 2)) = version
                                        && let Some(len) = w(8)
                                        && let Some(table) = p.checked_add(16).and_then(|q| m.read_u64(q).ok())
                                        && table != 0
                                    {
                                        let stride = if v == 1 { 20 } else { 24 };
                                        for j in 0..len.min(32) {
                                            let Some(r) = table.checked_add(u64::from(j) * stride) else { break };
                                            let field = |off: u64| r.checked_add(off).and_then(|q| m.read_u32(q).ok());
                                            let flags = if v == 1 { Some(0) } else { field(16) };
                                            eprintln!("[ROOT-RANGE] param={i} index={j} kind={:?} count={:?} register={:?} space={:?} flags={flags:x?} offset={:?}", field(0), field(4), field(8), field(12), field(stride - 4));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if a.r8 != 0
                        && let Some(p) = allocate(
                            m,
                            &mut st,
                            entries,
                            b"Unsupported or invalid root signature descriptor\0",
                        )?
                    {
                        write(m, a.r8, p)?;
                    }
                    Ok(INVALID)
                }
            }
        },
    );
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wave20_digest_vectors() {
        assert_eq!(
            digest(&[0x5a; 0]),
            [
                20, 13, 96, 246, 183, 117, 226, 186, 78, 74, 190, 212, 1, 178, 233, 161
            ]
        );
        assert_eq!(
            digest(&[0x5a; 1]),
            [
                113, 103, 250, 223, 63, 93, 156, 173, 76, 119, 245, 185, 232, 186, 212, 239
            ]
        );
        assert_eq!(
            digest(&[0x5a; 55]),
            [
                18, 155, 81, 95, 192, 183, 44, 72, 252, 169, 90, 191, 239, 178, 211, 206
            ]
        );
        assert_eq!(
            digest(&[0x5a; 56]),
            [
                41, 131, 47, 26, 163, 242, 157, 43, 84, 104, 249, 154, 52, 82, 45, 62
            ]
        );
        assert_eq!(
            digest(&[0x5a; 63]),
            [
                35, 59, 204, 72, 76, 242, 96, 227, 41, 202, 231, 136, 248, 253, 184, 251
            ]
        );
        assert_eq!(
            digest(&[0x5a; 64]),
            [
                30, 250, 76, 112, 21, 209, 3, 13, 29, 138, 200, 4, 92, 55, 74, 79
            ]
        );
        assert_eq!(
            digest(&[0x5a; 120]),
            [
                159, 37, 209, 61, 36, 43, 7, 222, 118, 173, 60, 15, 236, 168, 145, 67
            ]
        );
        assert_eq!(
            digest(&[0x5a; 128]),
            [
                169, 80, 13, 173, 251, 225, 49, 103, 153, 224, 151, 137, 28, 194, 147, 143
            ]
        );
    }
    #[test]
    fn wave20_container_structure() {
        let root = RootSignature {
            static_samplers: vec![],
            version: 1,
            flags: 0,
            parameters: vec![],
        };
        let b = container(&root).unwrap();
        assert_eq!(&b[..4], b"DXBC");
        assert_eq!(b.len(), 68);
        assert_eq!(&b[4..20], &digest(&b[20..]));
        assert_eq!(&b[36..40], b"RTS0");
        assert_eq!(RootSignature::decode_rts0(&b[44..]), Ok(root));
    }
}
