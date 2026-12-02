// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicit fixture object ABI; no native Xbox object layout or GPU commands.
use crate::bvh_reference::{Bounds, Builder, Bvh, Primitive, prebuild};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const DLL: &str = "XboxBvhBuilder.dll";
const FIX: &str = "xenora_bvh_fixture.dll";
const CTOR: &str = "??0XboxBvhBuilder@@QEAA@PEAUID3D12Device11@@_N@Z";
const DTOR: &str = "??1XboxBvhBuilder@@QEAA@XZ";
const SET: &str = "?Set64BitMortonCodes@XboxBvhBuilder@@QEAAX_N@Z";
const INVALID: u64 = 0x80070057;
const OOM: u64 = 0x8007000e;
const BUSY: u64 = 0x800700aa;
const SMALL: u64 = 0x8007007a;
const FAULT: ExitReason = ExitReason::IllegalInstruction(0xfe);
const MAX_OBJECTS: usize = 64;
const MAX_ITEMS: usize = 65536;
const ITEM_BYTES: usize = 28;
const COOKIE: u64 = 0x5842_5648_4649_5801;
type R<T> = Result<T, u64>;

fn check(m: &GuestMemory, p: u64, n: usize, mode: &'static str) -> R<()> {
    if p == 0 || n == 0 || p.checked_add(n as u64).is_none() {
        return Err(INVALID);
    }
    m.validate_access(p, n, mode).map_err(|_| INVALID)
}
fn count(n: u64) -> R<usize> {
    let n = usize::try_from(n).map_err(|_| INVALID)?;
    if n > MAX_ITEMS { Err(INVALID) } else { Ok(n) }
}
fn parse_items(bytes: &[u8]) -> R<Vec<Primitive>> {
    if !bytes.len().is_multiple_of(ITEM_BYTES) || bytes.len() / ITEM_BYTES > MAX_ITEMS {
        return Err(INVALID);
    }
    bytes
        .as_chunks::<ITEM_BYTES>()
        .0
        .iter()
        .map(|b| {
            let w = |i: usize| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
            let f = |i: usize| f32::from_bits(w(i));
            let bounds =
                Bounds::new([f(1), f(2), f(3)], [f(4), f(5), f(6)]).map_err(|_| INVALID)?;
            Ok(Primitive { id: w(0), bounds })
        })
        .collect()
}
fn disjoint(a: u64, n: usize, b: u64, k: usize) -> bool {
    match (a.checked_add(n as u64), b.checked_add(k as u64)) {
        (Some(ae), Some(be)) => ae <= b || be <= a,
        _ => false,
    }
}
#[derive(Default)]
struct State {
    objects: BTreeMap<u64, Option<Builder>>,
}
impl State {
    fn owned(&self, m: &GuestMemory, p: u64) -> R<()> {
        if !self.objects.contains_key(&p)
            || m.heap_allocation_size(PROCESS_HEAP, p) != Some(8)
            || m.read_u64(p).ok() != Some(COOKIE)
        {
            return Err(INVALID);
        }
        Ok(())
    }
    fn reserve(&mut self, m: &mut GuestMemory, out: u64) -> R<u64> {
        check(m, out, 8, "write")?;
        if self.objects.len() >= MAX_OBJECTS {
            return Err(OOM);
        }
        let p = m.map_heap_allocation(PROCESS_HEAP, 8).map_err(|_| OOM)?;
        if m.write_u64(p, COOKIE).is_err() || m.write_u64(out, p).is_err() {
            m.release_heap_allocation(PROCESS_HEAP, p);
            return Err(INVALID);
        }
        self.objects.insert(p, None);
        Ok(0)
    }
    fn release(&mut self, m: &mut GuestMemory, p: u64) -> R<u64> {
        self.owned(m, p)?;
        if self.objects.get(&p).is_some_and(|b| b.is_some()) {
            return Err(BUSY);
        }
        if !m.release_heap_allocation(PROCESS_HEAP, p) {
            return Err(INVALID);
        }
        self.objects.remove(&p);
        Ok(0)
    }
    fn construct(&mut self, p: u64, device: u64, flag: u64) -> R<u64> {
        // Only explicit CPU fixture storage; never accept a real D3D12 device.
        if device != 0 || flag != 0 {
            return Err(INVALID);
        }
        let slot = self.objects.get_mut(&p).ok_or(INVALID)?;
        if slot.is_some() {
            return Err(BUSY);
        }
        *slot = Some(Builder::new());
        Ok(p)
    }
    fn destroy(&mut self, p: u64) -> R<u64> {
        let slot = self.objects.get_mut(&p).ok_or(INVALID)?;
        if slot.take().is_none() {
            return Err(INVALID);
        }
        Ok(0)
    }
    fn wide(&mut self, p: u64, value: u64) -> R<u64> {
        if value > 1 {
            return Err(INVALID);
        }
        self.objects
            .get_mut(&p)
            .and_then(Option::as_mut)
            .ok_or(INVALID)?
            .set_64_bit_morton_codes(value != 0);
        Ok(0)
    }
    fn build(&self, m: &mut GuestMemory, a: &Win64Args) -> R<u64> {
        self.owned(m, a.rcx)?;
        let builder = self
            .objects
            .get(&a.rcx)
            .and_then(Option::as_ref)
            .ok_or(INVALID)?;
        let n = count(a.r8)?;
        let cap = a.get(4, m).map_err(|_| INVALID)?;
        let size = prebuild(n).map_err(|_| INVALID)?.serialized_bytes;
        if cap < size as u64 {
            return Err(SMALL);
        }
        check(m, a.r9, size, "write")?;
        if !disjoint(a.rcx, 8, a.r9, size) {
            return Err(INVALID);
        }
        let mut bytes = vec![0; n * ITEM_BYTES];
        if n != 0 {
            check(m, a.rdx, bytes.len(), "read")?;
            m.read_bytes(a.rdx, &mut bytes).map_err(|_| INVALID)?;
        }
        let items = parse_items(&bytes)?;
        let b = builder.build(&items).map_err(|_| INVALID)?.serialize();
        m.write_bytes(a.r9, &b).map_err(|_| INVALID)?;
        Ok(0)
    }
}
fn sizes(m: &mut GuestMemory, n: u64, out: u64) -> R<u64> {
    let p = prebuild(count(n)?).map_err(|_| INVALID)?;
    check(m, out, 16, "write")?;
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&(p.nodes as u64).to_le_bytes());
    bytes[8..].copy_from_slice(&(p.serialized_bytes as u64).to_le_bytes());
    m.write_bytes(out, &bytes).map_err(|_| INVALID)?;
    Ok(0)
}
fn copy_blob(m: &mut GuestMemory, src: u64, len: u64, dst: u64, cap: u64) -> R<u64> {
    let len = usize::try_from(len).map_err(|_| INVALID)?;
    if !(16..=16 + MAX_ITEMS * ITEM_BYTES).contains(&len) {
        return Err(INVALID);
    }
    if cap < len as u64 {
        return Err(SMALL);
    }
    check(m, src, len, "read")?;
    check(m, dst, len, "write")?;
    let mut b = vec![0; len];
    m.read_bytes(src, &mut b).map_err(|_| INVALID)?;
    let canonical = Bvh::rehydrate(&b).map_err(|_| INVALID)?.serialize();
    m.write_bytes(dst, &canonical).map_err(|_| INVALID)?;
    Ok(0)
}

