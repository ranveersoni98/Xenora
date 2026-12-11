// SPDX-License-Identifier: GPL-3.0-or-later

//! User-mode CNG random generation and hashing.
//!
//! Random bytes come from the host entropy source. Hash digests are computed
//! by the established RustCrypto implementations already packaged as `sha2`,
//! `sha1` and `md-5`; expectations in tests are independent known answers.

use super::{ServicesState, fill_random};
mod asym209;
use crate::cpu::ExitReason;
use crate::memory::{DYNAMIC_BUDGET, GuestMemory};
pub(crate) use asym209::register as register_asym209;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_PROVIDERS: usize = 64;
const MAX_HASHES: usize = 128;
const MAX_NAME_UNITS: u64 = 256;
const OBJECT_LENGTH: u32 = 128;

const BCRYPT_RNG_ALG_HANDLE: u64 = 0x81;
const BCRYPT_RNG_USE_ENTROPY_IN_BUFFER: u32 = 0x1;
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x2;
const BCRYPT_HASH_REUSABLE_FLAG: u32 = 0x20;
const BCRYPT_ALG_HANDLE_HMAC_FLAG: u32 = 0x8;
const MAX_SECRET_BYTES: usize = 65_536;

const STATUS_SUCCESS: u32 = 0;
const STATUS_UNSUCCESSFUL: u32 = 0xC000_0001;
const STATUS_INVALID_HANDLE: u32 = 0xC000_0008;
const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
const STATUS_NO_MEMORY: u32 = 0xC000_0017;
const STATUS_BUFFER_TOO_SMALL: u32 = 0xC000_0023;
const STATUS_NOT_SUPPORTED: u32 = 0xC000_00BB;
const STATUS_PROCESS_IS_TERMINATING: u32 = 0xC000_010A;
const STATUS_NOT_FOUND: u32 = 0xC000_0225;

static NEXT_PROVIDER: AtomicU64 = AtomicU64::new(0x4243_5259_0000_0004);
static NEXT_HASH: AtomicU64 = AtomicU64::new(0x4841_5348_0000_0004);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CngAlgorithm {
    Rng,
    Md5,
    Sha1,
    Sha256,
    Sha384,
    Sha512,
    EcdsaP256,
}

impl CngAlgorithm {
    fn name(self) -> &'static str {
        match self {
            Self::Rng => "RNG",
            Self::EcdsaP256 => "ECDSA_P256",
            Self::Md5 => "MD5",
            Self::Sha1 => "SHA1",
            Self::Sha256 => "SHA256",
            Self::Sha384 => "SHA384",
            Self::Sha512 => "SHA512",
        }
    }

    fn digest_length(self) -> u32 {
        match self {
            Self::Md5 => 16,
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
            Self::Rng | Self::EcdsaP256 => 0,
        }
    }

    fn block_length(self) -> u32 {
        match self {
            Self::Md5 | Self::Sha1 | Self::Sha256 => 64,
            Self::Sha384 | Self::Sha512 => 128,
            Self::Rng | Self::EcdsaP256 => 0,
        }
    }
}

#[derive(Clone)]
enum DigestState {
    Md5(md5::Md5),
    Sha1(sha1::Sha1),
    Sha256(sha2::Sha256),
    Sha384(sha2::Sha384),
    Sha512(sha2::Sha512),
    HmacMd5(hmac::Hmac<md5::Md5>),
    HmacSha1(hmac::Hmac<sha1::Sha1>),
    HmacSha256(hmac::Hmac<sha2::Sha256>),
    HmacSha384(hmac::Hmac<sha2::Sha384>),
    HmacSha512(hmac::Hmac<sha2::Sha512>),
}

