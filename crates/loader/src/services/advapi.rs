// SPDX-License-Identifier: GPL-3.0-or-later

//! The cryptographic randomness and user identity of advapi32.
//!
//! The randomness is real host entropy: a simulated machine must not offer
//! predictable bytes behind an interface whose entire contract is
//! unpredictability, so the bytes come from the host's own entropy source.
//! The provider handle is a token in the process table - acquire creates
//! it, generate validates it, release destroys it - because that lifecycle
//! is the observable behavior of the API.

mod bcrypt;
pub(crate) use bcrypt::register_asym209;

pub(crate) use bcrypt::{
    CngState, bcrypt_close_algorithm_provider_typed, bcrypt_create_hash_typed,
    bcrypt_destroy_hash_typed, bcrypt_duplicate_hash_typed, bcrypt_finish_hash_typed,
    bcrypt_gen_random_typed, bcrypt_get_property_typed, bcrypt_hash_data_typed, bcrypt_hash_typed,
    bcrypt_open_algorithm_provider_typed,
};

use super::{ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ServicesState};
use crate::cpu::ExitReason;
#[cfg(test)]
use crate::imports::ImportRegistry;
use std::collections::BTreeSet;
#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
const MODULE: &str = "advapi32.dll";
const MAX_RANDOM_BYTES: usize = 65_536;
const ERROR_NOT_SUPPORTED: u32 = 50;

/// The live provider tokens of the process.
#[derive(Default)]
pub(crate) struct CryptoProviders {
    next: u64,
    live: BTreeSet<u64>,
}

pub(super) fn fill_random(buffer: &mut [u8]) -> Result<(), u32> {
    use std::io::Read;
    let mut source = std::fs::File::open("/dev/urandom").map_err(|_| ERROR_NOT_SUPPORTED)?;
    source.read_exact(buffer).map_err(|_| ERROR_NOT_SUPPORTED)
}

// ---- typed cryptographic and identity services, one per catalog handler ----