// Wave 45: deliberately private contracts behind the remaining decorated names.
const W45_BUILD: &str = "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z";
const W45_COPY: &str = "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z";
const W45_PREBUILD: &str = "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z";
const W45_REHYDRATE: &str = "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@PEB_K@Z";
const W45_TAG: u64 = 0x5842_5648_3435_0001;
const W45_COPY_MODE: u64 = 0x5842_3435;
const W45_MAX_BATCH: usize = 16;
const W45_UNSUPPORTED: u64 = 0x80004001;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct W45Record {
    src: u64,
    count_or_len: u64,
    dst: u64,
    cap: u64,
}
fn w45_record(b: &[u8]) -> R<W45Record> {
    if b.len() != 32 {
        return Err(INVALID);
    }
    let q = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    Ok(W45Record {
        src: q(0),
        count_or_len: q(8),
        dst: q(16),
        cap: q(24),
    })
}
fn w45_blob_count(n: usize) -> R<usize> {
    if n < 16 || !(n - 16).is_multiple_of(ITEM_BYTES) {
        return Err(INVALID);
    }
    count(((n - 16) / ITEM_BYTES) as u64)
}
fn w45_accumulate(total: usize, n: usize) -> R<usize> {
    total.checked_add(n).filter(|v| *v <= MAX_ITEMS).ok_or(OOM)
}
impl State {
    fn w45_builder(&self, m: &GuestMemory, p: u64) -> R<&Builder> {
        self.owned(m, p)?;
        self.objects.get(&p).and_then(Option::as_ref).ok_or(INVALID)
    }
    fn w45_output(&self, m: &GuestMemory, dst: u64, len: usize) -> R<()> {
        check(m, dst, len, "write")?;
        if self.objects.keys().any(|&p| !disjoint(dst, len, p, 8)) {
            return Err(INVALID);
        }
        Ok(())
    }
    fn w45_batch(&self, m: &mut GuestMemory, a: &Win64Args, rehydrate: bool) -> R<u64> {
        let builder = self.w45_builder(m, a.rcx)?;
        if a.rdx != W45_TAG {
            return Err(W45_UNSUPPORTED);
        }
        // Fixture rehydration contains source addresses in its own records.
        if rehydrate && a.get(4, m).map_err(|_| INVALID)? != 0 {
            return Err(W45_UNSUPPORTED);
        }
        let n = usize::try_from(a.r8).map_err(|_| INVALID)?;
        if !(1..=W45_MAX_BATCH).contains(&n) {
            return Err(INVALID);
        }
        let desc_len = n * 32;
        check(m, a.r9, desc_len, "read")?;
        let mut desc = vec![0; desc_len];
        m.read_bytes(a.r9, &mut desc).map_err(|_| INVALID)?;
        let mut total = 0;
        let mut pending: Vec<(u64, Vec<u8>)> = Vec::with_capacity(n);
        // Snapshot and validate every input and output before any guest write.
        for record in desc.as_chunks::<32>().0 {
            let r = w45_record(record)?;
            let (items, source_len, output_len) = if rehydrate {
                let len = usize::try_from(r.count_or_len).map_err(|_| INVALID)?;
                (w45_blob_count(len)?, len, len)
            } else {
                let count = count(r.count_or_len)?;
                (
                    count,
                    count * ITEM_BYTES,
                    prebuild(count).map_err(|_| INVALID)?.serialized_bytes,
                )
            };
            total = w45_accumulate(total, items)?;
            if r.cap < output_len as u64 {
                return Err(SMALL);
            }
            self.w45_output(m, r.dst, output_len)?;
            if !disjoint(r.dst, output_len, a.r9, desc_len)
                || pending
                    .iter()
                    .any(|(p, b)| !disjoint(r.dst, output_len, *p, b.len()))
            {
                return Err(INVALID);
            }
            let mut bytes = vec![0; source_len];
            if source_len != 0 {
                check(m, r.src, source_len, "read")?;
                m.read_bytes(r.src, &mut bytes).map_err(|_| INVALID)?;
            }
            let tree = if rehydrate {
                Bvh::rehydrate(&bytes).map_err(|_| INVALID)?
            } else {
                builder.build(&parse_items(&bytes)?).map_err(|_| INVALID)?
            };
            let result = tree.serialize();
            if result.len() != output_len {
                return Err(INVALID);
            }
            pending.push((r.dst, result));
        }
        for (dst, bytes) in pending {
            m.write_bytes(dst, &bytes).map_err(|_| INVALID)?;
        }
        Ok(0)
    }
    fn w45_copy(&self, m: &mut GuestMemory, a: &Win64Args) -> R<u64> {
        self.w45_builder(m, a.rcx)?;
        if a.rdx != W45_TAG || a.get(4, m).map_err(|_| INVALID)? != W45_COPY_MODE {
            return Err(W45_UNSUPPORTED);
        }
        check(m, a.r9, 16, "read")?;
        let mut header = [0; 16];
        m.read_bytes(a.r9, &mut header).map_err(|_| INVALID)?;
        if &header[..4] != b"XBVH" {
            return Err(INVALID);
        }
        let n = count(u32::from_le_bytes(header[12..16].try_into().unwrap()) as u64)?;
        let len = prebuild(n).map_err(|_| INVALID)?.serialized_bytes;
        self.w45_output(m, a.r8, len)?;
        // Copy is canonicalized by Wave 40, including format and bounds validation.
        copy_blob(m, a.r9, len as u64, a.r8, len as u64)
    }
    fn w45_prebuild(&self, m: &mut GuestMemory, a: &Win64Args) -> R<u64> {
        self.w45_builder(m, a.rcx)?;
        if a.r8 != W45_TAG {
            return Err(W45_UNSUPPORTED);
        }
        check(m, a.rdx, 8, "read")?;
        let n = m.read_u64(a.rdx).map_err(|_| INVALID)?;
        self.w45_output(m, a.r9, 16)?;
        sizes(m, n, a.r9)
    }
}
fn wave45_register(registry: &mut ImportRegistry, shared: &Arc<Mutex<State>>) {
    for (op, name) in [
        (0, W45_BUILD),
        (1, W45_COPY),
        (2, W45_PREBUILD),
        (3, W45_REHYDRATE),
    ] {
        let shared = Arc::clone(shared);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let s = shared.lock().map_err(|_| FAULT)?;
            let result = match op {
                0 => s.w45_batch(m, a, false),
                1 => s.w45_copy(m, a),
                2 => s.w45_prebuild(m, a),
                _ => s.w45_batch(m, a, true),
            };
            // The decorated rehydrate method has HRESULT return; the other
            // methods are void and must stop rather than silently ignore failure.
            if op == 3 {
                Ok(result.unwrap_or_else(|e| e))
            } else {
                result.map_err(|_| FAULT)
            }
        });
    }
}

