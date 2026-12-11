// SPDX-License-Identifier: GPL-3.0-or-later

//! Process-local asymmetric key and secret handles for the typed CNG adapters.

use super::{
    CngAlgorithm, CngState, STATUS_BUFFER_TOO_SMALL, STATUS_DATA_ERROR, STATUS_INVALID_HANDLE,
    STATUS_INVALID_PARAMETER, STATUS_NO_MEMORY, STATUS_NOT_SUPPORTED, STATUS_SUCCESS,
    STATUS_UNSUCCESSFUL, exiting, next_token, provider, provider_name, status,
};
/// NTSTATUS the batch-209 contract pins for operations in the wrong key state:
/// export or signing with an unfinalized key, a second finalization, or
/// signing without private material.
const INVALID_STATE: u32 = 0xc0000184;
use crate::cpu::ExitReason;
use crate::memory::GuestMemory;
use crate::runtime::ServiceContext;
use crate::services::ServicesState;
use std::sync::atomic::AtomicU64;
use xenora_cng::{Algorithm, Error, Hash, Key, blobs, kdf};

pub(crate) const INVALID_SIGNATURE: u32 = 0xc000_a000;
const MAX_HANDLES: usize = 128;
const MAX_BYTES: usize = 1 << 20;
const MAX_DERIVED: usize = 65536;
const PAD_PKCS1: u32 = 2;
const PAD_OAEP: u32 = 4;
const PAD_PSS: u32 = 8;

static NEXT_PAIR: AtomicU64 = AtomicU64::new(0x434e_474b_0000_0004);
static NEXT_SECRET: AtomicU64 = AtomicU64::new(0x434e_4753_0000_0004);

pub(super) struct Pair {
    pub algorithm: Algorithm,
    pub bits: u32,
    pub material: Option<Key>,
}

pub(crate) struct Agreed {
    pub bytes: Vec<u8>,
    pub algorithm: Algorithm,
    hash: Option<Hash>,
    prk: Option<Vec<u8>>,
}

impl Agreed {
    pub(crate) fn new(bytes: Vec<u8>, algorithm: Algorithm) -> Self {
        Self {
            bytes,
            algorithm,
            hash: None,
            prk: None,
        }
    }
}

impl Drop for Agreed {
    fn drop(&mut self) {
        super::secret::wipe(&mut self.bytes);
        if let Some(prk) = &mut self.prk {
            super::secret::wipe(prk);
        }
    }
}

pub(crate) fn map_error(error: Error) -> u32 {
    match error {
        Error::InvalidSignature => INVALID_SIGNATURE,
        Error::InvalidPadding | Error::AuthenticationFailed => STATUS_DATA_ERROR,
        Error::InvalidKey | Error::InvalidEncoding | Error::InvalidInput => {
            STATUS_INVALID_PARAMETER
        }
        Error::Unsupported => STATUS_NOT_SUPPORTED,
        Error::Limit => STATUS_NO_MEMORY,
        Error::Entropy => STATUS_UNSUCCESSFUL,
        Error::State => STATUS_INVALID_HANDLE,
    }
}

pub(crate) fn entropy(output: &mut [u8]) -> xenora_cng::Result<()> {
    super::fill_random(output).map_err(|_| Error::Entropy)
}

pub(crate) fn read_name(memory: &GuestMemory, address: u64) -> Result<String, u32> {
    provider_name(memory, address)
}

pub(crate) fn read_bytes(memory: &GuestMemory, address: u64, len: u32) -> Result<Vec<u8>, u32> {
    let len = len as usize;
    if len > MAX_BYTES || (len != 0 && (address == 0 || !memory.can_read(address, len))) {
        return Err(STATUS_INVALID_PARAMETER);
    }
    let mut result = vec![0; len];
    if len != 0 {
        memory
            .read_bytes(address, &mut result)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
    }
    Ok(result)
}