/// CryptAcquireContextA creates a provider token in the process table exactly
/// as documented: the provider type must be RSA full and the flags one of the
/// documented machine-default forms, because the machine has no key
/// containers and anything but a fresh default context is honest refusal.
pub(super) fn crypt_acquire_context_a_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    output: u64,
    provider_type: u64,
    flags: u64,
) -> Result<u64, ExitReason> {
    if provider_type as u32 != 1 || flags as u32 & !0xF0000000 != 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if output == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let mut live = state
        .crypto_providers
        .lock()
        .expect("crypto provider state");
    if live.live.len() >= 64 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    live.next += 4;
    let token = 0xC0DE_0000 + live.next;
    live.live.insert(token);
    memory
        .write_u64(output, token)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

/// CryptReleaseContext destroys a live provider token exactly as documented.
pub(super) fn crypt_release_context_typed(
    state: &ServicesState,
    teb: u64,
    provider: u64,
) -> Result<u64, ExitReason> {
    let mut live = state
        .crypto_providers
        .lock()
        .expect("crypto provider state");
    if !live.live.remove(&provider) {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    Ok(1)
}

/// CryptGenRandom fills the buffer with real host entropy for a live provider
/// exactly as documented: a simulated machine must not offer predictable
/// bytes behind an interface whose entire contract is unpredictability.
pub(super) fn crypt_gen_random_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    provider: u64,
    length: u64,
    buffer: u64,
) -> Result<u64, ExitReason> {
    if !state
        .crypto_providers
        .lock()
        .expect("crypto provider state")
        .live
        .contains(&provider)
    {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    random_bytes_typed(state, memory, teb, length, buffer)
}

/// SystemFunction036 is RtlGenRandom, the unexported-by-name form the CRT and
/// mingw binaries call directly: no provider, just the bytes.
pub(super) fn system_function_036_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    buffer: u64,
    length: u64,
) -> Result<u64, ExitReason> {
    random_bytes_typed(state, memory, teb, length, buffer)
}

fn random_bytes_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    length: u64,
    buffer: u64,
) -> Result<u64, ExitReason> {
    let length = length as usize;
    if length > MAX_RANDOM_BYTES {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let mut bytes = vec![0u8; length];
    if fill_random(&mut bytes).is_err() {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    memory
        .write_bytes(buffer, &bytes)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

/// GetUserNameA answers the machine's one fixed user exactly as documented,
/// with its terminator included in the size contract.
pub(super) fn get_user_name_a_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    buffer: u64,
    size: u64,
) -> Result<u64, ExitReason> {
    let name = b"xenora\0";
    if size == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let capacity = memory.read_u32(size).map_err(ExitReason::MemoryFault)? as usize;
    memory
        .write_u32(size, name.len() as u32)
        .map_err(ExitReason::MemoryFault)?;
    if capacity < name.len() {
        return state.fail(teb, ERROR_INSUFFICIENT_BUFFER, 0);
    }
    memory
        .write_bytes(buffer, name)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

// The security-token surface of a machine with exactly one identity.
// There is one user, one logon session, one token: every process token is
// that token, duplication yields the same identity, and the information
// classes answer its fixed contents. AccessCheck follows the same machine
// truth as the SAFER surface below: nothing on the machine is restricted,
// so the one fully trusted identity is never denied. That is not security
// theater - it is what unrestricted execution on a machine without
// privilege separation truthfully answers. What it does not do is evaluate
// a DACL, because the machine models no access control lists; the grant
// is the machine's, not the descriptor's.

const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

// The SAFER surface and the remaining token queries. The machine has one
// identity and no privilege separation: every token is the fully trusted
// one because nothing on the machine is restricted. The SAFER bookkeeping
// is real - level handles validate, their levels are remembered, closing
// ends them - but a computed token is the machine's one token, which is
// what unrestricted execution on a machine without privilege separation
// truthfully is. SetTokenInformation would reprogram the one fixed
// identity, so it is honestly unsupported.

/// The machine's one token handle, shared with the token surface above.
pub(super) const MACHINE_TOKEN: u64 = 0x70C0DE;
/// The machine user's SID bytes: revision 1, one sub-authority, NT
/// authority (5), RID 1000 - the layout GetTokenInformation answers.
const MACHINE_SID: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 0xE8, 0x03, 0, 0];

/// The live SAFER level handles and the level each was opened for.
#[derive(Default)]
pub(crate) struct SaferLevels {
    next: u64,
    live: std::collections::BTreeMap<u64, u32>,
}

// ---- typed security-descriptor query, one per catalog handler ----

/// GetSecurityInfo answers the machine's one identity for the owner and
/// group shapes exactly as documented, allocating the fixed SID copies from
/// the process heap. The ACL shapes are honestly refused because the machine
/// models no access control lists: an empty DACL means "deny everyone", a
/// null DACL means "allow everyone", and neither is true here. The service
/// answers the error code itself rather than zero on failure.
#[allow(clippy::too_many_arguments)]
pub(super) fn get_security_info_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    handle: u64,
    requested: u64,
    owner_out: u64,
    group_out: u64,
    _dacl_out: u64,
    _sacl_out: u64,
    descriptor_out: u64,
) -> Result<u64, ExitReason> {
    use crate::memory::PROCESS_HEAP;
    const OWNER_SECURITY_INFORMATION: u32 = 1;
    const GROUP_SECURITY_INFORMATION: u32 = 2;
    const DACL_SECURITY_INFORMATION: u32 = 4;
    const SACL_SECURITY_INFORMATION: u32 = 8;
    let requested = requested as u32;
    let fail = |error: u32| state.fail(teb, error, error as u64);
    if handle == 0 {
        return fail(ERROR_INVALID_PARAMETER);
    }
    // NOTE: a non-zero handle that names no live object is deliberately
    // not rejected here: Xenora's synthetic handle spaces (console
    // pseudo-handles, fixed machine-token and module handles that never
    // enter the object table) have no single registry to validate
    // against, and the `advapi_security_info` witness pins this contract
    // with a synthetic handle value. Rejecting unknown values would
    // break those documented shapes; revisit only with a unified
    // handle-validity model.
    let modelled = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION;
    if requested & !(modelled | DACL_SECURITY_INFORMATION | SACL_SECURITY_INFORMATION) != 0 {
        return fail(ERROR_INVALID_PARAMETER);
    }
    if requested & (DACL_SECURITY_INFORMATION | SACL_SECURITY_INFORMATION) != 0
        || descriptor_out != 0
    {
        return fail(ERROR_NOT_SUPPORTED);
    }
    for (bit, out) in [
        (OWNER_SECURITY_INFORMATION, owner_out),
        (GROUP_SECURITY_INFORMATION, group_out),
    ] {
        if requested & bit == 0 {
            continue;
        }
        if out == 0 {
            return fail(ERROR_INVALID_PARAMETER);
        }
        let sid = match memory.map_heap_allocation(PROCESS_HEAP, MACHINE_SID.len()) {
            Ok(base) => base,
            Err(_) => return fail(8), // ERROR_NOT_ENOUGH_MEMORY
        };
        if memory.write_bytes(sid, &MACHINE_SID).is_err() || memory.write_u64(out, sid).is_err() {
            return fail(ERROR_INVALID_PARAMETER);
        }
    }
    Ok(0)
}

// ---- typed SAFER level services, one per catalog handler ----

const SAFER_LEVELS: [u32; 5] = [0, 0x1000, 0x10000, 0x20000, 0x40000];

/// SaferCreateLevel validates its scope and level and remembers the level
/// under the handle it hands out exactly as documented. The scope ids are
/// USER (1) and MACHINE (2); the levels are the five documented trust steps.
#[allow(clippy::too_many_arguments)]
pub(super) fn safer_create_level_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    scope: u64,
    level: u64,
    flags: u64,
    output: u64,
    reserved: u64,
) -> Result<u64, ExitReason> {
    if !(1..=2).contains(&(scope as u32))
        || !SAFER_LEVELS.contains(&(level as u32))
        || flags & !1 != 0
        || reserved != 0
        || output == 0
    {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let mut live = state.safer_levels.lock().expect("SAFER level state");
    if live.live.len() >= 64 {
        return state.fail(teb, ERROR_NOT_SUPPORTED, 0);
    }
    live.next += 4;
    let handle = 0x5AFE_0000 + live.next;
    live.live.insert(handle, level as u32);
    memory
        .write_u64(output, handle)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

/// SaferComputeTokenFromLevel answers the machine's one token for a valid
/// level handle exactly as documented: there is no privilege separation to
/// compute into, so the machine token is what restriction truthfully
/// computes to here. The input token, when given, must be that same token.
pub(super) fn safer_compute_token_from_level_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    level: u64,
    token: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    if output == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let live = state.safer_levels.lock().expect("SAFER level state");
    if !live.live.contains_key(&level) {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    if token != 0 && !super::win32_compat_batch208::known_token(state, token) {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    // A SAFER-computed token is its own closable handle, like every
    // other token this runtime mints.
    let handle = match super::win32_compat_batch208::open_machine_token(state, 0) {
        Ok(handle) => handle,
        Err(error) => return state.fail(teb, error, 0),
    };
    if let Err(error) = memory.write_u64(output, handle) {
        super::win32_compat_batch208::close_token_handle(state, handle);
        return Err(ExitReason::MemoryFault(error));
    }
    Ok(1)
}

/// SaferCloseLevel ends the handle's life exactly as documented; a second
/// close is the documented invalid handle.
pub(super) fn safer_close_level_typed(
    state: &ServicesState,
    teb: u64,
    level: u64,
) -> Result<u64, ExitReason> {
    let mut live = state.safer_levels.lock().expect("SAFER level state");
    if live.live.remove(&level).is_none() {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    Ok(1)
}

#[cfg(test)]
#[test]
fn crypto_randomness_is_real_and_the_provider_lifecycle_validates() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::MockClock;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    super::super::register_standard_services(&mut registry, state.clone());
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let call = |memory: &mut GuestMemory, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        let descriptor = registry
            .resolve(MODULE, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };
    // Acquire, generate, release: the lifecycle validates.
    assert_eq!(
        call(
            &mut memory,
            "CryptAcquireContextA",
            &[0x1100, 0, 0, 1, 0xF0000000]
        ),
        1
    );
    let token = memory.read_u64(0x1100).unwrap();
    assert_ne!(token, 0);
    assert_eq!(call(&mut memory, "CryptGenRandom", &[token, 32, 0x1200]), 1);
    // Two generations differ: the bytes are real entropy, not a fixed fill.
    let mut first = [0; 32];
    memory.read_bytes(0x1200, &mut first).unwrap();
    assert_eq!(call(&mut memory, "CryptGenRandom", &[token, 32, 0x1200]), 1);
    let mut second = [0; 32];
    memory.read_bytes(0x1200, &mut second).unwrap();
    assert_ne!(first, second, "real entropy never repeats a 32-byte draw");
    // RtlGenRandom needs no provider.
    assert_eq!(call(&mut memory, "SystemFunction036", &[0x1200, 16]), 1);
    // Release destroys the token; reuse is a bad handle.
    assert_eq!(call(&mut memory, "CryptReleaseContext", &[token, 0]), 1);
    assert_eq!(call(&mut memory, "CryptGenRandom", &[token, 32, 0x1200]), 0);
    // The fixed user name with its size contract.
    memory.write_u32(0x1300, 32).unwrap();
    assert_eq!(call(&mut memory, "GetUserNameA", &[0x1400, 0x1300]), 1);
    assert_eq!(memory.read_u32(0x1300).unwrap(), 7);
    let mut name = [0; 7];
    memory.read_bytes(0x1400, &mut name).unwrap();
    assert_eq!(&name, b"xenora\0");
    // A small buffer reports the needed size and fails honestly.
    memory.write_u32(0x1300, 3).unwrap();
    assert_eq!(call(&mut memory, "GetUserNameA", &[0x1400, 0x1300]), 0);
    assert_eq!(memory.read_u32(0x1300).unwrap(), 7);
}

#[cfg(test)]
#[test]
fn the_fixed_identity_token_answers_its_information_classes() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::MockClock;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    super::super::register_standard_services(&mut registry, state.clone());
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let try_call = |memory: &mut GuestMemory, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        let descriptor = registry
            .resolve(MODULE, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory)
    };
    let call = |memory: &mut GuestMemory, symbol: &str, args: &[u64]| {
        try_call(memory, symbol, args).unwrap()
    };
    // The current process opens its one token; a foreign handle fails.
    assert_eq!(
        call(&mut memory, "OpenProcessToken", &[u64::MAX, 0, 0x1100]),
        1
    );
    // A fresh closable handle, not the shared machine-token constant.
    let opened = memory.read_u64(0x1100).unwrap();
    assert_ne!(opened, 0);
    assert_ne!(opened, 0x70C0DE);
    assert_eq!(
        call(&mut memory, "OpenProcessToken", &[0xDEAD, 0, 0x1100]),
        0
    );
    // Duplication yields the same fixed identity.
    assert_eq!(
        call(&mut memory, "DuplicateToken", &[0x70C0DE, 0, 0x1100]),
        1
    );
    // TokenUser answers the fixed SID with its size contract.
    assert_eq!(
        call(
            &mut memory,
            "GetTokenInformation",
            &[0x70C0DE, 1, 0x1200, 64, 0x1180]
        ),
        1
    );
    assert_eq!(memory.read_u32(0x1180).unwrap(), 28);
    assert_eq!(memory.read_u64(0x1200).unwrap(), 0x1210);
    assert_eq!(
        memory.read_u64(0x1208).unwrap(),
        0,
        "attributes and padding"
    );
    assert_eq!(memory.read_u8(0x1210).unwrap(), 1, "SID revision");
    // A small buffer reports the needed size.
    assert_eq!(
        call(
            &mut memory,
            "GetTokenInformation",
            &[0x70C0DE, 1, 0x1200, 4, 0x1180]
        ),
        0
    );
    assert_eq!(memory.read_u32(0x1180).unwrap(), 28);
    // The full record does not fit at the end of this writable mapping.
    // The first 16 bytes and ReturnLength must retain their original values.
    let canary = [0x5a; 16];
    memory.write_bytes(0x2ff0, &canary).unwrap();
    memory.write_u32(0x1180, 0xabcd).unwrap();
    assert!(matches!(
        try_call(
            &mut memory,
            "GetTokenInformation",
            &[MACHINE_TOKEN, 1, 0x2ff0, 28, 0x1180]
        ),
        Err(ExitReason::MemoryFault(_))
    ));
    let mut header = [0; 16];
    memory.read_bytes(0x2ff0, &mut header).unwrap();
    assert_eq!(header, canary);
    assert_eq!(memory.read_u32(0x1180).unwrap(), 0xabcd);
    // EqualSid compares byte-for-byte.
    let sid: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 0xE8, 0x03, 0, 0];
    memory.write_bytes(0x1300, &sid).unwrap();
    memory.write_bytes(0x1310, &sid).unwrap();
    assert_eq!(call(&mut memory, "EqualSid", &[0x1300, 0x1310]), 1);
    memory.write_u8(0x1318, 0xE9).unwrap();
    assert_eq!(call(&mut memory, "EqualSid", &[0x1300, 0x1310]), 0);
}

