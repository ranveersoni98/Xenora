// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental AcpHal memory subset, not a hardware audio processor.
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const DLL: &str = "AcpHal.dll";
const INVALID: u64 = 0x80070057;
const OOM: u64 = 0x8007000e;
const BUSY: u64 = 0x800700aa;
const UNSUPPORTED: u64 = 0x80004001;
const MAX_LIVE: usize = 32 * 1024 * 1024;
const MAX_BLOCKS: usize = 256;
const MAX_ALIGNMENT: u64 = 65536;
const DEVICE_START: u64 = 0x1000_0000;
const DEVICE_END: u64 = 0xffff_0000;
type R<T> = Result<T, u64>;

fn aligned(value: u64, alignment: u64) -> R<u64> {
    if alignment == 0 || !alignment.is_power_of_two() || alignment > MAX_ALIGNMENT {
        return Err(INVALID);
    }
    value
        .checked_add(alignment - 1)
        .map(|v| v & !(alignment - 1))
        .ok_or(INVALID)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Block {
    size: usize,
    device: u64,
}
struct Apu {
    configured: Option<(u32, u32)>,
    live: usize,
    next_device: u64,
    blocks: BTreeMap<u64, Block>,
}
impl Default for Apu {
    fn default() -> Self {
        Self {
            configured: None,
            live: 0,
            next_device: DEVICE_START,
            blocks: BTreeMap::new(),
        }
    }
}
impl Apu {
    fn configure(&mut self, cached: u64, noncached: u64) -> R<u64> {
        let cached = u32::try_from(cached).map_err(|_| INVALID)?;
        let noncached = u32::try_from(noncached).map_err(|_| INVALID)?;
        if cached == 0 && noncached == 0 {
            return Err(INVALID);
        }
        if let Some(old) = self.configured {
            return if old == (cached, noncached) {
                Ok(0)
            } else {
                Err(BUSY)
            };
        }
        // Logical limits only; actual memory is committed per allocation.
        self.configured = Some((cached, noncached));
        Ok(0)
    }
    fn plan(&self, size: usize, alignment: u64) -> R<(u64, u64)> {
        let (cached, _) = self.configured.ok_or(INVALID)?;
        if size == 0 || alignment < 4 {
            return Err(INVALID);
        }
        let start = aligned(self.next_device, alignment)?;
        let next = start.checked_add(size as u64).ok_or(OOM)?;
        if self.blocks.len() >= MAX_BLOCKS
            || next > DEVICE_END
            || self
                .live
                .checked_add(size)
                .is_none_or(|v| v > MAX_LIVE.min(cached as usize))
        {
            return Err(OOM);
        }
        Ok((start, next))
    }
    fn live_block(m: &GuestMemory, base: u64, b: Block) -> bool {
        m.heap_allocation_size(PROCESS_HEAP, base) == Some(b.size)
            && m.validate_access(base, b.size, "read").is_ok()
    }
    fn alloc(
        &mut self,
        m: &mut GuestMemory,
        out: u64,
        physical_out: u64,
        size: u64,
        alignment: u64,
    ) -> R<u64> {
        // The public DirectXTK12 caller passes a null physical output.
        // Do not guess the width or ABI of that optional output.
        if physical_out != 0 {
            return Err(UNSUPPORTED);
        }
        if out == 0 || out.checked_add(8).is_none() || m.validate_access(out, 8, "write").is_err() {
            return Err(INVALID);
        }
        let size = u32::try_from(size).map_err(|_| INVALID)? as usize;
        let (device, next) = self.plan(size, alignment)?;
        let base = m
            .map_heap_allocation_aligned(PROCESS_HEAP, size, alignment.max(65536))
            .map_err(|_| OOM)?;
        if self.blocks.contains_key(&base) || m.write_u64(out, base).is_err() {
            m.release_heap_allocation(PROCESS_HEAP, base);
            return Err(INVALID);
        }
        self.blocks.insert(base, Block { size, device });
        self.live += size;
        self.next_device = next;
        Ok(0)
    }
    fn free(&mut self, m: &mut GuestMemory, ptr: u64) -> R<u64> {
        if ptr == 0 {
            return Ok(0);
        }
        let b = *self.blocks.get(&ptr).ok_or(INVALID)?;
        if !Self::live_block(m, ptr, b) || !m.release_heap_allocation(PROCESS_HEAP, ptr) {
            return Err(INVALID);
        }
        self.blocks.remove(&ptr);
        self.live -= b.size;
        Ok(0)
    }
    fn locate(&self, ptr: u64) -> Option<(u64, Block, u64)> {
        let (&base, &block) = self.blocks.range(..=ptr).next_back()?;
        let offset = ptr.checked_sub(base)?;
        (offset < block.size as u64).then_some((base, block, offset))
    }
    fn to_device(&self, m: &GuestMemory, ptr: u64) -> u64 {
        self.locate(ptr)
            .filter(|(base, b, _)| Self::live_block(m, *base, *b))
            .map_or(0, |(_, b, off)| b.device + off)
    }
    fn to_virtual(&self, m: &GuestMemory, addr: u64) -> u64 {
        self.blocks
            .iter()
            .find_map(|(&base, &b)| {
                let off = addr.checked_sub(b.device)?;
                if off >= b.size as u64 || !Self::live_block(m, base, b) {
                    return None;
                }
                base.checked_add(off)
            })
            .unwrap_or(0)
    }
    fn valid(&self, m: &GuestMemory, ptr: u64, alignment: u64) -> bool {
        aligned(ptr, alignment) == Ok(ptr) && self.to_device(m, ptr) != 0
    }
    fn invoke(&mut self, name: &str, a: &Win64Args, m: &mut GuestMemory) -> R<u64> {
        match name {
            "ApuCreateHeap" => self.configure(a.rcx, a.rdx),
            "ApuAlloc" => self.alloc(m, a.rcx, a.rdx, a.r8, a.r9),
            "ApuFree" => self.free(m, a.rcx),
            "ApuMapVirtualAddress" => Ok(self.to_device(m, a.rcx)),
            "ApuMapApuAddress" => Ok(self.to_virtual(m, a.rcx)),
            "ApuIsVirtualAddressValid" => Ok(u64::from(self.valid(m, a.rcx, a.rdx))),
            _ => Err(UNSUPPORTED),
        }
    }
}

pub(super) fn register(registry: &mut ImportRegistry) {
    let state = Arc::new(Mutex::new(Apu::default()));
    for name in [
        "ApuCreateHeap",
        "ApuAlloc",
        "ApuFree",
        "ApuMapVirtualAddress",
        "ApuMapApuAddress",
        "ApuIsVirtualAddressValid",
    ] {
        let shared = Arc::clone(&state);
        registry.register_with_status(DLL, name, ServiceStatus::Partial, move |a, _, m| {
            let mut apu = shared
                .lock()
                .map_err(|_| ExitReason::IllegalInstruction(0xfe))?;
            match apu.invoke(name, a, m) {
                Ok(v) => Ok(v),
                // Void free cannot communicate an HRESULT to a guest caller.
                Err(_) if name == "ApuFree" => Err(ExitReason::IllegalInstruction(0xfe)),
                Err(e) => Ok(e),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wave39_configuration() {
        let mut a = Apu::default();
        assert_eq!(a.plan(8, 4), Err(INVALID));
        assert_eq!(a.configure(0, 0), Err(INVALID));
        assert_eq!(a.configure(1024, 256), Ok(0));
        assert_eq!(a.configure(1024, 256), Ok(0));
        assert_eq!(a.configure(2048, 256), Err(BUSY));
        assert_eq!(a.plan(1025, 4), Err(OOM));
        assert_eq!(a.plan(4, 3), Err(INVALID));
        assert_eq!(a.plan(4, 6), Err(INVALID));
    }
    #[test]
    fn wave39_address_bounds() {
        let mut a = Apu::default();
        a.configure(4096, 0).unwrap();
        let (start, end) = a.plan(128, 64).unwrap();
        assert_eq!(start % 64, 0);
        a.blocks.insert(
            0x2000,
            Block {
                size: 128,
                device: start,
            },
        );
        a.live = 128;
        a.next_device = end;
        assert_eq!(a.locate(0x207f).unwrap().2, 127);
        assert!(a.locate(0x2080).is_none());
        assert!(a.locate(0x1fff).is_none());
        assert!(a.plan(128, 64).unwrap().0 >= end);
        assert_eq!(aligned(u64::MAX, 4), Err(INVALID));
    }
    #[test]
    fn wave39_limits() {
        let mut a = Apu::default();
        a.configure(u32::MAX as u64, 0).unwrap();
        assert_eq!(a.plan(MAX_LIVE + 1, 4), Err(OOM));
        a.next_device = DEVICE_END - 4;
        assert_eq!(a.plan(8, 4), Err(OOM));
        a.next_device = DEVICE_START;
        for i in 0..MAX_BLOCKS as u64 {
            a.blocks.insert(
                i * 64,
                Block {
                    size: 8,
                    device: DEVICE_START + i * 64,
                },
            );
        }
        assert_eq!(a.plan(8, 4), Err(OOM));
    }
}