pub(crate) fn write_result(
    memory: &mut GuestMemory,
    output: u64,
    capacity: u32,
    result: u64,
    bytes: &[u8],
) -> Result<(), u32> {
    if query_output(memory, output, capacity, result, bytes.len())? {
        return Ok(());
    }
    if !bytes.is_empty() {
        memory
            .write_bytes(output, bytes)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
    }
    Ok(())
}

/// Publish required size and validate output without carrying out a randomized operation.
fn query_output(
    memory: &mut GuestMemory,
    output: u64,
    capacity: u32,
    result: u64,
    required: usize,
) -> Result<bool, u32> {
    if result == 0 || !memory.can_write(result, 4) || required > u32::MAX as usize {
        return Err(STATUS_INVALID_PARAMETER);
    }
    memory
        .write_u32(result, required as u32)
        .map_err(|_| STATUS_INVALID_PARAMETER)?;
    if output == 0 {
        return Ok(true);
    }
    if (capacity as usize) < required {
        return Err(STATUS_BUFFER_TOO_SMALL);
    }
    if required != 0 && !memory.can_write(output, required) {
        return Err(STATUS_INVALID_PARAMETER);
    }
    Ok(false)
}

fn read_pointer(memory: &GuestMemory, address: u64, offset: u64) -> Result<u64, u32> {
    if address == 0 {
        return Err(STATUS_INVALID_PARAMETER);
    }
    memory
        .read_u64(
            address
                .checked_add(offset)
                .ok_or(STATUS_INVALID_PARAMETER)?,
        )
        .map_err(|_| STATUS_INVALID_PARAMETER)
}

fn read_dword(memory: &GuestMemory, address: u64, offset: u64) -> Result<u32, u32> {
    if address == 0 {
        return Err(STATUS_INVALID_PARAMETER);
    }
    memory
        .read_u32(
            address
                .checked_add(offset)
                .ok_or(STATUS_INVALID_PARAMETER)?,
        )
        .map_err(|_| STATUS_INVALID_PARAMETER)
}

fn read_hash(memory: &GuestMemory, pointer: u64) -> Result<Hash, u32> {
    Hash::from_name(&read_name(memory, pointer)?).ok_or(STATUS_NOT_SUPPORTED)
}

fn hash_from_digest(digest: &[u8]) -> Result<Hash, u32> {
    match digest.len() {
        20 => Ok(Hash::Sha1),
        32 => Ok(Hash::Sha256),
        48 => Ok(Hash::Sha384),
        64 => Ok(Hash::Sha512),
        _ => Err(STATUS_INVALID_PARAMETER),
    }
}

enum Signing {
    Ecdsa(Hash),
    Pkcs1(Hash),
    Pss(Hash, usize),
}