impl DigestState {
    fn new(algorithm: CngAlgorithm, hmac_enabled: bool, key: &[u8]) -> Option<Self> {
        use digest::Digest;
        use hmac::Mac;
        if algorithm.digest_length() == 0 {
            return None;
        }
        if hmac_enabled {
            return Some(match algorithm {
                CngAlgorithm::Md5 => {
                    Self::HmacMd5(<hmac::Hmac<md5::Md5> as Mac>::new_from_slice(key).ok()?)
                }
                CngAlgorithm::Sha1 => {
                    Self::HmacSha1(<hmac::Hmac<sha1::Sha1> as Mac>::new_from_slice(key).ok()?)
                }
                CngAlgorithm::Sha256 => {
                    Self::HmacSha256(<hmac::Hmac<sha2::Sha256> as Mac>::new_from_slice(key).ok()?)
                }
                CngAlgorithm::Sha384 => {
                    Self::HmacSha384(<hmac::Hmac<sha2::Sha384> as Mac>::new_from_slice(key).ok()?)
                }
                CngAlgorithm::Sha512 => {
                    Self::HmacSha512(<hmac::Hmac<sha2::Sha512> as Mac>::new_from_slice(key).ok()?)
                }
                CngAlgorithm::Rng | CngAlgorithm::EcdsaP256 => unreachable!("non-hash algorithm"),
            });
        }
        Some(match algorithm {
            CngAlgorithm::Md5 => Self::Md5(md5::Md5::new()),
            CngAlgorithm::Sha1 => Self::Sha1(sha1::Sha1::new()),
            CngAlgorithm::Sha256 => Self::Sha256(sha2::Sha256::new()),
            CngAlgorithm::Sha384 => Self::Sha384(sha2::Sha384::new()),
            CngAlgorithm::Sha512 => Self::Sha512(sha2::Sha512::new()),
            CngAlgorithm::Rng | CngAlgorithm::EcdsaP256 => unreachable!("non-hash algorithm"),
        })
    }

    fn update(&mut self, bytes: &[u8]) {
        use digest::Digest;
        use hmac::Mac;
        match self {
            Self::Md5(digest) => digest.update(bytes),
            Self::Sha1(digest) => digest.update(bytes),
            Self::Sha256(digest) => digest.update(bytes),
            Self::Sha384(digest) => digest.update(bytes),
            Self::Sha512(digest) => digest.update(bytes),
            Self::HmacMd5(mac) => Mac::update(mac, bytes),
            Self::HmacSha1(mac) => Mac::update(mac, bytes),
            Self::HmacSha256(mac) => Mac::update(mac, bytes),
            Self::HmacSha384(mac) => Mac::update(mac, bytes),
            Self::HmacSha512(mac) => Mac::update(mac, bytes),
        }
    }

    fn finish(&self) -> Vec<u8> {
        use digest::Digest;
        use hmac::Mac;
        match self {
            Self::Md5(digest) => digest.clone().finalize().to_vec(),
            Self::Sha1(digest) => digest.clone().finalize().to_vec(),
            Self::Sha256(digest) => digest.clone().finalize().to_vec(),
            Self::Sha384(digest) => digest.clone().finalize().to_vec(),
            Self::Sha512(digest) => digest.clone().finalize().to_vec(),
            Self::HmacMd5(mac) => Mac::finalize(mac.clone()).into_bytes().to_vec(),
            Self::HmacSha1(mac) => Mac::finalize(mac.clone()).into_bytes().to_vec(),
            Self::HmacSha256(mac) => Mac::finalize(mac.clone()).into_bytes().to_vec(),
            Self::HmacSha384(mac) => Mac::finalize(mac.clone()).into_bytes().to_vec(),
            Self::HmacSha512(mac) => Mac::finalize(mac.clone()).into_bytes().to_vec(),
        }
    }
}

struct Provider {
    algorithm: CngAlgorithm,
    reusable: bool,
    hmac: bool,
}

struct HashObject {
    algorithm: CngAlgorithm,
    hmac: bool,
    key: Vec<u8>,
    digest: DigestState,
    reusable: bool,
    finished: bool,
    object_memory: Option<(u64, u32)>,
}

#[derive(Default)]
pub(crate) struct CngState {
    providers: BTreeMap<u64, Provider>,
    hashes: BTreeMap<u64, HashObject>,
    keys209: BTreeMap<u64, asym209::Key209>,
}

fn status(code: u32) -> Result<u64, ExitReason> {
    Ok(u64::from(code))
}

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

fn algorithm_name(name: &str) -> Option<CngAlgorithm> {
    match name {
        "RNG" => Some(CngAlgorithm::Rng),
        "ECDSA_P256" => Some(CngAlgorithm::EcdsaP256),
        "MD5" => Some(CngAlgorithm::Md5),
        "SHA1" => Some(CngAlgorithm::Sha1),
        "SHA256" => Some(CngAlgorithm::Sha256),
        "SHA384" => Some(CngAlgorithm::Sha384),
        "SHA512" => Some(CngAlgorithm::Sha512),
        _ => None,
    }
}

