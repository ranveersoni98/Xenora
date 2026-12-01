// SPDX-License-Identifier: GPL-3.0-or-later

//! Win32 resource handlers backed by explicitly admitted PE images.
//!
//! Module admission/retirement and standard import registration are separate
//! lifecycle hooks. The caller must admit each mapped image at its real guest
//! base and retire it before its mapping is released or reused. The runtime
//! stores validated resource metadata and never opens a guest-supplied host path.

mod activation;
mod enumeration;
mod version;

use super::{
    MAX_RESOURCE_ENTRIES, MAX_RESOURCE_NAME_UNITS, ResourceData, ResourceError, ResourceIdentifier,
    ResourceTable, strings,
};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;
use crate::module_graph::validate_file_name;
use crate::module_store::{MAX_PROVISIONED_MODULES, MAX_PROVISIONED_TOTAL_BYTES};
use crate::pe::ParsedPe;
use crate::services::ServicesState;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};

type WinResult<T> = Result<T, u32>;

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_INVALID_DATA: u32 = 13;
const ERROR_NOT_SUPPORTED: u32 = 50;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_NOACCESS: u32 = 998;
const ERROR_NO_UNICODE_TRANSLATION: u32 = 1113;
const ERROR_RESOURCE_DATA_NOT_FOUND: u32 = 1812;
const ERROR_RESOURCE_TYPE_NOT_FOUND: u32 = 1813;
const ERROR_RESOURCE_NAME_NOT_FOUND: u32 = 1814;
const ERROR_RESOURCE_LANG_NOT_FOUND: u32 = 1815;

const KERNEL32: &str = "kernel32.dll";
const USER32: &str = "user32.dll";
const EN_US: u16 = 0x0409;
const RT_STRING: u32 = 6;
const MAX_STRING_UNITS: usize = u16::MAX as usize;
const MAX_OPEN_RESOURCES: usize = 65_536;
// Independent of raw file bytes, bound the aggregate retained indexes.
const MAX_MOUNTED_ENTRIES: usize = 4 * MAX_RESOURCE_ENTRIES;
const MAX_MOUNTED_NAME_UNITS: usize = 4 * MAX_RESOURCE_NAME_UNITS;
const RESOURCE_HANDLE_BASE: u64 = 0x0000_0007_f800_0000;
const LOADED_HANDLE_BASE: u64 = 0x0000_0007_f900_0000;
const MAX_HANDLE_SERIAL: u64 = 0x00ff_ffff;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Encoding {
    Ansi,
    Wide,
}

impl Encoding {
    fn read_string(self, memory: &GuestMemory, address: u64) -> WinResult<String> {
        if address == 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        match self {
            Self::Ansi => {
                let mut bytes = Vec::new();
                for offset in 0..=MAX_STRING_UNITS {
                    let at = address.checked_add(offset as u64).ok_or(ERROR_NOACCESS)?;
                    let byte = memory.read_u8(at).map_err(|_| ERROR_NOACCESS)?;
                    if byte == 0 {
                        return String::from_utf8(bytes).map_err(|_| ERROR_NO_UNICODE_TRANSLATION);
                    }
                    bytes.push(byte);
                }
            }
            Self::Wide => {
                let mut units = Vec::new();
                for offset in 0..=MAX_STRING_UNITS {
                    let at = address
                        .checked_add((offset * 2) as u64)
                        .ok_or(ERROR_NOACCESS)?;
                    let unit = memory.read_u16(at).map_err(|_| ERROR_NOACCESS)?;
                    if unit == 0 {
                        return String::from_utf16(&units)
                            .map_err(|_| ERROR_NO_UNICODE_TRANSLATION);
                    }
                    units.push(unit);
                }
            }
        }
        Err(ERROR_INVALID_PARAMETER)
    }

