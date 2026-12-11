// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded software KSP scoped to an explicitly shared synthetic session profile.
use super::{ServicesState, advapi::asymmetric as common};
use crate::{cpu::ExitReason, memory::GuestMemory, runtime::ServiceContext};
use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use xenora_cng::{Algorithm, Key, blobs, pkcs8};

const OK: u32 = 0;
const BAD_SIGNATURE: u32 = 0x80090006;
const BAD_DATA: u32 = 0x80090005;
const BAD_FLAGS: u32 = 0x80090009;
const BAD_KEY_STATE: u32 = 0x8009000b;
const BAD_KEYSET: u32 = 0x80090016;
const EXISTS: u32 = 0x8009000f;
const NOT_FOUND: u32 = 0x80090011;
const NO_MEMORY: u32 = 0x8009000e;
const PERM: u32 = 0x80090010;
const INVALID_HANDLE: u32 = 0x80090026;
const INVALID_PARAMETER: u32 = 0x80090027;
const BUFFER_TOO_SMALL: u32 = 0x80090028;
const NOT_SUPPORTED: u32 = 0x80090029;
const NO_MORE_ITEMS: u32 = 0x8009002a;
const FAIL: u32 = 0x80090020;
const SILENT: u32 = 0x40;
const OVERWRITE: u32 = 0x80;
const DO_NOT_FINALIZE: u32 = 0x400;
const ALLOW_EXPORT: u32 = 1;
const ALLOW_PLAINTEXT: u32 = 2;
const DECRYPT: u32 = 1;
const SIGN: u32 = 2;
const AGREEMENT: u32 = 4;
const ALL_USAGE: u32 = 0x00ff_ffff;
const MAX_OBJECTS: usize = 128;
const MAX_RECORDS: usize = 64;
const MAX_BUFFERS: usize = 256;
const PROVIDER: &str = "Microsoft Software Key Storage Provider";
const OPAQUE: &str = "OpaqueTransport";
const PKCS8: &str = "PKCS8_PRIVATEKEY";
const HEADER: &[u8] = b"XKSP\x02";
static NEXT: AtomicU64 = AtomicU64::new(0x4e43_5259_0000_0004);
type R<T> = Result<T, u32>;

fn token() -> R<u64> {
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        value.checked_add(4)
    })
    .map_err(|_| NO_MEMORY)
}
fn status(result: R<()>) -> u32 {
    result.err().unwrap_or(OK)
}
fn translate(error: u32) -> u32 {
    match error {
        0xc000_a000 => BAD_SIGNATURE,
        0xc000_003e => BAD_DATA,
        0xc000_0008 => INVALID_HANDLE,
        0xc000_0023 => BUFFER_TOO_SMALL,
        0xc000_0017 => NO_MEMORY,
        0xc000_00bb => NOT_SUPPORTED,
        0xc000_000d => INVALID_PARAMETER,
        _ => FAIL,
    }
}
fn crypto(error: xenora_cng::Error) -> u32 {
    translate(common::map_error(error))
}
fn read_name(m: &GuestMemory, address: u64) -> R<String> {
    common::read_name(m, address).map_err(translate)
}
fn flags(value: u32, allowed: u32) -> R<()> {
    if value & !allowed == 0 {
        Ok(())
    } else {
        Err(BAD_FLAGS)
    }
}
fn output(m: &GuestMemory, address: u64, length: usize) -> R<()> {
    if address != 0 && m.can_write(address, length) {
        Ok(())
    } else {
        Err(INVALID_PARAMETER)
    }
}
fn publish(m: &mut GuestMemory, address: u64, value: u64) -> R<()> {
    m.write_u64(address, value).map_err(|_| INVALID_PARAMETER)
}
fn write_result(m: &mut GuestMemory, dst: u64, len: u32, result: u64, bytes: &[u8]) -> R<()> {
    common::write_result(m, dst, len, result, bytes).map_err(translate)
}
fn name_valid(name: &str) -> R<()> {
    if name.is_empty()
        || name.encode_utf16().count() > 128
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
    {
        Err(INVALID_PARAMETER)
    } else {
        Ok(())
    }
}
fn wide(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}
fn admitted(a: Algorithm) -> bool {
    a.default_bits() != 0
}
fn algorithm(name: &str) -> R<Algorithm> {
    Algorithm::from_name(name)
        .filter(|a| admitted(*a))
        .ok_or(NOT_SUPPORTED)
}
fn default_usage(a: Algorithm) -> u32 {
    if a == Algorithm::Rsa {
        DECRYPT | SIGN
    } else if a.allows_signing() {
        SIGN
    } else {
        AGREEMENT
    }
}
fn operation(a: Algorithm) -> u32 {
    // NCRYPT_ASYMMETRIC_ENCRYPTION_OPERATION, SIGNATURE_OPERATION and SECRET_AGREEMENT_OPERATION.
    if a == Algorithm::Rsa {
        4 | 16
    } else if a.allows_signing() {
        16
    } else {
        8
    }
}

#[derive(Clone)]
struct Record {
    id: u64,
    algorithm: Algorithm,
    der: Vec<u8>,
    export: u32,
    usage: u32,
}
#[derive(Default)]
struct ProfileStorage {
    records: BTreeMap<String, Record>,
    transport: Option<[u8; 32]>,
}
/// Share a profile explicitly between guest startups. No filesystem or host
/// keychain interaction occurs, and the store is bounded to this process.
#[derive(Clone, Default)]
pub struct NcryptProfile(Arc<Mutex<ProfileStorage>>);

