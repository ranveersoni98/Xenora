// SPDX-License-Identifier: GPL-3.0-or-later

//! Local offline subset of the public GDK `XGameSave` API.
//!
//! Persistence is supplied by `xenora-save` below one bounded host root. This
//! is not Xbox Live connected storage: there is no network authentication,
//! cloud synchronization, service UI or authentic console container format.

use super::ServicesState;
use super::xuser::LEGACY_FIXTURE_KEY;
use crate::cpu::ExitReason;
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args,
};
use crate::memory::{GuestMemory, MemoryPermissions};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use xenora_save::{BlobInfo, ContainerInfo, SaveContainer, SaveError, SaveProvider, SaveUpdate};

const MODULE: &str = "xgameruntime.dll";
const E_INVALIDARG: u64 = 0x8007_0057;
const E_PENDING: u64 = 0x8000_000A;
const E_HANDLE: u64 = 0x8007_0006;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const E_UNEXPECTED: u64 = 0x8000_FFFF;
const E_GS_INVALID_CONTAINER_NAME: u64 = 0x8083_0001;
const E_GS_UPDATE_TOO_BIG: u64 = 0x8083_0005;
const E_GS_QUOTA_EXCEEDED: u64 = 0x8083_0006;
const E_GS_PROVIDED_BUFFER_TOO_SMALL: u64 = 0x8083_0007;
const E_GS_BLOB_NOT_FOUND: u64 = 0x8083_0008;
const E_GS_HANDLE_EXPIRED: u64 = 0x8083_000D;
const FIRST_SAVE_HANDLE: u64 = 0x4753_5600_0000_0001;
static TEMP_ROOT_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const PAGE_READWRITE: u32 = 0x04;
const MAX_NAMES: usize = 1024;
const MAX_NAME_BYTES: usize = 256;
const ASYNC_BLOCK_SIZE: usize = 56;
const ASYNC_CALLBACK_OFFSET: u64 = 16;

pub(crate) struct XGameSaves {
    // None records an explicitly selected but invalid environment value.
    pub(crate) root: Option<PathBuf>,
    next_handle: u64,
    providers: BTreeMap<u64, SaveProvider>,
    containers: BTreeMap<u64, SaveContainer>,
    updates: BTreeMap<u64, SaveUpdate>,
    async_values: BTreeMap<u64, AsyncValue>,
}

enum AsyncValue {
    Provider(Result<u64, u64>),
    Quota(i64),
    Read {
        names: Vec<Vec<u8>>,
        data: Vec<Vec<u8>>,
    },
    Status(u64),
}

/// Default persistent save root: `~/Documents/Example Publisher/ExampleGame/saves`
/// when `HOME` is absolute, else `None` (caller falls back to a temp dir).
fn documents_save_root(home: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let home = PathBuf::from(home?);
    home.is_absolute().then(|| {
        home.join("Documents")
            .join("Example Publisher")
            .join("ExampleGame")
            .join("saves")
    })
}

impl Default for XGameSaves {
    fn default() -> Self {
        Self {
            root: match std::env::var_os("XENORA_SAVE_ROOT") {
                Some(path) => {
                    let path = PathBuf::from(path);
                    path.is_absolute().then_some(path)
                }
                None => Some(
                    documents_save_root(std::env::var_os("HOME").as_deref()).unwrap_or_else(|| {
                        std::env::temp_dir().join(format!(
                            "xenora-xgamesave-{}-{}",
                            std::process::id(),
                            TEMP_ROOT_SEQUENCE.fetch_add(1, Ordering::Relaxed)
                        ))
                    }),
                ),
            },
            next_handle: FIRST_SAVE_HANDLE,
            providers: BTreeMap::new(),
            containers: BTreeMap::new(),
            updates: BTreeMap::new(),
            async_values: BTreeMap::new(),
        }
    }
}

impl XGameSaves {
    pub(crate) fn has_open_objects(&self) -> bool {
        !self.providers.is_empty() || !self.containers.is_empty() || !self.updates.is_empty()
    }

    pub(crate) fn active_runtime_resources(&self) -> usize {
        self.providers.len() + self.containers.len() + self.updates.len()
    }

    fn next_handle(&mut self) -> Result<u64, u64> {
        if self.providers.len() + self.containers.len() + self.updates.len() >= 512 {
            return Err(E_OUTOFMEMORY);
        }
        let handle = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1);
        if self.next_handle == 0 {
            self.next_handle = FIRST_SAVE_HANDLE;
        }
        Ok(handle)
    }
}

fn save_error(error: SaveError) -> u64 {
    match error {
        SaveError::InvalidContainerName => E_GS_INVALID_CONTAINER_NAME,
        SaveError::InvalidBlobName
        | SaveError::DuplicateBlobAction
        | SaveError::InvalidSessionName => E_INVALIDARG,
        SaveError::BlobTooLarge | SaveError::UpdateTooLarge => E_GS_UPDATE_TOO_BIG,
        SaveError::QuotaExceeded
        | SaveError::ContainerTooLarge
        | SaveError::TooManyContainers
        | SaveError::TooManyBlobs => E_GS_QUOTA_EXCEEDED,
        SaveError::BlobNotFound => E_GS_BLOB_NOT_FOUND,
        SaveError::ContainerNotFound | SaveError::SessionNotFound => 0x8007_0002,
        SaveError::HandleExpired => E_GS_HANDLE_EXPIRED,
        SaveError::ContainerInUse => E_UNEXPECTED,
        SaveError::CorruptContainer(_)
        | SaveError::Io(_)
        | SaveError::PublicationNotSynced(_)
        | SaveError::HistoryNotFinalized(_)
        | SaveError::DeletionCleanupIncomplete(_)
        | SaveError::PoisonedLock => E_UNEXPECTED,
    }
}

