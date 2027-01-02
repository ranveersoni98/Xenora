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
// The two configured heaps share a device address space. Large blocks use
// the process heap's demand-backed allocator and its resident-page budget.
const MAX_LIVE: usize = (DEVICE_END - DEVICE_START) as usize;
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
    noncached: bool,
}

mod acp;
const FAIL: u64 = 0x80004005;
struct Apu {
    configured: Option<(u32, u32)>,
    live: usize,
    next_device: u64,
    blocks: BTreeMap<u64, Block>,
    hals: BTreeMap<u64, acp::Acp>,
    table: Vec<u64>,
    contexts: Option<[u64; 6]>,
}
impl Default for Apu {
    fn default() -> Self {
        Self {
            configured: None,
            live: 0,
            next_device: DEVICE_START,
            blocks: BTreeMap::new(),
            hals: BTreeMap::new(),
            table: vec![],
            contexts: None,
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
    fn plan(&self, size: usize, alignment: u64, noncached: bool) -> R<(u64, u64)> {
        let (cached, uncached) = self.configured.ok_or(INVALID)?;
        if size == 0 || alignment < 4 {
            return Err(INVALID);
        }
        let budget = if noncached { uncached } else { cached };
        let used: usize = self
            .blocks
            .values()
            .filter(|b| b.noncached == noncached)
            .map(|b| b.size)
            .sum();
        if size > (budget as usize).saturating_sub(used) {
            return Err(OOM);
        }
        let start = aligned(self.next_device, alignment)?;
        let next = start.checked_add(size as u64).ok_or(OOM)?;
        if self.blocks.len() >= MAX_BLOCKS
            || next > DEVICE_END
            || self.live.checked_add(size).is_none_or(|v| v > MAX_LIVE)
        {
            return Err(OOM);
        }
        Ok((start, next))
    }
    fn live_block(m: &GuestMemory, base: u64, b: Block) -> bool {
        m.heap_allocation_size(PROCESS_HEAP, base) == Some(b.size)
            && m.validate_access(base, b.size, "read").is_ok()
    }
    fn allocate(
        &mut self,
        m: &mut GuestMemory,
        size: usize,
        alignment: u64,
        noncached: bool,
    ) -> R<(u64, u32)> {
        let (device, next) = self.plan(size, alignment, noncached)?;
        let base = m
            .map_heap_allocation_aligned(PROCESS_HEAP, size, alignment.max(65536))
            .map_err(|_| OOM)?;
        self.blocks.insert(
            base,
            Block {
                size,
                device,
                noncached,
            },
        );
        self.live += size;
        self.next_device = next;
        Ok((base, device as u32))
    }
    fn alloc(&mut self, m: &mut GuestMemory, a: &Win64Args) -> R<u64> {
        if a.rcx == 0
            || m.validate_access(a.rcx, 8, "write").is_err()
            || (a.rdx != 0 && m.validate_access(a.rdx, 4, "write").is_err())
        {
            return Err(INVALID);
        }
        let noncached = a.get(4, m).map_err(|_| INVALID)? as u32 & 2 != 0;
        let size = a.r8 as u32 as usize;
        let alignment = u64::from(a.r9 as u32);
        let (base, device) = self.allocate(m, size, alignment, noncached).inspect_err(|hr| {
            eprintln!(
                "[apu-alloc] rejected size={size:#x} alignment={alignment:#x} noncached={noncached} heaps={:x?} live={:#x} blocks={} next={:#x} hr={hr:#x}",
                self.configured, self.live, self.blocks.len(), self.next_device
            );
        })?;
        if size > 32 << 20 {
            eprintln!("[apu-alloc] mapped size={size:#x} base={base:#x} device={device:#x} noncached={noncached}");
        }
        m.write_u64(a.rcx, base).map_err(|_| INVALID)?;
        if a.rdx != 0 {
            m.write_u32(a.rdx, device).map_err(|_| INVALID)?;
        }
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

    fn shape_alloc(&mut self, m: &mut GuestMemory, p: u64) -> R<u64> {
        if self.contexts.is_some() {
            return Err(FAIL);
        }
        if p == 0
            || m.validate_access(p, 96, "read").is_err()
            || m.validate_access(p, 96, "write").is_err()
        {
            return Err(INVALID);
        }
        let mut arrays = [0; 6];
        let mut output = [0; 72];
        let saved = self.next_device;
        for (i, stride) in [32, 256, 256, 16, 64, 256].into_iter().enumerate() {
            let count = m.read_u32(p + i as u64 * 4).map_err(|_| INVALID)? as usize;
            if count == 0 {
                continue;
            }
            let Ok((base, device)) = self.allocate(m, count * stride, 256, false) else {
                for ptr in arrays {
                    self.free(m, ptr)?;
                }
                self.next_device = saved;
                return Err(OOM);
            };
            arrays[i] = base;
            output[i * 8..i * 8 + 8].copy_from_slice(&base.to_le_bytes());
            output[48 + i * 4..52 + i * 4].copy_from_slice(&device.to_le_bytes());
        }
        m.write_bytes(p + 24, &output).map_err(|_| INVALID)?;
        self.contexts = Some(arrays);
        Ok(0)
    }
    fn heap_state(&self, m: &mut GuestMemory, out: u64, flags: u32) -> R<u64> {
        let (c, n) = self.configured.ok_or(0x8aca0002u64)?;
        let size = match flags {
            1 => c,
            2 => n,
            _ => return Err(INVALID),
        };
        let mut count = 0u32;
        let mut used = 0u32;
        for b in self.blocks.values().filter(|b| b.noncached == (flags == 2)) {
            count += 1;
            used += b.size as u32;
        }
        let free = size.saturating_sub(used);
        let bytes: Vec<_> = [free, used, 0, free, count]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        m.write_bytes(out, &bytes).map_err(|_| INVALID)?;
        Ok(0)
    }
    fn invoke(&mut self, name: &str, a: &Win64Args, m: &mut GuestMemory) -> R<u64> {
        match name {
            "ApuCreateHeap" => self.configure(a.rcx, a.rdx),
            "ApuAlloc" => self.alloc(m, a),
            "ApuFree" => {
                if a.rcx != 0 && self.contexts.is_some_and(|v| v.contains(&a.rcx)) {
                    return Err(INVALID);
                }
                self.free(m, a.rcx)
            }
            "AcpHalCreate" => self.create(m, a.rcx),
            "ApuHeapGetState" => self.heap_state(m, a.rcx, a.rdx as u32),
            "AcpHalAllocateShapeContexts" => self.shape_alloc(m, a.rcx),
            "AcpHalReleaseShapeContexts" => {
                for ptr in self.contexts.take().ok_or(FAIL)? {
                    self.free(m, ptr)?;
                }
                Ok(0)
            }
            "ApuMapVirtualAddress" => Ok(self.to_device(m, a.rcx)),
            "ApuMapApuAddress" => Ok(self.to_virtual(m, a.rcx)),
            "ApuIsVirtualAddressValid" => Ok(u64::from(self.valid(m, a.rcx, a.rdx))),
            _ => Err(UNSUPPORTED),
        }
    }
}

pub(super) fn register(registry: &mut ImportRegistry) {
    let state = Arc::new(Mutex::new(Apu::default()));
    acp::register(registry, &state);
    for name in [
        "ApuCreateHeap",
        "ApuAlloc",
        "ApuFree",
        "ApuMapVirtualAddress",
        "ApuMapApuAddress",
        "ApuIsVirtualAddressValid",
        "AcpHalCreate",
        "AcpHalAllocateShapeContexts",
        "AcpHalReleaseShapeContexts",
        "ApuHeapGetState",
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
    fn large_audio_pool_respects_configured_heap_and_maps_both_ends() {
        let mut a = Apu::default();
        let mut memory = GuestMemory::new();
        a.configure(0xff00000, 0x226e00).unwrap();
        a.allocate(&mut memory, 0x222e00, 0x800, true).unwrap();
        let size = 0xfba26c0;
        let (base, device) = a.allocate(&mut memory, size, 0x800, false).unwrap();
        assert_eq!(base % 0x800, 0);
        assert_eq!(memory.read_u64(base).unwrap(), 0);
        let last = base + size as u64 - 8;
        memory.write_u64(last, 42).unwrap();
        assert_eq!(memory.read_u64(last).unwrap(), 42);
        assert_eq!(a.to_device(&memory, last), u64::from(device) + size as u64 - 8);
        assert_eq!(a.plan(0xff00000 - size + 1, 0x800, false), Err(OOM));
        a.free(&mut memory, base).unwrap();
        assert_eq!(a.to_device(&memory, last), 0);
    }

    #[test]
    fn wave39_configuration() {
        let mut a = Apu::default();
        assert_eq!(a.plan(8, 4, false), Err(INVALID));
        assert_eq!(a.configure(0, 0), Err(INVALID));
        assert_eq!(a.configure(1024, 256), Ok(0));
        assert_eq!(a.configure(1024, 256), Ok(0));
        assert_eq!(a.configure(2048, 256), Err(BUSY));
        assert_eq!(a.plan(1025, 4, false), Err(OOM));
        assert_eq!(a.plan(4, 3, false), Err(INVALID));
        assert_eq!(a.plan(4, 6, false), Err(INVALID));
    }
    #[test]
    fn wave39_address_bounds() {
        let mut a = Apu::default();
        a.configure(4096, 0).unwrap();
        let (start, end) = a.plan(128, 64, false).unwrap();
        assert_eq!(start % 64, 0);
        a.blocks.insert(
            0x2000,
            Block {
                size: 128,
                device: start,
                noncached: false,
            },
        );
        a.live = 128;
        a.next_device = end;
        assert_eq!(a.locate(0x207f).unwrap().2, 127);
        assert!(a.locate(0x2080).is_none());
        assert!(a.locate(0x1fff).is_none());
        assert!(a.plan(128, 64, false).unwrap().0 >= end);
        assert_eq!(aligned(u64::MAX, 4), Err(INVALID));
    }
    #[test]
    fn wave39_limits() {
        let mut a = Apu::default();
        a.configure(u32::MAX as u64, 0).unwrap();
        assert_eq!(a.plan(MAX_LIVE + 1, 4, false), Err(OOM));
        a.next_device = DEVICE_END - 4;
        assert_eq!(a.plan(8, 4, false), Err(OOM));
        a.next_device = DEVICE_START;
        for i in 0..MAX_BLOCKS as u64 {
            a.blocks.insert(
                i * 64,
                Block {
                    size: 8,
                    device: DEVICE_START + i * 64,
                    noncached: false,
                },
            );
        }
        assert_eq!(a.plan(8, 4, false), Err(OOM));
    }
}
