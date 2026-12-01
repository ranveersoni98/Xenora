// SPDX-License-Identifier: GPL-3.0-or-later

//! Current-user registry data and handles live only in the guest's registry.

use super::{ERROR_ACCESS_DENIED, ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED, ServicesState};
use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError};
use std::collections::BTreeMap;

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_MORE_DATA: u32 = 234;
const HKCU: u32 = 0x8000_0001;
const ROOTS: [u32; 5] = [
    0x8000_0000, // HKEY_CLASSES_ROOT
    HKCU,
    0x8000_0002, // HKEY_LOCAL_MACHINE
    0x8000_0003, // HKEY_USERS
    0x8000_0005, // HKEY_CURRENT_CONFIG
];
const KEY_QUERY_VALUE: u32 = 1;
const KEY_SET_VALUE: u32 = 2;
const LEGACY_ACCESS: u32 = KEY_QUERY_VALUE | KEY_SET_VALUE;
const WOW64_VIEWS: u32 = 0x0300;
const REG_DWORD: u32 = 4;
const DWORD_BYTES: u32 = 4;
const REG_CREATED_NEW_KEY: u32 = 1;
const REG_OPENED_EXISTING_KEY: u32 = 2;
const MAX_NAME_UNITS: usize = 1024;
const MAX_KEY_DEPTH: usize = 32;
const MAX_KEYS: usize = 128;
const MAX_VALUES: usize = 256;
const MAX_HANDLES: usize = 128;
const HANDLE_BASE: u64 = 0x5245_4700_0000_0000;

enum RegistryError {
    Status(u32),
    Memory(MemoryError),
}

impl From<u32> for RegistryError {
    fn from(status: u32) -> Self {
        Self::Status(status)
    }
}

impl From<MemoryError> for RegistryError {
    fn from(error: MemoryError) -> Self {
        Self::Memory(error)
    }
}

type RegistryResult<T> = Result<T, RegistryError>;

fn predefined_root(handle: u64) -> Option<u32> {
    // Win64 sign-extends the LONG from winreg.h. Older Xenora guests also
    // pass the zero-extended form of the same root constant.
    ROOTS
        .into_iter()
        .find(|&root| handle == u64::from(root) || handle == i64::from(root as i32) as u64)
}

fn requested_access(mask: u32) -> RegistryResult<u32> {
    if mask & WOW64_VIEWS == WOW64_VIEWS {
        return Err(ERROR_INVALID_PARAMETER.into());
    }
    Ok(mask & LEGACY_ACCESS)
}

fn read_name(memory: &GuestMemory, address: u64, wide: bool) -> RegistryResult<String> {
    if address == 0 {
        return Ok(String::new());
    }
    if wide {
        let mut units = Vec::new();
        for index in 0..=MAX_NAME_UNITS {
            let offset = address
                .checked_add(2 * index as u64)
                .ok_or(MemoryError::Overflow)?;
            let unit = memory.read_u16(offset)?;
            if unit == 0 {
                return String::from_utf16(&units).map_err(|_| ERROR_INVALID_PARAMETER.into());
            }
            units.push(unit);
        }
    } else {
        let mut bytes = Vec::new();
        for index in 0..=MAX_NAME_UNITS {
            let offset = address
                .checked_add(index as u64)
                .ok_or(MemoryError::Overflow)?;
            let byte = memory.read_u8(offset)?;
            if byte == 0 {
                return String::from_utf8(bytes).map_err(|_| ERROR_INVALID_PARAMETER.into());
            }
            bytes.push(byte);
        }
    }
    Err(ERROR_INVALID_PARAMETER.into())
}

fn canonical_name(name: &str) -> String {
    name.chars()
        .map(|character| {
            let mut upper = character.to_uppercase();
            let first = upper.next().unwrap_or(character);
            // Keep an expanding lowercase spelling distinct from a name
            // that actually contains the corresponding sequence of letters.
            if upper.next().is_none() {
                first
            } else {
                character
            }
        })
        .collect()
}

fn relative_path(parent: &str, child: &str) -> RegistryResult<String> {
    if child.is_empty() {
        return Ok(parent.to_owned());
    }
    let child = canonical_name(child);
    let path = if parent.is_empty() {
        child
    } else {
        format!("{parent}\\{child}")
    };
    if path.encode_utf16().count() > MAX_NAME_UNITS
        || path.split('\\').count() > MAX_KEY_DEPTH
        || path
            .split('\\')
            .any(|part| part.is_empty() || part.encode_utf16().count() > 255)
    {
        return Err(ERROR_INVALID_PARAMETER.into());
    }
    Ok(path)
}

struct OpenKey {
    path: String,
    access: u32,
}

pub(crate) struct GuestRegistry {
    keys: BTreeMap<String, BTreeMap<String, u32>>,
    handles: BTreeMap<u64, OpenKey>,
    next_handle: u32,
    value_count: usize,
}

impl Default for GuestRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl GuestRegistry {
    fn new() -> Self {
        Self {
            keys: BTreeMap::from([(String::new(), BTreeMap::new())]),
            handles: BTreeMap::new(),
            next_handle: 0,
            value_count: 0,
        }
    }

