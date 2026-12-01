// SPDX-License-Identifier: GPL-3.0-or-later

//! User-mode CNG random number generation backed by host entropy.

use super::{ServicesState, fill_random};
use crate::cpu::ExitReason;
use crate::memory::{DYNAMIC_BUDGET, GuestMemory};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_PROVIDERS: usize = 64;
const MAX_NAME_UNITS: u64 = 256;

const BCRYPT_RNG_ALG_HANDLE: u64 = 0x81;
const BCRYPT_RNG_USE_ENTROPY_IN_BUFFER: u32 = 0x1;
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x2;

const STATUS_SUCCESS: u32 = 0;
const STATUS_UNSUCCESSFUL: u32 = 0xC000_0001;
const STATUS_INVALID_HANDLE: u32 = 0xC000_0008;
const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
const STATUS_NO_MEMORY: u32 = 0xC000_0017;
const STATUS_NOT_SUPPORTED: u32 = 0xC000_00BB;
const STATUS_PROCESS_IS_TERMINATING: u32 = 0xC000_010A;
const STATUS_NOT_FOUND: u32 = 0xC000_0225;

// The table is per registry. Allocate distinct tokens across registries so a
// handle from a different process cannot equal a handle in the current table.
static NEXT_PROVIDER: AtomicU64 = AtomicU64::new(0x4243_5259_0000_0004);

fn provider_name(memory: &GuestMemory, address: u64) -> Result<String, u32> {
    if address == 0 {
        return Err(STATUS_INVALID_PARAMETER);
    }
    let mut units = Vec::new();
    for index in 0..MAX_NAME_UNITS {
        let unit_address = address
            .checked_add(index * 2)
            .ok_or(STATUS_INVALID_PARAMETER)?;
        let unit = memory
            .read_u16(unit_address)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        if unit == 0 {
            return String::from_utf16(&units).map_err(|_| STATUS_INVALID_PARAMETER);
        }
        units.push(unit);
    }
    Err(STATUS_INVALID_PARAMETER)
}

fn open(
    output: u64,
    algorithm_address: u64,
    implementation_address: u64,
    flags: u64,
    memory: &mut GuestMemory,
    providers: &mut BTreeSet<u64>,
) -> Result<(), u32> {
    if output == 0 || !memory.can_write(output, size_of::<u64>()) {
        return Err(STATUS_INVALID_PARAMETER);
    }
    // ULONG uses only the low 32 bits of its argument register on Win64.
    if flags as u32 != 0 {
        return Err(STATUS_NOT_SUPPORTED);
    }
    let algorithm = provider_name(memory, algorithm_address)?;
    let implementation = if implementation_address == 0 {
        None
    } else {
        Some(provider_name(memory, implementation_address)?)
    };
    // Support the exact documented spellings of the RNG and provider names.
    if algorithm != "RNG"
        || !matches!(
            implementation.as_deref(),
            None | Some("Microsoft Primitive Provider")
        )
    {
        return Err(STATUS_NOT_FOUND);
    }
    if providers.len() >= MAX_PROVIDERS {
        return Err(STATUS_NO_MEMORY);
    }
    let handle = NEXT_PROVIDER
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            next.checked_add(4)
        })
        .map_err(|_| STATUS_NO_MEMORY)?;
    memory
        .write_u64(output, handle)
        .map_err(|_| STATUS_INVALID_PARAMETER)?;
    providers.insert(handle);
    Ok(())
}

fn generate(
    provider: u64,
    buffer: u64,
    length: u64,
    flags: u64,
    memory: &mut GuestMemory,
    providers: &BTreeSet<u64>,
) -> Result<(), u32> {
    let length = length as u32 as usize;
    let flags = flags as u32;
    let system_preferred = flags & BCRYPT_USE_SYSTEM_PREFERRED_RNG != 0;
    // Windows 8 and later ignore BCRYPT_RNG_USE_ENTROPY_IN_BUFFER.
    if flags & !(BCRYPT_RNG_USE_ENTROPY_IN_BUFFER | BCRYPT_USE_SYSTEM_PREFERRED_RNG) != 0
        || (system_preferred && provider != 0)
        || length as u64 > DYNAMIC_BUDGET
        || buffer == 0
        || !memory.can_write(buffer, length)
    {
        return Err(STATUS_INVALID_PARAMETER);
    }
    if !system_preferred && provider != BCRYPT_RNG_ALG_HANDLE && !providers.contains(&provider) {
        return Err(STATUS_INVALID_HANDLE);
    }
    if length == 0 {
        return Ok(());
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length)
        .map_err(|_| STATUS_NO_MEMORY)?;
    bytes.resize(length, 0);
    fill_random(&mut bytes).map_err(|_| STATUS_UNSUCCESSFUL)?;
    memory
        .write_bytes(buffer, &bytes)
        .map_err(|_| STATUS_INVALID_PARAMETER)
}

fn close(provider: u64, flags: u64, providers: &mut BTreeSet<u64>) -> Result<(), u32> {
    if flags as u32 != 0 {
        return Err(STATUS_INVALID_PARAMETER);
    }
    if !providers.remove(&provider) {
        return Err(STATUS_INVALID_HANDLE);
    }
    Ok(())
}

// ---- typed CNG random-generation services, one per catalog handler ----

/// Run one CNG operation serialized with ExitProcess so it cannot publish a
/// handle or write random bytes after process teardown starts.
fn run_cng(
    state: &ServicesState,
    operation: impl FnOnce(&mut std::collections::BTreeSet<u64>) -> Result<(), u32>,
) -> Result<u64, ExitReason> {
    let exited = state.exit_status.lock().expect("guest exit status");
    if exited.is_some() {
        return Ok(u64::from(STATUS_PROCESS_IS_TERMINATING));
    }
    let mut providers = state.cng_providers.lock().expect("CNG RNG provider table");
    let status = operation(&mut providers).err().unwrap_or(STATUS_SUCCESS);
    Ok(u64::from(status))
}

/// BCryptOpenAlgorithmProvider opens the RNG provider exactly as documented.
pub(crate) fn bcrypt_open_algorithm_provider_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    output: u64,
    algorithm: u64,
    implementation: u64,
    flags: u64,
) -> Result<u64, ExitReason> {
    run_cng(state, |providers| {
        open(output, algorithm, implementation, flags, memory, providers)
    })
}

/// BCryptGenRandom fills the buffer with real host entropy exactly as
/// documented.
pub(crate) fn bcrypt_gen_random_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    provider: u64,
    buffer: u64,
    length: u64,
    flags: u64,
) -> Result<u64, ExitReason> {
    let exited = state.exit_status.lock().expect("guest exit status");
    if exited.is_some() {
        return Ok(u64::from(STATUS_PROCESS_IS_TERMINATING));
    }
    let providers = state.cng_providers.lock().expect("CNG RNG provider table");
    let status = generate(provider, buffer, length, flags, memory, &providers)
        .err()
        .unwrap_or(STATUS_SUCCESS);
    Ok(u64::from(status))
}

/// BCryptCloseAlgorithmProvider ends the provider's life exactly as
/// documented.
pub(crate) fn bcrypt_close_algorithm_provider_typed(
    state: &ServicesState,
    provider: u64,
    flags: u64,
) -> Result<u64, ExitReason> {
    run_cng(state, |providers| close(provider, flags, providers))
}