fn next_token(counter: &AtomicU64) -> Result<u64, u32> {
    counter
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            next.checked_add(4)
        })
        .map_err(|_| STATUS_NO_MEMORY)
}

fn provider(state: &CngState, handle: u64) -> Result<&Provider, u32> {
    state.providers.get(&handle).ok_or(STATUS_INVALID_HANDLE)
}

fn object_property(algorithm: CngAlgorithm, property: &str) -> Option<Vec<u8>> {
    let dword = |value: u32| Some(value.to_le_bytes().to_vec());
    match property {
        "HashDigestLength" if algorithm.digest_length() != 0 => dword(algorithm.digest_length()),
        "HashBlockLength" if algorithm.block_length() != 0 => dword(algorithm.block_length()),
        "ObjectLength" if algorithm.digest_length() != 0 => dword(OBJECT_LENGTH),
        "KeyLength" if algorithm == CngAlgorithm::EcdsaP256 => dword(256),
        "KeyLengths" if algorithm == CngAlgorithm::EcdsaP256 => Some(
            [256u32, 256, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
        ),
        "AlgorithmName" => Some(
            algorithm
                .name()
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect(),
        ),
        _ => None,
    }
}

fn exiting(state: &ServicesState) -> bool {
    state
        .exit_status
        .lock()
        .expect("guest exit status")
        .is_some()
}

/// BCryptOpenAlgorithmProvider opens the documented RNG and hash algorithms.
pub(crate) fn bcrypt_open_algorithm_provider_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    output: u64,
    algorithm_address: u64,
    implementation_address: u64,
    flags: u64,
) -> Result<u64, ExitReason> {
    if exiting(state) {
        return status(STATUS_PROCESS_IS_TERMINATING);
    }
    let mut cng = state.cng.lock().expect("CNG state");
    let result = (|| {
        if output == 0 || !memory.can_write(output, size_of::<u64>()) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let flags = flags as u32;
        if flags & !(BCRYPT_HASH_REUSABLE_FLAG | BCRYPT_ALG_HANDLE_HMAC_FLAG) != 0 {
            return Err(STATUS_NOT_SUPPORTED);
        }
        let algorithm_text = provider_name(memory, algorithm_address)?;
        let implementation = if implementation_address == 0 {
            None
        } else {
            Some(provider_name(memory, implementation_address)?)
        };
        let Some(algorithm) = algorithm_name(&algorithm_text) else {
            return Err(STATUS_NOT_FOUND);
        };
        if !matches!(
            implementation.as_deref(),
            None | Some("Microsoft Primitive Provider")
        ) {
            return Err(STATUS_NOT_FOUND);
        }
        if matches!(algorithm, CngAlgorithm::Rng | CngAlgorithm::EcdsaP256) && flags != 0 {
            return Err(STATUS_NOT_SUPPORTED);
        }
        if cng.providers.len() >= MAX_PROVIDERS {
            return Err(STATUS_NO_MEMORY);
        }
        let handle = next_token(&NEXT_PROVIDER)?;
        memory
            .write_u64(output, handle)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        cng.providers.insert(
            handle,
            Provider {
                algorithm,
                reusable: flags & BCRYPT_HASH_REUSABLE_FLAG != 0,
                hmac: flags & BCRYPT_ALG_HANDLE_HMAC_FLAG != 0,
            },
        );
        Ok(())
    })();
    status(result.err().unwrap_or(STATUS_SUCCESS))
}