#[derive(Clone)]
struct KeyObject {
    name: Option<String>,
    transport_source: Option<String>,
    record_id: Option<u64>,
    overwrite: bool,
    algorithm: Algorithm,
    bits: u32,
    material: Option<Key>,
    finalized: bool,
    export: u32,
    usage: u32,
}
impl KeyObject {
    fn new(algorithm: Algorithm, name: Option<String>, overwrite: bool) -> Self {
        Self {
            name,
            transport_source: None,
            record_id: None,
            overwrite,
            algorithm,
            bits: algorithm.default_bits(),
            material: None,
            finalized: false,
            export: 0,
            usage: default_usage(algorithm),
        }
    }
    fn ready(&self) -> R<&Key> {
        if !self.finalized {
            return Err(BAD_KEY_STATE);
        }
        self.material.as_ref().ok_or(BAD_KEY_STATE)
    }
    fn allow(&self, usage: u32) -> R<()> {
        if self.usage & usage == usage {
            Ok(())
        } else {
            Err(PERM)
        }
    }
    fn plaintext(&self) -> R<&Key> {
        if self.export & ALLOW_PLAINTEXT == 0 {
            return Err(PERM);
        }
        let key = self.ready()?;
        if !key.has_private() {
            return Err(BAD_KEY_STATE);
        }
        Ok(key)
    }
}
enum Object {
    Provider,
    Key(Box<KeyObject>),
    Secret(common::Agreed),
}
struct Enumeration {
    provider: u64,
    names: Vec<(String, Algorithm)>,
    next: usize,
}

#[derive(Default)]
pub(crate) struct NcryptState {
    objects: BTreeMap<u64, Object>,
    buffers: BTreeSet<u64>,
    enum_heap: Option<u64>,
    enumerations: BTreeMap<u64, Enumeration>,
}
impl NcryptState {
    fn reserve(&self) -> R<u64> {
        if self.objects.len() >= MAX_OBJECTS {
            Err(NO_MEMORY)
        } else {
            token()
        }
    }
    fn provider(&self, h: u64) -> R<()> {
        if matches!(self.objects.get(&h), Some(Object::Provider)) {
            Ok(())
        } else {
            Err(INVALID_HANDLE)
        }
    }
    fn key(&self, h: u64) -> R<&KeyObject> {
        match self.objects.get(&h) {
            Some(Object::Key(key)) => Ok(key),
            _ => Err(INVALID_HANDLE),
        }
    }
    fn key_mut(&mut self, h: u64) -> R<&mut KeyObject> {
        match self.objects.get_mut(&h) {
            Some(Object::Key(key)) => Ok(key),
            _ => Err(INVALID_HANDLE),
        }
    }
}
fn saved(profile: &NcryptProfile, name: &str, object: &mut KeyObject) -> R<()> {
    let der = pkcs8::export_pkcs8(object.ready()?).map_err(crypto)?;
    let mut profile = profile.0.lock().expect("NCrypt profile");
    if profile.records.contains_key(name) {
        if !object.overwrite {
            return Err(EXISTS);
        }
    } else if profile.records.len() >= MAX_RECORDS {
        return Err(NO_MEMORY);
    }
    let id = token()?;
    profile.records.insert(
        name.to_owned(),
        Record {
            id,
            algorithm: object.algorithm,
            der,
            export: object.export,
            usage: object.usage,
        },
    );
    object.record_id = Some(id);
    Ok(())
}
fn from_record(name: &str, record: Record) -> R<KeyObject> {
    let material = pkcs8::import_pkcs8(&record.der).map_err(crypto)?;
    Ok(KeyObject {
        name: Some(name.to_string()),
        transport_source: None,
        record_id: Some(record.id),
        overwrite: false,
        algorithm: record.algorithm,
        bits: material.bits(),
        material: Some(material),
        finalized: true,
        export: record.export,
        usage: record.usage,
    })
}
fn record(profile: &NcryptProfile, name: &str) -> R<Record> {
    profile
        .0
        .lock()
        .expect("NCrypt profile")
        .records
        .get(name)
        .cloned()
        .ok_or(BAD_KEYSET)
}
fn make_import(
    key: Key,
    algorithm: Algorithm,
    name: Option<String>,
    exportable: bool,
    overwrite: bool,
) -> KeyObject {
    let mut object = KeyObject::new(algorithm, name, overwrite);
    object.bits = key.bits();
    object.material = Some(key);
    object.finalized = true;
    if exportable {
        object.export = ALLOW_EXPORT | ALLOW_PLAINTEXT;
    }
    object
}
pub(crate) fn import_ephemeral_with_usage(
    state: &ServicesState,
    key: Key,
    exportable: bool,
    usage: u32,
) -> R<u64> {
    let mut store = state.ncrypt.lock().expect("NCrypt state");
    let handle = store.reserve()?;
    let algorithm = key.algorithm();
    let mut object = make_import(key, algorithm, None, exportable, false);
    object.usage = usage & default_usage(algorithm);
    store.objects.insert(handle, Object::Key(Box::new(object)));
    Ok(handle)
}
pub(crate) fn import_named_with_usage(
    state: &ServicesState,
    name: &str,
    key: Key,
    exportable: bool,
    overwrite: bool,
    usage: u32,
) -> R<u64> {
    name_valid(name)?;
    let mut store = state.ncrypt.lock().expect("NCrypt state");
    let handle = store.reserve()?;
    let algorithm = key.algorithm();
    let mut object = make_import(
        key,
        algorithm,
        Some(name.to_string()),
        exportable,
        overwrite,
    );
    object.usage = usage & default_usage(algorithm);
    saved(&state.ncrypt_profile, name, &mut object)?;
    store.objects.insert(handle, Object::Key(Box::new(object)));
    Ok(handle)
}
pub(crate) fn open_named(state: &ServicesState, name: &str) -> R<u64> {
    name_valid(name)?;
    let mut store = state.ncrypt.lock().expect("NCrypt state");
    let handle = store.reserve()?;
    let object = from_record(name, record(&state.ncrypt_profile, name)?)?;
    store.objects.insert(handle, Object::Key(Box::new(object)));
    Ok(handle)
}
pub(crate) fn key_material(state: &ServicesState, h: u64) -> R<Key> {
    Ok(state
        .ncrypt
        .lock()
        .expect("NCrypt state")
        .key(h)?
        .ready()?
        .clone())
}
pub(crate) fn key_material_for_usage(state: &ServicesState, h: u64, usage: u32) -> R<Key> {
    let store = state.ncrypt.lock().expect("NCrypt state");
    let key = store.key(h)?;
    key.allow(usage)?;
    Ok(key.ready()?.clone())
}
pub(crate) fn exportable_key_material(state: &ServicesState, h: u64) -> R<Key> {
    Ok(state
        .ncrypt
        .lock()
        .expect("NCrypt state")
        .key(h)?
        .plaintext()?
        .clone())
}
pub(crate) fn release_handle(state: &ServicesState, h: u64) -> R<()> {
    state
        .ncrypt
        .lock()
        .expect("NCrypt state")
        .objects
        .remove(&h)
        .map(|_| ())
        .ok_or(INVALID_HANDLE)
}