pub(super) fn register(registry: &mut ImportRegistry) {
    let shared = Arc::new(Mutex::new(State::default()));
    wave45_register(registry, &shared);
    for (op, name) in [(0, CTOR), (1, DTOR), (2, SET)] {
        let shared = Arc::clone(&shared);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let mut s = shared.lock().map_err(|_| FAULT)?;
            s.owned(m, a.rcx).map_err(|_| FAULT)?;
            match op {
                0 => s.construct(a.rcx, a.rdx, a.r8 & 0xff),
                1 => s.destroy(a.rcx),
                _ => s.wide(a.rcx, a.rdx & 0xff),
            }
            .map_err(|_| FAULT)
        });
    }
    for (op, name) in [
        (0, "Reserve"),
        (1, "Release"),
        (2, "Prebuild"),
        (3, "Build"),
        (4, "ValidateCopy"),
    ] {
        let shared = Arc::clone(&shared);
        registry.register_with_status(FIX, name, ServiceStatus::Partial, move |a, _, m| {
            let mut s = shared.lock().map_err(|_| FAULT)?;
            let r = match op {
                0 => s.reserve(m, a.rcx),
                1 => s.release(m, a.rcx),
                2 => sizes(m, a.rcx, a.rdx),
                3 => s.build(m, a),
                _ => copy_blob(m, a.rcx, a.rdx, a.r8, a.r9),
            };
            Ok(r.unwrap_or_else(|e| e))
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wave45_record_and_blob_bounds() {
        let bytes: Vec<u8> = [1u64, 2, 3, 4]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect();
        assert_eq!(
            w45_record(&bytes),
            Ok(W45Record {
                src: 1,
                count_or_len: 2,
                dst: 3,
                cap: 4
            })
        );
        assert_eq!(w45_record(&bytes[..31]), Err(INVALID));
        assert_eq!(w45_blob_count(16), Ok(0));
        assert_eq!(w45_blob_count(44), Ok(1));
        assert_eq!(w45_blob_count(43), Err(INVALID));
        assert_eq!(
            w45_blob_count(16 + (MAX_ITEMS + 1) * ITEM_BYTES),
            Err(INVALID)
        );
    }
    #[test]
    fn wave45_batch_budget() {
        assert_eq!(w45_accumulate(MAX_ITEMS - 1, 1), Ok(MAX_ITEMS));
        assert_eq!(w45_accumulate(MAX_ITEMS, 1), Err(OOM));
        assert_eq!(w45_accumulate(usize::MAX, 1), Err(OOM));
    }

    #[test]
    fn wave40_lifecycle() {
        let mut s = State::default();
        s.objects.insert(8, None);
        assert_eq!(s.construct(8, 1, 0), Err(INVALID));
        assert_eq!(s.construct(8, 0, 1), Err(INVALID));
        assert_eq!(s.construct(8, 0, 0), Ok(8));
        assert_eq!(s.construct(8, 0, 0), Err(BUSY));
        assert_eq!(s.wide(8, 2), Err(INVALID));
        assert_eq!(s.wide(8, 1), Ok(0));
        assert!(
            s.objects[&8]
                .as_ref()
                .unwrap()
                .build(&[])
                .unwrap()
                .uses_wide_morton()
        );
        assert_eq!(s.destroy(8), Ok(0));
        assert_eq!(s.destroy(8), Err(INVALID));
    }
    #[test]
    fn wave40_records() {
        let mut bytes = [0; 28];
        bytes[..4].copy_from_slice(&7u32.to_le_bytes());
        let items = parse_items(&bytes).unwrap();
        assert_eq!(items[0].id, 7);
        assert!(parse_items(&bytes[..27]).is_err());
        bytes[4..8].copy_from_slice(&f32::NAN.to_bits().to_le_bytes());
        assert!(parse_items(&bytes).is_err());
    }
    #[test]
    fn wave40_ranges() {
        assert_eq!(count(65536), Ok(65536));
        assert_eq!(count(65537), Err(INVALID));
        assert!(disjoint(8, 8, 16, 4));
        assert!(!disjoint(8, 8, 15, 4));
        assert!(!disjoint(u64::MAX, 8, 0, 1));
    }
}