fn cstring(memory: &GuestMemory, address: u64, limit: usize) -> Result<String, u64> {
    if address == 0 {
        return Err(E_INVALIDARG);
    }
    let mut bytes = Vec::new();
    for offset in 0..limit {
        let mut byte = [0];
        if memory
            .read_bytes(address + offset as u64, &mut byte)
            .is_err()
        {
            return Err(E_INVALIDARG);
        }
        if byte[0] == 0 {
            return String::from_utf8(bytes).map_err(|_| E_INVALIDARG);
        }
        bytes.push(byte[0]);
    }
    Err(E_INVALIDARG)
}

fn read_u32(memory: &GuestMemory, address: u64) -> Result<u32, ExitReason> {
    let mut bytes = [0; 4];
    memory
        .read_bytes(address, &mut bytes)
        .map_err(ExitReason::MemoryFault)?;
    Ok(u32::from_le_bytes(bytes))
}

fn write_u32(memory: &mut GuestMemory, address: u64, value: u32) -> Result<(), ExitReason> {
    memory
        .write_bytes(address, &value.to_le_bytes())
        .map_err(ExitReason::MemoryFault)
}

fn write_u64(memory: &mut GuestMemory, address: u64, value: u64) -> Result<(), ExitReason> {
    memory
        .write_u64(address, value)
        .map_err(ExitReason::MemoryFault)
}

fn provider(saves: &XGameSaves, handle: u64) -> Result<&SaveProvider, u64> {
    saves.providers.get(&handle).ok_or(if handle == 0 {
        E_INVALIDARG
    } else {
        E_GS_HANDLE_EXPIRED
    })
}

fn container(saves: &XGameSaves, handle: u64) -> Result<&SaveContainer, u64> {
    saves.containers.get(&handle).ok_or(if handle == 0 {
        E_INVALIDARG
    } else {
        E_GS_HANDLE_EXPIRED
    })
}

fn base64url_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = u32::from(*chunk.get(1).unwrap_or(&0));
        let third = u32::from(*chunk.get(2).unwrap_or(&0));
        let value = first << 16 | second << 8 | third;
        out.push(ALPHABET[(value >> 18) as usize & 63] as char);
        out.push(ALPHABET[(value >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(value >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[value as usize & 63] as char);
        }
    }
    out
}

fn configuration_session(user: u64, configuration: &str) -> String {
    // The empty configuration is the default namespace.
    if configuration.is_empty() {
        return format!("u{user}_default");
    }
    // Base64url is collision-free and uses only xenora-save's session
    // alphabet. A normal textual SCID GUID therefore fits with room to spare.
    let prefix = format!("u{user}-");
    let encoded = base64url_encode(configuration.as_bytes());
    if prefix.len() + encoded.len() <= xenora_save::MAX_SESSION_NAME_BYTES {
        return prefix + &encoded;
    }
    // Longer printable configurations hash into a fixed-length key instead
    // of being refused. The `_` separator keeps this namespace disjoint from
    // the base64url one above (which always has `-` after the user digits),
    // and the user id stays in the prefix.
    let mut hash = Sha256::new();
    hash.update(b"xenora/xgamesave-long-configuration/v1\0");
    hash.update(configuration.as_bytes());
    let digest = hash.finalize();
    let mut name = format!("u{user}_h1-");
    for &byte in &digest[..16] {
        name.push(char::from_digit(u32::from(byte >> 4), 16).expect("hex digit"));
        name.push(char::from_digit(u32::from(byte & 0x0f), 16).expect("hex digit"));
    }
    name
}

fn named_profile_session(key: &str, configuration: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"xenora/local-profile-save/v1\0");
    // Fixture keys and title configuration strings are independently validated.
    for field in [key.as_bytes(), configuration.as_bytes()] {
        hash.update((field.len() as u32).to_be_bytes());
        hash.update(field);
    }
    let digest = hash.finalize();
    let mut name = String::with_capacity(59);
    name.push_str("p1-");
    for &byte in &digest[..28] {
        name.push(char::from_digit(u32::from(byte >> 4), 16).expect("hex digit"));
        name.push(char::from_digit(u32::from(byte & 0x0f), 16).expect("hex digit"));
    }
    name
}

/// Resolve the provider identity for a guest user handle. A null or unknown
/// handle falls back to the user a device press would pair with: the
/// signed-in user when there is one, otherwise the default local fixture.
fn resolve_user(state: &ServicesState, user_handle: u64) -> Result<(u64, String), u64> {
    let mut users = state.xusers.lock().expect("XUser state");
    let identity = |users: &super::xuser::XUsers, handle: u64| -> Result<(u64, String), u64> {
        let user = users.user(handle)?;
        Ok((
            user.local_id().map_err(|_| E_HANDLE)?,
            user.fixture_key().map_err(|_| E_HANDLE)?,
        ))
    };
    match identity(&users, user_handle) {
        Ok(identity) => Ok(identity),
        Err(_) => {
            let fallback = users.find_for_device_handle()?;
            let identity = identity(&users, fallback);
            drop(users.release_handle(fallback));
            identity
        }
    }
}

/// The title configuration string. A null pointer and an empty string both
/// select the default namespace; other values must be printable ASCII.
fn read_configuration(memory: &GuestMemory, address: u64) -> Result<String, u64> {
    if address == 0 {
        return Ok(String::new());
    }
    let value = cstring(memory, address, MAX_NAME_BYTES)?;
    if !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
        return Err(E_INVALIDARG);
    }
    Ok(value)
}