pub(crate) fn ncrypt_open_storage_provider(
    c: &mut ServiceContext<'_>,
    out: u64,
    provider: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, 0)?;
        output(c.memory, out, 8)?;
        if provider != 0 && read_name(c.memory, provider)? != PROVIDER {
            return Err(NOT_SUPPORTED);
        }
        let mut store = c.state.ncrypt.lock().expect("NCrypt state");
        let handle = store.reserve()?;
        publish(c.memory, out, handle)?;
        store.objects.insert(handle, Object::Provider);
        Ok(())
    })()))
}
pub(crate) fn ncrypt_is_alg_supported(
    c: &mut ServiceContext<'_>,
    provider: u64,
    name: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, SILENT)?;
        c.state
            .ncrypt
            .lock()
            .expect("NCrypt state")
            .provider(provider)?;
        algorithm(&read_name(c.memory, name)?)?;
        Ok(())
    })()))
}
pub(crate) fn ncrypt_create_persisted_key(
    c: &mut ServiceContext<'_>,
    provider: u64,
    out: u64,
    alg: u64,
    name: u64,
    legacy: u32,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, SILENT | OVERWRITE)?;
        output(c.memory, out, 8)?;
        if legacy != 0 {
            return Err(NOT_SUPPORTED);
        }
        let algorithm = algorithm(&read_name(c.memory, alg)?)?;
        let name = if name == 0 {
            None
        } else {
            let name = read_name(c.memory, name)?;
            name_valid(&name)?;
            Some(name)
        };
        let mut store = c.state.ncrypt.lock().expect("NCrypt state");
        store.provider(provider)?;
        let overwrite = f & OVERWRITE != 0;
        if let Some(name) = &name
            && !overwrite
            && c.state
                .ncrypt_profile
                .0
                .lock()
                .expect("NCrypt profile")
                .records
                .contains_key(name)
        {
            return Err(EXISTS);
        }
        let handle = store.reserve()?;
        publish(c.memory, out, handle)?;
        store.objects.insert(
            handle,
            Object::Key(Box::new(KeyObject::new(algorithm, name, overwrite))),
        );
        Ok(())
    })()))
}
pub(crate) fn ncrypt_open_key(
    c: &mut ServiceContext<'_>,
    provider: u64,
    out: u64,
    name: u64,
    legacy: u32,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, SILENT)?;
        output(c.memory, out, 8)?;
        if legacy != 0 {
            return Err(NOT_SUPPORTED);
        }
        c.state
            .ncrypt
            .lock()
            .expect("NCrypt state")
            .provider(provider)?;
        let handle = open_named(c.state, &read_name(c.memory, name)?)?;
        publish(c.memory, out, handle)
    })()))
}
pub(crate) fn ncrypt_finalize_key(
    c: &mut ServiceContext<'_>,
    h: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, SILENT)?;
        let mut store = c.state.ncrypt.lock().expect("NCrypt state");
        let object = store.key_mut(h)?;
        if object.finalized {
            return Err(BAD_KEY_STATE);
        }
        let mut candidate = object.clone();
        if candidate.material.is_none() {
            candidate.material = Some(
                Key::generate(object.algorithm, object.bits, &mut common::entropy)
                    .map_err(crypto)?,
            );
        }
        candidate.finalized = true;
        if let Some(name) = candidate.name.clone() {
            saved(&c.state.ncrypt_profile, &name, &mut candidate)?;
        }
        *object = candidate;
        Ok(())
    })()))
}
pub(crate) fn ncrypt_delete_key(
    c: &mut ServiceContext<'_>,
    h: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, SILENT)?;
        let mut store = c.state.ncrypt.lock().expect("NCrypt state");
        let key = store.key(h)?;
        key.ready()?;
        if let Some(name) = &key.name {
            let mut profile = c.state.ncrypt_profile.0.lock().expect("NCrypt profile");
            if !profile
                .records
                .get(name)
                .is_some_and(|r| Some(r.id) == key.record_id)
            {
                return Err(BAD_KEYSET);
            }
            profile.records.remove(name);
        }
        store.objects.remove(&h);
        Ok(())
    })()))
}
pub(crate) fn ncrypt_free_object(c: &mut ServiceContext<'_>, h: u64) -> Result<u32, ExitReason> {
    Ok(status(release_handle(c.state, h)))
}
pub(crate) fn ncrypt_is_key_handle(c: &mut ServiceContext<'_>, h: u64) -> Result<bool, ExitReason> {
    Ok(c.state.ncrypt.lock().expect("NCrypt state").key(h).is_ok())
}
/// `NCryptTranslateHandle` reports the documented boundary: this machine keeps
/// no legacy CryptoAPI provider or key, so no handle can be translated and the
/// answer is `NTE_NOT_SUPPORTED`. The call does not read the legacy handles,
/// which the synthetic CNG witness asserts.
pub(crate) fn ncrypt_translate_handle(
    _c: &mut ServiceContext<'_>,
    provider: u64,
    key: u64,
    legacy_provider: u64,
    legacy_key: u64,
    legacy_spec: u32,
    f: u32,
) -> Result<u32, ExitReason> {
    let _ = (provider, key, legacy_provider, legacy_key, legacy_spec, f);
    Ok(status(Err(NOT_SUPPORTED)))
}

