// SPDX-License-Identifier: GPL-3.0-or-later
//! Fixture ABI and opaque device-backed builders with guest prebuild queries.
mod guest_prebuild;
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

use super::{
    ServicesState,
    d3d12_device::{self, Kind, Objects},
};

// Opaque sidecar only: never write a guessed private C++ object layout.
struct ClxixDeviceBuilder {
    device: u64,
    builder: Builder,
}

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
    clxix_devices: BTreeMap<u64, ClxixDeviceBuilder>,
}
impl State {
    fn clxix_construct(
        &mut self,
        m: &GuestMemory,
        devices: &Mutex<Objects>,
        p: u64,
        device: u64,
        flag: u64,
    ) -> Result<u64, ExitReason> {
        if flag != 0
            || p & 7 != 0
            || device == 0
            || p == device
            || self.objects.contains_key(&p)
            || self.clxix_devices.contains_key(&p)
            || self.objects.len() + self.clxix_devices.len() >= MAX_OBJECTS
        {
            return Err(FAULT);
        }
        check(m, p, 8, "write").map_err(|_| FAULT)?;
        let mut d = devices.lock().map_err(|_| FAULT)?;
        // Reject aliases into any live COM object's known guest allocation.
        for &base in d.0.keys() {
            let size = m.heap_allocation_size(PROCESS_HEAP, base).ok_or(FAULT)?;
            if !disjoint(p, 8, base, size) {
                return Err(FAULT);
            }
        }
        let obj =
            d.0.get_mut(&device)
                .filter(|o| o.kind == Kind::Device)
                .ok_or(FAULT)?;
        obj.references = obj.references.checked_add(1).ok_or(FAULT)?;
        self.clxix_devices.insert(
            p,
            ClxixDeviceBuilder {
                device,
                builder: Builder::new(),
            },
        );
        eprintln!(
            "[CLXIX] BVH opaque constructor this={p:#x} device={device:#x} flag={flag} refs={}",
            obj.references
        );
        Ok(p)
    }