/// BCryptGenRandom fills the buffer with real host entropy exactly as documented.
pub(crate) fn bcrypt_gen_random_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    provider_handle: u64,
    buffer: u64,
    length: u64,
    flags: u64,
) -> Result<u64, ExitReason> {
    if exiting(state) {
        return status(STATUS_PROCESS_IS_TERMINATING);
    }
    let cng = state.cng.lock().expect("CNG state");
    let result = (|| {
        let length = length as u32 as usize;
        let flags = flags as u32;
        let system_preferred = flags & BCRYPT_USE_SYSTEM_PREFERRED_RNG != 0;
        if flags & !(BCRYPT_RNG_USE_ENTROPY_IN_BUFFER | BCRYPT_USE_SYSTEM_PREFERRED_RNG) != 0
            || (system_preferred && provider_handle != 0)
            || length as u64 > DYNAMIC_BUDGET
            || buffer == 0
            || !memory.can_write(buffer, length)
        {
            return Err(STATUS_INVALID_PARAMETER);
        }
        if !system_preferred && provider_handle != BCRYPT_RNG_ALG_HANDLE {
            let opened = provider(&cng, provider_handle)?;
            if opened.algorithm != CngAlgorithm::Rng {
                return Err(STATUS_INVALID_HANDLE);
            }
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
    })();
    status(result.err().unwrap_or(STATUS_SUCCESS))
}

#[allow(clippy::too_many_arguments)] // Shared implementation preserves the documented BCrypt ABI.
fn create_hash_locked(
    cng: &mut CngState,
    memory: &mut GuestMemory,
    algorithm_handle: u64,
    object: u64,
    object_length: u32,
    secret: u64,
    secret_length: u32,
    flags: u64,
) -> Result<(u64, HashObject), u32> {
    if flags as u32 & !BCRYPT_HASH_REUSABLE_FLAG != 0 {
        return Err(STATUS_INVALID_PARAMETER);
    }
    let (algorithm, provider_reusable, hmac_enabled) = {
        let opened = provider(cng, algorithm_handle)?;
        (opened.algorithm, opened.reusable, opened.hmac)
    };
    if secret == 0 && secret_length != 0
        || secret_length as usize > MAX_SECRET_BYTES
        || !hmac_enabled && (secret != 0 || secret_length != 0)
    {
        return Err(STATUS_INVALID_PARAMETER);
    }
    let mut key = vec![0u8; secret_length as usize];
    if secret_length != 0 {
        memory
            .read_bytes(secret, &mut key)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
    }
    let Some(digest) = DigestState::new(algorithm, hmac_enabled, &key) else {
        return Err(STATUS_INVALID_PARAMETER);
    };
    if algorithm.digest_length() == 0 {
        return Err(STATUS_INVALID_HANDLE);
    }
    if (object == 0) != (object_length == 0) {
        return Err(STATUS_INVALID_PARAMETER);
    }
    let object_memory = if object == 0 {
        None
    } else {
        if object_length < OBJECT_LENGTH || !memory.can_write(object, object_length as usize) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        Some((object, object_length))
    };
    if cng.hashes.len() >= MAX_HASHES {
        return Err(STATUS_NO_MEMORY);
    }
    let handle = next_token(&NEXT_HASH)?;
    if let Some((object, _)) = object_memory {
        let mut marker = [0u8; OBJECT_LENGTH as usize];
        marker[..8].copy_from_slice(&handle.to_le_bytes());
        marker[8] = algorithm as u8;
        memory
            .write_bytes(object, &marker)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
    }
    Ok((
        handle,
        HashObject {
            algorithm,
            hmac: hmac_enabled,
            key,
            digest,
            reusable: provider_reusable || flags as u32 & BCRYPT_HASH_REUSABLE_FLAG != 0,
            finished: false,
            object_memory,
        },
    ))
}

/// BCryptCreateHash creates independent incremental hash state.
#[allow(clippy::too_many_arguments)] // Preserves the documented BCrypt ABI.
pub(crate) fn bcrypt_create_hash_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    algorithm_handle: u64,
    output: u64,
    object: u64,
    object_length: u32,
    secret: u64,
    secret_length: u32,
    flags: u64,
) -> Result<u64, ExitReason> {
    if exiting(state) {
        return status(STATUS_PROCESS_IS_TERMINATING);
    }
    let mut cng = state.cng.lock().expect("CNG state");
    let result = (|| {
        if output == 0 || !memory.can_write(output, 8) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        memory
            .write_u64(output, 0)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        let (handle, object) = create_hash_locked(
            &mut cng,
            memory,
            algorithm_handle,
            object,
            object_length,
            secret,
            secret_length,
            flags,
        )?;
        memory
            .write_u64(output, handle)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        cng.hashes.insert(handle, object);
        Ok(())
    })();
    status(result.err().unwrap_or(STATUS_SUCCESS))
}