pub(crate) fn ncrypt_get_property(
    c: &mut ServiceContext<'_>,
    h: u64,
    name: u64,
    dst: u64,
    len: u32,
    result: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, SILENT)?;
        let name = read_name(c.memory, name)?;
        let store = c.state.ncrypt.lock().expect("NCrypt state");
        let value = match store.objects.get(&h).ok_or(INVALID_HANDLE)? {
            Object::Provider => match name.as_str() {
                "Name" => wide(PROVIDER),
                "Impl Type" => 2u32.to_le_bytes().to_vec(),
                "Version" => 1u32.to_le_bytes().to_vec(),
                "Max Name Length" => 128u32.to_le_bytes().to_vec(),
                _ => return Err(NOT_SUPPORTED),
            },
            Object::Key(key) => match name.as_str() {
                "Name" | "Unique Name" => wide(key.name.as_deref().ok_or(NOT_FOUND)?),
                "Algorithm Name" => wide(key.algorithm.name()),
                "Algorithm Group" => wide(if key.algorithm == Algorithm::Rsa {
                    "RSA"
                } else if key.algorithm.allows_signing() {
                    "ECDSA"
                } else {
                    "ECDH"
                }),
                "Length" | "PublicKeyLength" => key.bits.to_le_bytes().to_vec(),
                "Export Policy" => key.export.to_le_bytes().to_vec(),
                "Key Usage" => key.usage.to_le_bytes().to_vec(),
                "Key Type" => 0u32.to_le_bytes().to_vec(),
                "Impl Type" => 2u32.to_le_bytes().to_vec(),
                "Lengths" => {
                    let values = if key.algorithm == Algorithm::Rsa {
                        [2048u32, 3072, 1024, 2048]
                    } else {
                        [key.bits, key.bits, 0, key.bits]
                    };
                    values.into_iter().flat_map(u32::to_le_bytes).collect()
                }
                _ => return Err(NOT_SUPPORTED),
            },
            Object::Secret(_) => return Err(NOT_SUPPORTED),
        };
        write_result(c.memory, dst, len, result, &value)
    })()))
}
pub(crate) fn ncrypt_set_property(
    c: &mut ServiceContext<'_>,
    h: u64,
    name: u64,
    src: u64,
    len: u32,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, SILENT)?;
        let name = read_name(c.memory, name)?;
        let mut store = c.state.ncrypt.lock().expect("NCrypt state");
        if let Some(Object::Secret(secret)) = store.objects.get_mut(&h) {
            return common::set_secret_property(c.memory, secret, &name, src, len)
                .map_err(translate);
        }
        let bytes = common::read_bytes(c.memory, src, len).map_err(translate)?;
        let value = u32::from_le_bytes(bytes.try_into().map_err(|_| INVALID_PARAMETER)?);
        let key = store.key_mut(h)?;
        if key.finalized {
            return Err(PERM);
        }
        match name.as_str() {
            "Length"
                if key.algorithm.valid_bits(value)
                    && (key.material.is_none() || key.bits == value) =>
            {
                key.bits = value
            }
            "Length" => return Err(INVALID_PARAMETER),
            "Export Policy" if value & !(ALLOW_EXPORT | ALLOW_PLAINTEXT) == 0 => key.export = value,
            "Export Policy" => return Err(NOT_SUPPORTED),
            "Key Usage" if value == ALL_USAGE => key.usage = ALL_USAGE,
            "Key Usage" if value & !default_usage(key.algorithm) == 0 => key.usage = value,
            "Key Usage" => return Err(INVALID_PARAMETER),
            _ => return Err(NOT_SUPPORTED),
        }
        Ok(())
    })()))
}