fn signing(
    memory: &GuestMemory,
    algorithm: Algorithm,
    padding: u64,
    flags: u32,
    digest: &[u8],
) -> Result<Signing, u32> {
    if !algorithm.allows_signing() {
        return Err(STATUS_NOT_SUPPORTED);
    }
    if algorithm == Algorithm::Rsa {
        let hash = read_hash(memory, read_pointer(memory, padding, 0)?)?;
        if digest.len() != hash.len() {
            return Err(STATUS_INVALID_PARAMETER);
        }
        match flags {
            PAD_PKCS1 => Ok(Signing::Pkcs1(hash)),
            PAD_PSS => Ok(Signing::Pss(hash, read_dword(memory, padding, 8)? as usize)),
            _ => Err(STATUS_NOT_SUPPORTED),
        }
    } else if flags == 0 && padding == 0 {
        Ok(Signing::Ecdsa(hash_from_digest(digest)?))
    } else {
        Err(STATUS_INVALID_PARAMETER)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SignatureCall {
    pub padding: u64,
    pub digest: u64,
    pub digest_len: u32,
    pub signature: u64,
    pub signature_len: u32,
    pub result: u64,
    pub flags: u32,
}

pub(crate) fn sign(
    memory: &mut GuestMemory,
    key: &Key,
    algorithm: Algorithm,
    call: SignatureCall,
) -> Result<(), u32> {
    if !key.has_private() {
        return Err(INVALID_STATE);
    }
    let digest = read_bytes(memory, call.digest, call.digest_len)?;
    let mode = signing(memory, algorithm, call.padding, call.flags, &digest)?;
    let length = match (&mode, key) {
        (Signing::Ecdsa(_), Key::Ec(_)) => (key.bits() / 4) as usize,
        (Signing::Pkcs1(_), Key::Rsa(rsa)) => rsa.n.len(),
        (Signing::Pss(hash, len), Key::Rsa(rsa))
            if *len <= rsa.n.len().saturating_sub(hash.len() + 2) =>
        {
            rsa.n.len()
        }
        _ => return Err(STATUS_INVALID_PARAMETER),
    };
    if query_output(
        memory,
        call.signature,
        call.signature_len,
        call.result,
        length,
    )? {
        return Ok(());
    }
    let signature = match (mode, key) {
        (Signing::Ecdsa(hash), Key::Ec(ec)) => ec.sign_digest(hash, &digest),
        (Signing::Pkcs1(hash), Key::Rsa(rsa)) => rsa.sign_pkcs1(hash, &digest),
        (Signing::Pss(hash, len), Key::Rsa(rsa)) => {
            let mut salt = vec![0; len];
            entropy(&mut salt).map_err(map_error)?;
            rsa.sign_pss(hash, &digest, &salt)
        }
        _ => return Err(STATUS_INVALID_PARAMETER),
    }
    .map_err(map_error)?;
    if signature.len() != length {
        return Err(STATUS_DATA_ERROR);
    }
    memory
        .write_bytes(call.signature, &signature)
        .map_err(|_| STATUS_INVALID_PARAMETER)
}

pub(crate) fn verify(
    memory: &GuestMemory,
    key: &Key,
    algorithm: Algorithm,
    call: SignatureCall,
) -> Result<(), u32> {
    let digest = read_bytes(memory, call.digest, call.digest_len)?;
    let signature = read_bytes(memory, call.signature, call.signature_len)?;
    let mode = signing(memory, algorithm, call.padding, call.flags, &digest)?;
    match (mode, key) {
        (Signing::Ecdsa(_), Key::Ec(ec)) => {
            if ec.verify_digest(&digest, &signature).map_err(map_error)? {
                Ok(())
            } else {
                Err(INVALID_SIGNATURE)
            }
        }
        (Signing::Pkcs1(hash), Key::Rsa(rsa)) => rsa
            .verify_pkcs1(hash, &digest, &signature)
            .map_err(|_| INVALID_SIGNATURE),
        (Signing::Pss(hash, len), Key::Rsa(rsa)) => rsa
            .verify_pss(hash, &digest, &signature, len)
            .map_err(|_| INVALID_SIGNATURE),
        _ => Err(STATUS_INVALID_PARAMETER),
    }
}

enum Encryption {
    Pkcs1,
    Oaep(Hash, Vec<u8>),
}

fn encryption(memory: &GuestMemory, padding: u64, flags: u32) -> Result<Encryption, u32> {
    match flags {
        PAD_PKCS1 if padding == 0 => Ok(Encryption::Pkcs1),
        PAD_OAEP => {
            let hash = read_hash(memory, read_pointer(memory, padding, 0)?)?;
            let label = read_bytes(
                memory,
                read_pointer(memory, padding, 8)?,
                read_dword(memory, padding, 16)?,
            )?;
            Ok(Encryption::Oaep(hash, label))
        }
        _ => Err(STATUS_NOT_SUPPORTED),
    }
}

#[derive(Clone, Copy)]
pub(crate) struct EncryptionCall {
    pub input: u64,
    pub input_len: u32,
    pub padding: u64,
    pub output: u64,
    pub output_len: u32,
    pub result: u64,
    pub flags: u32,
}

pub(crate) fn rsa_crypt(
    memory: &mut GuestMemory,
    key: &Key,
    call: EncryptionCall,
    decrypt: bool,
) -> Result<(), u32> {
    let Key::Rsa(rsa) = key else {
        return Err(STATUS_NOT_SUPPORTED);
    };
    if decrypt && !key.has_private() {
        return Err(STATUS_INVALID_HANDLE);
    }
    let input = read_bytes(memory, call.input, call.input_len)?;
    let mode = encryption(memory, call.padding, call.flags)?;
    if !decrypt {
        let overhead = match &mode {
            Encryption::Pkcs1 => 11,
            Encryption::Oaep(hash, _) => 2 * hash.len() + 2,
        };
        if input.len() > rsa.n.len().saturating_sub(overhead) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        if query_output(
            memory,
            call.output,
            call.output_len,
            call.result,
            rsa.n.len(),
        )? {
            return Ok(());
        }
    } else if input.len() != rsa.n.len() {
        return Err(STATUS_DATA_ERROR);
    }
    let bytes = match (mode, decrypt) {
        (Encryption::Pkcs1, false) => rsa.encrypt_pkcs1(&input, &mut entropy),
        (Encryption::Pkcs1, true) => rsa.decrypt_pkcs1(&input),
        (Encryption::Oaep(hash, label), false) => {
            let mut seed = vec![0; hash.len()];
            entropy(&mut seed).map_err(map_error)?;
            rsa.encrypt_oaep(hash, &input, &label, &seed)
        }
        (Encryption::Oaep(hash, label), true) => rsa.decrypt_oaep(hash, &input, &label),
    }
    .map_err(|error| {
        if decrypt {
            STATUS_DATA_ERROR
        } else {
            map_error(error)
        }
    })?;
    write_result(memory, call.output, call.output_len, call.result, &bytes)
}

pub(crate) fn agree(private: &Key, public: &Key, algorithm: Algorithm) -> Result<Agreed, u32> {
    if !algorithm.allows_agreement() || !private.has_private() || !public.compatible(algorithm) {
        return Err(STATUS_INVALID_PARAMETER);
    }
    match (private, public) {
        (Key::Ec(private), Key::Ec(public)) => private
            .agree(public)
            .map(|bytes| Agreed::new(bytes, algorithm))
            .map_err(map_error),
        _ => Err(STATUS_NOT_SUPPORTED),
    }
}

/// Read the documented Win64 BCryptBufferDesc and its checked buffer array.
pub(crate) fn parameters(memory: &GuestMemory, list: u64) -> Result<Vec<(u32, Vec<u8>)>, u32> {
    if list == 0 {
        return Ok(Vec::new());
    }
    let version = read_dword(memory, list, 0)?;
    let count = read_dword(memory, list, 4)?;
    let buffers = read_pointer(memory, list, 8)?;
    if version != 0 || count > 64 || (count != 0 && buffers == 0) {
        return Err(STATUS_INVALID_PARAMETER);
    }
    let mut result = Vec::with_capacity(count as usize);
    let mut total = 0usize;
    for i in 0..count {
        let address = buffers
            .checked_add(u64::from(i) * 16)
            .ok_or(STATUS_INVALID_PARAMETER)?;
        let size = read_dword(memory, address, 0)?;
        let kind = read_dword(memory, address, 4)?;
        let data = read_pointer(memory, address, 8)?;
        // Secret handles embedded in buffers are distinct from byte spans.
        if kind == 6 {
            return Err(STATUS_NOT_SUPPORTED);
        }
        total = total
            .checked_add(size as usize)
            .ok_or(STATUS_INVALID_PARAMETER)?;
        if total > MAX_BYTES {
            return Err(STATUS_INVALID_PARAMETER);
        }
        result.push((kind, read_bytes(memory, data, size)?));
    }
    Ok(result)
}

fn one(params: &[(u32, Vec<u8>)], kind: u32) -> Result<Option<&[u8]>, u32> {
    let mut values = params.iter().filter(|(which, _)| *which == kind);
    let result = values.next().map(|(_, value)| value.as_slice());
    if values.next().is_some() {
        Err(STATUS_INVALID_PARAMETER)
    } else {
        Ok(result)
    }
}

fn hash_name(bytes: &[u8]) -> Result<Hash, u32> {
    if bytes.len() < 2 || !bytes.len().is_multiple_of(2) || !bytes.ends_with(&[0, 0]) {
        return Err(STATUS_INVALID_PARAMETER);
    }
    let units: Vec<_> = bytes[..bytes.len() - 2]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();
    Hash::from_name(&String::from_utf16(&units).map_err(|_| STATUS_INVALID_PARAMETER)?)
        .ok_or(STATUS_NOT_SUPPORTED)
}

fn allowed(params: &[(u32, Vec<u8>)], kinds: &[u32]) -> Result<(), u32> {
    if params.iter().any(|(kind, _)| !kinds.contains(kind)) {
        Err(STATUS_NOT_SUPPORTED)
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DeriveCall {
    pub kdf: u64,
    pub params: u64,
    pub output: u64,
    pub length: u32,
    pub result: u64,
    pub flags: u32,
}

pub(crate) fn derive(
    memory: &mut GuestMemory,
    secret: &Agreed,
    call: DeriveCall,
) -> Result<(), u32> {
    let algorithm = read_name(memory, call.kdf)?;
    let params = parameters(memory, call.params)?;
    let hash_parameter = one(&params, 0)?.map(hash_name).transpose()?;
    let optional = |kind| one(&params, kind).map(|value| value.unwrap_or(&[]));
    let mut len = call.length as usize;
    if let Some(value) = one(&params, 0x12)? {
        let bits = u32::from_le_bytes(value.try_into().map_err(|_| STATUS_INVALID_PARAMETER)?);
        if bits == 0 || !bits.is_multiple_of(8) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let requested = (bits / 8) as usize;
        if len != 0 && len != requested {
            return Err(STATUS_INVALID_PARAMETER);
        }
        len = requested;
    }
    if len > MAX_DERIVED || (call.flags != 0 && !(algorithm == "HMAC" && call.flags == 1)) {
        return Err(STATUS_INVALID_PARAMETER);
    }
    let output = match algorithm.as_str() {
        "HASH" | "HMAC" => {
            allowed(&params, &[0, 1, 2, 3])?;
            if algorithm == "HASH" && one(&params, 3)?.is_some() {
                return Err(STATUS_INVALID_PARAMETER);
            }
            let hash = hash_parameter.unwrap_or(Hash::Sha1);
            let mut content = Vec::new();
            for (_, value) in params.iter().filter(|(kind, _)| *kind == 1) {
                content.extend(value);
            }
            content.extend(&secret.bytes);
            for (_, value) in params.iter().filter(|(kind, _)| *kind == 2) {
                content.extend(value);
            }
            let mut output = if algorithm == "HASH" {
                hash.digest(&content)
            } else {
                let key = one(&params, 3)?;
                if call.flags == 1 && key.is_some() {
                    return Err(STATUS_INVALID_PARAMETER);
                }
                let key = if call.flags == 1 {
                    secret.bytes.as_slice()
                } else {
                    key.unwrap_or(&[])
                };
                hash.hmac(key, &content)
            };
            if call.output != 0 {
                output.truncate(len.min(output.len()));
            }
            output
        }
        "HKDF" => {
            allowed(&params, &[0x12, 0x14])?;
            let hash = secret.hash.ok_or(STATUS_INVALID_PARAMETER)?;
            let prk = secret.prk.as_ref().ok_or(STATUS_INVALID_PARAMETER)?;
            if len == 0 {
                len = hash.len();
            }
            kdf::hkdf_expand(hash, prk, optional(0x14)?, len).map_err(map_error)?
        }
        "SP800_56A_CONCAT" => {
            allowed(&params, &[0, 8, 9, 10, 11, 12, 0x12])?;
            let hash = if secret.algorithm == Algorithm::EcdhP384 {
                Hash::Sha384
            } else {
                Hash::Sha256
            };
            if hash_parameter.is_some_and(|requested| requested != hash) {
                return Err(STATUS_INVALID_PARAMETER);
            }
            if len == 0 {
                len = hash.len();
            }
            let mut info = Vec::new();
            for kind in 8..=12 {
                match one(&params, kind)? {
                    Some(value) => info.extend(value),
                    None if kind <= 10 => return Err(STATUS_INVALID_PARAMETER),
                    None => {}
                }
            }
            kdf::concat(hash, &secret.bytes, &info, len).map_err(map_error)?
        }
        // A synthetic convenience for sharing the same agreement output with
        // the counter-mode KDF provider; parameter encodings follow BCryptBuffer.
        "SP800_108_CTR_HMAC" => {
            allowed(&params, &[0, 13, 14, 0x12])?;
            let hash = hash_parameter.unwrap_or(Hash::Sha256);
            if len == 0 {
                len = hash.len();
            }
            let label = one(&params, 13)?.ok_or(STATUS_INVALID_PARAMETER)?;
            let context = one(&params, 14)?.ok_or(STATUS_INVALID_PARAMETER)?;
            kdf::counter_hmac(hash, &secret.bytes, label, context, len).map_err(map_error)?
        }
        _ => return Err(STATUS_NOT_SUPPORTED),
    };
    write_result(memory, call.output, call.length, call.result, &output)
}

pub(crate) fn set_secret_property(
    memory: &GuestMemory,
    secret: &mut Agreed,
    name: &str,
    input: u64,
    length: u32,
) -> Result<(), u32> {
    if secret.prk.is_some() {
        return Err(STATUS_INVALID_PARAMETER);
    }
    match name {
        "HkdfHashAlgorithm" => {
            secret.hash = Some(hash_name(&read_bytes(memory, input, length)?)?);
            Ok(())
        }
        "HkdfSaltAndFinalize" => {
            let hash = secret.hash.ok_or(STATUS_INVALID_PARAMETER)?;
            secret.prk = Some(kdf::hkdf_extract(
                hash,
                &read_bytes(memory, input, length)?,
                &secret.bytes,
            ));
            Ok(())
        }
        "HkdfPrkAndFinalize" if length == 0 => {
            let hash = secret.hash.ok_or(STATUS_INVALID_PARAMETER)?;
            if secret.bytes.len() < hash.len() {
                return Err(STATUS_INVALID_PARAMETER);
            }
            secret.prk = Some(secret.bytes.clone());
            Ok(())
        }
        _ => Err(STATUS_NOT_SUPPORTED),
    }
}

fn pair(cng: &CngState, handle: u64) -> Result<(&Key, Algorithm), u32> {
    let pair = cng.pairs.get(&handle).ok_or(STATUS_INVALID_HANDLE)?;
    Ok((
        pair.material.as_ref().ok_or(STATUS_INVALID_HANDLE)?,
        pair.algorithm,
    ))
}

pub(crate) fn bcrypt_key_material(
    state: &ServicesState,
    handle: u64,
) -> Result<(Algorithm, Key), u32> {
    let cng = state.cng.lock().expect("CNG state");
    let (key, algorithm) = pair(&cng, handle)?;
    Ok((algorithm, key.clone()))
}

pub(crate) fn bcrypt_import_public_key(
    state: &ServicesState,
    key: Key,
    algorithm: Algorithm,
) -> Result<u64, u32> {
    if !key.compatible(algorithm) {
        return Err(STATUS_INVALID_PARAMETER);
    }
    let mut cng = state.cng.lock().expect("CNG state");
    insert_pair(&mut cng, algorithm, key.bits(), Some(key.public_only()))
}

fn insert_pair(
    cng: &mut CngState,
    algorithm: Algorithm,
    bits: u32,
    material: Option<Key>,
) -> Result<u64, u32> {
    if cng.pairs.len() >= MAX_HANDLES {
        return Err(STATUS_NO_MEMORY);
    }
    let handle = next_token(&NEXT_PAIR)?;
    cng.pairs.insert(
        handle,
        Pair {
            algorithm,
            bits,
            material,
        },
    );
    Ok(handle)
}

type Outcome = Result<u64, ExitReason>;

fn finish(result: Result<(), u32>) -> Outcome {
    status(result.err().unwrap_or(STATUS_SUCCESS))
}

pub(crate) fn bcrypt_generate_key_pair(
    context: &mut ServiceContext<'_>,
    algorithm_handle: u64,
    output: u64,
    bits: u32,
    flags: u32,
) -> Outcome {
    let result = (|| {
        if flags != 0 || output == 0 || !context.memory.can_write(output, 8) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        if exiting(context.state) {
            return Err(super::STATUS_PROCESS_IS_TERMINATING);
        }
        let mut cng = context.state.cng.lock().expect("CNG state");
        let CngAlgorithm::Asymmetric(algorithm) = provider(&cng, algorithm_handle)?.algorithm
        else {
            return Err(STATUS_NOT_SUPPORTED);
        };
        if !algorithm.valid_bits(bits) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let handle = insert_pair(&mut cng, algorithm, bits, None)?;
        context
            .memory
            .write_u64(output, handle)
            .map_err(|_| STATUS_INVALID_PARAMETER)
    })();
    finish(result)
}

pub(crate) fn bcrypt_finalize_key_pair(
    context: &mut ServiceContext<'_>,
    handle: u64,
    flags: u32,
) -> Outcome {
    let result = (|| {
        if flags != 0 {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let mut cng = context.state.cng.lock().expect("CNG state");
        let pair = cng.pairs.get_mut(&handle).ok_or(STATUS_INVALID_HANDLE)?;
        if pair.material.is_some() {
            return Err(INVALID_STATE);
        }
        pair.material =
            Some(Key::generate(pair.algorithm, pair.bits, &mut entropy).map_err(map_error)?);
        Ok(())
    })();
    finish(result)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn bcrypt_import_key_pair(
    context: &mut ServiceContext<'_>,
    algorithm_handle: u64,
    import_key: u64,
    blob_type: u64,
    output: u64,
    input: u64,
    input_length: u32,
    flags: u32,
) -> Outcome {
    let result = (|| {
        if flags != 0 || import_key != 0 || output == 0 || !context.memory.can_write(output, 8) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let name = read_name(context.memory, blob_type)?;
        let bytes = read_bytes(context.memory, input, input_length)?;
        let mut cng = context.state.cng.lock().expect("CNG state");
        let CngAlgorithm::Asymmetric(algorithm) = provider(&cng, algorithm_handle)?.algorithm
        else {
            return Err(STATUS_NOT_SUPPORTED);
        };
        let (blob_algorithm, key) = blobs::import_blob(&name, &bytes).map_err(map_error)?;
        if blob_algorithm != algorithm || !key.compatible(algorithm) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let handle = insert_pair(&mut cng, algorithm, key.bits(), Some(key))?;
        context
            .memory
            .write_u64(output, handle)
            .map_err(|_| STATUS_INVALID_PARAMETER)
    })();
    finish(result)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn bcrypt_export_key(
    context: &mut ServiceContext<'_>,
    key: u64,
    export_key: u64,
    blob_type: u64,
    output: u64,
    output_length: u32,
    result: u64,
    flags: u32,
) -> Outcome {
    finish((|| {
        if flags != 0 || export_key != 0 {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let name = read_name(context.memory, blob_type)?;
        let cng = context.state.cng.lock().expect("CNG state");
        // Export distinguishes what signing cannot: an unfinalized key is a
        // live handle in the wrong state, not an invalid one — the batch-209
        // contract pins the state answer here while the guest pfx witness
        // pins invalid-handle for signing through the same object.
        let raw = cng.pairs.get(&key).ok_or(STATUS_INVALID_HANDLE)?;
        if raw.material.is_none() {
            return Err(INVALID_STATE);
        }
        let (key, algorithm) = pair(&cng, key)?;
        let bytes = blobs::export_blob(&name, algorithm, key).map_err(map_error)?;
        write_result(context.memory, output, output_length, result, &bytes)
    })())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn bcrypt_sign_hash(
    context: &mut ServiceContext<'_>,
    key: u64,
    padding: u64,
    digest: u64,
    digest_len: u32,
    signature: u64,
    signature_len: u32,
    result: u64,
    flags: u32,
) -> Outcome {
    finish((|| {
        let cng = context.state.cng.lock().expect("CNG state");
        let (key, algorithm) = pair(&cng, key)?;
        sign(
            context.memory,
            key,
            algorithm,
            SignatureCall {
                padding,
                digest,
                digest_len,
                signature,
                signature_len,
                result,
                flags,
            },
        )
    })())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn bcrypt_verify_signature(
    context: &mut ServiceContext<'_>,
    key: u64,
    padding: u64,
    digest: u64,
    digest_len: u32,
    signature: u64,
    signature_len: u32,
    flags: u32,
) -> Outcome {
    finish((|| {
        let cng = context.state.cng.lock().expect("CNG state");
        let (key, algorithm) = pair(&cng, key)?;
        verify(
            context.memory,
            key,
            algorithm,
            SignatureCall {
                padding,
                digest,
                digest_len,
                signature,
                signature_len,
                result: 0,
                flags,
            },
        )
    })())
}

pub(crate) fn bcrypt_secret_agreement(
    context: &mut ServiceContext<'_>,
    private: u64,
    public: u64,
    output: u64,
    flags: u32,
) -> Outcome {
    finish((|| {
        if flags != 0 || output == 0 || !context.memory.can_write(output, 8) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let mut cng = context.state.cng.lock().expect("CNG state");
        if cng.secrets.len() >= MAX_HANDLES {
            return Err(STATUS_NO_MEMORY);
        }
        let (private, a) = pair(&cng, private)?;
        let (public, b) = pair(&cng, public)?;
        if a != b {
            return Err(STATUS_INVALID_PARAMETER);
        }
        let agreed = agree(private, public, a)?;
        let handle = next_token(&NEXT_SECRET)?;
        context
            .memory
            .write_u64(output, handle)
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        cng.secrets.insert(handle, agreed);
        Ok(())
    })())
}

pub(crate) fn bcrypt_destroy_secret(context: &mut ServiceContext<'_>, secret: u64) -> Outcome {
    let mut cng = context.state.cng.lock().expect("CNG state");
    finish(
        cng.secrets
            .remove(&secret)
            .map(|_| ())
            .ok_or(STATUS_INVALID_HANDLE),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn bcrypt_derive_key(
    context: &mut ServiceContext<'_>,
    secret: u64,
    kdf: u64,
    params: u64,
    output: u64,
    length: u32,
    result: u64,
    flags: u32,
) -> Outcome {
    finish((|| {
        let cng = context.state.cng.lock().expect("CNG state");
        let agreed = cng.secrets.get(&secret).ok_or(STATUS_INVALID_HANDLE)?;
        derive(
            context.memory,
            agreed,
            DeriveCall {
                kdf,
                params,
                output,
                length,
                result,
                flags,
            },
        )
    })())
}