fn open_provider(
    state: &ServicesState,
    memory: &GuestMemory,
    user_handle: u64,
    configuration_address: u64,
) -> Result<std::result::Result<u64, u64>, ExitReason> {
    let (local_id, fixture_key) = match resolve_user(state, user_handle) {
        Ok(identity) => identity,
        Err(error) => return Ok(Err(error)),
    };
    let configuration = match read_configuration(memory, configuration_address) {
        Ok(configuration) => configuration,
        Err(error) => return Ok(Err(error)),
    };
    let session = if fixture_key == LEGACY_FIXTURE_KEY {
        configuration_session(local_id, &configuration)
    } else {
        named_profile_session(&fixture_key, &configuration)
    };
    let mut saves = state.xgamesaves.lock().expect("XGameSave state");
    let Some(root) = &saves.root else {
        return Ok(Err(E_INVALIDARG));
    };
    let provider =
        match SaveProvider::open_session(root, &session, xenora_save::DEFAULT_QUOTA_BYTES) {
            Ok(provider) => provider,
            Err(error) => return Ok(Err(save_error(error))),
        };
    let handle = match saves.next_handle() {
        Ok(handle) => handle,
        Err(error) => return Ok(Err(error)),
    };
    saves.providers.insert(handle, provider);
    Ok(Ok(handle))
}

// Reject malformed completion inputs before creating a provider or changing saves.
// This does not reserve the shared XAsync operation or completion queue slot.
fn preflight_async_block(
    state: &ServicesState,
    memory: &GuestMemory,
    block: u64,
) -> Result<u64, ExitReason> {
    if block == 0 {
        return Ok(E_INVALIDARG);
    }
    memory
        .check_write(block, ASYNC_BLOCK_SIZE)
        .map_err(ExitReason::MemoryFault)?;
    let queue = memory.read_u64(block).map_err(ExitReason::MemoryFault)?;
    if queue != 0
        && !state
            .gdk_queues
            .lock()
            .expect("GDK queue handle table")
            .contains(queue)
    {
        return Ok(E_INVALIDARG);
    }
    // The full-block check above also rules out address overflow here.
    let callback = memory
        .read_u64(block + ASYNC_CALLBACK_OFFSET)
        .map_err(ExitReason::MemoryFault)?;
    if callback != 0 && memory.fetch_instruction_byte(callback).is_err() {
        return Ok(E_INVALIDARG);
    }
    Ok(0)
}

fn complete_with_value(
    state: &ServicesState,
    memory: &mut GuestMemory,
    block: u64,
    result: u64,
    value: AsyncValue,
) -> Result<u64, ExitReason> {
    let completion = super::xasync::complete_native_offline(state, memory, block, result);
    if matches!(completion, Ok(0)) {
        state
            .xgamesaves
            .lock()
            .expect("XGameSave state")
            .async_values
            .insert(block, value);
    } else if let AsyncValue::Provider(Ok(handle)) = value {
        state
            .xgamesaves
            .lock()
            .expect("XGameSave state")
            .providers
            .remove(&handle);
    }
    completion
}

fn take_async<T>(
    state: &ServicesState,
    block: u64,
    select: impl FnOnce(AsyncValue) -> Result<T, AsyncValue>,
) -> Option<T> {
    let mut saves = state.xgamesaves.lock().expect("XGameSave state");
    let value = saves.async_values.remove(&block)?;
    match select(value) {
        Ok(result) => Some(result),
        Err(value) => {
            saves.async_values.insert(block, value);
            None
        }
    }
}

fn allocate_guest(memory: &mut GuestMemory, bytes: usize) -> Option<u64> {
    memory
        .virtual_reserve_and_commit(
            0,
            bytes as u64,
            PAGE_READWRITE,
            MemoryPermissions::READ_WRITE,
            false,
            None,
        )
        .ok()
}

enum EnumerationItem {
    Container(ContainerInfo),
    Blob(BlobInfo),
}

fn container_info_layout(info: &ContainerInfo) -> (usize, usize, usize, usize) {
    let name = info.name.len() + 1;
    let display = info.display_name.len() + 1;
    let object = (name + display + 7) & !7;
    (name, display, object, object + 48)
}

fn blob_info_layout(info: &BlobInfo) -> (usize, usize, usize) {
    let name = info.name.len() + 1;
    let object = (name + 7) & !7;
    (name, object, object + 16)
}

fn prepare_item(
    memory: &mut GuestMemory,
    item: &EnumerationItem,
) -> Result<Option<(u64, u64)>, ExitReason> {
    match item {
        EnumerationItem::Container(info) => {
            let (name_len, _display_len, object_offset, total) = container_info_layout(info);
            let Some(base) = allocate_guest(memory, total) else {
                return Ok(None);
            };
            let name = base;
            let display = base + name_len as u64;
            let object = base + object_offset as u64;
            memory
                .write_bytes(name, info.name.as_bytes())
                .and_then(|_| memory.write_bytes(name + info.name.len() as u64, &[0]))
                .and_then(|_| memory.write_bytes(display, info.display_name.as_bytes()))
                .and_then(|_| memory.write_bytes(display + info.display_name.len() as u64, &[0]))
                .and_then(|_| memory.write_u64(object, name))
                .and_then(|_| memory.write_u64(object + 8, display))
                .and_then(|_| memory.write_bytes(object + 16, &info.blob_count.to_le_bytes()))
                .and_then(|_| memory.write_u64(object + 24, info.total_size))
                .and_then(|_| {
                    let seconds = info
                        .last_modified
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |duration| duration.as_secs());
                    memory.write_u64(object + 32, seconds)
                })
                .and_then(|_| memory.write_bytes(object + 40, &[u8::from(info.needs_sync)]))
                .map_err(ExitReason::MemoryFault)?;
            Ok(Some((base, object)))
        }
        EnumerationItem::Blob(info) => {
            let (_name_len, object_offset, total) = blob_info_layout(info);
            let Some(base) = allocate_guest(memory, total) else {
                return Ok(None);
            };
            let name = base;
            let object = base + object_offset as u64;
            memory
                .write_bytes(name, info.name.as_bytes())
                .and_then(|_| memory.write_bytes(name + info.name.len() as u64, &[0]))
                .and_then(|_| memory.write_u64(object, name))
                .and_then(|_| memory.write_bytes(object + 8, &(info.size as u32).to_le_bytes()))
                .map_err(ExitReason::MemoryFault)?;
            Ok(Some((base, object)))
        }
    }
}