fn transport_key(profile: &NcryptProfile, create: bool) -> R<[u8; 32]> {
    let mut profile = profile.0.lock().expect("NCrypt profile");
    if let Some(key) = profile.transport {
        return Ok(key);
    }
    if !create {
        return Err(BAD_DATA);
    }
    let mut key = [0; 32];
    common::entropy(&mut key).map_err(crypto)?;
    profile.transport = Some(key);
    Ok(key)
}
fn seal(profile: &NcryptProfile, object: &KeyObject) -> R<Vec<u8>> {
    if object.export & ALLOW_EXPORT == 0 {
        return Err(PERM);
    }
    let der = pkcs8::export_pkcs8(object.ready()?).map_err(crypto)?;
    let name = object.algorithm.name().as_bytes();
    let mut data = vec![name.len() as u8];
    data.extend_from_slice(name);
    data.extend_from_slice(&object.export.to_le_bytes());
    data.extend_from_slice(&object.usage.to_le_bytes());
    let source = object
        .name
        .as_ref()
        .or(object.transport_source.as_ref())
        .map_or("", String::as_str);
    data.extend_from_slice(&(source.len() as u16).to_le_bytes());
    data.extend_from_slice(source.as_bytes());
    data.extend(der);
    let key = transport_key(profile, true)?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| FAIL)?;
    let mut nonce = [0; 12];
    common::entropy(&mut nonce).map_err(crypto)?;
    let encrypted = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &data,
                aad: HEADER,
            },
        )
        .map_err(|_| FAIL)?;
    let mut result = HEADER.to_vec();
    result.extend(nonce);
    result.extend(encrypted);
    Ok(result)
}
fn unseal(profile: &NcryptProfile, data: &[u8]) -> R<KeyObject> {
    if !data.starts_with(HEADER) || data.len() < HEADER.len() + 12 + 16 {
        return Err(BAD_DATA);
    }
    let key = transport_key(profile, false)?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| FAIL)?;
    let tail = &data[HEADER.len()..];
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&tail[..12]),
            Payload {
                msg: &tail[12..],
                aad: HEADER,
            },
        )
        .map_err(|_| BAD_DATA)?;
    let n = *plaintext.first().ok_or(BAD_DATA)? as usize;
    if plaintext.len() < 1 + n + 10 {
        return Err(BAD_DATA);
    }
    let algorithm = algorithm(std::str::from_utf8(&plaintext[1..1 + n]).map_err(|_| BAD_DATA)?)?;
    let export = u32::from_le_bytes(plaintext[n + 1..n + 5].try_into().unwrap());
    let usage = u32::from_le_bytes(plaintext[n + 5..n + 9].try_into().unwrap());
    let source_len = u16::from_le_bytes(plaintext[n + 9..n + 11].try_into().unwrap()) as usize;
    let body = n + 11 + source_len;
    let source =
        std::str::from_utf8(plaintext.get(n + 11..body).ok_or(BAD_DATA)?).map_err(|_| BAD_DATA)?;
    let source = if source.is_empty() {
        None
    } else {
        name_valid(source).map_err(|_| BAD_DATA)?;
        Some(source.to_owned())
    };
    let key = pkcs8::import_pkcs8(&plaintext[body..]).map_err(crypto)?;
    if !key.compatible(algorithm)
        || export & !(ALLOW_EXPORT | ALLOW_PLAINTEXT) != 0
        || (usage != ALL_USAGE && usage & !default_usage(algorithm) != 0)
    {
        return Err(BAD_DATA);
    }
    let mut object = make_import(key, algorithm, None, false, false);
    object.export = export;
    object.usage = usage;
    object.transport_source = source;
    Ok(object)
}
fn import_parameters(m: &GuestMemory, params: u64) -> R<(Option<String>, Option<String>)> {
    let mut name = None;
    let mut password = None;
    for (ty, value) in common::parameters(m, params).map_err(translate)? {
        if value.len() < 2
            || value.len() > 1026
            || !value.len().is_multiple_of(2)
            || !value.ends_with(&[0, 0])
        {
            return Err(INVALID_PARAMETER);
        }
        let units: Vec<_> = value[..value.len() - 2]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes(*b))
            .collect();
        let text = String::from_utf16(&units).map_err(|_| INVALID_PARAMETER)?;
        match ty {
            // NCRYPTBUFFER_PKCS_KEY_NAME and NCRYPTBUFFER_PKCS_SECRET.
            45 if name.is_none() => {
                name_valid(&text)?;
                name = Some(text);
            }
            46 if password.is_none() => password = Some(text),
            _ => return Err(NOT_SUPPORTED),
        }
    }
    Ok((name, password))
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn ncrypt_import_key(
    c: &mut ServiceContext<'_>,
    provider: u64,
    import_key: u64,
    kind: u64,
    params: u64,
    out: u64,
    input: u64,
    len: u32,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, SILENT | OVERWRITE | DO_NOT_FINALIZE)?;
        output(c.memory, out, 8)?;
        if import_key != 0 {
            return Err(NOT_SUPPORTED);
        }
        let kind = read_name(c.memory, kind)?;
        if f & DO_NOT_FINALIZE != 0 && kind != PKCS8 {
            return Err(BAD_FLAGS);
        }
        let bytes = common::read_bytes(c.memory, input, len).map_err(translate)?;
        let (name, password) = import_parameters(c.memory, params)?;
        let mut store = c.state.ncrypt.lock().expect("NCrypt state");
        store.provider(provider)?;
        let handle = store.reserve()?;
        let mut object = if kind == OPAQUE {
            if password.is_some() || f & DO_NOT_FINALIZE != 0 {
                return Err(NOT_SUPPORTED);
            }
            unseal(&c.state.ncrypt_profile, &bytes)?
        } else {
            let (algorithm, key) = if kind == PKCS8 {
                let decoded = if let Some(password) = &password {
                    xenora_cng::pkcs12::decrypt_pkcs8(&bytes, password).map_err(crypto)?
                } else {
                    bytes
                };
                let k = pkcs8::import_pkcs8(&decoded).map_err(crypto)?;
                (k.algorithm(), k)
            } else {
                if password.is_some() {
                    return Err(NOT_SUPPORTED);
                }
                blobs::import_blob(&kind, &bytes).map_err(crypto)?
            };
            make_import(key, algorithm, None, false, false)
        };
        // The authenticated source name is provenance. Restoring it requires
        // an explicit identical destination; an unnamed restore stays ephemeral.
        if let (Some(source), Some(destination)) = (&object.transport_source, &name)
            && source != destination
        {
            return Err(INVALID_PARAMETER);
        }
        object.name = name.clone();
        object.overwrite = f & OVERWRITE != 0;
        object.finalized = f & DO_NOT_FINALIZE == 0;
        if object.finalized
            && let Some(name) = name
        {
            saved(&c.state.ncrypt_profile, &name, &mut object)?;
        }
        publish(c.memory, out, handle)?;
        store.objects.insert(handle, Object::Key(Box::new(object)));
        Ok(())
    })()))
}
fn private_blob(kind: &str) -> bool {
    matches!(
        kind,
        PKCS8 | "RSAPRIVATEBLOB" | "RSAFULLPRIVATEBLOB" | "ECCPRIVATEBLOB" | "PRIVATEBLOB"
    )
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn ncrypt_export_key(
    c: &mut ServiceContext<'_>,
    h: u64,
    export_key: u64,
    kind: u64,
    params: u64,
    dst: u64,
    len: u32,
    result: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, SILENT)?;
        if export_key != 0 {
            return Err(NOT_SUPPORTED);
        }
        let name = read_name(c.memory, kind)?;
        let (key_name, password) = import_parameters(c.memory, params)?;
        if key_name.is_some() || password.is_some() && name != PKCS8 {
            return Err(NOT_SUPPORTED);
        }
        let store = c.state.ncrypt.lock().expect("NCrypt state");
        let key = store.key(h)?;
        let material = if password.is_some() {
            if key.export & ALLOW_EXPORT == 0 {
                return Err(PERM);
            }
            key.ready()?
        } else if private_blob(&name) {
            key.plaintext()?
        } else {
            key.ready()?
        };
        let bytes = if name == PKCS8 {
            let der = pkcs8::export_pkcs8(material).map_err(crypto)?;
            if let Some(password) = password {
                xenora_cng::pkcs12::encrypt_pkcs8(&der, &password, &mut common::entropy)
                    .map_err(crypto)?
            } else {
                der
            }
        } else if name == OPAQUE {
            seal(&c.state.ncrypt_profile, key)?
        } else {
            blobs::export_blob(&name, key.algorithm, material).map_err(crypto)?
        };
        write_result(c.memory, dst, len, result, &bytes)
    })()))
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn ncrypt_sign_hash(
    c: &mut ServiceContext<'_>,
    h: u64,
    padding: u64,
    digest: u64,
    digest_len: u32,
    signature: u64,
    signature_len: u32,
    result: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        let store = c.state.ncrypt.lock().expect("NCrypt state");
        let key = store.key(h)?;
        key.allow(SIGN)?;
        common::sign(
            c.memory,
            key.ready()?,
            key.algorithm,
            common::SignatureCall {
                padding,
                digest,
                digest_len,
                signature,
                signature_len,
                result,
                flags: f & !SILENT,
            },
        )
        .map_err(translate)
    })()))
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn ncrypt_verify_signature(
    c: &mut ServiceContext<'_>,
    h: u64,
    padding: u64,
    digest: u64,
    digest_len: u32,
    signature: u64,
    signature_len: u32,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        let store = c.state.ncrypt.lock().expect("NCrypt state");
        let key = store.key(h)?;
        common::verify(
            c.memory,
            key.ready()?,
            key.algorithm,
            common::SignatureCall {
                padding,
                digest,
                digest_len,
                signature,
                signature_len,
                result: 0,
                flags: f & !SILENT,
            },
        )
        .map_err(translate)
    })()))
}
fn crypt(c: &mut ServiceContext<'_>, h: u64, call: common::EncryptionCall, decrypt: bool) -> u32 {
    status((|| {
        let store = c.state.ncrypt.lock().expect("NCrypt state");
        let key = store.key(h)?;
        if decrypt {
            key.allow(DECRYPT)?;
        }
        common::rsa_crypt(c.memory, key.ready()?, call, decrypt).map_err(translate)
    })())
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn ncrypt_encrypt(
    c: &mut ServiceContext<'_>,
    h: u64,
    input: u64,
    input_len: u32,
    padding: u64,
    output: u64,
    output_len: u32,
    result: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(crypt(
        c,
        h,
        common::EncryptionCall {
            input,
            input_len,
            padding,
            output,
            output_len,
            result,
            flags: f & !SILENT,
        },
        false,
    ))
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn ncrypt_decrypt(
    c: &mut ServiceContext<'_>,
    h: u64,
    input: u64,
    input_len: u32,
    padding: u64,
    output: u64,
    output_len: u32,
    result: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(crypt(
        c,
        h,
        common::EncryptionCall {
            input,
            input_len,
            padding,
            output,
            output_len,
            result,
            flags: f & !SILENT,
        },
        true,
    ))
}
pub(crate) fn ncrypt_secret_agreement(
    c: &mut ServiceContext<'_>,
    private: u64,
    public: u64,
    out: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, SILENT)?;
        output(c.memory, out, 8)?;
        let mut store = c.state.ncrypt.lock().expect("NCrypt state");
        let handle = store.reserve()?;
        let a = store.key(private)?;
        let b = store.key(public)?;
        a.allow(AGREEMENT)?;
        if a.algorithm != b.algorithm {
            return Err(INVALID_PARAMETER);
        }
        let secret = common::agree(a.ready()?, b.ready()?, a.algorithm).map_err(translate)?;
        publish(c.memory, out, handle)?;
        store.objects.insert(handle, Object::Secret(secret));
        Ok(())
    })()))
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn ncrypt_derive_key(
    c: &mut ServiceContext<'_>,
    h: u64,
    kdf: u64,
    params: u64,
    output: u64,
    length: u32,
    result: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        let store = c.state.ncrypt.lock().expect("NCrypt state");
        let Some(Object::Secret(secret)) = store.objects.get(&h) else {
            return Err(INVALID_HANDLE);
        };
        common::derive(
            c.memory,
            secret,
            common::DeriveCall {
                kdf,
                params,
                output,
                length,
                result,
                flags: f & !SILENT,
            },
        )
        .map_err(translate)
    })()))
}

