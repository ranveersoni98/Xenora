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
    Provider(u64),
    Quota(i64),
    Read {
        names: Vec<Vec<u8>>,
        data: Vec<Vec<u8>>,
    },
    Status(u64),
}

impl Default for XGameSaves {
    fn default() -> Self {
        Self {
            root: match std::env::var_os("XENORA_SAVE_ROOT") {
                Some(path) => {
                    let path = PathBuf::from(path);
                    path.is_absolute().then_some(path)
                }
                None => Some(std::env::temp_dir().join(format!(
                    "xenora-xgamesave-{}-{}",
                    std::process::id(),
                    TEMP_ROOT_SEQUENCE.fetch_add(1, Ordering::Relaxed)
                ))),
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

fn configuration_session(user: u64, configuration: &str) -> Option<String> {
    // Base64url is collision-free and uses only xenora-save's session
    // alphabet. A normal textual SCID GUID therefore fits with room to spare;
    // longer printable strings are refused rather than compressed into a
    // lossy hash that could merge two titles' namespaces.
    let prefix = format!("u{user}-");
    let encoded = base64url_encode(configuration.as_bytes());
    (prefix.len() + encoded.len() <= xenora_save::MAX_SESSION_NAME_BYTES).then(|| prefix + &encoded)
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

fn open_provider(
    state: &ServicesState,
    memory: &GuestMemory,
    user_handle: u64,
    configuration_address: u64,
) -> Result<std::result::Result<u64, u64>, ExitReason> {
    let (local_id, fixture_key) = {
        let users = state.xusers.lock().expect("XUser state");
        match users.user(user_handle).and_then(|user| {
            let id = user.local_id().map_err(|_| E_HANDLE)?;
            let key = user.fixture_key().map_err(|_| E_HANDLE)?;
            Ok((id, key))
        }) {
            Ok(identity) => identity,
            Err(error) => return Ok(Err(error)),
        }
    };
    let configuration = match cstring(memory, configuration_address, MAX_NAME_BYTES) {
        Ok(value)
            if !value.is_empty() && value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) =>
        {
            value
        }
        _ => return Ok(Err(E_INVALIDARG)),
    };
    let session = if fixture_key == LEGACY_FIXTURE_KEY {
        let Some(session) = configuration_session(local_id, &configuration) else {
            return Ok(Err(E_INVALIDARG));
        };
        session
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

fn complete_with_value(
    state: &ServicesState,
    memory: &mut GuestMemory,
    block: u64,
    result: u64,
    value: AsyncValue,
) -> Result<u64, ExitReason> {
    if block == 0 {
        return Ok(E_INVALIDARG);
    }
    let completion = super::xasync::complete_native_offline(state, memory, block, result)?;
    if completion == 0 {
        state
            .xgamesaves
            .lock()
            .expect("XGameSave state")
            .async_values
            .insert(block, value);
    }
    Ok(completion)
}

fn take_async<T>(
    state: &ServicesState,
    block: u64,
    select: impl FnOnce(AsyncValue) -> Option<T>,
) -> Option<T> {
    let value = state
        .xgamesaves
        .lock()
        .expect("XGameSave state")
        .async_values
        .remove(&block)?;
    select(value)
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

fn async_status_result(state: &ServicesState, block: u64) -> u64 {
    match take_async(state, block, |value| match value {
        AsyncValue::Status(result) => Some(result),
        _ => None,
    }) {
        Some(result) => result,
        None => E_INVALIDARG,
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
            let (result, value) = match open_provider(&init_async, memory, args.rcx, args.rdx)? {
                Ok(handle) => (0, AsyncValue::Provider(handle)),
                Err(error) => (error, AsyncValue::Status(error)),
            };
            complete_with_value(&init_async, memory, block, result, value)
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
            match take_async(&init_result, args.rcx, |value| match value {
                AsyncValue::Provider(handle) => Some(Ok(handle)),
                AsyncValue::Status(error) => Some(Err(error)),
                _ => None,
            }) {
                Some(Ok(handle)) => {
                    write_u64(memory, args.rdx, handle)?;
                    Ok(0)
                }
                Some(Err(error)) => Ok(error),
                None => Ok(E_INVALIDARG),
            }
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
        move |args, _cpu, _memory| Ok(async_status_result(&delete_result, args.rcx)),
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
                AsyncValue::Quota(quota) => Some(Ok(quota)),
                AsyncValue::Status(error) => Some(Err(error)),
                _ => None,
            }) {
                Some(Ok(quota)) => {
                    write_u64(memory, args.rdx, quota as u64)?;
                    Ok(0)
                }
                Some(Err(error)) => Ok(error),
                None => Ok(E_INVALIDARG),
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
        move |args, _cpu, _memory| Ok(async_status_result(&submit_result, args.rcx)),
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
                AsyncValue::Read { names, data } => Some(Ok((names, data))),
                AsyncValue::Status(error) => Some(Err(error)),
                _ => None,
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
                None => Ok(E_INVALIDARG),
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