    fn read_identifier(self, memory: &GuestMemory, value: u64) -> WinResult<ResourceIdentifier> {
        if value <= u64::from(u16::MAX) {
            return Ok(ResourceIdentifier::Id(value as u32));
        }
        let name = self.read_string(memory, value)?;
        if let Some(decimal) = name.strip_prefix('#') {
            if decimal.is_empty() || !decimal.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(ERROR_INVALID_PARAMETER);
            }
            let id = decimal
                .parse::<u16>()
                .map_err(|_| ERROR_INVALID_PARAMETER)?;
            return Ok(ResourceIdentifier::Id(u32::from(id)));
        }
        Ok(ResourceIdentifier::Name(name.encode_utf16().collect()))
    }
}

#[derive(Debug)]
pub enum MountError {
    InvalidImage(ResourceError),
    InvalidName,
    InvalidBase,
    OverlappingImage,
    DuplicateName,
    DuplicateMain,
    BudgetExceeded,
}

impl fmt::Display for MountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidImage(error) => write!(f, "{error}"),
            Self::InvalidName => f.write_str("invalid logical resource image name"),
            Self::InvalidBase => f.write_str("invalid resource image base or size"),
            Self::OverlappingImage => f.write_str("resource image overlaps an admitted image"),
            Self::DuplicateName => f.write_str("resource image name already admitted"),
            Self::DuplicateMain => f.write_str("a main resource image is already admitted"),
            Self::BudgetExceeded => f.write_str("resource image admission budget exceeded"),
        }
    }
}

impl std::error::Error for MountError {}

struct ResourceImage {
    base: u64,
    size: u32,
    name: String,
    is_dll: bool,
    bytes: Arc<[u8]>,
    table: Option<ResourceTable>,
    entry_count: usize,
    name_units: usize,
}