struct EnumerationTask {
    items: Vec<EnumerationItem>,
    index: usize,
    context: u64,
    callback: u64,
    allocation: u64,
}

impl CallbackTask for EnumerationTask {
    fn resume(
        &mut self,
        result: u64,
        _teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        if self.allocation != 0 {
            let _ = memory.virtual_release(self.allocation, 0);
            self.allocation = 0;
        }
        if result & 0xff == 0 || self.index == self.items.len() {
            return Ok(CallbackStep::Return(0));
        }
        let item = &self.items[self.index];
        self.index += 1;
        let Some((allocation, object)) = prepare_item(memory, item)? else {
            return Ok(CallbackStep::Return(E_OUTOFMEMORY));
        };
        self.allocation = allocation;
        Ok(CallbackStep::Call {
            entry: self.callback,
            args: [object, self.context, 0, 0],
        })
    }
}

fn begin_enumeration(
    items: Vec<EnumerationItem>,
    context: u64,
    callback: u64,
    memory: &mut GuestMemory,
) -> Result<CallbackStart, ExitReason> {
    if callback == 0 {
        return Ok(CallbackStart::Return(E_INVALIDARG));
    }
    let mut task = EnumerationTask {
        items,
        index: 0,
        context,
        callback,
        allocation: 0,
    };
    match task.resume(1, 0, memory)? {
        CallbackStep::Call { entry, args } => Ok(CallbackStart::Call {
            task: Box::new(task),
            entry,
            args,
        }),
        CallbackStep::Return(value) => Ok(CallbackStart::Return(value)),
    }
}

fn enum_containers_start(
    state: &ServicesState,
    args: &Win64Args,
    memory: &mut GuestMemory,
    mode: ContainerEnumeration,
) -> Result<CallbackStart, ExitReason> {
    let (prefix, context, callback) = match mode {
        ContainerEnumeration::All => (String::new(), args.rdx, args.r8),
        ContainerEnumeration::Prefix => (
            if args.rdx == 0 {
                String::new()
            } else {
                match cstring(memory, args.rdx, MAX_NAME_BYTES) {
                    Ok(prefix) => prefix,
                    Err(error) => return Ok(CallbackStart::Return(error)),
                }
            },
            args.r8,
            args.r9,
        ),
        ContainerEnumeration::Exact => (
            match cstring(memory, args.rdx, MAX_NAME_BYTES) {
                Ok(name) => name,
                Err(error) => return Ok(CallbackStart::Return(error)),
            },
            args.r8,
            args.r9,
        ),
    };
    let items = {
        let saves = state.xgamesaves.lock().expect("XGameSave state");
        match provider(&saves, args.rcx)
            .and_then(|provider| provider.enumerate_containers().map_err(save_error))
        {
            Ok(items) => items,
            Err(error) => return Ok(CallbackStart::Return(error)),
        }
    };
    let items = items
        .into_iter()
        .filter(|item| match mode {
            ContainerEnumeration::All => true,
            ContainerEnumeration::Prefix => item.name.starts_with(&prefix),
            ContainerEnumeration::Exact => item.name == prefix,
        })
        .map(EnumerationItem::Container)
        .collect();
    begin_enumeration(items, context, callback, memory)
}

#[derive(Clone, Copy)]
enum ContainerEnumeration {
    All,
    Prefix,
    Exact,
}

fn enum_blobs_start(
    state: &ServicesState,
    args: &Win64Args,
    memory: &mut GuestMemory,
    by_name: bool,
) -> Result<CallbackStart, ExitReason> {
    let (prefix, context, callback) = if by_name {
        (
            if args.rdx == 0 {
                String::new()
            } else {
                match cstring(memory, args.rdx, MAX_NAME_BYTES) {
                    Ok(prefix) => prefix,
                    Err(error) => return Ok(CallbackStart::Return(error)),
                }
            },
            args.r8,
            args.r9,
        )
    } else {
        (String::new(), args.rdx, args.r8)
    };
    let items = {
        let saves = state.xgamesaves.lock().expect("XGameSave state");
        match container(&saves, args.rcx)
            .and_then(|container| container.enumerate_blobs().map_err(save_error))
        {
            Ok(items) => items,
            Err(error) => return Ok(CallbackStart::Return(error)),
        }
    };
    let items = items
        .into_iter()
        .filter(|item| !by_name || item.name.starts_with(&prefix))
        .map(EnumerationItem::Blob)
        .collect();
    begin_enumeration(items, context, callback, memory)
}

type BlobSet = (Vec<Vec<u8>>, Vec<Vec<u8>>);

fn read_blob_set(
    container: &SaveContainer,
    memory: &GuestMemory,
    names_address: u64,
    count: usize,
) -> std::result::Result<BlobSet, u64> {
    if count > MAX_NAMES || (count != 0 && names_address == 0) {
        return Err(E_INVALIDARG);
    }
    let mut names = Vec::with_capacity(count);
    let mut data = Vec::with_capacity(count);
    for index in 0..count {
        let pointer = memory
            .read_u64(names_address + index as u64 * 8)
            .map_err(|_| E_INVALIDARG)?;
        let name = cstring(memory, pointer, MAX_NAME_BYTES)?;
        let bytes = container.read_blob(&name).map_err(save_error)?;
        names.push(name.into_bytes());
        data.push(bytes);
    }
    Ok((names, data))
}

fn packed_blob_bytes(names: &[Vec<u8>], data: &[Vec<u8>]) -> u64 {
    let mut total = names.len() as u64 * 24;
    for (name, bytes) in names.iter().zip(data) {
        total += name.len() as u64 + 1 + bytes.len() as u64;
    }
    total
}

