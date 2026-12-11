// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded Microsoft x64 classic-locale MSVCP140 ctype services.
//!
//! The public Microsoft STL `stl/src/_tolower.cpp` at commit
//! `0cabaf3c7e0a73fe3040aabce40cd8833e80392b` defines `_Getctype`, `_Tolower`
//! and `_Toupper`. `_Getctype` answers a 32-byte `_Ctypevec` record in
//! guest memory through the hidden result pointer: the ANSI codepage
//! selector, a caller-owned 256-entry narrow classification table copied
//! through the CRT allocation, the deletion flag and the locale name. The
//! classic C locale has no locale name, so the bounded table classifies
//! ASCII exactly as the public bit values document and carries zeroes above
//! 0x7F. Case conversion over a classic vector or the default locale is the
//! documented pure ASCII mapping across the signed int argument. A vector
//! naming a non-classic locale and storage exhaustion are explicit
//! boundaries, never silent misbehavior.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use std::sync::Mutex;

const LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);
const TABLE_ENTRIES: usize = 256;
const TABLE_BYTES: usize = TABLE_ENTRIES * 2;

// Public bit values shared with the CRT ctype classification.
const UPPER: u16 = 0x1;
const LOWER: u16 = 0x2;
const DIGIT: u16 = 0x4;
const SPACE: u16 = 0x8;
const PUNCT: u16 = 0x10;
const CONTROL: u16 = 0x20;
const BLANK: u16 = 0x40;
const HEX: u16 = 0x80;

/// The classic C locale narrow classification table: ASCII entries only.
fn classic_entry(c: u8) -> u16 {
    match c {
        0..=8 | 14..=31 | 127 => CONTROL,
        9..=13 => CONTROL | SPACE,
        b' ' => SPACE | BLANK,
        b'0'..=b'9' => DIGIT | HEX,
        b'A'..=b'F' => UPPER | HEX,
        b'G'..=b'Z' => UPPER,
        b'a'..=b'f' => LOWER | HEX,
        b'g'..=b'z' => LOWER,
        33..=47 | 58..=64 | 91..=96 | 123..=126 => PUNCT,
        _ => 0,
    }
}

fn write_classic_table(memory: &mut GuestMemory, address: u64) -> Result<(), ExitReason> {
    for c in 0..TABLE_ENTRIES {
        memory
            .write_u16(address + (c * 2) as u64, classic_entry(c as u8))
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(())
}

/// A canonical shared copy backing the documented deletion-flag-zero
/// fallback when a fresh copy cannot be allocated.
type Canonical = Mutex<Option<u64>>;

fn canonical_table(canonical: &Canonical, memory: &mut GuestMemory) -> Result<u64, ExitReason> {
    let mut slot = canonical.lock().map_err(|_| LIMIT)?;
    if let Some(address) = *slot {
        return Ok(address);
    }
    let address = memory
        .map_heap_allocation(PROCESS_HEAP, TABLE_BYTES)
        .map_err(ExitReason::MemoryFault)?;
    write_classic_table(memory, address)?;
    *slot = Some(address);
    Ok(address)
}

fn getctype(
    canonical: &Canonical,
    args_rcx: u64,
    memory: &mut GuestMemory,
) -> Result<u64, ExitReason> {
    let result = args_rcx;
    if result == 0 {
        return Err(LIMIT);
    }
    let fresh = memory.map_heap_allocation(PROCESS_HEAP, TABLE_BYTES);
    let (table, deletion) = match fresh {
        Ok(address) => {
            write_classic_table(memory, address)?;
            (address, 1u32)
        }
        Err(_) => (canonical_table(canonical, memory)?, 0),
    };
    // The ANSI codepage selector of the C locale; never consulted while the
    // locale name is null because conversion is the pure ASCII mapping.
    memory
        .write_u32(result, 0)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(result + 8, table)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(result + 16, deletion)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(result + 24, 0)
        .map_err(ExitReason::MemoryFault)?;
    Ok(result)
}

fn case_convert(
    args_rcx: u64,
    args_rdx: u64,
    memory: &mut GuestMemory,
    lower: bool,
) -> Result<u64, ExitReason> {
    let c = args_rcx as u32 as i32;
    if args_rdx != 0 {
        let vector = args_rdx
            .checked_add(24)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
        let name = memory.read_u64(vector).map_err(ExitReason::MemoryFault)?;
        if name != 0 {
            // A vector naming a non-classic locale needs the operating
            // system string conversion the bounded runtime does not model.
            return Err(LIMIT);
        }
    }
    let converted = if lower {
        if (b'A' as i32..=b'Z' as i32).contains(&c) {
            c + 32
        } else {
            c
        }
    } else if (b'a' as i32..=b'z' as i32).contains(&c) {
        c - 32
    } else {
        c
    };
    Ok(converted as i64 as u64)
}

// ---- typed implementations, one per catalog handler ----

/// _Getctype: write the documented ctype structure at the result address,
/// allocating a fresh table with the canonical fallback exactly as the
/// handwritten body did.
pub(super) fn getctype_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    result: u64,
) -> Result<u64, ExitReason> {
    getctype(&state.msvc_ctype_canonical, result, memory)
}