/// BCryptHash performs one complete hash or MAC operation and always destroys its temporary object.
#[allow(clippy::too_many_arguments)] // Preserves the documented BCrypt ABI.
pub(crate) fn bcrypt_hash_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    algorithm_handle: u64,
    secret: u64,
    secret_length: u32,
    input: u64,
    input_length: u32,
    output: u64,
    output_length: u32,
) -> Result<u64, ExitReason> {
    if exiting(state) {
        return status(STATUS_PROCESS_IS_TERMINATING);
    }
    let mut cng = state.cng.lock().expect("CNG state");
    let result = (|| {
        if input == 0 && input_length != 0 || output == 0 {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let (_handle, mut object) = create_hash_locked(
            &mut cng,
            memory,
            algorithm_handle,
            0,
            0,
            secret,
            secret_length,
            0,
        )?;
        if output_length != object.algorithm.digest_length()
            || !memory.can_write(output, output_length as usize)
        {
            return Err(STATUS_INVALID_PARAMETER);
        }
        if input_length != 0 {
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(input_length as usize)
                .map_err(|_| STATUS_NO_MEMORY)?;
            bytes.resize(input_length as usize, 0);
            memory
                .read_bytes(input, &mut bytes)
                .map_err(|_| STATUS_INVALID_PARAMETER)?;
            object.digest.update(&bytes);
        }
        memory
            .write_bytes(output, &object.digest.finish())
            .map_err(|_| STATUS_INVALID_PARAMETER)
    })();
    status(result.err().unwrap_or(STATUS_SUCCESS))
}

/// BCryptDuplicateHash clones all state of an existing hash object at the point of duplication.
pub(crate) fn bcrypt_duplicate_hash_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    hash_handle: u64,
    output: u64,
    object: u64,
    object_length: u32,
    flags: u64,
) -> Result<u64, ExitReason> {
    if exiting(state) {
        return status(STATUS_PROCESS_IS_TERMINATING);
    }
    let mut cng = state.cng.lock().expect("CNG state");
    let result = (|| {
        if output == 0 || !memory.can_write(output, 8) || flags as u32 != 0 {
            return Err(STATUS_INVALID_PARAMETER);
        }
        memory
            .write_u64(output, 0)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        if (object == 0) != (object_length == 0) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let object_memory = if object == 0 {
            None
        } else {
            if object_length < OBJECT_LENGTH || !memory.can_write(object, object_length as usize) {
                return Err(STATUS_INVALID_PARAMETER);
            }
            Some((object, object_length))
        };
        let Some(source) = cng.hashes.get(&hash_handle) else {
            return Err(STATUS_INVALID_HANDLE);
        };
        if cng.hashes.len() >= MAX_HASHES {
            return Err(STATUS_NO_MEMORY);
        }
        let handle = next_token(&NEXT_HASH)?;
        let duplicate = HashObject {
            algorithm: source.algorithm,
            hmac: source.hmac,
            key: source.key.clone(),
            digest: source.digest.clone(),
            reusable: source.reusable,
            finished: source.finished,
            object_memory,
        };
        if let Some((object, _)) = object_memory {
            let mut marker = [0u8; OBJECT_LENGTH as usize];
            marker[..8].copy_from_slice(&handle.to_le_bytes());
            marker[8] = duplicate.algorithm as u8;
            memory
                .write_bytes(object, &marker)
                .map_err(|_| STATUS_INVALID_PARAMETER)?;
        }
        memory
            .write_u64(output, handle)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        cng.hashes.insert(handle, duplicate);
        Ok(())
    })();
    status(result.err().unwrap_or(STATUS_SUCCESS))
}

/// BCryptHashData appends bytes to a live incremental hash.
pub(crate) fn bcrypt_hash_data_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    hash_handle: u64,
    input: u64,
    input_length: u32,
    flags: u64,
) -> Result<u64, ExitReason> {
    if exiting(state) {
        return status(STATUS_PROCESS_IS_TERMINATING);
    }
    let mut cng = state.cng.lock().expect("CNG state");
    let result = (|| {
        if flags as u32 != 0 || (input == 0 && input_length != 0) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let object = cng
            .hashes
            .get_mut(&hash_handle)
            .ok_or(STATUS_INVALID_HANDLE)?;
        if object.finished {
            return Err(STATUS_INVALID_HANDLE);
        }
        if input_length != 0 {
            let mut bytes = vec![0u8; input_length as usize];
            memory
                .read_bytes(input, &mut bytes)
                .map_err(|_| STATUS_INVALID_PARAMETER)?;
            object.digest.update(&bytes);
        }
        Ok(())
    })();
    status(result.err().unwrap_or(STATUS_SUCCESS))
}

