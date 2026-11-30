// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft x64 narrow stream formatting controls for initialized tracked
//! streams, following the pinned public Microsoft STL `xiosbase` and `ios`
//! sources at commit `0cabaf3c7e0a73fe3040aabce40cd8833e80392b`. Each control
//! answers the prior value exactly as the public member function documents:
//! `flags` replaces under the 16-bit format mask, `setf` merges, `unsetf`
//! clears, `precision` and `width` replace, and narrow `fill` replaces the
//! one-byte fill member.

use super::ServicesState;
use crate::cpu::ExitReason;
use crate::memory::GuestMemory;

use super::msvc_ios_lifecycle::field;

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

// ---- typed implementations, one per catalog handler ----

/// ios_base::flags: answer the previous flags, replacing them masked.
pub(super) fn ios_flags_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    new: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    flags(memory, object, new as u32)
}

/// ios_base::setf, two-argument form: answer the previous flags, setting the
/// masked bits.
pub(super) fn ios_setf_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    new: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    setf(memory, object, new as u32)
}

/// ios_base::setf, three-argument form: clear the mask first, then apply the
/// new bits intersected with the mask exactly as the STL documents.
pub(super) fn ios_setf_masked_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    new: u64,
    mask: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    setf_masked(memory, object, new as u32, mask as u32)
}

/// ios_base::unsetf: clear exactly the mask bits.
pub(super) fn ios_unsetf_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    mask: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    unsetf(memory, object, mask as u32)
}

/// ios_base::precision: answer the previous precision, replacing it.
pub(super) fn ios_precision_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    new: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    replace_size(memory, object, PRECISION, new)
}

/// ios_base::width: answer the previous width, replacing it.
pub(super) fn ios_width_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    new: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    replace_size(memory, object, WIDTH, new)
}

/// basic_ios::fill: answer the previous fill character, replacing it.
pub(super) fn ios_fill_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object: u64,
    new: u64,
) -> Result<u64, ExitReason> {
    let _ = state;
    fill(memory, object, new as u32)
}