/// _Tolower: ASCII lowercasing with the locale-vector rejection quirk.
pub(super) fn tolower_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    c: u64,
    locale: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    case_convert(c, locale, memory, true)
}

/// _Toupper: ASCII uppercasing with the locale-vector rejection quirk.
pub(super) fn toupper_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    c: u64,
    locale: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    case_convert(c, locale, memory, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_conversion_reports_overflowing_locale_vector_as_guest_fault() {
        let mut memory = GuestMemory::new();
        for lower in [true, false] {
            let result = case_convert(b'a' as u64, u64::MAX - 8, &mut memory, lower);
            assert_eq!(
                result,
                Err(ExitReason::MemoryFault(MemoryError::Overflow)),
                "lower={lower}"
            );
        }
    }

    #[test]
    fn case_conversion_still_converts_ascii_without_a_vector() {
        let mut memory = GuestMemory::new();
        assert_eq!(
            case_convert(b'A' as u64, 0, &mut memory, true),
            Ok(b'a' as u64)
        );
        assert_eq!(
            case_convert(b'z' as u64, 0, &mut memory, false),
            Ok(b'Z' as u64)
        );
    }
}

pub(super) fn register_phoenix_ctype(registry: &mut crate::imports::ImportRegistry) {
    use crate::imports::{CallbackStart, CallbackStep, CallbackTask, ServiceStatus};
    struct ResultTask(bool);
    impl CallbackTask for ResultTask {
        fn resume(
            &mut self,
            result: u64,
            _: u64,
            _: &mut GuestMemory,
        ) -> Result<CallbackStep, ExitReason> {
            Ok(CallbackStep::Return(if self.0 {
                result & 0xff
            } else {
                result
            }))
        }
    }
    const DLL: &str = "msvcp_win.dll";
    for (name, slot, scalar) in [
        ("?tolower@?$ctype@D@std@@QEBADD@Z", 3u64, true),
        ("?tolower@?$ctype@D@std@@QEBAPEBDPEADPEBD@Z", 4u64, false),
    ] {
        registry.register_callback_task(DLL, name, ServiceStatus::Partial, move |a, _, m, _| {
            let table = m.read_u64(a.rcx).map_err(ExitReason::MemoryFault)?;
            let at = table
                .checked_add(slot * 8)
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
            let entry = m.read_u64(at).map_err(ExitReason::MemoryFault)?;
            if entry == 0 || m.fetch_instruction_byte(entry).is_err() {
                return Err(LIMIT);
            }
            if !scalar
                && a.r8
                    .checked_sub(a.rdx)
                    .filter(|n| *n <= 1_048_576)
                    .is_none()
            {
                return Err(LIMIT);
            }
            Ok(CallbackStart::Call {
                task: Box::new(ResultTask(scalar)),
                entry,
                args: [
                    a.rcx,
                    if scalar { a.rdx & 0xff } else { a.rdx },
                    if scalar { 0 } else { a.r8 },
                    0,
                ],
            })
        });
    }
    registry.register_with_status(
        DLL,
        "?is@?$ctype@D@std@@QEBA_NFD@Z",
        ServiceStatus::Partial,
        |a, _, m| {
            let at = a
                .rcx
                .checked_add(24)
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
            let table = m.read_u64(at).map_err(ExitReason::MemoryFault)?;
            if table == 0 {
                return Err(LIMIT);
            }
            let at = table
                .checked_add(2 * (a.r8 & 0xff))
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
            let bits = m.read_u16(at).map_err(ExitReason::MemoryFault)?;
            Ok(u64::from(bits & a.rdx as u16 != 0))
        },
    );
}