/// BCryptFinishHash writes the exact digest length and ends non-reusable state.
pub(crate) fn bcrypt_finish_hash_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    hash_handle: u64,
    output: u64,
    output_length: u32,
    flags: u64,
) -> Result<u64, ExitReason> {
    if exiting(state) {
        return status(STATUS_PROCESS_IS_TERMINATING);
    }
    let mut cng = state.cng.lock().expect("CNG state");
    let result = (|| {
        if flags as u32 != 0 || output == 0 {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let object = cng
            .hashes
            .get_mut(&hash_handle)
            .ok_or(STATUS_INVALID_HANDLE)?;
        if object.finished {
            return Err(STATUS_INVALID_HANDLE);
        }
        let length = object.algorithm.digest_length();
        if output_length != length || !memory.can_write(output, length as usize) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let digest = object.digest.finish();
        memory
            .write_bytes(output, &digest)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        if object.reusable {
            object.digest = DigestState::new(object.algorithm, object.hmac, &object.key)
                .ok_or(STATUS_INVALID_PARAMETER)?;
        } else {
            object.finished = true;
        }
        Ok(())
    })();
    status(result.err().unwrap_or(STATUS_SUCCESS))
}

/// BCryptDestroyHash destroys one hash handle and scrubs caller-supplied object memory.
pub(crate) fn bcrypt_destroy_hash_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    hash_handle: u64,
) -> Result<u64, ExitReason> {
    if exiting(state) {
        return status(STATUS_PROCESS_IS_TERMINATING);
    }
    let mut cng = state.cng.lock().expect("CNG state");
    let Some(object) = cng.hashes.remove(&hash_handle) else {
        return status(STATUS_INVALID_HANDLE);
    };
    if let Some((address, length)) = object.object_memory {
        let _ = memory.write_bytes(address, &vec![0; length as usize]);
    }
    status(STATUS_SUCCESS)
}

/// BCryptGetProperty reports documented hash object properties.
#[allow(clippy::too_many_arguments)] // Preserves the documented BCrypt ABI.
pub(crate) fn bcrypt_get_property_typed(
    state: &ServicesState,
    memory: &mut GuestMemory,
    object_handle: u64,
    property_address: u64,
    output: u64,
    output_length: u32,
    result_length: u64,
    flags: u64,
) -> Result<u64, ExitReason> {
    if exiting(state) {
        return status(STATUS_PROCESS_IS_TERMINATING);
    }
    let cng = state.cng.lock().expect("CNG state");
    let result = (|| {
        if flags as u32 != 0 || result_length == 0 || !memory.can_write(result_length, 4) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        memory
            .write_u32(result_length, 0)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        let property = provider_name(memory, property_address)?;
        let algorithm = if let Some(opened) = cng.providers.get(&object_handle) {
            opened.algorithm
        } else if cng.keys209.contains_key(&object_handle) {
            CngAlgorithm::EcdsaP256
        } else if let Some(object) = cng.hashes.get(&object_handle) {
            object.algorithm
        } else {
            return Err(STATUS_INVALID_HANDLE);
        };
        let Some(value) = object_property(algorithm, &property) else {
            return Err(STATUS_NOT_SUPPORTED);
        };
        memory
            .write_u32(result_length, value.len() as u32)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        if output == 0 {
            return Ok(());
        }
        if output_length < value.len() as u32 {
            return Err(STATUS_BUFFER_TOO_SMALL);
        }
        if !memory.can_write(output, value.len()) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        memory
            .write_bytes(output, &value)
            .map_err(|_| STATUS_INVALID_PARAMETER)
    })();
    status(result.err().unwrap_or(STATUS_SUCCESS))
}

/// BCryptCloseAlgorithmProvider ends the provider's life exactly as documented.
pub(crate) fn bcrypt_close_algorithm_provider_typed(
    state: &ServicesState,
    provider_handle: u64,
    flags: u64,
) -> Result<u64, ExitReason> {
    if exiting(state) {
        return status(STATUS_PROCESS_IS_TERMINATING);
    }
    let mut cng = state.cng.lock().expect("CNG state");
    if flags as u32 != 0 {
        return status(STATUS_INVALID_PARAMETER);
    }
    if cng.providers.remove(&provider_handle).is_none() {
        return status(STATUS_INVALID_HANDLE);
    }
    status(STATUS_SUCCESS)
}
