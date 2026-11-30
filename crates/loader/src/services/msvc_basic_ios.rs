// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft x64 narrow stream formatting controls for initialized tracked
//! streams, following the pinned public Microsoft STL `xiosbase` and `ios`
//! sources at commit `0cabaf3c7e0a73fe3040aabce40cd8833e80392b`. Each control
//! answers the prior value exactly as the public member function documents:
//! `flags` replaces under the 16-bit format mask, `setf` merges, `unsetf`
//! clears, `precision` and `width` replace, and narrow `fill` replaces the
//! one-byte fill member.

use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;

use super::msvc_ios_lifecycle::field;

const MODULE: &str = "msvcp140.dll";

/// Public x64 `basic_ios` field offsets relative to the `ios_base` subobject,
/// shared with the lifecycle module: flags at 24, precision at 32, width at
/// 40, narrow fill byte at 88.
const FLAGS: u64 = 24;
const PRECISION: u64 = 32;
const WIDTH: u64 = 40;
const FILL: u64 = 88;
/// `_Fmtmask` is 16 bits in the public sources.
const FMTMASK: u32 = 0xffff;

fn read_flags(memory: &GuestMemory, object: u64) -> Result<u32, ExitReason> {
    memory
        .read_u32(field(object, FLAGS)?)
        .map_err(ExitReason::MemoryFault)
}

fn write_flags(memory: &mut GuestMemory, object: u64, value: u32) -> Result<(), ExitReason> {
    memory
        .write_u32(field(object, FLAGS)?, value)
        .map_err(ExitReason::MemoryFault)
}

/// `ios_base::flags(fmtflags)`: replace the flags under the 16-bit mask and
/// answer the prior value.
fn flags(memory: &mut GuestMemory, object: u64, new: u32) -> Result<u64, ExitReason> {
    let old = read_flags(memory, object)?;
    write_flags(memory, object, new & FMTMASK)?;
    Ok(u64::from(old))
}

/// `ios_base::setf(fmtflags)`: merge the argument into the flags under the
/// 16-bit mask and answer the prior value.
fn setf(memory: &mut GuestMemory, object: u64, new: u32) -> Result<u64, ExitReason> {
    let old = read_flags(memory, object)?;
    write_flags(memory, object, old | (new & FMTMASK))?;
    Ok(u64::from(old))
}

/// `ios_base::setf(fmtflags, fmtflags)`: merge the argument under the mask
/// argument and the 16-bit format mask, then answer the prior value.
fn setf_masked(
    memory: &mut GuestMemory,
    object: u64,
    new: u32,
    mask: u32,
) -> Result<u64, ExitReason> {
    let old = read_flags(memory, object)?;
    write_flags(memory, object, (old & !mask) | (new & mask & FMTMASK))?;
    Ok(u64::from(old))
}

/// `ios_base::unsetf(fmtflags)`: clear the flags under the mask argument.
fn unsetf(memory: &mut GuestMemory, object: u64, mask: u32) -> Result<u64, ExitReason> {
    let old = read_flags(memory, object)?;
    write_flags(memory, object, old & !mask)?;
    Ok(0)
}

/// `ios_base::precision(streamsize)` and `width(streamsize)`: replace the
/// signed stream size and answer the prior value.
fn replace_size(
    memory: &mut GuestMemory,
    object: u64,
    offset: u64,
    new: u64,
) -> Result<u64, ExitReason> {
    let address = field(object, offset)?;
    let old = memory.read_u64(address).map_err(ExitReason::MemoryFault)?;
    memory
        .write_u64(address, new)
        .map_err(ExitReason::MemoryFault)?;
    Ok(old)
}

/// `basic_ios<char>::fill(char)`: replace the one-byte fill member and answer
/// the prior character.
fn fill(memory: &mut GuestMemory, object: u64, new: u32) -> Result<u64, ExitReason> {
    let address = field(object, FILL)?;
    let old = memory.read_u8(address).map_err(ExitReason::MemoryFault)?;
    memory
        .write_bytes(address, &[new as u8])
        .map_err(ExitReason::MemoryFault)?;
    Ok(u64::from(old))
}

pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_with_status(
        MODULE,
        "?flags@ios_base@std@@QEAAHH@Z",
        ServiceStatus::Partial,
        |args, _, memory| flags(memory, args.rcx, args.rdx as u32),
    );
    registry.register_with_status(
        MODULE,
        "?setf@ios_base@std@@QEAAHH@Z",
        ServiceStatus::Partial,
        |args, _, memory| setf(memory, args.rcx, args.rdx as u32),
    );
    registry.register_with_status(
        MODULE,
        "?setf@ios_base@std@@QEAAHHH@Z",
        ServiceStatus::Partial,
        |args, _, memory| setf_masked(memory, args.rcx, args.rdx as u32, args.r8 as u32),
    );
    registry.register_with_status(
        MODULE,
        "?unsetf@ios_base@std@@QEAAXH@Z",
        ServiceStatus::Partial,
        |args, _, memory| unsetf(memory, args.rcx, args.rdx as u32),
    );
    registry.register_with_status(
        MODULE,
        "?precision@ios_base@std@@QEAA_J_J@Z",
        ServiceStatus::Partial,
        |args, _, memory| replace_size(memory, args.rcx, PRECISION, args.rdx),
    );
    registry.register_with_status(
        MODULE,
        "?width@ios_base@std@@QEAA_J_J@Z",
        ServiceStatus::Partial,
        |args, _, memory| replace_size(memory, args.rcx, WIDTH, args.rdx),
    );
    registry.register_with_status(
        MODULE,
        "?fill@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAADD@Z",
        ServiceStatus::Partial,
        |args, _, memory| fill(memory, args.rcx, args.rdx as u32),
    );
}