    fn key(&self, handle: u64) -> RegistryResult<(u32, &str, u32)> {
        if let Some(root) = predefined_root(handle) {
            return Ok((root, "", LEGACY_ACCESS));
        }
        let key = self.handles.get(&handle).ok_or(ERROR_INVALID_HANDLE)?;
        Ok((HKCU, &key.path, key.access))
    }

    fn available_handle(&self) -> RegistryResult<u64> {
        if self.handles.len() >= MAX_HANDLES {
            return Err(ERROR_NOT_ENOUGH_MEMORY.into());
        }
        let next = self
            .next_handle
            .checked_add(1)
            .ok_or(ERROR_NOT_ENOUGH_MEMORY)?;
        Ok(HANDLE_BASE + u64::from(next))
    }

    fn insert_handle(&mut self, handle: u64, path: String, access: u32) {
        self.handles.insert(handle, OpenKey { path, access });
        self.next_handle = (handle - HANDLE_BASE) as u32;
    }

    #[allow(clippy::too_many_arguments)]
    fn open(
        &mut self,
        memory: &mut GuestMemory,
        key: u64,
        subkey_ptr: u64,
        reserved: u64,
        sam: u64,
        output: u64,
        legacy: bool,
        wide: bool,
    ) -> RegistryResult<()> {
        let access = if legacy {
            LEGACY_ACCESS
        } else {
            if reserved as u32 != 0 {
                return Err(ERROR_INVALID_PARAMETER.into());
            }
            requested_access(sam as u32)?
        };
        if output == 0 {
            return Err(ERROR_INVALID_PARAMETER.into());
        }
        let (root, parent, _) = self.key(key)?;
        let subkey = read_name(memory, subkey_ptr, wide)?;
        if subkey.is_empty() && (legacy || predefined_root(key).is_some()) {
            memory.write_u64(output, key)?;
            return Ok(());
        }
        if root != HKCU {
            return Err(ERROR_FILE_NOT_FOUND.into());
        }
        let path = relative_path(parent, &subkey)?;
        if !self.keys.contains_key(&path) {
            return Err(ERROR_FILE_NOT_FOUND.into());
        }
        let handle = self.available_handle()?;
        memory.write_u64(output, handle)?;
        self.insert_handle(handle, path, access);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        &mut self,
        memory: &mut GuestMemory,
        key: u64,
        subkey_ptr: u64,
        reserved: u64,
        options: u64,
        access_mask: u64,
        security: u64,
        output: u64,
        disposition: u64,
    ) -> RegistryResult<()> {
        let (root, parent, _) = self.key(key)?;
        let options = options as u32;
        let access = requested_access(access_mask as u32)?;
        if subkey_ptr == 0 || reserved as u32 != 0 || output == 0 {
            return Err(ERROR_INVALID_PARAMETER.into());
        }
        if root != HKCU {
            return Err(ERROR_ACCESS_DENIED.into());
        }
        // Both ordinary and volatile keys have the same guest-run lifetime.
        if options > 1 || security != 0 {
            return Err(ERROR_NOT_SUPPORTED.into());
        }
        let path = relative_path(parent, &read_name(memory, subkey_ptr, true)?)?;
        let mut missing = Vec::new();
        if !self.keys.contains_key(&path) {
            for (offset, _) in path.match_indices('\\') {
                let prefix = &path[..offset];
                if !self.keys.contains_key(prefix) {
                    missing.push(prefix);
                }
            }
            missing.push(path.as_str());
        }
        if self.keys.len() + missing.len() > MAX_KEYS {
            return Err(ERROR_NOT_ENOUGH_MEMORY.into());
        }

        let handle = self.available_handle()?;
        memory.check_write(output, 8)?;
        if disposition != 0 {
            memory.write_u32(
                disposition,
                if missing.is_empty() {
                    REG_OPENED_EXISTING_KEY
                } else {
                    REG_CREATED_NEW_KEY
                },
            )?;
        }
        memory.write_u64(output, handle)?;
        for key in missing {
            self.keys.insert(key.to_owned(), BTreeMap::new());
        }
        self.insert_handle(handle, path, access);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn set(
        &mut self,
        memory: &GuestMemory,
        key: u64,
        name_ptr: u64,
        reserved: u64,
        value_type: u64,
        data: u64,
        size: u64,
    ) -> RegistryResult<()> {
        let (root, path, access) = self.key(key)?;
        if root != HKCU || access & KEY_SET_VALUE == 0 {
            return Err(ERROR_ACCESS_DENIED.into());
        }
        if value_type as u32 != REG_DWORD {
            return Err(ERROR_NOT_SUPPORTED.into());
        }
        if reserved as u32 != 0 || data == 0 || size as u32 != DWORD_BYTES {
            return Err(ERROR_INVALID_PARAMETER.into());
        }
        let name = canonical_name(&read_name(memory, name_ptr, true)?);
        let value = memory.read_u32(data)?;
        let path = path.to_owned();
        let values = self.keys.get_mut(&path).expect("open registry key");
        if !values.contains_key(&name) {
            if self.value_count >= MAX_VALUES {
                return Err(ERROR_NOT_ENOUGH_MEMORY.into());
            }
            self.value_count += 1;
        }
        values.insert(name, value);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn query(
        &self,
        memory: &mut GuestMemory,
        key: u64,
        name_ptr: u64,
        reserved: u64,
        type_out: u64,
        data: u64,
        size: u64,
        wide: bool,
    ) -> RegistryResult<()> {
        let (root, path, access) = self.key(key)?;
        if access & KEY_QUERY_VALUE == 0 {
            return Err(ERROR_ACCESS_DENIED.into());
        }
        let name = canonical_name(&read_name(memory, name_ptr, wide)?);
        if root != HKCU {
            return Err(ERROR_FILE_NOT_FOUND.into());
        }
        let values = self.keys.get(path).expect("open registry key");
        let value = *values.get(&name).ok_or(ERROR_FILE_NOT_FOUND)?;

        if reserved != 0 || data != 0 && size == 0 {
            return Err(ERROR_INVALID_PARAMETER.into());
        }
        let short = data != 0 && memory.read_u32(size)? < DWORD_BYTES;
        if data != 0 && !short {
            memory.check_write(data, DWORD_BYTES as usize)?;
        }
        if size != 0 {
            memory.check_write(size, 4)?;
        }
        if type_out != 0 {
            memory.write_u32(type_out, REG_DWORD)?;
        }
        if size != 0 {
            memory.write_u32(size, DWORD_BYTES)?;
        }
        if short {
            return Err(ERROR_MORE_DATA.into());
        }
        if data != 0 {
            memory.write_u32(data, value)?;
        }
        Ok(())
    }

    fn close(&mut self, handle: u64) -> u32 {
        if predefined_root(handle).is_some() || self.handles.remove(&handle).is_some() {
            0
        } else {
            ERROR_INVALID_HANDLE
        }
    }
}

fn status(state: &ServicesState, teb: u64, result: RegistryResult<()>) -> Result<u64, ExitReason> {
    match result {
        Ok(()) => Ok(0),
        Err(RegistryError::Status(error)) => state.fail(teb, error, u64::from(error)),
        Err(RegistryError::Memory(error)) => Err(ExitReason::MemoryFault(error)),
    }
}

/// Open a registry key. The legacy form has a three-argument ABI and
/// uses its third argument for the output handle. The Ex forms use the
/// fifth argument and validate the access mask and reserved argument.
#[allow(clippy::too_many_arguments)]
pub(super) fn reg_open_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    key: u64,
    subkey: u64,
    reserved: u64,
    sam: u64,
    output: u64,
    legacy: bool,
    wide: bool,
) -> Result<u64, ExitReason> {
    let result = state
        .guest_registry()
        .lock()
        .expect("guest registry")
        .open(memory, key, subkey, reserved, sam, output, legacy, wide);
    status(state, teb, result)
}

/// RegCreateKeyExW creates the missing keys of the path inside the
/// current-user hive and answers whether the key was new.
#[allow(clippy::too_many_arguments)]
pub(super) fn reg_create_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    key: u64,
    subkey: u64,
    reserved: u64,
    options: u64,
    access: u64,
    security: u64,
    output: u64,
    disposition: u64,
) -> Result<u64, ExitReason> {
    let result = state
        .guest_registry()
        .lock()
        .expect("guest registry")
        .create(
            memory,
            key,
            subkey,
            reserved,
            options,
            access,
            security,
            output,
            disposition,
        );
    status(state, teb, result)
}