    fn clxix_destroy(
        &mut self,
        m: &mut GuestMemory,
        devices: &Mutex<Objects>,
        state: &ServicesState,
        p: u64,
    ) -> Result<u64, ExitReason> {
        check(m, p, 8, "write").map_err(|_| FAULT)?;
        let device = self.clxix_devices.get(&p).ok_or(FAULT)?.device;
        // Do not release caller-owned C++ storage. Only drop our device reference.
        d3d12_device::release(devices, state, m, device)?;
        self.clxix_devices.remove(&p);
        eprintln!("[CLXIX] BVH opaque destructor this={p:#x} device={device:#x}");
        Ok(0)
    }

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
        self.w45_output(m, out, 8)?;
        if self.objects.len() + self.clxix_devices.len() >= MAX_OBJECTS {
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
        self.w45_output(m, a.r9, size)?;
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
fn sizes(state: &State, m: &mut GuestMemory, n: u64, out: u64) -> R<u64> {
    let p = prebuild(count(n)?).map_err(|_| INVALID)?;
    state.w45_output(m, out, 16)?;
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&(p.nodes as u64).to_le_bytes());
    bytes[8..].copy_from_slice(&(p.serialized_bytes as u64).to_le_bytes());
    m.write_bytes(out, &bytes).map_err(|_| INVALID)?;
    Ok(0)
}
fn copy_blob(state: &State, m: &mut GuestMemory, src: u64, len: u64, dst: u64, cap: u64) -> R<u64> {
    let len = usize::try_from(len).map_err(|_| INVALID)?;
    if !(16..=16 + MAX_ITEMS * ITEM_BYTES).contains(&len) {
        return Err(INVALID);
    }
    if cap < len as u64 {
        return Err(SMALL);
    }
    check(m, src, len, "read")?;
    state.w45_output(m, dst, len)?;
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
        if self
            .objects
            .keys()
            .chain(self.clxix_devices.keys())
            .any(|&p| !disjoint(dst, len, p, 8))
        {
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
        // Copy is canonicalized by Wave 40, including format and bounds validation.
        copy_blob(self, m, a.r9, len as u64, a.r8, len as u64)
    }
    fn w45_prebuild(&self, m: &mut GuestMemory, a: &Win64Args) -> R<u64> {
        self.w45_builder(m, a.rcx)?;
        if a.r8 != W45_TAG {
            return Err(W45_UNSUPPORTED);
        }
        check(m, a.rdx, 8, "read")?;
        let n = m.read_u64(a.rdx).map_err(|_| INVALID)?;
        sizes(self, m, n, a.r9)
    }
}
fn wave45_register(
    registry: &mut ImportRegistry,
    shared: &Arc<Mutex<State>>,
    context: Option<&(Arc<ServicesState>, Arc<Mutex<Objects>>)>,
) {
    for (op, name) in [
        (0, W45_BUILD),
        (1, W45_COPY),
        (2, W45_PREBUILD),
        (3, W45_REHYDRATE),
    ] {
        let shared = Arc::clone(shared);
        let context = context.cloned();
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let s = shared.lock().map_err(|_| FAULT)?;
            let result = match op {
                0 if s.clxix_devices.contains_key(&a.rcx) => {
                    check(m, a.rcx, 8, "write").map_err(|_| FAULT)?;
                    let (state, devices) = context.as_ref().ok_or(FAULT)?;
                    let live = devices.lock().map_err(|_| FAULT)?;
                    let device = live
                        .0
                        .get(&s.clxix_devices[&a.rcx].device)
                        .filter(|o| o.kind == Kind::Device)
                        .ok_or(FAULT)?;
                    let list = live
                        .0
                        .get(&a.rdx)
                        .filter(|o| o.kind == Kind::List)
                        .ok_or(FAULT)?;
                    // The decorated method takes UINT; only R8D carries the count.
                    let count = u64::from(a.r8 as u32);
                    state
                        .graphics
                        .lock()
                        .map_err(|_| FAULT)?
                        .record_ray_builds(device.handle, list.handle, m, count, a.r9)
                        .map_err(|err| {
                            eprintln!("BVH batch rejected: {err:?}");
                            FAULT
                        })?;
                    Ok(0)
                }
                0 => s.w45_batch(m, a, false),
                1 => s.w45_copy(m, a),
                2 if s.clxix_devices.contains_key(&a.rcx) => {
                    s.guest_prebuild(m, a, &context.as_ref().ok_or(FAULT)?.1)
                }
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

#[allow(dead_code)]
pub(super) fn register(registry: &mut ImportRegistry) {
    register_inner(registry, None);
}

pub(super) fn register_with_device_context(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    devices: &Arc<Mutex<Objects>>,
) {
    register_inner(registry, Some((Arc::clone(state), Arc::clone(devices))));
}

fn register_inner(
    registry: &mut ImportRegistry,
    context: Option<(Arc<ServicesState>, Arc<Mutex<Objects>>)>,
) {
    let shared = Arc::new(Mutex::new(State::default()));
    wave45_register(registry, &shared, context.as_ref());
    for (op, name) in [(0, CTOR), (1, DTOR), (2, SET)] {
        let shared = Arc::clone(&shared);
        let context = context.clone();
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let mut s = shared.lock().map_err(|_| FAULT)?;
            if std::env::var_os("XENORA_CLXIX_BVH_LIFECYCLE").is_some_and(|v| v == "1") {
                if let Some((state, devices)) = &context {
                    if op == 0 && a.rdx != 0 {
                        return s.clxix_construct(m, devices, a.rcx, a.rdx, a.r8 & 0xff);
                    }
                    if s.clxix_devices.contains_key(&a.rcx) {
                        if op == 1 {
                            return s.clxix_destroy(m, devices, state, a.rcx);
                        }
                        if op == 2 {
                            check(m, a.rcx, 8, "write").map_err(|_| FAULT)?;
                            let flag = a.rdx & 0xff;
                            if flag > 1 {
                                return Err(FAULT);
                            }
                            s.clxix_devices
                                .get_mut(&a.rcx)
                                .ok_or(FAULT)?
                                .builder
                                .set_64_bit_morton_codes(flag != 0);
                            eprintln!(
                                "[CLXIX] BVH Set64BitMortonCodes this={:#x} wide={flag}",
                                a.rcx
                            );
                            return Ok(0);
                        }
                        return Err(FAULT);
                    }
                }
            }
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
                2 => sizes(&s, m, a.rcx, a.rdx),
                3 => s.build(m, a),
                _ => copy_blob(&s, m, a.rcx, a.rdx, a.r8, a.r9),
            };
            Ok(r.unwrap_or_else(|e| e))
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phoenix_clxix_device_builder_lifecycle() {
        use crate::memory::MemoryPermissions;
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let mut registry = ImportRegistry::new();
        let devices = d3d12_device::register_objects(&mut registry, &state);
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        assert_eq!(
            d3d12_device::create_xbox_device_object(
                &state,
                &devices,
                &mut m,
                &d3d12_device::DEVICE,
                0x10000
            )
            .unwrap(),
            0
        );
        let dev = m.read_u64(0x10000).unwrap();
        let p = 0x10100;
        m.write_u64(p, 0x12345678).unwrap();
        let mut s = State::default();
        assert!(s.clxix_construct(&m, &devices, p, 0xdead, 0).is_err());
        assert!(s.clxix_construct(&m, &devices, p, dev, 1).is_err());
        assert!(s.clxix_construct(&m, &devices, dev, dev, 0).is_err());
        assert_eq!(s.clxix_construct(&m, &devices, p, dev, 0).unwrap(), p);
        assert_eq!(devices.lock().unwrap().0[&dev].references, 2);
        assert!(s.clxix_construct(&m, &devices, p, dev, 0).is_err());
        assert!(s.owned(&m, p).is_err()); // Never admit native state as a CPU fixture.
        assert_eq!(s.reserve(&mut m, p), Err(INVALID));
        assert_eq!(sizes(&s, &mut m, 1, p - 15), Err(INVALID));
        assert_eq!(s.w45_output(&m, p + 7, 16), Err(INVALID));
        assert_eq!(s.w45_output(&m, p + 8, 16), Ok(()));
        let mut query = Win64Args {
            rcx: p,
            rdx: 0x10200,
            r8: W45_TAG,
            r9: 0x10300,
            rsp: 0,
        };
        m.write_bytes(query.r9, &[0xab; 24]).unwrap();
        assert!(s.guest_prebuild(&mut m, &query, &devices).is_err());
        assert_eq!(m.read_u64(query.r9).unwrap(), 0xabababababababab);
        query.r8 = 0;
        query.r9 = p;
        assert_eq!(s.guest_prebuild(&mut m, &query, &devices), Err(INVALID));
        assert_eq!(s.clxix_destroy(&mut m, &devices, &state, p).unwrap(), 0);
        assert_eq!(devices.lock().unwrap().0[&dev].references, 1);
        assert_eq!(m.read_u64(p).unwrap(), 0x12345678);
        assert!(s.clxix_destroy(&mut m, &devices, &state, p).is_err());
        assert_eq!(
            d3d12_device::release(&devices, &state, &mut m, dev).unwrap(),
            0
        );
    }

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
