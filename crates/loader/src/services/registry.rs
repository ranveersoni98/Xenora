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
const HKLM: u32 = 0x8000_0002;
/// Canonical (uppercase) path of the OEM key carrying the console device
/// type. Title-linked code reads `ConsoleMode` here and takes a missing
/// value for a PC, so Xenora must answer it: Series X `0x64`, Series S
/// `0x60` (the same selection `XENORA_CONSOLE=series-s` drives elsewhere).
const OEM_KEY_PATH: &str = "SOFTWARE\\MICROSOFT\\WINDOWS NT\\CURRENTVERSION\\OEM";
const CONSOLE_MODE_VALUE: &str = "CONSOLEMODE";

fn console_mode_value() -> u32 {
    if std::env::var_os("XENORA_CONSOLE").is_some_and(|v| v == "series-s") {
        0x60
    } else {
        0x64
    }
}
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
    root: u32,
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
        Ok((key.root, &key.path, key.access))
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

    fn insert_handle(&mut self, handle: u64, root: u32, path: String, access: u32) {
        self.handles.insert(handle, OpenKey { root, path, access });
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
        let path = relative_path(parent, &subkey)?;
        if root == HKLM {
            // The synthetic OEM key only; the title opens it in one call
            // with the full path and has no subkeys.
            if path != OEM_KEY_PATH {
                return Err(ERROR_FILE_NOT_FOUND.into());
            }
            let handle = self.available_handle()?;
            memory.write_u64(output, handle)?;
            self.insert_handle(handle, HKLM, path, access);
            return Ok(());
        }
        if root != HKCU {
            return Err(ERROR_FILE_NOT_FOUND.into());
        }
        if !self.keys.contains_key(&path) {
            return Err(ERROR_FILE_NOT_FOUND.into());
        }
        let handle = self.available_handle()?;
        memory.write_u64(output, handle)?;
        self.insert_handle(handle, HKCU, path, access);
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
        self.insert_handle(handle, HKCU, path, access);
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
        let synthetic = root == HKLM && path == OEM_KEY_PATH;
        if root != HKCU && !synthetic {
            return Err(ERROR_FILE_NOT_FOUND.into());
        }
        let value = if synthetic {
            if name != CONSOLE_MODE_VALUE {
                return Err(ERROR_FILE_NOT_FOUND.into());
            }
            let value = console_mode_value();
            if std::env::var_os("XENORA_SERVICE_TRACE").is_some_and(|v| v == "1") {
                eprintln!("[registry] ConsoleMode -> {value:#x}");
            }
            value
        } else {
            let values = self.keys.get(path).expect("open registry key");
            *values.get(&name).ok_or(ERROR_FILE_NOT_FOUND)?
        };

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

fn phoenix_lookup(
    r: &GuestRegistry,
    m: &GuestMemory,
    key: u64,
    sub: u64,
    name: u64,
) -> RegistryResult<u32> {
    let (root, parent, access) = r.key(key)?;
    if access & KEY_QUERY_VALUE == 0 {
        return Err(ERROR_ACCESS_DENIED.into());
    }
    if root != HKCU {
        return Err(ERROR_FILE_NOT_FOUND.into());
    }
    let path = relative_path(parent, &read_name(m, sub, true)?)?;
    let name = canonical_name(&read_name(m, name, true)?);
    r.keys
        .get(&path)
        .and_then(|v| v.get(&name))
        .copied()
        .ok_or(ERROR_FILE_NOT_FOUND.into())
}

// PHOENIX XXIV: documented RegGetValueW flags and lookup precedence.
const RRF_ZEROONFAILURE: u32 = 0x2000_0000;
const RRF_NOEXPAND: u32 = 0x1000_0000;
const RRF_TYPE_MASK: u32 = 0x0000_ffff;
const RRF_RT_REG_DWORD: u32 = 0x10;
const ERROR_UNSUPPORTED_TYPE: u32 = 1630;

fn phoenix_get_flags(flags: u32, data: u64, size: u64) -> RegistryResult<()> {
    // Separate registry views remain outside the isolated HKCU model.
    if flags & !(RRF_TYPE_MASK | RRF_NOEXPAND | RRF_ZEROONFAILURE) != 0 || (data != 0 && size == 0)
    {
        return Err(ERROR_INVALID_PARAMETER.into());
    }
    Ok(())
}

fn phoenix_get_dword(
    r: &GuestRegistry,
    m: &GuestMemory,
    key: u64,
    sub: u64,
    name: u64,
    flags: u32,
) -> RegistryResult<u32> {
    // A type restriction applies to a value that actually exists.
    let value = phoenix_lookup(r, m, key, sub, name)?;
    let mask = flags & RRF_TYPE_MASK;
    if mask != 0 && mask & RRF_RT_REG_DWORD == 0 {
        return Err(ERROR_UNSUPPORTED_TYPE.into());
    }
    Ok(value)
}

fn phoenix_get_zero_on_failure(
    m: &mut GuestMemory,
    flags: u32,
    data: u64,
    capacity: u32,
    result: &RegistryResult<()>,
) -> Result<(), ExitReason> {
    if matches!(result, Err(RegistryError::Status(_)))
        && flags & RRF_ZEROONFAILURE != 0
        && data != 0
        && capacity != 0
    {
        if capacity > 1_048_576 {
            return Err(ExitReason::IllegalInstruction(0xfe));
        }
        m.check_write(data, capacity as usize)
            .map_err(ExitReason::MemoryFault)?;
        m.write_bytes(data, &vec![0; capacity as usize])
            .map_err(ExitReason::MemoryFault)?;
    }
    Ok(())
}

pub(super) fn register_phoenix_registry(
    registry: &mut crate::imports::ImportRegistry,
    state: &std::sync::Arc<ServicesState>,
) {
    use crate::imports::ServiceStatus;
    const GET: &str = "api-ms-win-core-registry-l1-1-0.dll";
    const DEL: &str = "api-ms-win-core-registry-l2-1-0.dll";
    const MULTI: &str = "api-ms-win-core-registry-l1-1-2.dll";
    let st = std::sync::Arc::clone(state);
    registry.register_with_status(
        GET,
        "RegGetValueW",
        ServiceStatus::Partial,
        move |a, c, m| {
            let ty = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            let data = a.get(5, m).map_err(ExitReason::MemoryFault)?;
            let size = a.get(6, m).map_err(ExitReason::MemoryFault)?;
            let flags = a.r9 as u32;
            let capacity = if data != 0 && size != 0 {
                m.read_u32(size).map_err(ExitReason::MemoryFault)?
            } else {
                0
            };
            let result = (|| -> RegistryResult<()> {
                phoenix_get_flags(flags, data, size)?;
                let value = phoenix_get_dword(
                    &st.guest_registry().lock().expect("guest registry"),
                    m,
                    a.rcx,
                    a.rdx,
                    a.r8,
                    flags,
                )?;
                if ty != 0 {
                    m.check_write(ty, 4)?;
                }
                if size != 0 {
                    m.check_write(size, 4)?;
                }
                if data != 0 && capacity >= 4 {
                    m.check_write(data, 4)?;
                }
                if ty != 0 {
                    m.write_u32(ty, REG_DWORD)?;
                }
                if size != 0 {
                    m.write_u32(size, 4)?;
                }
                if data != 0 {
                    if capacity < 4 {
                        return Err(ERROR_MORE_DATA.into());
                    }
                    m.write_u32(data, value)?;
                }
                Ok(())
            })();
            phoenix_get_zero_on_failure(m, flags, data, capacity, &result)?;
            status(&st, c.gs_base, result)
        },
    );
    let st = std::sync::Arc::clone(state);
    registry.register_with_status(
        DEL,
        "RegDeleteKeyW",
        ServiceStatus::Partial,
        move |a, c, m| {
            let mut r = st.guest_registry().lock().expect("guest registry");
            let result = (|| -> RegistryResult<()> {
                let (root, parent, access) = r.key(a.rcx)?;
                if root != HKCU || access & KEY_SET_VALUE == 0 {
                    return Err(ERROR_ACCESS_DENIED.into());
                }
                let sub = read_name(m, a.rdx, true)?;
                if sub.is_empty() {
                    return Err(ERROR_INVALID_PARAMETER.into());
                }
                let path = relative_path(parent, &sub)?;
                let prefix = format!("{path}\\");
                if !r.keys.contains_key(&path) {
                    return Err(ERROR_FILE_NOT_FOUND.into());
                }
                // Deletion of keys that are still open, or that have children,
                // is outside this bounded model; do not invalidate live handles.
                if r.keys.keys().any(|p| p.starts_with(&prefix))
                    || r.handles.values().any(|h| h.path == path)
                {
                    return Err(ERROR_ACCESS_DENIED.into());
                }
                let removed = r.keys.remove(&path).expect("checked registry key");
                r.value_count -= removed.len();
                Ok(())
            })();
            status(&st, c.gs_base, result)
        },
    );
    let st = std::sync::Arc::clone(state);
    registry.register_with_status(
        MULTI,
        "RegQueryMultipleValuesW",
        ServiceStatus::Partial,
        move |a, c, m| {
            let size = a.get(4, m).map_err(ExitReason::MemoryFault)?;
            let result = (|| -> RegistryResult<()> {
                let count = a.r8 as u32 as usize;
                if size == 0 || count == 0 || count > MAX_VALUES || a.rdx == 0 {
                    return Err(ERROR_INVALID_PARAMETER.into());
                }
                let capacity = m.read_u32(size)?;
                m.check_write(size, 4)?;
                // VALENTW (x64): name 0, length 8, value pointer 16, type 24.
                m.validate_access(a.rdx, count * 32, "write")?;
                let r = st.guest_registry().lock().expect("guest registry");
                let mut values = Vec::with_capacity(count);
                for i in 0..count {
                    let e = a
                        .rdx
                        .checked_add(i as u64 * 32)
                        .ok_or(MemoryError::Overflow)?;
                    values.push(phoenix_lookup(&r, m, a.rcx, 0, m.read_u64(e)?)?);
                }
                let needed = (count * 4) as u32;
                if a.r9 == 0 || capacity < needed {
                    m.write_u32(size, needed)?;
                    return Err(ERROR_MORE_DATA.into());
                }
                m.check_write(a.r9, needed as usize)?;
                // Avoid publishing inconsistent results for overlapping buffers.
                let desc_end = a
                    .rdx
                    .checked_add(count as u64 * 32)
                    .ok_or(MemoryError::Overflow)?;
                let data_end =
                    a.r9.checked_add(u64::from(needed))
                        .ok_or(MemoryError::Overflow)?;
                let size_end = size.checked_add(4).ok_or(MemoryError::Overflow)?;
                if (a.rdx < data_end && a.r9 < desc_end)
                    || (size < desc_end && a.rdx < size_end)
                    || (size < data_end && a.r9 < size_end)
                {
                    return Err(ERROR_INVALID_PARAMETER.into());
                }
                for (i, value) in values.into_iter().enumerate() {
                    let e = a.rdx + i as u64 * 32;
                    let ptr = a.r9 + i as u64 * 4;
                    m.write_u32(ptr, value)?;
                    m.write_u32(e + 8, 4)?;
                    m.write_u64(e + 16, ptr)?;
                    m.write_u32(e + 24, REG_DWORD)?;
                }
                m.write_u32(size, needed)?;
                Ok(())
            })();
            status(&st, c.gs_base, result)
        },
    );
}

// PHOENIX 197: additional operations on the existing isolated guest registry.
pub(super) fn register_batch197(
    registry: &mut crate::imports::ImportRegistry,
    state: &std::sync::Arc<ServicesState>,
) {
    use crate::imports::ServiceStatus;
    let st = std::sync::Arc::clone(state);
    let module = "api-ms-win-core-registry-l1-1-0.dll";
    if registry.binding(module, "RegOpenCurrentUser").is_none() {
        registry.register_with_status(
            module,
            "RegOpenCurrentUser",
            ServiceStatus::Partial,
            move |a, c, m| {
                let result = (|| -> RegistryResult<()> {
                    if a.rdx == 0 {
                        return Err(ERROR_INVALID_PARAMETER.into());
                    }
                    let access = requested_access(a.rcx as u32)?;
                    let mut r = st.guest_registry().lock().expect("guest registry");
                    let h = r.available_handle()?;
                    m.write_u64(a.rdx, h)?;
                    r.insert_handle(h, HKCU, String::new(), access);
                    Ok(())
                })();
                status(&st, c.gs_base, result)
            },
        );
    }
    let st = std::sync::Arc::clone(state);
    if registry.binding(module, "RegEnumKeyExW").is_none() {
        registry.register_with_status(
            module,
            "RegEnumKeyExW",
            ServiceStatus::Partial,
            move |a, c, m| {
                let reserved = a.get(4, m).map_err(ExitReason::MemoryFault)?;
                let class = a.get(5, m).map_err(ExitReason::MemoryFault)?;
                let classlen = a.get(6, m).map_err(ExitReason::MemoryFault)?;
                let time = a.get(7, m).map_err(ExitReason::MemoryFault)?;
                let result = (|| -> RegistryResult<()> {
                    if reserved != 0 || a.r8 == 0 || a.r9 == 0 || (class != 0 && classlen == 0) {
                        return Err(ERROR_INVALID_PARAMETER.into());
                    }
                    let r = st.guest_registry().lock().expect("guest registry");
                    let (root, parent, access) = r.key(a.rcx)?;
                    if root != HKCU {
                        return Err(259u32.into());
                    }
                    if access & KEY_QUERY_VALUE == 0 {
                        return Err(ERROR_ACCESS_DENIED.into());
                    }
                    let prefix = if parent.is_empty() {
                        String::new()
                    } else {
                        format!("{parent}\\")
                    };
                    let child = r
                        .keys
                        .keys()
                        .filter_map(|k| k.strip_prefix(&prefix))
                        .filter(|s| !s.is_empty() && !s.contains('\\'))
                        .nth(a.rdx as u32 as usize)
                        .ok_or(259u32)?;
                    let v: Vec<u16> = child.encode_utf16().chain([0]).collect();
                    let cap = m.read_u32(a.r9)?;
                    if cap < v.len() as u32 {
                        return Err(ERROR_MORE_DATA.into());
                    }
                    if class != 0 && m.read_u32(classlen)? == 0 {
                        return Err(ERROR_MORE_DATA.into());
                    }
                    m.check_write(a.r8, v.len() * 2)?;
                    m.check_write(a.r9, 4)?;
                    if classlen != 0 {
                        m.check_write(classlen, 4)?;
                    }
                    if class != 0 {
                        m.check_write(class, 2)?;
                    }
                    if time != 0 {
                        m.check_write(time, 8)?;
                    }
                    let b: Vec<u8> = v.iter().copied().flat_map(u16::to_le_bytes).collect();
                    m.write_bytes(a.r8, &b)?;
                    m.write_u32(a.r9, v.len() as u32 - 1)?;
                    if class != 0 {
                        m.write_u16(class, 0)?;
                    }
                    if classlen != 0 {
                        m.write_u32(classlen, 0)?;
                    }
                    if time != 0 {
                        m.write_u64(time, 0)?;
                    }
                    Ok(())
                })();
                status(&st, c.gs_base, result)
            },
        );
    }
    let st = std::sync::Arc::clone(state);
    let module = "api-ms-win-core-registry-l1-1-1.dll";
    if registry.binding(module, "RegSetKeyValueW").is_none() {
        registry.register_with_status(
            module,
            "RegSetKeyValueW",
            ServiceStatus::Partial,
            move |a, c, m| {
                let data = a.get(4, m).map_err(ExitReason::MemoryFault)?;
                let size = a.get(5, m).map_err(ExitReason::MemoryFault)?;
                let result = (|| -> RegistryResult<()> {
                    if a.r9 as u32 != REG_DWORD {
                        return Err(ERROR_NOT_SUPPORTED.into());
                    }
                    if data == 0 || size as u32 != DWORD_BYTES {
                        return Err(ERROR_INVALID_PARAMETER.into());
                    }
                    let mut r = st.guest_registry().lock().expect("guest registry");
                    let (root, parent, access) = r.key(a.rcx)?;
                    if root != HKCU || access & KEY_SET_VALUE == 0 {
                        return Err(ERROR_ACCESS_DENIED.into());
                    }
                    let path = relative_path(parent, &read_name(m, a.rdx, true)?)?;
                    let name = canonical_name(&read_name(m, a.r8, true)?);
                    let value = m.read_u32(data)?;
                    let mut missing = Vec::new();
                    let mut sofar = String::new();
                    for part in path.split('\\').filter(|s| !s.is_empty()) {
                        if !sofar.is_empty() {
                            sofar.push('\\');
                        }
                        sofar.push_str(part);
                        if !r.keys.contains_key(&sofar) {
                            missing.push(sofar.clone());
                        }
                    }
                    let new = !r.keys.get(&path).is_some_and(|v| v.contains_key(&name));
                    if r.keys.len() + missing.len() > MAX_KEYS
                        || (new && r.value_count >= MAX_VALUES)
                    {
                        return Err(ERROR_NOT_ENOUGH_MEMORY.into());
                    }
                    for key in missing {
                        r.keys.insert(key, BTreeMap::new());
                    }
                    r.keys
                        .get_mut(&path)
                        .expect("registry path")
                        .insert(name, value);
                    if new {
                        r.value_count += 1;
                    }
                    Ok(())
                })();
                status(&st, c.gs_base, result)
            },
        );
    }
}

#[cfg(test)]
mod phoenix_xxiv_registry_tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    #[test]
    fn missing_value_precedes_type_restriction() {
        let mut r = GuestRegistry::new();
        let m = GuestMemory::new();
        assert!(matches!(
            phoenix_get_dword(&r, &m, HKCU as u64, 0, 0, 2),
            Err(RegistryError::Status(ERROR_FILE_NOT_FOUND))
        ));
        r.keys.get_mut("").unwrap().insert(String::new(), 42);
        assert!(matches!(
            phoenix_get_dword(&r, &m, HKCU as u64, 0, 0, 2),
            Err(RegistryError::Status(ERROR_UNSUPPORTED_TYPE))
        ));
        assert!(matches!(
            phoenix_get_dword(&r, &m, HKCU as u64, 0, 0, 0x10),
            Ok(42)
        ));
        assert!(matches!(
            phoenix_get_dword(&r, &m, HKCU as u64, 0, 0, 0x18),
            Ok(42)
        ));
        assert!(matches!(
            phoenix_get_dword(&r, &m, HKCU as u64, 0, 0, 0xffff),
            Ok(42)
        ));
    }

    #[test]
    fn documented_flags_and_zero_on_failure() {
        assert!(phoenix_get_flags(0x2000_0002, 1, 2).is_ok());
        assert!(phoenix_get_flags(0x3000_0010, 1, 2).is_ok());
        assert!(matches!(
            phoenix_get_flags(0x8000_0010, 1, 2),
            Err(RegistryError::Status(ERROR_INVALID_PARAMETER))
        ));
        assert!(phoenix_get_flags(0, 1, 0).is_err());
        let mut m = GuestMemory::new();
        m.map_region(0x10000, 4096, MemoryPermissions::READ_WRITE)
            .unwrap();
        m.write_u64(0x10000, u64::MAX).unwrap();
        let error = Err(RegistryError::Status(ERROR_MORE_DATA));
        phoenix_get_zero_on_failure(&mut m, 0x8000_0000, 0x10000, 4, &error).unwrap();
        assert_eq!(m.read_u64(0x10000), Ok(u64::MAX));
        phoenix_get_zero_on_failure(&mut m, RRF_ZEROONFAILURE, 0x10000, 4, &error).unwrap();
        assert_eq!(m.read_u64(0x10000), Ok(0xffff_ffff_0000_0000));
        m.write_u64(0x10000, u64::MAX).unwrap();
        phoenix_get_zero_on_failure(&mut m, RRF_ZEROONFAILURE, 0x10000, 4, &Ok(())).unwrap();
        assert_eq!(m.read_u64(0x10000), Ok(u64::MAX));
    }
}