impl ResourceImage {
    fn address(&self, memory: &GuestMemory, data: &ResourceData) -> WinResult<u64> {
        let address = self
            .base
            .checked_add(u64::from(data.rva))
            .ok_or(ERROR_NOACCESS)?;
        let length = data.size.max(1) as usize;
        let end = address.checked_add(length as u64).ok_or(ERROR_NOACCESS)?;
        let region = memory
            .committed_region_info(address)
            .ok_or(ERROR_NOACCESS)?;
        if !region.image
            || region.allocation_base != self.base
            || end > region.end
            || !memory.can_read(address, length)
        {
            return Err(ERROR_NOACCESS);
        }
        Ok(address)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ResourceKey {
    base: u64,
    ty: usize,
    name: usize,
    language: usize,
}

struct ResourceHandle {
    image: Arc<ResourceImage>,
    data: ResourceData,
    loaded: Option<u64>,
}

#[derive(Default)]
struct Catalog {
    main: Option<u64>,
    images: BTreeMap<u64, Arc<ResourceImage>>,
    total_bytes: u64,
    entry_count: usize,
    name_units: usize,
    handles: BTreeMap<u64, ResourceHandle>,
    keys: BTreeMap<ResourceKey, u64>,
    loaded: BTreeMap<u64, u64>,
    next_resource: u64,
    next_loaded: u64,
}

impl Catalog {
    fn module(&self, module: u64) -> WinResult<&Arc<ResourceImage>> {
        let base = if module == 0 {
            self.main.ok_or(ERROR_INVALID_HANDLE)?
        } else {
            module
        };
        self.images.get(&base).ok_or(ERROR_INVALID_HANDLE)
    }

    fn handle(&self, module: u64, resource: u64) -> WinResult<&ResourceHandle> {
        let image = self.module(module)?;
        let handle = self.handles.get(&resource).ok_or(ERROR_INVALID_HANDLE)?;
        if !Arc::ptr_eq(image, &handle.image) {
            return Err(ERROR_INVALID_HANDLE);
        }
        Ok(handle)
    }

    fn allocate_handle(serial: &mut u64, base: u64) -> WinResult<u64> {
        let next = serial
            .checked_add(1)
            .filter(|next| *next <= MAX_HANDLE_SERIAL)
            .ok_or(ERROR_NOT_ENOUGH_MEMORY)?;
        *serial = next;
        Ok(base + next)
    }
}

/// Process-local resource and activation state. The host module loader owns
/// mapping and lifetime; this object owns only resource indexes and handles.
#[derive(Default)]
pub struct ResourceRuntime {
    catalog: Mutex<Catalog>,
    activation: Mutex<activation::ActivationState>,
    enum_names: Mutex<enumeration::NameStorage>,
}

impl ResourceRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    /// Admit an immutable image snapshot at its actual guest load base.
    /// The caller maps the image and applies relocations itself.
    pub fn mount_image(
        &self,
        base: u64,
        name: &str,
        bytes: Arc<[u8]>,
        is_main: bool,
    ) -> Result<(), MountError> {
        validate_file_name(name).map_err(|_| MountError::InvalidName)?;
        if bytes.len() as u64 > MAX_PROVISIONED_TOTAL_BYTES {
            return Err(MountError::BudgetExceeded);
        }
        let pe = ParsedPe::parse(&bytes)
            .map_err(|error| MountError::InvalidImage(ResourceError::Pe(error)))?;
        let end = base
            .checked_add(u64::from(pe.size_of_image))
            .filter(|end| base != 0 && *end > base)
            .ok_or(MountError::InvalidBase)?;
        if is_main && pe.is_dll() {
            return Err(MountError::InvalidBase);
        }
        let table = ResourceTable::parse(&bytes).map_err(MountError::InvalidImage)?;
        let (entry_count, name_units) = index_counts(table.as_ref());
        let mut catalog = self.catalog.lock().expect("resource catalog");
        if is_main && catalog.main.is_some() {
            return Err(MountError::DuplicateMain);
        }
        if catalog
            .images
            .values()
            .any(|image| image.name.eq_ignore_ascii_case(name))
        {
            return Err(MountError::DuplicateName);
        }
        if catalog
            .images
            .values()
            .any(|image| base < image.base + u64::from(image.size) && image.base < end)
        {
            return Err(MountError::OverlappingImage);
        }
        let total = catalog
            .total_bytes
            .checked_add(bytes.len() as u64)
            .filter(|total| *total <= MAX_PROVISIONED_TOTAL_BYTES)
            .ok_or(MountError::BudgetExceeded)?;
        if catalog.images.len() >= MAX_PROVISIONED_MODULES
            || catalog.entry_count + entry_count > MAX_MOUNTED_ENTRIES
            || catalog.name_units + name_units > MAX_MOUNTED_NAME_UNITS
        {
            return Err(MountError::BudgetExceeded);
        }
        catalog.images.insert(
            base,
            Arc::new(ResourceImage {
                base,
                size: pe.size_of_image,
                name: name.to_owned(),
                is_dll: pe.is_dll(),
                bytes,
                table,
                entry_count,
                name_units,
            }),
        );
        catalog.total_bytes = total;
        catalog.entry_count += entry_count;
        catalog.name_units += name_units;
        if is_main {
            catalog.main = Some(base);
        }
        Ok(())
    }

    /// Invalidate every resource handle and enumeration name copy owned by
    /// this instance before its guest mapping can be released and reused.
    pub fn retire_image(&self, base: u64, memory: &mut GuestMemory) -> bool {
        let mut catalog = self.catalog.lock().expect("resource catalog");
        let Some(image) = catalog.images.remove(&base) else {
            return false;
        };
        catalog.total_bytes -= image.bytes.len() as u64;
        catalog.entry_count -= image.entry_count;
        catalog.name_units -= image.name_units;
        if catalog.main == Some(base) {
            catalog.main = None;
        }
        let retired: Vec<_> = catalog
            .handles
            .iter()
            .filter_map(|(&handle, entry)| {
                Arc::ptr_eq(&image, &entry.image).then_some((handle, entry.loaded))
            })
            .collect();
        for (handle, loaded) in retired {
            catalog.handles.remove(&handle);
            if let Some(loaded) = loaded {
                catalog.loaded.remove(&loaded);
            }
        }
        catalog.keys.retain(|key, _| key.base != base);
        self.enum_names
            .lock()
            .expect("resource enumeration names")
            .retire_module(base, memory);
        true
    }

    /// Drop references held by a guest thread's activation-context stack.
    /// The host calls this at TEB retirement.
    pub fn retire_thread(&self, teb: u64) {
        self.activation
            .lock()
            .expect("activation contexts")
            .retire_thread(teb);
    }

    fn module(&self, module: u64) -> WinResult<Arc<ResourceImage>> {
        self.catalog
            .lock()
            .expect("resource catalog")
            .module(module)
            .cloned()
    }

    fn is_mounted(&self, image: &Arc<ResourceImage>) -> bool {
        self.catalog
            .lock()
            .expect("resource catalog")
            .images
            .get(&image.base)
            .is_some_and(|current| Arc::ptr_eq(image, current))
    }

    /// Resolve a logical file name using mounted immutable snapshots or the
    /// host's closed-world provisioning. The callback cannot retain borrowed
    /// file bytes and no guest path is interpreted by the host filesystem.
    fn with_file<T>(
        &self,
        state: &ServicesState,
        name: &str,
        read: impl FnOnce(&[u8], Option<&ResourceTable>, bool) -> WinResult<T>,
    ) -> WinResult<T> {
        validate_file_name(name).map_err(|_| ERROR_FILE_NOT_FOUND)?;
        let mounted = self
            .catalog
            .lock()
            .expect("resource catalog")
            .images
            .values()
            .find(|image| image.name.eq_ignore_ascii_case(name))
            .cloned();
        if let Some(image) = mounted {
            return read(&image.bytes, image.table.as_ref(), image.is_dll);
        }
        if let Some(store) = state.provisioned_modules()
            && let Some(module) = store.get(name)
        {
            return read_file(module.bytes(), read);
        }
        if state.spawn_image_name().eq_ignore_ascii_case(name)
            && let Some(bytes) = state.spawn_image()
        {
            return read_file(&bytes, read);
        }
        Err(ERROR_FILE_NOT_FOUND)
    }

    /// Install the supported named imports into a process registry. Standard
    /// startup must call this along with the corresponding lifecycle hooks.
    pub fn register(self: &Arc<Self>, registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
        for (find, find_ex, load_string, encoding) in [
            (
                "FindResourceA",
                "FindResourceExA",
                "LoadStringA",
                Encoding::Ansi,
            ),
            (
                "FindResourceW",
                "FindResourceExW",
                "LoadStringW",
                Encoding::Wide,
            ),
        ] {
            register_call(
                registry,
                state,
                self,
                KERNEL32,
                find,
                move |runtime, _, args, _, memory| {
                    let name = encoding.read_identifier(memory, args.rdx)?;
                    let ty = encoding.read_identifier(memory, args.r8)?;
                    runtime.find(args.rcx, &ty, &name, None)
                },
            );
            register_call(
                registry,
                state,
                self,
                KERNEL32,
                find_ex,
                move |runtime, _, args, _, memory| {
                    let ty = encoding.read_identifier(memory, args.rdx)?;
                    let name = encoding.read_identifier(memory, args.r8)?;
                    runtime.find(args.rcx, &ty, &name, Some(args.r9 as u16))
                },
            );
            register_call(
                registry,
                state,
                self,
                USER32,
                load_string,
                move |runtime, _, args, _, memory| runtime.load_string(args, memory, encoding),
            );
        }
        register_call(
            registry,
            state,
            self,
            KERNEL32,
            "LoadResource",
            |runtime, _, args, _, memory| runtime.load(args.rcx, args.rdx, memory),
        );
        register_call(
            registry,
            state,
            self,
            KERNEL32,
            "LockResource",
            |runtime, _, args, _, memory| runtime.lock_resource(args.rcx, memory),
        );
        register_call(
            registry,
            state,
            self,
            KERNEL32,
            "SizeofResource",
            |runtime, _, args, _, _| runtime.size(args.rcx, args.rdx),
        );
        enumeration::register(registry, state, self);
        version::register(registry, state, self);
        activation::register(registry, state, self);
    }

    fn find(
        &self,
        module: u64,
        ty: &ResourceIdentifier,
        name: &ResourceIdentifier,
        language: Option<u16>,
    ) -> WinResult<u64> {
        let mut catalog = self.catalog.lock().expect("resource catalog");
        let image = Arc::clone(catalog.module(module)?);
        let table = image.table.as_ref().ok_or(ERROR_RESOURCE_DATA_NOT_FOUND)?;
        let (ty, name, language) = select_indices(table, ty, name, language)?;
        let key = ResourceKey {
            base: image.base,
            ty,
            name,
            language,
        };
        if let Some(&handle) = catalog.keys.get(&key) {
            return Ok(handle);
        }
        if catalog.handles.len() >= MAX_OPEN_RESOURCES {
            return Err(ERROR_NOT_ENOUGH_MEMORY);
        }
        let data = table.types[ty].names[name].languages[language].data.clone();
        let handle = Catalog::allocate_handle(&mut catalog.next_resource, RESOURCE_HANDLE_BASE)?;
        catalog.keys.insert(key, handle);
        catalog.handles.insert(
            handle,
            ResourceHandle {
                image,
                data,
                loaded: None,
            },
        );
        Ok(handle)
    }

    fn load(&self, module: u64, resource: u64, memory: &GuestMemory) -> WinResult<u64> {
        let mut catalog = self.catalog.lock().expect("resource catalog");
        let handle = catalog.handle(module, resource)?;
        handle.image.address(memory, &handle.data)?;
        if let Some(loaded) = handle.loaded {
            return Ok(loaded);
        }
        let loaded = Catalog::allocate_handle(&mut catalog.next_loaded, LOADED_HANDLE_BASE)?;
        catalog
            .handles
            .get_mut(&resource)
            .expect("validated resource handle")
            .loaded = Some(loaded);
        catalog.loaded.insert(loaded, resource);
        Ok(loaded)
    }

    fn lock_resource(&self, loaded: u64, memory: &GuestMemory) -> WinResult<u64> {
        let catalog = self.catalog.lock().expect("resource catalog");
        let resource = catalog.loaded.get(&loaded).ok_or(ERROR_INVALID_HANDLE)?;
        let handle = catalog.handles.get(resource).ok_or(ERROR_INVALID_HANDLE)?;
        handle.image.address(memory, &handle.data)
    }

    fn size(&self, module: u64, resource: u64) -> WinResult<u64> {
        let catalog = self.catalog.lock().expect("resource catalog");
        Ok(u64::from(catalog.handle(module, resource)?.data.size))
    }

    fn load_string(
        &self,
        args: &Win64Args,
        memory: &mut GuestMemory,
        encoding: Encoding,
    ) -> WinResult<u64> {
        let maximum = args.r9 as u32 as i32;
        if maximum < 0 || (maximum == 0 && encoding == Encoding::Ansi) {
            return Err(ERROR_INVALID_PARAMETER);
        }
        let (block, slot) =
            strings::string_location(args.rdx as u32).ok_or(ERROR_RESOURCE_NAME_NOT_FOUND)?;
        let image = self.module(args.rcx)?;
        let data = select_data(
            image.table.as_ref(),
            &ResourceIdentifier::Id(RT_STRING),
            &ResourceIdentifier::Id(u32::from(block)),
            None,
        )?;
        let address = image.address(memory, data)?;
        // String operations read the mapped payload so both the copying form
        // and the pointer form observe the same guest bytes.
        // A string block has at most sixteen WORD counts and 16*65535 units.
        if data.size as usize > 16 * (2 + 2 * MAX_STRING_UNITS) {
            return Err(ERROR_INVALID_DATA);
        }
        let mut payload = vec![0; data.size as usize];
        memory
            .read_bytes(address, &mut payload)
            .map_err(|_| ERROR_NOACCESS)?;
        let string = strings::string_slot(&payload, slot).map_err(|_| ERROR_INVALID_DATA)?;
        if args.r8 == 0 {
            return Err(ERROR_INVALID_PARAMETER);
        }
        if maximum == 0 {
            // LoadStringW's borrowed pointer is documented as read-only.
            if memory
                .committed_region_info(address)
                .is_some_and(|region| region.permissions.write)
            {
                return Err(ERROR_NOT_SUPPORTED);
            }
            let pointer = address
                .checked_add(string.byte_offset as u64)
                .ok_or(ERROR_NOACCESS)?;
            memory
                .write_u64(args.r8, pointer)
                .map_err(|_| ERROR_NOACCESS)?;
            return Ok(string.units.len() as u64);
        }
        let capacity = maximum as usize - 1;
        match encoding {
            Encoding::Wide => {
                let units = &string.units[..string.units.len().min(capacity)];
                let mut bytes: Vec<_> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
                bytes.extend_from_slice(&[0, 0]);
                memory
                    .write_bytes(args.r8, &bytes)
                    .map_err(|_| ERROR_NOACCESS)?;
                Ok(units.len() as u64)
            }
            Encoding::Ansi => {
                // Xenora's CP_ACP is UTF-8. Use replacement for unpaired
                // UTF-16 input and truncate on a complete UTF-8 scalar.
                let text = String::from_utf16_lossy(&string.units);
                let mut len = text.len().min(capacity);
                while !text.is_char_boundary(len) {
                    len -= 1;
                }
                let mut bytes = text.as_bytes()[..len].to_vec();
                bytes.push(0);
                memory
                    .write_bytes(args.r8, &bytes)
                    .map_err(|_| ERROR_NOACCESS)?;
                Ok(len as u64)
            }
        }
    }
}

fn index_counts(table: Option<&ResourceTable>) -> (usize, usize) {
    let mut entries = 0;
    let mut units = 0;
    let name_len = |identifier: &ResourceIdentifier| match identifier {
        ResourceIdentifier::Name(name) => name.len(),
        ResourceIdentifier::Id(_) => 0,
    };
    if let Some(table) = table {
        for ty in &table.types {
            entries += 1;
            units += name_len(&ty.identifier);
            for name in &ty.names {
                entries += 1 + name.languages.len();
                units += name_len(&name.identifier);
            }
        }
    }
    (entries, units)
}

fn read_file<T>(
    file: &[u8],
    read: impl FnOnce(&[u8], Option<&ResourceTable>, bool) -> WinResult<T>,
) -> WinResult<T> {
    let pe = ParsedPe::parse(file).map_err(|_| ERROR_INVALID_DATA)?;
    let table = ResourceTable::parse(file).map_err(|_| ERROR_INVALID_DATA)?;
    read(file, table.as_ref(), pe.is_dll())
}

/// Bounded language policy for the synthetic process's en-US default. An
/// explicit nonzero LANGID is exact; automatic or neutral selection tries
/// en-US, language-neutral, then the first stored language.
fn select_indices(
    table: &ResourceTable,
    ty: &ResourceIdentifier,
    name: &ResourceIdentifier,
    language: Option<u16>,
) -> WinResult<(usize, usize, usize)> {
    let ty = table
        .types
        .iter()
        .position(|entry| &entry.identifier == ty)
        .ok_or(ERROR_RESOURCE_TYPE_NOT_FOUND)?;
    let names = &table.types[ty].names;
    let name = names
        .iter()
        .position(|entry| &entry.identifier == name)
        .ok_or(ERROR_RESOURCE_NAME_NOT_FOUND)?;
    let languages = &names[name].languages;
    let index = |id| languages.iter().position(|entry| entry.language == id);
    let selected = match language {
        Some(id) if id != 0 => index(id),
        _ => index(EN_US)
            .or_else(|| index(0))
            .or_else(|| (!languages.is_empty()).then_some(0)),
    }
    .ok_or(ERROR_RESOURCE_LANG_NOT_FOUND)?;
    Ok((ty, name, selected))
}

fn select_data<'a>(
    table: Option<&'a ResourceTable>,
    ty: &ResourceIdentifier,
    name: &ResourceIdentifier,
    language: Option<u16>,
) -> WinResult<&'a ResourceData> {
    let table = table.ok_or(ERROR_RESOURCE_DATA_NOT_FOUND)?;
    let (ty, name, language) = select_indices(table, ty, name, language)?;
    Ok(&table.types[ty].names[name].languages[language].data)
}