fn enum_alloc(
    store: &mut NcryptState,
    m: &mut GuestMemory,
    bytes: &[u8],
    pointers: &[(usize, usize)],
) -> R<u64> {
    if store.buffers.len() >= MAX_BUFFERS {
        return Err(NO_MEMORY);
    }
    let heap = match store.enum_heap {
        Some(heap) => heap,
        None => {
            let heap = m.create_private_heap(0).ok_or(NO_MEMORY)?;
            store.enum_heap = Some(heap);
            heap
        }
    };
    let address = m
        .map_heap_allocation(heap, bytes.len())
        .map_err(|_| NO_MEMORY)?;
    let mut data = bytes.to_vec();
    for &(slot, offset) in pointers {
        data[slot..slot + 8].copy_from_slice(&(address + offset as u64).to_le_bytes());
    }
    if m.write_bytes(address, &data).is_err() {
        m.release_heap_allocation(heap, address);
        return Err(INVALID_PARAMETER);
    }
    store.buffers.insert(address);
    Ok(address)
}
fn free_enum(store: &mut NcryptState, m: &mut GuestMemory, address: u64) -> R<()> {
    if address == 0 {
        return Ok(());
    }
    if !store.buffers.remove(&address) {
        return Err(INVALID_PARAMETER);
    }
    store.enumerations.remove(&address);
    let heap = store.enum_heap.ok_or(INVALID_PARAMETER)?;
    if !m.release_heap_allocation(heap, address) {
        return Err(INVALID_PARAMETER);
    }
    Ok(())
}
pub(crate) fn ncrypt_free_buffer(
    c: &mut ServiceContext<'_>,
    address: u64,
) -> Result<u32, ExitReason> {
    let mut store = c.state.ncrypt.lock().expect("NCrypt state");
    Ok(status(free_enum(&mut store, c.memory, address)))
}
pub(crate) fn ncrypt_enum_storage_providers(
    c: &mut ServiceContext<'_>,
    count: u64,
    list: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, 0)?;
        output(c.memory, count, 4)?;
        output(c.memory, list, 8)?;
        let mut store = c.state.ncrypt.lock().expect("NCrypt state");
        let mut data = vec![0; 16];
        data.extend(wide(PROVIDER));
        let address = enum_alloc(&mut store, c.memory, &data, &[(0, 16)])?;
        c.memory
            .write_u32(count, 1)
            .map_err(|_| INVALID_PARAMETER)?;
        publish(c.memory, list, address)
    })()))
}
pub(crate) fn ncrypt_enum_algorithms(
    c: &mut ServiceContext<'_>,
    provider: u64,
    operations: u32,
    count: u64,
    list: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, SILENT)?;
        output(c.memory, count, 4)?;
        output(c.memory, list, 8)?;
        let mut store = c.state.ncrypt.lock().expect("NCrypt state");
        store.provider(provider)?;
        if operations & !(1 | 2 | 4 | 8 | 16) != 0 {
            return Err(INVALID_PARAMETER);
        }
        let selected: Vec<_> = Algorithm::ALL
            .into_iter()
            .filter(|a| admitted(*a) && (operations == 0 || operation(*a) & operations != 0))
            .collect();
        if selected.is_empty() {
            c.memory
                .write_u32(count, 0)
                .map_err(|_| INVALID_PARAMETER)?;
            return publish(c.memory, list, 0);
        }
        // NCryptAlgorithmName: pointer, DWORD class, operations, flags; 24 bytes Win64.
        let mut bytes = vec![0; selected.len() * 24];
        let mut pointers = Vec::new();
        for (i, a) in selected.iter().enumerate() {
            let offset = i * 24;
            let class = if *a == Algorithm::Rsa {
                3u32
            } else if a.allows_signing() {
                5
            } else {
                4
            };
            bytes[offset + 8..offset + 12].copy_from_slice(&class.to_le_bytes());
            bytes[offset + 12..offset + 16].copy_from_slice(&operation(*a).to_le_bytes());
            pointers.push((offset, bytes.len()));
            bytes.extend(wide(a.name()));
        }
        let address = enum_alloc(&mut store, c.memory, &bytes, &pointers)?;
        c.memory
            .write_u32(count, selected.len() as u32)
            .map_err(|_| INVALID_PARAMETER)?;
        publish(c.memory, list, address)
    })()))
}
pub(crate) fn ncrypt_enum_keys(
    c: &mut ServiceContext<'_>,
    provider: u64,
    scope: u64,
    out: u64,
    state: u64,
    f: u32,
) -> Result<u32, ExitReason> {
    Ok(status((|| {
        flags(f, SILENT)?;
        output(c.memory, out, 8)?;
        output(c.memory, state, 8)?;
        if scope != 0 {
            return Err(NOT_SUPPORTED);
        }
        let mut store = c.state.ncrypt.lock().expect("NCrypt state");
        store.provider(provider)?;
        let mut handle = c.memory.read_u64(state).map_err(|_| INVALID_PARAMETER)?;
        if handle == 0 {
            let names = c
                .state
                .ncrypt_profile
                .0
                .lock()
                .expect("NCrypt profile")
                .records
                .iter()
                .map(|(name, record)| (name.clone(), record.algorithm))
                .collect();
            handle = enum_alloc(&mut store, c.memory, &[0; 8], &[])?;
            store.enumerations.insert(
                handle,
                Enumeration {
                    provider,
                    names,
                    next: 0,
                },
            );
            publish(c.memory, state, handle)?;
        }
        let enumeration = store.enumerations.get(&handle).ok_or(INVALID_PARAMETER)?;
        if enumeration.provider != provider {
            return Err(INVALID_PARAMETER);
        }
        let Some((name, algorithm)) = enumeration.names.get(enumeration.next) else {
            publish(c.memory, out, 0)?;
            return Err(NO_MORE_ITEMS);
        };
        // NCryptKeyName: name, algorithm, legacy key spec, flags (24 bytes Win64).
        let mut bytes = vec![0; 24];
        bytes.extend(wide(name));
        let alg_offset = bytes.len();
        bytes.extend(wide(algorithm.name()));
        let address = enum_alloc(&mut store, c.memory, &bytes, &[(0, 24), (8, alg_offset)])?;
        publish(c.memory, out, address)?;
        store.enumerations.get_mut(&handle).unwrap().next += 1;
        Ok(())
    })()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::MockClock;
    use xenora_cng::{Curve, EcKey};

    fn state(profile: NcryptProfile) -> ServicesState {
        ServicesState::new(Arc::new(MockClock::new(0))).with_ncrypt_profile(profile)
    }
    fn fixture(value: u8) -> Key {
        let mut scalar = [0; 32];
        scalar[31] = value;
        Key::Ec(EcKey::from_private(Curve::P256, &scalar).unwrap())
    }
    #[test]
    fn explicit_profile_ownership_and_export_policy() {
        let first = state(NcryptProfile::default());
        assert_eq!(
            import_named_with_usage(&first, "bad/name", fixture(1), true, false, SIGN),
            Err(INVALID_PARAMETER)
        );
        assert_eq!(
            import_named_with_usage(&first, &"x".repeat(129), fixture(1), true, false, SIGN),
            Err(INVALID_PARAMETER)
        );
        let h = import_named_with_usage(&first, "persisted", fixture(1), false, false, 0).unwrap();
        assert_eq!(
            import_named_with_usage(&first, "persisted", fixture(2), true, false, SIGN),
            Err(EXISTS)
        );
        assert!(key_material(&first, h).unwrap().has_private());
        assert!(matches!(key_material_for_usage(&first, h, SIGN), Err(PERM)));
        assert!(matches!(exportable_key_material(&first, h), Err(PERM)));
        let second = state(first.ncrypt_profile());
        assert!(matches!(key_material(&second, h), Err(INVALID_HANDLE)));
        let reopened = open_named(&second, "persisted").unwrap();
        assert_ne!(reopened, h);
        assert!(matches!(
            exportable_key_material(&second, reopened),
            Err(PERM)
        ));
        assert!(matches!(
            key_material_for_usage(&second, reopened, SIGN),
            Err(PERM)
        ));
        let isolated = state(NcryptProfile::default());
        assert_eq!(open_named(&isolated, "persisted"), Err(BAD_KEYSET));
        release_handle(&first, h).unwrap();
        assert_eq!(release_handle(&first, h), Err(INVALID_HANDLE));
        let replaced =
            import_named_with_usage(&second, "persisted", fixture(2), true, true, SIGN).unwrap();
        assert!(
            exportable_key_material(&second, replaced)
                .unwrap()
                .has_private()
        );
        let before = second
            .ncrypt
            .lock()
            .unwrap()
            .key(reopened)
            .unwrap()
            .record_id;
        let current = record(&second.ncrypt_profile, "persisted").unwrap().id;
        assert_ne!(before, Some(current));
    }
    #[test]
    fn enumeration_buffers_own_private_heap_allocations() {
        let mut store = NcryptState::default();
        let mut memory = GuestMemory::new();
        let foreign = memory
            .map_heap_allocation(crate::memory::PROCESS_HEAP, 8)
            .unwrap();
        let owned = enum_alloc(&mut store, &mut memory, &[0; 8], &[]).unwrap();
        assert_ne!(foreign, owned);
        assert_eq!(
            free_enum(&mut store, &mut memory, foreign),
            Err(INVALID_PARAMETER)
        );
        assert!(!memory.release_heap_allocation(crate::memory::PROCESS_HEAP, owned));
        assert_eq!(free_enum(&mut store, &mut memory, owned), Ok(()));
        assert_eq!(
            free_enum(&mut store, &mut memory, owned),
            Err(INVALID_PARAMETER)
        );
        assert!(memory.release_heap_allocation(crate::memory::PROCESS_HEAP, foreign));
    }
    #[test]
    fn opaque_transport_authenticates_profile_and_policy() {
        let profile = NcryptProfile::default();
        let mut object = make_import(
            fixture(1),
            Algorithm::EcdsaP256,
            Some("source".to_string()),
            false,
            false,
        );
        assert_eq!(seal(&profile, &object), Err(PERM));
        object.export = ALLOW_EXPORT;
        let mut blob = seal(&profile, &object).unwrap();
        let reopened = unseal(&profile, &blob).unwrap();
        assert_eq!(reopened.export, ALLOW_EXPORT);
        assert_eq!(reopened.transport_source.as_deref(), Some("source"));
        assert!(matches!(reopened.plaintext(), Err(PERM)));
        assert_eq!(
            pkcs8::export_pkcs8(object.ready().unwrap()).unwrap(),
            pkcs8::export_pkcs8(reopened.ready().unwrap()).unwrap()
        );
        assert!(matches!(
            unseal(&NcryptProfile::default(), &blob),
            Err(BAD_DATA)
        ));
        *blob.last_mut().unwrap() ^= 1;
        assert!(matches!(unseal(&profile, &blob), Err(BAD_DATA)));
    }
}