fn write_blob_pack(
    memory: &mut GuestMemory,
    output: u64,
    capacity: u64,
    names: &[Vec<u8>],
    data: &[Vec<u8>],
) -> Result<u64, ExitReason> {
    let required = packed_blob_bytes(names, data);
    if output == 0 && required != 0 {
        return Ok(E_INVALIDARG);
    }
    if capacity < required {
        return Ok(E_GS_PROVIDED_BUFFER_TOO_SMALL);
    }
    let count = names.len() as u64;
    let mut cursor = output + count * 24;
    for (index, (name, bytes)) in names.iter().zip(data).enumerate() {
        let header = output + index as u64 * 24;
        let name_address = cursor;
        memory
            .write_bytes(name_address, name)
            .and_then(|_| memory.write_bytes(name_address + name.len() as u64, &[0]))
            .map_err(ExitReason::MemoryFault)?;
        cursor += name.len() as u64 + 1;
        let data_address = cursor;
        memory
            .write_bytes(data_address, bytes)
            .map_err(ExitReason::MemoryFault)?;
        cursor += bytes.len() as u64;
        memory
            .write_u64(header, name_address)
            .and_then(|_| memory.write_bytes(header + 8, &(bytes.len() as u32).to_le_bytes()))
            .and_then(|_| memory.write_u64(header + 16, data_address))
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(0)
}

/// The answer for a result call that found no recorded value: the block's
/// guest-visible XAsync status word (internal+8) decides between a still
/// pending operation and an invalid one. The begin/completion path publishes
/// E_PENDING there before doing any work and the terminal status afterwards.
fn missing_async_result(memory: &GuestMemory, block: u64) -> u64 {
    const STATUS_OFFSET: u64 = 24 + 8;
    let mut bytes = [0u8; 4];
    let read = block
        .checked_add(STATUS_OFFSET)
        .ok_or(())
        .and_then(|address| memory.read_bytes(address, &mut bytes).map_err(|_| ()));
    match read {
        Ok(()) if u32::from_le_bytes(bytes) == E_PENDING as u32 => E_PENDING,
        _ => E_INVALIDARG,
    }
}

fn async_status_result(state: &ServicesState, memory: &GuestMemory, block: u64) -> u64 {
    match take_async(state, block, |value| match value {
        AsyncValue::Status(result) => Ok(result),
        other => Err(other),
    }) {
        Some(result) => result,
        None => missing_async_result(memory, block),
    }
}

pub(super) fn register(registry: &mut ImportRegistry, state: &std::sync::Arc<ServicesState>) {
    let init = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveInitializeProvider",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.r9 == 0 {
                return Ok(E_INVALIDARG);
            }
            memory
                .check_write(args.r9, 8)
                .map_err(ExitReason::MemoryFault)?;
            match open_provider(&init, memory, args.rcx, args.rdx)? {
                Ok(handle) => {
                    write_u64(memory, args.r9, handle)?;
                    Ok(0)
                }
                Err(error) => Ok(error),
            }
        },
    );

    let init_async = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveInitializeProviderAsync",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let block = args.r9;
            let admission = preflight_async_block(&init_async, memory, block)?;
            if admission != 0 {
                return Ok(admission);
            }
            let result = open_provider(&init_async, memory, args.rcx, args.rdx)?;
            complete_with_value(
                &init_async,
                memory,
                block,
                result.err().unwrap_or(0),
                AsyncValue::Provider(result),
            )
        },
    );

    let init_result = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveInitializeProviderResult",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            let mut saves = init_result.xgamesaves.lock().expect("XGameSave state");
            let result = match saves.async_values.get(&args.rcx) {
                Some(AsyncValue::Provider(Ok(handle))) => {
                    write_u64(memory, args.rdx, *handle)?;
                    0
                }
                Some(AsyncValue::Provider(Err(error))) => *error,
                Some(_) => return Ok(E_INVALIDARG),
                None => return Ok(missing_async_result(memory, args.rcx)),
            };
            saves.async_values.remove(&args.rcx);
            Ok(result)
        },
    );

    let close_provider = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveCloseProvider",
        ServiceStatus::Partial,
        move |args, _cpu, _memory| {
            close_provider
                .xgamesaves
                .lock()
                .expect("XGameSave state")
                .providers
                .remove(&args.rcx);
            Ok(0)
        },
    );

    let create_container = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveCreateContainer",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.r8 == 0 {
                return Ok(E_INVALIDARG);
            }
            let name = match cstring(memory, args.rdx, MAX_NAME_BYTES + 1) {
                Ok(name) => name,
                Err(error) => return Ok(error),
            };
            let mut saves = create_container.xgamesaves.lock().expect("XGameSave state");
            let created = provider(&saves, args.rcx)
                .and_then(|provider| provider.create_container(&name).map_err(save_error));
            let created = match created {
                Ok(created) => created,
                Err(error) => return Ok(error),
            };
            let handle = match saves.next_handle() {
                Ok(handle) => handle,
                Err(error) => return Ok(error),
            };
            saves.containers.insert(handle, created);
            drop(saves);
            write_u64(memory, args.r8, handle)?;
            Ok(0)
        },
    );

    let close_container = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveCloseContainer",
        ServiceStatus::Partial,
        move |args, _cpu, _memory| {
            close_container
                .xgamesaves
                .lock()
                .expect("XGameSave state")
                .containers
                .remove(&args.rcx);
            Ok(0)
        },
    );

    let delete_container = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveDeleteContainer",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let name = match cstring(memory, args.rdx, MAX_NAME_BYTES + 1) {
                Ok(name) => name,
                Err(error) => return Ok(error),
            };
            let saves = delete_container.xgamesaves.lock().expect("XGameSave state");
            match provider(&saves, args.rcx)
                .and_then(|provider| provider.delete_container(&name).map_err(save_error))
            {
                Ok(()) => Ok(0),
                Err(error) => Ok(error),
            }
        },
    );

    let delete_async = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveDeleteContainerAsync",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let block = args.r8;
            let admission = preflight_async_block(&delete_async, memory, block)?;
            if admission != 0 {
                return Ok(admission);
            }
            let result = match cstring(memory, args.rdx, MAX_NAME_BYTES + 1) {
                Ok(name) => {
                    let saves = delete_async.xgamesaves.lock().expect("XGameSave state");
                    provider(&saves, args.rcx)
                        .and_then(|provider| provider.delete_container(&name).map_err(save_error))
                        .err()
                        .unwrap_or(0)
                }
                Err(error) => error,
            };
            complete_with_value(
                &delete_async,
                memory,
                block,
                result,
                AsyncValue::Status(result),
            )
        },
    );

    let delete_result = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveDeleteContainerResult",
        ServiceStatus::Partial,
        move |args, _cpu, memory| Ok(async_status_result(&delete_result, memory, args.rcx)),
    );

    let quota = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveGetRemainingQuota",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            let remaining = {
                let saves = quota.xgamesaves.lock().expect("XGameSave state");
                match provider(&saves, args.rcx).and_then(|p| p.quota().map_err(save_error)) {
                    Ok(quota) => quota.remaining,
                    Err(error) => return Ok(error),
                }
            };
            write_u64(memory, args.rdx, remaining)?;
            Ok(0)
        },
    );

    let quota_async = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveGetRemainingQuotaAsync",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let result = {
                let saves = quota_async.xgamesaves.lock().expect("XGameSave state");
                provider(&saves, args.rcx).and_then(|p| p.quota().map_err(save_error))
            };
            let (status, value) = match result {
                Ok(quota) => (0, AsyncValue::Quota(quota.remaining as i64)),
                Err(error) => (error, AsyncValue::Status(error)),
            };
            complete_with_value(&quota_async, memory, args.rdx, status, value)
        },
    );

    let quota_result = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveGetRemainingQuotaResult",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.rdx == 0 {
                return Ok(E_INVALIDARG);
            }
            match take_async(&quota_result, args.rcx, |value| match value {
                AsyncValue::Quota(quota) => Ok(Ok(quota)),
                AsyncValue::Status(error) => Ok(Err(error)),
                other => Err(other),
            }) {
                Some(Ok(quota)) => {
                    write_u64(memory, args.rdx, quota as u64)?;
                    Ok(0)
                }
                Some(Err(error)) => Ok(error),
                None => Ok(missing_async_result(memory, args.rcx)),
            }
        },
    );

    let create_update = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveCreateUpdate",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            if args.r8 == 0 {
                return Ok(E_INVALIDARG);
            }
            // The display name is metadata of the atomic update, while the
            // stable container name remains the storage identity.
            let display_name = match cstring(memory, args.rdx, MAX_NAME_BYTES) {
                Ok(display_name) => display_name,
                Err(error) => return Ok(error),
            };
            let mut saves = create_update.xgamesaves.lock().expect("XGameSave state");
            let update = match container(&saves, args.rcx).and_then(|container| {
                container
                    .create_update_with_display_name(&display_name)
                    .map_err(save_error)
            }) {
                Ok(update) => update,
                Err(error) => return Ok(error),
            };
            let handle = match saves.next_handle() {
                Ok(handle) => handle,
                Err(error) => return Ok(error),
            };
            saves.updates.insert(handle, update);
            drop(saves);
            write_u64(memory, args.r8, handle)?;
            Ok(0)
        },
    );

    let close_update = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveCloseUpdate",
        ServiceStatus::Partial,
        move |args, _cpu, _memory| {
            close_update
                .xgamesaves
                .lock()
                .expect("XGameSave state")
                .updates
                .remove(&args.rcx);
            Ok(0)
        },
    );

    let submit_write = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveSubmitBlobWrite",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let name = match cstring(memory, args.rdx, MAX_NAME_BYTES + 1) {
                Ok(name) => name,
                Err(error) => return Ok(error),
            };
            let byte_count = args.r9 as usize;
            if byte_count > xenora_save::MAX_BLOB_BYTES {
                return Ok(E_GS_UPDATE_TOO_BIG);
            }
            let mut bytes = vec![0; byte_count];
            memory
                .read_bytes(args.r8, &mut bytes)
                .map_err(ExitReason::MemoryFault)?;
            let mut saves = submit_write.xgamesaves.lock().expect("XGameSave state");
            let Some(mut update) = saves.updates.remove(&args.rcx) else {
                return Ok(E_GS_HANDLE_EXPIRED);
            };
            let result = update.write_blob(&name, bytes).map_err(save_error);
            saves.updates.insert(args.rcx, update);
            match result {
                Ok(()) => Ok(0),
                Err(error) => Ok(error),
            }
        },
    );

    let submit_delete = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveSubmitBlobDelete",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let name = match cstring(memory, args.rdx, MAX_NAME_BYTES + 1) {
                Ok(name) => name,
                Err(error) => return Ok(error),
            };
            let mut saves = submit_delete.xgamesaves.lock().expect("XGameSave state");
            let Some(mut update) = saves.updates.remove(&args.rcx) else {
                return Ok(E_GS_HANDLE_EXPIRED);
            };
            let result = update.delete_blob(&name).map_err(save_error);
            saves.updates.insert(args.rcx, update);
            match result {
                Ok(()) => Ok(0),
                Err(error) => Ok(error),
            }
        },
    );

    let submit = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveSubmitUpdate",
        ServiceStatus::Partial,
        move |args, _cpu, _memory| {
            let update = submit
                .xgamesaves
                .lock()
                .expect("XGameSave state")
                .updates
                .remove(&args.rcx);
            match update {
                Some(update) => match update.submit() {
                    Ok(()) => Ok(0),
                    Err(error) => Ok(save_error(error)),
                },
                None => Ok(E_GS_HANDLE_EXPIRED),
            }
        },
    );

    let submit_async = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveSubmitUpdateAsync",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let admission = preflight_async_block(&submit_async, memory, args.rdx)?;
            if admission != 0 {
                return Ok(admission);
            }
            let update = submit_async
                .xgamesaves
                .lock()
                .expect("XGameSave state")
                .updates
                .remove(&args.rcx);
            let result = match update {
                Some(update) => update.submit().err().map_or(0, save_error),
                None => E_GS_HANDLE_EXPIRED,
            };
            complete_with_value(
                &submit_async,
                memory,
                args.rdx,
                result,
                AsyncValue::Status(result),
            )
        },
    );

    let submit_result = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveSubmitUpdateResult",
        ServiceStatus::Partial,
        move |args, _cpu, memory| Ok(async_status_result(&submit_result, memory, args.rcx)),
    );

    let read = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveReadBlobData",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let count_address = args.r8;
            let capacity = args.r9;
            let output = args.get(4, memory).map_err(ExitReason::MemoryFault)?;
            if count_address == 0 {
                return Ok(E_INVALIDARG);
            }
            let count = read_u32(memory, count_address)? as usize;
            let (names, data) = {
                let saves = read.xgamesaves.lock().expect("XGameSave state");
                match container(&saves, args.rcx)
                    .and_then(|container| read_blob_set(container, memory, args.rdx, count))
                {
                    Ok(blobs) => blobs,
                    Err(error) => return Ok(error),
                }
            };
            let result = write_blob_pack(memory, output, capacity, &names, &data)?;
            if result == 0 {
                write_u32(memory, count_address, names.len() as u32)?;
            }
            Ok(result)
        },
    );

    let read_async = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveReadBlobDataAsync",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let count = args.r8 as usize;
            let block = args.r9;
            let read_result = {
                let saves = read_async.xgamesaves.lock().expect("XGameSave state");
                container(&saves, args.rcx)
                    .and_then(|container| read_blob_set(container, memory, args.rdx, count))
            };
            let (status, value) = match read_result {
                Ok((names, data)) => (0, AsyncValue::Read { names, data }),
                Err(error) => (error, AsyncValue::Status(error)),
            };
            complete_with_value(&read_async, memory, block, status, value)
        },
    );

    let read_result = std::sync::Arc::clone(state);
    registry.register_with_status(
        MODULE,
        "XGameSaveReadBlobDataResult",
        ServiceStatus::Partial,
        move |args, _cpu, memory| {
            let capacity = args.rdx;
            let output = args.r8;
            let count_output = args.r9;
            if count_output == 0 {
                return Ok(E_INVALIDARG);
            }
            match take_async(&read_result, args.rcx, |value| match value {
                AsyncValue::Read { names, data } => Ok(Ok((names, data))),
                AsyncValue::Status(error) => Ok(Err(error)),
                other => Err(other),
            }) {
                Some(Ok((names, data))) => {
                    let count = names.len() as u32;
                    let result = write_blob_pack(memory, output, capacity, &names, &data)?;
                    if result == 0 {
                        write_u32(memory, count_output, count)?;
                    }
                    Ok(result)
                }
                Some(Err(error)) => Ok(error),
                None => Ok(missing_async_result(memory, args.rcx)),
            }
        },
    );

    let enum_all = std::sync::Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "XGameSaveEnumerateContainerInfo",
        ServiceStatus::Partial,
        move |args, _teb, memory, _scratch| {
            enum_containers_start(&enum_all, args, memory, ContainerEnumeration::All)
        },
    );
    let enum_prefix = std::sync::Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "XGameSaveEnumerateContainerInfoByName",
        ServiceStatus::Partial,
        move |args, _teb, memory, _scratch| {
            enum_containers_start(&enum_prefix, args, memory, ContainerEnumeration::Prefix)
        },
    );
    let get_container = std::sync::Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "XGameSaveGetContainerInfo",
        ServiceStatus::Partial,
        move |args, _teb, memory, _scratch| {
            enum_containers_start(&get_container, args, memory, ContainerEnumeration::Exact)
        },
    );
    let enum_blobs = std::sync::Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "XGameSaveEnumerateBlobInfo",
        ServiceStatus::Partial,
        move |args, _teb, memory, _scratch| enum_blobs_start(&enum_blobs, args, memory, false),
    );
    let enum_blobs_prefix = std::sync::Arc::clone(state);
    registry.register_callback_task(
        MODULE,
        "XGameSaveEnumerateBlobInfoByName",
        ServiceStatus::Partial,
        move |args, _teb, memory, _scratch| {
            enum_blobs_start(&enum_blobs_prefix, args, memory, true)
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::CpuState;
    use crate::services::MockClock;
    use std::sync::Arc;

    #[test]
    fn documents_save_root_follows_an_absolute_home_only() {
        assert_eq!(
            documents_save_root(Some(std::ffi::OsStr::new("/home/tester"))),
            Some(PathBuf::from(
                "/home/tester/Documents/Example Publisher/ExampleGame/saves"
            ))
        );
        assert_eq!(documents_save_root(None), None);
        assert_eq!(
            documents_save_root(Some(std::ffi::OsStr::new("relative/home"))),
            None
        );
        assert_eq!(documents_save_root(Some(std::ffi::OsStr::new(""))), None);
        // The guest-drive settings root in files.rs defaults to this
        // same saves root (inside the one title directory), so both
        // stores share one title data directory by default.
        assert_eq!(
            documents_save_root(Some(std::ffi::OsStr::new("/home/tester")))
                .and_then(|root| root.parent().map(|parent| parent.to_path_buf())),
            Some(PathBuf::from(
                "/home/tester/Documents/Example Publisher/ExampleGame"
            ))
        );
    }

    #[test]
    fn failed_native_completion_releases_the_unpublished_provider() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let mut memory = GuestMemory::new();
        let block = allocate_guest(&mut memory, ASYNC_BLOCK_SIZE).unwrap();
        // Completed payload-free blocks are reusable. Supply an invalid
        // callback instead to exercise rollback on a rejected completion.
        memory.write_u64(block + 16, 1).unwrap();
        let root = std::env::temp_dir().join(format!(
            "xenora-save-provider-rollback-{}-{}",
            std::process::id(),
            TEMP_ROOT_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        for (attempt, rejected_block) in [block, 1].into_iter().enumerate() {
            let provider = SaveProvider::open_with_default_quota(&root).unwrap();
            state
                .xgamesaves
                .lock()
                .unwrap()
                .providers
                .insert(FIRST_SAVE_HANDLE, provider);
            let completion = complete_with_value(
                &state,
                &mut memory,
                rejected_block,
                0,
                AsyncValue::Provider(Ok(FIRST_SAVE_HANDLE)),
            );
            if attempt == 0 {
                assert_eq!(completion, Ok(E_INVALIDARG));
            } else {
                assert!(matches!(completion, Err(ExitReason::MemoryFault(_))));
            }
            let saves = state.xgamesaves.lock().unwrap();
            assert!(!saves.providers.contains_key(&FIRST_SAVE_HANDLE));
            assert!(saves.async_values.is_empty());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn provider_result_can_be_retrieved_after_a_faulting_output_write() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut memory = GuestMemory::new();
        let output = allocate_guest(&mut memory, 8).unwrap();
        let block = 0x1234;
        let mut registry = ImportRegistry::new();
        register(&mut registry, &state);
        let result = &registry
            .binding(MODULE, "XGameSaveInitializeProviderResult")
            .unwrap()
            .handler;
        let mut cpu = CpuState::new(0, 0);
        state
            .xgamesaves
            .lock()
            .unwrap()
            .async_values
            .insert(block, AsyncValue::Provider(Ok(FIRST_SAVE_HANDLE)));
        let mut args = Win64Args {
            rcx: block,
            rdx: 1,
            r8: 0,
            r9: 0,
            rsp: 0,
        };
        assert!(matches!(
            result(&args, &mut cpu, &mut memory),
            Err(ExitReason::MemoryFault(_))
        ));
        // A different result function must also leave the provider available.
        assert_eq!(async_status_result(&state, &memory, block), E_INVALIDARG);
        args.rdx = output;
        assert_eq!(result(&args, &mut cpu, &mut memory), Ok(0));
        assert_eq!(memory.read_u64(output).unwrap(), FIRST_SAVE_HANDLE);
        assert_eq!(result(&args, &mut cpu, &mut memory), Ok(E_INVALIDARG));

        state
            .xgamesaves
            .lock()
            .unwrap()
            .async_values
            .insert(block, AsyncValue::Provider(Err(E_HANDLE)));
        // A failed operation returns its typed error without writing the output.
        args.rdx = 1;
        assert_eq!(result(&args, &mut cpu, &mut memory), Ok(E_HANDLE));
        assert_eq!(result(&args, &mut cpu, &mut memory), Ok(E_INVALIDARG));
    }

    #[test]
    fn null_and_empty_configuration_select_the_default_namespace() {
        let mut memory = GuestMemory::new();
        assert_eq!(read_configuration(&memory, 0).unwrap(), "");
        let address = allocate_guest(&mut memory, 8).unwrap();
        memory.write_bytes(address, &[0]).unwrap();
        assert_eq!(read_configuration(&memory, address).unwrap(), "");
        memory.write_bytes(address, b"scid\0").unwrap();
        assert_eq!(read_configuration(&memory, address).unwrap(), "scid");
    }

    #[test]
    fn long_configurations_are_hashed_into_distinct_bounded_sessions() {
        assert_eq!(configuration_session(7, ""), "u7_default");
        assert_eq!(configuration_session(7, "scid"), "u7-c2NpZA");
        let first = configuration_session(7, &"x".repeat(200));
        assert_eq!(first, configuration_session(7, &"x".repeat(200)));
        assert_ne!(first, configuration_session(7, &"y".repeat(200)));
        assert!(first.starts_with("u7_h1-"));
        assert!(first.len() <= xenora_save::MAX_SESSION_NAME_BYTES);
    }

    #[test]
    fn a_pending_status_word_answers_e_pending() {
        let mut memory = GuestMemory::new();
        let block = allocate_guest(&mut memory, ASYNC_BLOCK_SIZE).unwrap();
        assert_eq!(missing_async_result(&memory, block), E_INVALIDARG);
        memory
            .write_bytes(block + 32, &(E_PENDING as u32).to_le_bytes())
            .unwrap();
        assert_eq!(missing_async_result(&memory, block), E_PENDING);
        memory.write_bytes(block + 32, &0u32.to_le_bytes()).unwrap();
        assert_eq!(missing_async_result(&memory, block), E_INVALIDARG);
        assert_eq!(missing_async_result(&memory, 1), E_INVALIDARG);
    }

    #[test]
    fn null_and_unknown_user_handles_fall_back_to_the_paired_user() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        let paired = {
            let mut users = state.xusers.lock().unwrap();
            let handle = users.find_for_device_handle().unwrap();
            let user = users.user(handle).unwrap();
            let identity = (user.local_id().unwrap(), user.fixture_key().unwrap());
            drop(users.release_handle(handle));
            identity
        };
        assert_eq!(resolve_user(&state, 0).unwrap(), paired);
        assert_eq!(resolve_user(&state, 0xdead_beef).unwrap(), paired);
    }
}