#[cfg(test)]
#[test]
fn the_safer_levels_validate_and_compute_the_one_token() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::MockClock;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    super::super::register_standard_services(&mut registry, state.clone());
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let call = |memory: &mut GuestMemory, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        let descriptor = registry
            .resolve(MODULE, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };
    // A level validates its scope, level, flags and output pointer.
    assert_eq!(
        call(&mut memory, "SaferCreateLevel", &[2, 0x40000, 1, 0x1100, 0]),
        1
    );
    let level = memory.read_u64(0x1100).unwrap();
    assert_ne!(level, 0);
    assert_eq!(
        call(&mut memory, "SaferCreateLevel", &[9, 0x40000, 1, 0x1100, 0]),
        0,
        "an unknown scope is refused"
    );
    assert_eq!(
        call(&mut memory, "SaferCreateLevel", &[2, 0x33333, 1, 0x1100, 0]),
        0,
        "an unknown level is refused"
    );
    // Computing over the level answers the machine's one token, and the
    // input token validates when given.
    assert_eq!(
        call(
            &mut memory,
            "SaferComputeTokenFromLevel",
            &[level, 0, 0x1100]
        ),
        1
    );
    let safer_token = memory.read_u64(0x1100).unwrap();
    assert_ne!(safer_token, 0);
    assert_ne!(safer_token, MACHINE_TOKEN);
    assert_eq!(
        call(
            &mut memory,
            "SaferComputeTokenFromLevel",
            &[level, 0xDEAD, 0x1100]
        ),
        0,
        "a foreign input token fails"
    );
    assert_eq!(
        call(
            &mut memory,
            "SaferComputeTokenFromLevel",
            &[0xDEAD, 0, 0x1100]
        ),
        0,
        "a foreign level handle fails"
    );
    // Closing ends the level once; the second close is invalid.
    assert_eq!(call(&mut memory, "SaferCloseLevel", &[level]), 1);
    assert_eq!(call(&mut memory, "SaferCloseLevel", &[level]), 0);
    // CheckTokenMembership: the machine user's own SID is a member of the
    // machine token, another SID is not, and a foreign token fails.
    memory.write_bytes(0x1300, &MACHINE_SID).unwrap();
    assert_eq!(
        call(&mut memory, "CheckTokenMembership", &[0, 0x1300, 0x1180]),
        1
    );
    assert_eq!(memory.read_u32(0x1180).unwrap(), 1, "own SID is a member");
    let mut other = MACHINE_SID;
    other[8] = 0xE9;
    memory.write_bytes(0x1300, &other).unwrap();
    assert_eq!(
        call(
            &mut memory,
            "CheckTokenMembership",
            &[MACHINE_TOKEN, 0x1300, 0x1180]
        ),
        1
    );
    assert_eq!(memory.read_u32(0x1180).unwrap(), 0, "another SID is not");
    assert_eq!(
        call(
            &mut memory,
            "CheckTokenMembership",
            &[0xDEAD, 0x1300, 0x1180]
        ),
        0
    );
    // SetTokenInformation validates its token and then honestly refuses.
    assert_eq!(
        call(
            &mut memory,
            "SetTokenInformation",
            &[0x70C0DE, 1, 0x1200, 4]
        ),
        0
    );
    assert_eq!(
        call(&mut memory, "SetTokenInformation", &[0xDEAD, 1, 0x1200, 4]),
        0
    );
}