/// RegSetValueExW stores the one supported value form — a dword — under
/// the canonicalized name.
#[allow(clippy::too_many_arguments)] // Preserves the Win32 RegSetValueEx arguments and guest context.
pub(super) fn reg_set_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    key: u64,
    name: u64,
    reserved: u64,
    value_type: u64,
    data: u64,
    size: u64,
) -> Result<u64, ExitReason> {
    let memory_read: &GuestMemory = memory;
    let result = state.guest_registry().lock().expect("guest registry").set(
        memory_read,
        key,
        name,
        reserved,
        value_type,
        data,
        size,
    );
    status(state, teb, result)
}

/// The query of a registry value: type, size and data beside the
/// documented short-buffer answer.
#[allow(clippy::too_many_arguments)]
pub(super) fn reg_query_typed(
    state: &ServicesState,
    teb: u64,
    memory: &mut GuestMemory,
    key: u64,
    name: u64,
    reserved: u64,
    type_out: u64,
    data: u64,
    size: u64,
    wide: bool,
) -> Result<u64, ExitReason> {
    let result = state
        .guest_registry()
        .lock()
        .expect("guest registry")
        .query(memory, key, name, reserved, type_out, data, size, wide);
    status(state, teb, result)
}

/// RegCloseKey releases the handle and answers the error directly as its
/// return value rather than through the last-error channel.
pub(super) fn reg_close_typed(state: &ServicesState, key: u64) -> u64 {
    u64::from(
        state
            .guest_registry()
            .lock()
            .expect("guest registry")
            .close(key),
    )
}
