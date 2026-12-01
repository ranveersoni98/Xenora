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
    if bytes.len() % ITEM_BYTES != 0 || bytes.len() / ITEM_BYTES > MAX_ITEMS {
        return Err(INVALID);
    }
    bytes
        .chunks_exact(ITEM_BYTES)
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
pub(super) fn register(registry: &mut ImportRegistry) {
    let shared = Arc::new(Mutex::new(State::default()));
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
