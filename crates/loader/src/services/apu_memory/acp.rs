// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest ACP vtable. SHAPE commands are acknowledged without executing graphs.
use super::*;
use std::{collections::VecDeque, time::Instant};

pub(super) struct Acp {
    start: Instant,
    capacity: Option<usize>,
    mask: u32,
    dropped: u32,
    queue: VecDeque<[u8; 28]>,
}
impl Acp {
    fn post(&mut self, kind: u32, value: u32, id: u64) {
        if self.mask & kind == 0 {
            return;
        }
        if self.queue.len() >= self.capacity.unwrap_or(0) {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        let time = self.start.elapsed().as_micros();
        let mut record = [0; 28];
        for (offset, word) in [
            (0, kind),
            (4, std::mem::take(&mut self.dropped)),
            (8, time as u32),
            (12, value),
        ] {
            record[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
        }
        if kind == 16 {
            record[16..24].copy_from_slice(&id.to_le_bytes());
            record[24..].copy_from_slice(&((time * 375 / 1_000_000) as u32).to_le_bytes());
        }
        self.queue.push_back(record);
    }
}
impl Apu {
    pub(super) fn create(&mut self, m: &mut GuestMemory, out: u64) -> R<u64> {
        if out == 0 || m.validate_access(out, 8, "write").is_err() {
            return Err(INVALID);
        }
        if self.hals.len() >= 8 {
            return Err(OOM);
        }
        let h = m
            .map_heap_allocation(PROCESS_HEAP, 8 + 8 * self.table.len())
            .map_err(|_| OOM)?;
        m.write_u64(h, h + 8).map_err(|_| INVALID)?;
        for (i, &entry) in self.table.iter().enumerate() {
            m.write_u64(h + 8 + i as u64 * 8, entry)
                .map_err(|_| INVALID)?;
        }
        m.write_u64(out, h).map_err(|_| INVALID)?;
        self.hals.insert(
            h,
            Acp {
                start: Instant::now(),
                capacity: None,
                mask: 0,
                dropped: 0,
                queue: VecDeque::new(),
            },
        );
        Ok(0)
    }
    fn method(&mut self, slot: usize, a: &Win64Args, m: &mut GuestMemory) -> R<u64> {
        let acp = self.hals.get_mut(&a.rcx).ok_or(INVALID)?;
        let arg = a.rdx as u32;
        match slot {
            0 => {
                if arg == 0 {
                    return Err(INVALID);
                }
                acp.capacity = Some((a.r8 as u32 as usize).min(65536));
            }
            1 => {
                if acp.capacity.is_none() {
                    return Err(FAIL);
                }
                acp.post(128, 0, 0);
                acp.capacity = None;
            }
            2 => {
                let data = a.get(4, m).map_err(|_| INVALID)?;
                let addr = a.get(5, m).map_err(|_| INVALID)? as u32 as u64;
                if matches!(arg, 1..=3) {
                    let value = if data == 0 {
                        0
                    } else {
                        m.read_u32(
                            data.checked_add(if arg == 1 { 4 } else { 0 })
                                .ok_or(INVALID)?,
                        )
                        .map_err(|_| INVALID)?
                    };
                    match arg {
                        1 => acp.post(2, value, 0),
                        2 => acp.mask |= value,
                        _ => acp.mask &= !value,
                    }
                }
                if a.r8 != 0 {
                    acp.post(16, arg, a.r8);
                }
                if addr != 0 && addr.is_multiple_of(4) {
                    let ptr = self.to_virtual(m, addr);
                    if ptr != 0
                        && ptr.is_multiple_of(4)
                        && self
                            .locate(ptr)
                            .is_some_and(|(_, b, off)| off + 4 <= b.size as u64)
                    {
                        // GuestMemory is exclusively borrowed during dispatch.
                        std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
                        m.write_u32(ptr, 1).map_err(|_| INVALID)?;
                    }
                }
            }
            3 => {
                let Some(record) = acp.queue.front() else {
                    return Ok(0);
                };
                if m.write_bytes(a.rdx, record).is_err() {
                    return Ok(0);
                }
                acp.queue.pop_front();
                return Ok(1);
            }
            4 => return Ok(acp.queue.len() as u64),
            5 => {
                self.hals.remove(&a.rcx);
                m.release_heap_allocation(PROCESS_HEAP, a.rcx);
            }
            _ => return Err(UNSUPPORTED),
        }
        Ok(0)
    }
}
pub(super) fn register(registry: &mut ImportRegistry, state: &Arc<Mutex<Apu>>) {
    let module = "xenora_acp.dll";
    for (slot, name) in [
        "Connect",
        "Disconnect",
        "Submit",
        "PopMessage",
        "MessageCount",
        "Release",
        "Beyond0",
        "Beyond1",
        "Beyond2",
        "Beyond3",
        "Beyond4",
        "Beyond5",
        "Beyond6",
        "Beyond7",
    ]
    .iter()
    .enumerate()
    {
        let shared = Arc::clone(state);
        registry.register_with_status(module, name, ServiceStatus::Partial, move |a, _, m| {
            let mut apu = shared
                .lock()
                .map_err(|_| ExitReason::IllegalInstruction(0xfe))?;
            Ok(apu.method(slot, a, m).unwrap_or_else(|e| e))
        });
        let index = registry.service_index(module, name).expect("ACP method");
        state
            .lock()
            .expect("ACP")
            .table
            .push(registry.dynamic_trampolines().expose(index));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::PROCESS_HEAP;

    fn args(rcx: u64, rdx: u64, r8: u64) -> Win64Args {
        Win64Args {
            rcx,
            rdx,
            r8,
            r9: 0,
            rsp: 0,
        }
    }

    #[test]
    fn slots_past_the_known_table_are_e_notimpl() {
        let mut m = GuestMemory::new();
        let out = m.map_heap_allocation(PROCESS_HEAP, 8).unwrap();
        let mut apu = Apu::default();
        apu.create(&mut m, out).unwrap();
        let h = m.read_u64(out).unwrap();
        // Known slots still answer: MessageCount is empty before Connect.
        assert_eq!(apu.method(4, &args(h, 0, 0), &mut m), Ok(0));
        assert_eq!(apu.method(0, &args(h, 1, 16), &mut m), Ok(0));
        assert_eq!(apu.method(1, &args(h, 0, 0), &mut m), Ok(0));
        // Every spare slot in the published table, and any slot a newer
        // title might probe past it, is an honest E_NOTIMPL.
        for slot in 6..=13 {
            assert_eq!(
                apu.method(slot, &args(h, 0, 0), &mut m),
                Err(UNSUPPORTED),
                "slot {slot}"
            );
        }
        for slot in [14usize, 100] {
            assert_eq!(
                apu.method(slot, &args(h, 0, 0), &mut m),
                Err(UNSUPPORTED),
                "slot {slot}"
            );
        }
        assert_eq!(apu.method(5, &args(h, 0, 0), &mut m), Ok(0));
        // After Release the object is gone.
        assert_eq!(apu.method(4, &args(h, 0, 0), &mut m), Err(INVALID));
    }
}