fn reply(
    state: &ServicesState,
    teb: u64,
    result: WinResult<u64>,
    failure: u64,
) -> Result<u64, ExitReason> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            state.set_last_error(teb, error);
            Ok(failure)
        }
    }
}

fn register_call(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    runtime: &Arc<ResourceRuntime>,
    module: &str,
    symbol: &str,
    handler: impl Fn(
        &ResourceRuntime,
        &ServicesState,
        &Win64Args,
        u64,
        &mut GuestMemory,
    ) -> WinResult<u64>
    + Send
    + Sync
    + 'static,
) {
    register_call_with_failure(registry, state, runtime, module, symbol, 0, handler);
}

fn register_call_with_failure(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    runtime: &Arc<ResourceRuntime>,
    module: &str,
    symbol: &str,
    failure: u64,
    handler: impl Fn(
        &ResourceRuntime,
        &ServicesState,
        &Win64Args,
        u64,
        &mut GuestMemory,
    ) -> WinResult<u64>
    + Send
    + Sync
    + 'static,
) {
    let state = Arc::clone(state);
    let runtime = Arc::clone(runtime);
    registry.register_with_status(
        module,
        symbol,
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            reply(
                &state,
                cpu.gs_base,
                handler(&runtime, &state, args, cpu.gs_base, memory),
                failure,
            )
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &[u8] = include_bytes!("../../../../../fixtures/pe/resources/resources.exe");

    #[test]
    fn aggregate_index_limits_refuse_admission_atomically_and_retire_counts() {
        let runtime = ResourceRuntime::new();
        let base = 0x1_4000_0000;
        // Fixture has five types, seven names and nine language leaves.
        // Counted names have six + six + four UTF-16 units.
        let (entries, units) = index_counts(ResourceTable::parse(EXE).unwrap().as_ref());
        assert_eq!((entries, units), (21, 16));
        for (near_entries, near_units) in [
            (MAX_MOUNTED_ENTRIES - entries + 1, 0),
            (0, MAX_MOUNTED_NAME_UNITS - units + 1),
        ] {
            {
                let mut catalog = runtime.catalog.lock().unwrap();
                catalog.entry_count = near_entries;
                catalog.name_units = near_units;
            }
            assert!(matches!(
                runtime.mount_image(base, "resources.exe", Arc::from(EXE), true),
                Err(MountError::BudgetExceeded)
            ));
            let catalog = runtime.catalog.lock().unwrap();
            assert!(catalog.images.is_empty());
            assert!(catalog.main.is_none());
            assert_eq!(
                (catalog.entry_count, catalog.name_units),
                (near_entries, near_units)
            );
        }
        {
            let mut catalog = runtime.catalog.lock().unwrap();
            catalog.entry_count = 0;
            catalog.name_units = 0;
        }
        runtime
            .mount_image(base, "resources.exe", Arc::from(EXE), true)
            .unwrap();
        {
            let catalog = runtime.catalog.lock().unwrap();
            assert_eq!((catalog.entry_count, catalog.name_units), (entries, units));
        }
        assert!(runtime.retire_image(base, &mut GuestMemory::new()));
        let catalog = runtime.catalog.lock().unwrap();
        assert_eq!((catalog.entry_count, catalog.name_units), (0, 0));
    }
}
