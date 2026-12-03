// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded immutable HSTRING ownership, from Microsoft's public winstring.h
//! reference. Null is empty; allocated handles own terminated UTF-16 buffers.
use super::ServicesState;
use crate::{
    ImportRegistry,
    cpu::ExitReason,
    imports::ServiceStatus,
    memory::{GuestMemory, PROCESS_HEAP},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
const INVALID: u64 = 0x80070057;
const POINTER: u64 = 0x80004003;
const OOM: u64 = 0x8007000e;
const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xfe);
#[derive(Default)]
struct Strings {
    next: u64,
    entries: BTreeMap<u64, Entry>,
    empty: Option<u64>,
}
struct Entry {
    units: Vec<u16>,
    buffer: u64,
    references: u32,
}
impl Strings {
    fn units(&self, handle: u64) -> Result<&[u16], ExitReason> {
        if handle == 0 {
            return Ok(&[]);
        }
        self.entries
            .get(&handle)
            .map(|entry| entry.units.as_slice())
            .ok_or(LIMIT)
    }
    fn create(
        &mut self,
        memory: &mut GuestMemory,
        units: Vec<u16>,
    ) -> Result<Option<u64>, ExitReason> {
        if units.is_empty() {
            return Ok(Some(0));
        }
        if self.entries.len() >= 4096 || units.len() > 1 << 20 {
            return Ok(None);
        }
        let Some(serial) = self.next.checked_add(1).filter(|value| *value < 1 << 48) else {
            return Ok(None);
        };
        let Ok(buffer) = memory.map_heap_allocation(PROCESS_HEAP, (units.len() + 1) * 2) else {
            return Ok(None);
        };
        let bytes: Vec<_> = units
            .iter()
            .copied()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        if let Err(error) = memory.write_bytes(buffer, &bytes) {
            memory.release_heap_allocation(PROCESS_HEAP, buffer);
            return Err(ExitReason::MemoryFault(error));
        }
        self.next = serial;
        let handle = 0x6100000000000000 | serial;
        self.entries.insert(
            handle,
            Entry {
                units,
                buffer,
                references: 1,
            },
        );
        Ok(Some(handle))
    }
}
pub(super) fn register(registry: &mut ImportRegistry, _state: &Arc<ServicesState>) {
    let strings = Arc::new(Mutex::new(Strings::default()));
    for name in [
        "WindowsCreateString",
        "WindowsDuplicateString",
        "WindowsDeleteString",
        "WindowsGetStringLen",
        "WindowsGetStringRawBuffer",
        "WindowsIsStringEmpty",
        "WindowsCompareStringOrdinal",
        "WindowsConcatString",
        "WindowsTrimStringStart",
        "WindowsTrimStringEnd",
    ] {
        let strings = Arc::clone(&strings);
        registry.register_with_status(
            "combase.dll",
            name,
            ServiceStatus::Partial,
            move |args, _, memory| {
                let mut strings = strings.lock().expect("HSTRING storage");
                match name {
                    "WindowsConcatString" | "WindowsTrimStringStart" | "WindowsTrimStringEnd" => {
                        if args.r8 == 0 {
                            return Ok(INVALID);
                        }
                        memory
                            .write_u64(args.r8, 0)
                            .map_err(ExitReason::MemoryFault)?;
                        let left = strings.units(args.rcx)?;
                        let right = strings.units(args.rdx)?;
                        let units = if name == "WindowsConcatString" {
                            if left.len().saturating_add(right.len()) > 1 << 20 {
                                return Ok(OOM);
                            }
                            [left, right].concat()
                        } else {
                            if right.is_empty() {
                                return Ok(INVALID);
                            }
                            if name == "WindowsTrimStringStart" {
                                let first = left
                                    .iter()
                                    .position(|unit| !right.contains(unit))
                                    .unwrap_or(left.len());
                                left[first..].to_vec()
                            } else {
                                let end = left
                                    .iter()
                                    .rposition(|unit| !right.contains(unit))
                                    .map_or(0, |index| index + 1);
                                left[..end].to_vec()
                            }
                        };
                        let Some(handle) = strings.create(memory, units)? else {
                            return Ok(OOM);
                        };
                        memory
                            .write_u64(args.r8, handle)
                            .map_err(ExitReason::MemoryFault)?;
                        Ok(0)
                    }
                    "WindowsCreateString" => {
                        if args.r8 == 0 {
                            return Ok(INVALID);
                        }
                        memory
                            .write_u64(args.r8, 0)
                            .map_err(ExitReason::MemoryFault)?;
                        let count = args.rdx as u32 as usize;
                        if args.rcx == 0 && count != 0 {
                            return Ok(POINTER);
                        }
                        if count > 1 << 20 {
                            return Ok(OOM);
                        }
                        let mut units = Vec::with_capacity(count);
                        for index in 0..count {
                            let address = args.rcx.checked_add(index as u64 * 2).ok_or(LIMIT)?;
                            units.push(memory.read_u16(address).map_err(ExitReason::MemoryFault)?);
                        }
                        let Some(handle) = strings.create(memory, units)? else {
                            return Ok(OOM);
                        };
                        memory
                            .write_u64(args.r8, handle)
                            .map_err(ExitReason::MemoryFault)?;
                        Ok(0)
                    }
                    "WindowsDuplicateString" => {
                        if args.rdx == 0 {
                            return Ok(INVALID);
                        }
                        memory
                            .write_u64(args.rdx, 0)
                            .map_err(ExitReason::MemoryFault)?;
                        if args.rcx != 0 {
                            let entry = strings.entries.get_mut(&args.rcx).ok_or(LIMIT)?;
                            let Some(count) = entry.references.checked_add(1) else {
                                return Ok(OOM);
                            };
                            entry.references = count;
                        }
                        memory
                            .write_u64(args.rdx, args.rcx)
                            .map_err(ExitReason::MemoryFault)?;
                        Ok(0)
                    }
                    "WindowsDeleteString" => {
                        if args.rcx == 0 {
                            return Ok(0);
                        }
                        let entry = strings.entries.get_mut(&args.rcx).ok_or(LIMIT)?;
                        entry.references -= 1;
                        if entry.references == 0 {
                            let buffer = entry.buffer;
                            strings.entries.remove(&args.rcx);
                            if !memory.release_heap_allocation(PROCESS_HEAP, buffer) {
                                return Err(LIMIT);
                            }
                        }
                        Ok(0)
                    }
                    "WindowsGetStringLen" => Ok(strings.units(args.rcx)?.len() as u64),
                    "WindowsIsStringEmpty" => Ok(u64::from(strings.units(args.rcx)?.is_empty())),
                    "WindowsCompareStringOrdinal" => {
                        if args.r8 == 0 {
                            return Ok(INVALID);
                        }
                        let result: i32 =
                            match strings.units(args.rcx)?.cmp(strings.units(args.rdx)?) {
                                std::cmp::Ordering::Less => -1,
                                std::cmp::Ordering::Equal => 0,
                                std::cmp::Ordering::Greater => 1,
                            };
                        memory
                            .write_u32(args.r8, result as u32)
                            .map_err(ExitReason::MemoryFault)?;
                        Ok(0)
                    }
                    "WindowsGetStringRawBuffer" => {
                        let length = strings.units(args.rcx)?.len() as u32;
                        if args.rdx != 0 {
                            memory
                                .write_u32(args.rdx, length)
                                .map_err(ExitReason::MemoryFault)?;
                        }
                        if args.rcx != 0 {
                            return Ok(strings.entries[&args.rcx].buffer);
                        }
                        if let Some(buffer) = strings.empty {
                            return Ok(buffer);
                        }
                        let buffer = memory
                            .map_heap_allocation(PROCESS_HEAP, 2)
                            .map_err(ExitReason::MemoryFault)?;
                        memory
                            .write_u16(buffer, 0)
                            .map_err(ExitReason::MemoryFault)?;
                        strings.empty = Some(buffer);
                        Ok(buffer)
                    }
                    _ => Err(LIMIT),
                }
            },
        );
        registry.alias(
            "api-ms-win-core-winrt-string-l1-1-0.dll",
            "combase.dll",
            name,
        );
    }
}