#[cfg(test)]
#[test]
fn security_info_answers_the_one_identity_and_refuses_acls() {
    use super::ServicesState;
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::MockClock;
    use std::sync::Arc;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    super::super::register_standard_services(&mut registry, state.clone());
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let call = |memory: &mut GuestMemory, module: &str, symbol: &str, args: &[u64]| {
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        let descriptor = registry
            .resolve(module, &ImportName::Name(symbol.to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };

    // Owner and group of any object are the machine's one identity.
    let result = call(
        &mut memory,
        MODULE,
        "GetSecurityInfo",
        &[0x70C0DE, 1, 3, 0x1100, 0x1108, 0, 0, 0],
    );
    assert_eq!(result, 0, "ERROR_SUCCESS for the modelled query");
    let owner = memory.read_u64(0x1100).unwrap();
    let group = memory.read_u64(0x1108).unwrap();
    assert_ne!(owner, 0);
    assert_ne!(group, 0);
    let mut sid = vec![0u8; MACHINE_SID.len()];
    memory.read_bytes(owner, &mut sid).unwrap();
    assert_eq!(
        sid[..],
        MACHINE_SID[..],
        "the owner is the machine identity"
    );
    memory.read_bytes(group, &mut sid).unwrap();
    assert_eq!(
        sid[..],
        MACHINE_SID[..],
        "the group is the machine identity"
    );
    // A DACL query is the honest refusal: the machine models no ACLs, and
    // the error comes back in the return value itself.
    const ERROR_NOT_SUPPORTED: u32 = 50;
    let result = call(
        &mut memory,
        MODULE,
        "GetSecurityInfo",
        &[0x70C0DE, 1, 4, 0x1100, 0, 0x1110, 0, 0],
    );
    assert_eq!(result, ERROR_NOT_SUPPORTED as u64);
}

#[cfg(test)]
#[test]
fn access_check_grants_the_one_identity_and_validates_exactly() {
    use crate::cpu::{CpuState, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::{GuestMemory, MemoryPermissions};
    use crate::services::MockClock;

    let mut registry = ImportRegistry::new();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    crate::runtime_table::register(&mut registry, &state);
    let mut memory = GuestMemory::new();
    memory
        .map_region(0x1000, 8192, MemoryPermissions::READ_WRITE)
        .unwrap();
    let call = |memory: &mut GuestMemory, args: &[u64]| {
        let mut cpu = CpuState::default();
        for (reg, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        cpu.set(Register::Rsp, 0x2000);
        for (index, &value) in args.iter().enumerate().skip(4) {
            memory
                .write_u64(0x2000 + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        let descriptor = registry
            .resolve(MODULE, &ImportName::Name("AccessCheck".to_owned()))
            .unwrap();
        (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, memory).unwrap()
    };
    // A self-relative descriptor header, the generic mapping of a file
    // object, and the output slots.
    memory.write_u32(0x1100, 1).unwrap(); // descriptor revision presence
    memory.write_u32(0x1200, 0x0012_0089).unwrap(); // generic read
    memory.write_u32(0x1204, 0x0012_0116).unwrap(); // generic write
    memory.write_u32(0x1208, 0x0012_00A0).unwrap(); // generic execute
    memory.write_u32(0x120C, 0x001F_01FF).unwrap(); // generic all
    memory.write_u32(0x1300, 64).unwrap(); // privilege buffer length
    // GENERIC_READ alone maps to the file-read bits and is granted.
    let args = [
        0x1100,
        MACHINE_TOKEN,
        0x8000_0000,
        0x1200,
        0x1400,
        0x1300,
        0x1500,
        0x1504,
    ];
    assert_eq!(call(&mut memory, &args), 1);
    assert_eq!(memory.read_u32(0x1500).unwrap(), 0x0012_0089, "mapped read");
    assert_eq!(memory.read_u32(0x1504).unwrap(), 1, "access granted");
    // The empty privilege set header is written and the length updated.
    assert_eq!(memory.read_u32(0x1400).unwrap(), 0, "no privileges");
    assert_eq!(
        memory.read_u32(0x1300).unwrap(),
        8,
        "length of the empty set"
    );
    // Specific bits pass through unmapped, combined with generic mapping.
    memory.write_u32(0x1300, 64).unwrap();
    let args = [
        0x1100,
        MACHINE_TOKEN,
        0x8000_0004,
        0x1200,
        0x1400,
        0x1300,
        0x1500,
        0x1504,
    ];
    assert_eq!(call(&mut memory, &args), 1);
    assert_eq!(
        memory.read_u32(0x1500).unwrap(),
        0x0012_0089 | 4,
        "specific bits survive beside the mapping"
    );
    // A privilege buffer too small reports the needed eight bytes.
    memory.write_u32(0x1300, 4).unwrap();
    assert_eq!(call(&mut memory, &args), 0);
    assert_eq!(
        memory.read_u32(0x1300).unwrap(),
        8,
        "required size reported"
    );
    // A foreign token is a bad handle; a null descriptor is invalid.
    memory.write_u32(0x1300, 64).unwrap();
    let bad_token = [
        0x1100,
        0xDEAD,
        0x8000_0000,
        0x1200,
        0x1400,
        0x1300,
        0x1500,
        0x1504,
    ];
    assert_eq!(call(&mut memory, &bad_token), 0);
    let null_sd = [
        0,
        MACHINE_TOKEN,
        0x8000_0000,
        0x1200,
        0x1400,
        0x1300,
        0x1500,
        0x1504,
    ];
    assert_eq!(call(&mut memory, &null_sd), 0);
}

pub(super) fn check_token_membership_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    token: u64,
    sid: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    if token != 0 && token != MACHINE_TOKEN {
        return super::win32_compat_batch208::membership(state, memory, teb, token, sid, output);
    }
    if sid == 0 || output == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let mut bytes = vec![0u8; MACHINE_SID.len()];
    memory
        .read_bytes(sid, &mut bytes)
        .map_err(ExitReason::MemoryFault)?;
    let member = u32::from(bytes[..] == MACHINE_SID[..]);
    memory
        .write_u32(output, member)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

pub(super) fn set_token_information_typed(
    state: &ServicesState,
    teb: u64,
    token: u64,
) -> Result<u64, ExitReason> {
    if token != MACHINE_TOKEN {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    state.fail(teb, ERROR_NOT_SUPPORTED, 0)
}

pub(super) fn equal_sid_typed(
    memory: &mut crate::memory::GuestMemory,
    left: u64,
    right: u64,
) -> Result<u64, ExitReason> {
    let read_sid = |address: u64| -> Option<Vec<u8>> {
        let revision = memory.read_u8(address).ok()?;
        let count = memory.read_u8(address + 1).ok()? as u64;
        if revision != 1 || count > 15 {
            return None;
        }
        let length = 8 + count * 4;
        let mut bytes = vec![0; length as usize];
        memory.read_bytes(address, &mut bytes).ok()?;
        Some(bytes)
    };
    let (Some(left), Some(right)) = (read_sid(left), read_sid(right)) else {
        return Ok(0);
    };
    Ok(u64::from(left == right))
}

// Keep the documented ABI arguments explicit in the typed service bridge.
#[allow(clippy::too_many_arguments)]
pub(super) fn access_check_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    descriptor: u64,
    token: u64,
    desired: u64,
    mapping: u64,
    privilege_set: u64,
    privilege_length: u64,
    granted_out: u64,
    status_out: u64,
) -> Result<u64, ExitReason> {
    if descriptor == 0
        || mapping == 0
        || privilege_length == 0
        || granted_out == 0
        || status_out == 0
    {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if token != MACHINE_TOKEN {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    memory
        .read_u32(descriptor)
        .map_err(ExitReason::MemoryFault)?;
    let length = memory
        .read_u32(privilege_length)
        .map_err(ExitReason::MemoryFault)?;
    if privilege_set != 0 && length < 8 {
        memory
            .write_u32(privilege_length, 8)
            .map_err(ExitReason::MemoryFault)?;
        return state.fail(teb, ERROR_INSUFFICIENT_BUFFER, 0);
    }
    if privilege_set != 0 {
        memory
            .write_u32(privilege_set, 0)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u32(privilege_set + 4, 0)
            .map_err(ExitReason::MemoryFault)?;
        memory
            .write_u32(privilege_length, 8)
            .map_err(ExitReason::MemoryFault)?;
    }
    let generic_read = memory.read_u32(mapping).map_err(ExitReason::MemoryFault)?;
    let generic_write = memory
        .read_u32(mapping + 4)
        .map_err(ExitReason::MemoryFault)?;
    let generic_execute = memory
        .read_u32(mapping + 8)
        .map_err(ExitReason::MemoryFault)?;
    let generic_all = memory
        .read_u32(mapping + 12)
        .map_err(ExitReason::MemoryFault)?;
    let mut granted = desired as u32 & !0xF000_0000;
    if desired as u32 & 0x8000_0000 != 0 {
        granted |= generic_read;
    }
    if desired as u32 & 0x4000_0000 != 0 {
        granted |= generic_write;
    }
    if desired as u32 & 0x2000_0000 != 0 {
        granted |= generic_execute;
    }
    if desired as u32 & 0x1000_0000 != 0 {
        granted |= generic_all;
    }
    memory
        .write_u32(granted_out, granted)
        .map_err(ExitReason::MemoryFault)?;
    memory
        .write_u32(status_out, 1)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

pub(super) fn open_process_token_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    process: u64,
    access: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    if process != u64::MAX {
        return state.fail(teb, ERROR_INVALID_HANDLE, 0);
    }
    // A fresh, independently closable handle per open (the batch208
    // registry), never the shared machine-token constant: guests open,
    // use and close tokens in the standard pattern.
    let handle = match super::win32_compat_batch208::open_machine_token(state, access as u32) {
        Ok(handle) => handle,
        Err(error) => return state.fail(teb, error, 0),
    };
    if let Err(error) = memory.write_u64(output, handle) {
        super::win32_compat_batch208::close_token_handle(state, handle);
        return Err(ExitReason::MemoryFault(error));
    }
    Ok(1)
}

pub(super) fn duplicate_token_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    token: u64,
    level: u64,
    output: u64,
) -> Result<u64, ExitReason> {
    // The second argument is the impersonation level
    // (SECURITY_IMPERSONATION_LEVEL), as in securitybaseapi.h — not an
    // access mask. The duplicate is a distinct closable handle.
    let handle =
        match super::win32_compat_batch208::duplicate_token_handle(state, token, level as u32) {
            Ok(handle) => handle,
            Err(error) => return state.fail(teb, error, 0),
        };
    if let Err(error) = memory.write_u64(output, handle) {
        super::win32_compat_batch208::close_token_handle(state, handle);
        return Err(ExitReason::MemoryFault(error));
    }
    Ok(1)
}

// Keep the documented ABI arguments explicit in the typed service bridge.
#[allow(clippy::too_many_arguments)]
pub(super) fn get_token_information_typed(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    token: u64,
    class: u64,
    output: u64,
    length: u64,
    return_length: u64,
) -> Result<u64, ExitReason> {
    if token != MACHINE_TOKEN {
        return super::win32_compat_batch208::information(
            state,
            memory,
            teb,
            token,
            class,
            output,
            length,
            return_length,
        );
    }
    if class != 1 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    const HEADER_SIZE: usize = 16;
    const RECORD_SIZE: usize = HEADER_SIZE + MACHINE_SID.len();
    let short = (length as u32) < RECORD_SIZE as u32;
    if !short {
        memory
            .check_write(output, RECORD_SIZE)
            .map_err(ExitReason::MemoryFault)?;
    }
    memory
        .write_u32(return_length, RECORD_SIZE as u32)
        .map_err(ExitReason::MemoryFault)?;
    if short {
        return state.fail(teb, ERROR_INSUFFICIENT_BUFFER, 0);
    }
    let mut record = [0; RECORD_SIZE];
    record[..8].copy_from_slice(&(output + HEADER_SIZE as u64).to_le_bytes());
    record[HEADER_SIZE..].copy_from_slice(&MACHINE_SID);
    memory
        .write_bytes(output, &record)
        .map_err(ExitReason::MemoryFault)?;
    Ok(1)
}

fn phoenix_account_text(
    memory: &crate::memory::GuestMemory,
    p: u64,
) -> Result<Option<String>, ExitReason> {
    if p == 0 {
        return Ok(None);
    }
    let mut units = Vec::new();
    for i in 0..1024u64 {
        let address = p.checked_add(2 * i).ok_or(ExitReason::MemoryFault(
            crate::memory::MemoryError::Overflow,
        ))?;
        let unit = memory.read_u16(address).map_err(ExitReason::MemoryFault)?;
        if unit == 0 {
            return Ok(String::from_utf16(&units).ok());
        }
        units.push(unit);
    }
    Ok(None)
}

pub(super) fn register_phoenix_account_lookup(
    registry: &mut crate::imports::ImportRegistry,
    state: &std::sync::Arc<ServicesState>,
) {
    use crate::imports::ServiceStatus;
    let state = std::sync::Arc::clone(state);
    registry.register_with_status(
        "api-ms-win-security-lsalookup-l2-1-0.dll",
        "LookupAccountNameW",
        ServiceStatus::Partial,
        move |a, c, m| {
            let teb = c.gs_base;
            if a.rdx == 0 || a.r9 == 0 {
                return state.fail(teb, 87, 0);
            }
            let domain = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            let domain_len = a.get(5, m).map_err(ExitReason::MemoryFault)?;
            let use_out = a.get(6, m).map_err(ExitReason::MemoryFault)?;
            if domain_len == 0 || use_out == 0 {
                return state.fail(teb, 87, 0);
            }
            if a.rcx != 0 {
                let Some(system) = phoenix_account_text(m, a.rcx)? else {
                    return state.fail(teb, 87, 0);
                };
                if !system.is_empty() && system != "." && !system.eq_ignore_ascii_case("XENORA") {
                    return state.fail(teb, 50, 0); // no remote domain lookup
                }
            }
            let Some(account) = phoenix_account_text(m, a.rdx)? else {
                return state.fail(teb, 87, 0);
            };
            if !["xenora", "xenora\\xenora", ".\\xenora"]
                .iter()
                .any(|n| account.eq_ignore_ascii_case(n))
            {
                return state.fail(teb, 1332, 0);
            }
            let cb = m.read_u32(a.r9).map_err(ExitReason::MemoryFault)?;
            let cch = m.read_u32(domain_len).map_err(ExitReason::MemoryFault)?;
            if (a.r8 == 0 && cb != 0) || (domain == 0 && cch != 0) {
                return state.fail(teb, 87, 0);
            }
            m.validate_access(a.r9, 4, "write")
                .map_err(ExitReason::MemoryFault)?;
            m.validate_access(domain_len, 4, "write")
                .map_err(ExitReason::MemoryFault)?;
            let sid_len = MACHINE_SID.len() as u32;
            let name = "XENORA"
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<u8>>();
            let need = (name.len() / 2) as u32;
            if cb < sid_len || cch < need {
                m.write_u32(a.r9, sid_len)
                    .map_err(ExitReason::MemoryFault)?;
                m.write_u32(domain_len, need)
                    .map_err(ExitReason::MemoryFault)?;
                return state.fail(teb, 122, 0);
            }
            m.validate_access(a.r8, sid_len as usize, "write")
                .map_err(ExitReason::MemoryFault)?;
            m.validate_access(domain, name.len(), "write")
                .map_err(ExitReason::MemoryFault)?;
            m.validate_access(use_out, 4, "write")
                .map_err(ExitReason::MemoryFault)?;
            m.write_bytes(a.r8, &MACHINE_SID)
                .map_err(ExitReason::MemoryFault)?;
            m.write_bytes(domain, &name)
                .map_err(ExitReason::MemoryFault)?;
            m.write_u32(a.r9, sid_len)
                .map_err(ExitReason::MemoryFault)?;
            m.write_u32(domain_len, need - 1)
                .map_err(ExitReason::MemoryFault)?;
            m.write_u32(use_out, 1).map_err(ExitReason::MemoryFault)?; // SidTypeUser
            Ok(1)
        },
    );
}
