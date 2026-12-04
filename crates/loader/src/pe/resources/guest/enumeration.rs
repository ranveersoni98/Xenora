// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest resource enumeration in one explicitly mounted image. The callback
//! signatures and early-stop behavior follow Microsoft's documentation:
//! <https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-enumresourcetypesw>,
//! <https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-enumresourcenamesw>,
//! <https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-enumresourcelanguagesw>,
//! and the ENUMRESTYPEPROC, ENUMRESNAMEPROC and ENUMRESLANGPROC callback pages.
//! There is no search for separate language files. Entries follow validated
//! PE order. The module and type/name selectors passed to the service are
//! forwarded unchanged to its callback, as documented.

use super::{
    ERROR_INVALID_DATA, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY,
    ERROR_RESOURCE_DATA_NOT_FOUND, ERROR_RESOURCE_LANG_NOT_FOUND, ERROR_RESOURCE_NAME_NOT_FOUND,
    ERROR_RESOURCE_TYPE_NOT_FOUND, Encoding, KERNEL32, ResourceImage, ResourceRuntime, WinResult,
    reply,
};
use crate::cpu::ExitReason;
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args,
};
use crate::memory::{GuestMemory, MemoryPermissions};
use crate::pe::resources::{ResourceIdentifier, ResourceTable, ResourceType};
use crate::services::ServicesState;
use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::{Arc, Weak};

const ERROR_RESOURCE_ENUM_USER_STOP: u32 = 15106;

// Bound retained guest name bytes across every mounted image and both encodings.
const MAX_NAME_STORAGE: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub(super) struct NameStorage {
    images: BTreeMap<(u64, Encoding), CachedNames>,
    bytes: usize,
}

struct CachedNames {
    address: u64,
    bytes: usize,
    offsets: BTreeMap<Vec<u16>, usize>,
}

impl NameStorage {
    fn names(
        &mut self,
        image: &ResourceImage,
        table: &ResourceTable,
        encoding: Encoding,
        memory: &mut GuestMemory,
    ) -> WinResult<&CachedNames> {
        let key = (image.base, encoding);
        let vacant = match self.images.entry(key) {
            Entry::Occupied(existing) => return Ok(existing.into_mut()),
            Entry::Vacant(vacant) => vacant,
        };
        let cached = {
            let mut offsets = BTreeMap::new();
            let mut bytes = Vec::new();
            for identifier in table.types.iter().flat_map(|ty| {
                std::iter::once(&ty.identifier).chain(ty.names.iter().map(|name| &name.identifier))
            }) {
                let ResourceIdentifier::Name(units) = identifier else {
                    continue;
                };
                // The PE counted name may include a NUL. Such a name cannot
                // be expressed as a Win32 NUL-terminated callback argument.
                if units.contains(&0) {
                    continue;
                }
                let Entry::Vacant(name) = offsets.entry(units.clone()) else {
                    continue;
                };
                let offset = bytes.len();
                match encoding {
                    Encoding::Ansi => {
                        // Xenora's process ANSI page is UTF-8.
                        let text = String::from_utf16(units).map_err(|_| ERROR_INVALID_DATA)?;
                        bytes.extend_from_slice(text.as_bytes());
                        bytes.push(0);
                    }
                    Encoding::Wide => {
                        bytes.extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
                        bytes.extend_from_slice(&[0, 0]);
                    }
                }
                name.insert(offset);
                if bytes.len() > MAX_NAME_STORAGE - self.bytes {
                    return Err(ERROR_NOT_ENOUGH_MEMORY);
                }
            }
            // Reuse the internal allocation ownership kind used by TEB/stack
            // mappings. The memory methods do not register a thread or modify
            // scheduler state. Unlike a public VirtualAlloc, this mapping
            // cannot be released or reprotected through the guest APIs.
            // Initialize it via the loader's checked permission-bypass writes,
            // then keep immutable names until this image actually retires.
            bytes.resize(bytes.len().next_multiple_of(8), 0);
            if bytes.len() > MAX_NAME_STORAGE - self.bytes {
                return Err(ERROR_NOT_ENOUGH_MEMORY);
            }
            let address = if bytes.is_empty() {
                0
            } else {
                let address = memory
                    .map_thread_region(0, bytes.len(), MemoryPermissions::READ_ONLY)
                    .map_err(|_| ERROR_NOT_ENOUGH_MEMORY)?;
                for (offset, chunk) in bytes.as_chunks::<8>().0.iter().enumerate() {
                    if memory
                        .write_u64_bypass(address + (offset * 8) as u64, u64::from_le_bytes(*chunk))
                        .is_err()
                    {
                        memory.release_thread_region(address);
                        return Err(ERROR_INVALID_DATA);
                    }
                }
                address
            };
            self.bytes += bytes.len();
            CachedNames {
                address,
                bytes: bytes.len(),
                offsets,
            }
        };
        Ok(vacant.insert(cached))
    }

    pub(super) fn retire_module(&mut self, base: u64, memory: &mut GuestMemory) {
        for encoding in [Encoding::Ansi, Encoding::Wide] {
            if let Some(names) = self.images.remove(&(base, encoding)) {
                self.bytes -= names.bytes;
                if names.address != 0 {
                    memory.release_thread_region(names.address);
                }
            }
        }
    }
}

fn table(image: &ResourceImage) -> WinResult<&ResourceTable> {
    image.table.as_ref().ok_or(ERROR_RESOURCE_DATA_NOT_FOUND)
}

fn resource_type<'a>(
    table: &'a ResourceTable,
    identifier: &ResourceIdentifier,
) -> WinResult<&'a ResourceType> {
    table
        .types
        .iter()
        .find(|ty| &ty.identifier == identifier)
        .ok_or(ERROR_RESOURCE_TYPE_NOT_FOUND)
}

/// Language IDs in resource-directory order for the selected type and name.
pub(crate) fn language_plan(
    table: &ResourceTable,
    ty: &ResourceIdentifier,
    name: &ResourceIdentifier,
) -> WinResult<Vec<u16>> {
    let resource = resource_type(table, ty)?
        .names
        .iter()
        .find(|entry| &entry.identifier == name)
        .ok_or(ERROR_RESOURCE_NAME_NOT_FOUND)?;
    if resource.languages.is_empty() {
        return Err(ERROR_RESOURCE_LANG_NOT_FOUND);
    }
    Ok(resource
        .languages
        .iter()
        .map(|entry| entry.language)
        .collect())
}

#[derive(Clone, Copy)]
enum EnumerationKind {
    Types,
    Names {
        type_argument: u64,
    },
    Languages {
        type_argument: u64,
        name_argument: u64,
        context: u64,
        scratch: u64,
    },
}

impl EnumerationKind {
    fn store_stack_argument(self, memory: &mut GuestMemory) -> Result<(), ExitReason> {
        if let Self::Languages {
            context, scratch, ..
        } = self
        {
            // Service scratch is distinct from the incoming stack arguments.
            // Reinitialize the fifth argument for every invocation because
            // guest code may overwrite its incoming argument slot.
            let argument = crate::imports::callback_first_stack_argument(scratch)
                .map_err(ExitReason::MemoryFault)?;
            memory
                .write_u64(argument, context)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(())
    }
}

struct Enumeration {
    state: Arc<ServicesState>,
    runtime: Arc<ResourceRuntime>,
    image: Weak<ResourceImage>,
    kind: EnumerationKind,
    module: u64,
    callback: u64,
    context: u64,
    remaining: std::vec::IntoIter<u64>,
}

impl Enumeration {
    fn args(&self, value: u64) -> [u64; 4] {
        match self.kind {
            EnumerationKind::Types => [self.module, value, self.context, 0],
            EnumerationKind::Names { type_argument } => {
                [self.module, type_argument, value, self.context]
            }
            EnumerationKind::Languages {
                type_argument,
                name_argument,
                ..
            } => [self.module, type_argument, name_argument, value],
        }
    }
}

impl CallbackTask for Enumeration {
    fn resume(
        &mut self,
        result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        // BOOL is a 32-bit return value, regardless of the other RAX bits.
        if result as u32 == 0 {
            self.state
                .set_last_error(teb, ERROR_RESOURCE_ENUM_USER_STOP);
            return Ok(CallbackStep::Return(0));
        }
        if !self
            .image
            .upgrade()
            .is_some_and(|image| self.runtime.is_mounted(&image))
        {
            self.state.set_last_error(teb, ERROR_INVALID_HANDLE);
            return Ok(CallbackStep::Return(0));
        }
        Ok(match self.remaining.next() {
            Some(value) => {
                self.kind.store_stack_argument(memory)?;
                CallbackStep::Call {
                    entry: self.callback,
                    args: self.args(value),
                }
            }
            None => CallbackStep::Return(1),
        })
    }
}

fn resource_values(
    runtime: &ResourceRuntime,
    image: &ResourceImage,
    table: &ResourceTable,
    encoding: Encoding,
    identifiers: Vec<&ResourceIdentifier>,
    memory: &mut GuestMemory,
) -> WinResult<Vec<u64>> {
    let mut storage = runtime
        .enum_names
        .lock()
        .expect("resource enumeration names");
    let cached = if identifiers
        .iter()
        .any(|id| matches!(id, ResourceIdentifier::Name(_)))
    {
        Some(storage.names(image, table, encoding, memory)?)
    } else {
        None
    };
    identifiers
        .into_iter()
        .map(|identifier| match identifier {
            ResourceIdentifier::Id(id) => Ok(u64::from(
                u16::try_from(*id).map_err(|_| ERROR_INVALID_DATA)?,
            )),
            ResourceIdentifier::Name(units) => {
                let cached = cached.ok_or(ERROR_INVALID_DATA)?;
                let offset = cached.offsets.get(units).ok_or(ERROR_INVALID_DATA)?;
                Ok(cached.address + *offset as u64)
            }
        })
        .collect()
}

fn prepare(
    runtime: &Arc<ResourceRuntime>,
    state: &Arc<ServicesState>,
    encoding: Encoding,
    kind: EnumerationKind,
    args: &Win64Args,
    memory: &mut GuestMemory,
) -> WinResult<CallbackStart> {
    let (callback, context) = match kind {
        EnumerationKind::Types => (args.rdx, args.r8),
        EnumerationKind::Names { .. } => (args.r8, args.r9),
        EnumerationKind::Languages { context, .. } => (args.r9, context),
    };
    if callback == 0 {
        return Err(ERROR_INVALID_PARAMETER);
    }
    let image = runtime.module(args.rcx)?;
    let table = table(&image)?;
    let values: Vec<u64> = match kind {
        EnumerationKind::Types => {
            let identifiers = table.types.iter().map(|ty| &ty.identifier).collect();
            let values = resource_values(runtime, &image, table, encoding, identifiers, memory)?;
            if values.is_empty() {
                return Err(ERROR_RESOURCE_DATA_NOT_FOUND);
            }
            values
        }
        EnumerationKind::Names { type_argument } => {
            let ty = encoding.read_identifier(memory, type_argument)?;
            let identifiers = resource_type(table, &ty)?
                .names
                .iter()
                .map(|entry| &entry.identifier)
                .collect();
            let values = resource_values(runtime, &image, table, encoding, identifiers, memory)?;
            if values.is_empty() {
                return Err(ERROR_RESOURCE_TYPE_NOT_FOUND);
            }
            values
        }
        EnumerationKind::Languages {
            type_argument,
            name_argument,
            ..
        } => {
            let ty = encoding.read_identifier(memory, type_argument)?;
            let name = encoding.read_identifier(memory, name_argument)?;
            language_plan(table, &ty, &name)?
                .into_iter()
                .map(u64::from)
                .collect()
        }
    };
    let mut task = Enumeration {
        state: Arc::clone(state),
        runtime: Arc::clone(runtime),
        image: Arc::downgrade(&image),
        kind,
        module: args.rcx,
        callback,
        context,
        remaining: values.into_iter(),
    };
    let value = task.remaining.next().expect("nonempty enumeration");
    let args = task.args(value);
    Ok(CallbackStart::Call {
        task: Box::new(task),
        entry: callback,
        args,
    })
}

#[derive(Clone, Copy)]
enum Operation {
    Types,
    Names,
    Languages,
}

pub(super) fn register(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    runtime: &Arc<ResourceRuntime>,
) {
    for (symbol, encoding, operation) in [
        ("EnumResourceTypesA", Encoding::Ansi, Operation::Types),
        ("EnumResourceTypesW", Encoding::Wide, Operation::Types),
        ("EnumResourceNamesA", Encoding::Ansi, Operation::Names),
        ("EnumResourceNamesW", Encoding::Wide, Operation::Names),
        (
            "EnumResourceLanguagesA",
            Encoding::Ansi,
            Operation::Languages,
        ),
        (
            "EnumResourceLanguagesW",
            Encoding::Wide,
            Operation::Languages,
        ),
    ] {
        let state = Arc::clone(state);
        let runtime = Arc::clone(runtime);
        registry.register_callback_task(
            KERNEL32,
            symbol,
            ServiceStatus::Partial,
            move |args, teb, memory, scratch| {
                let kind = match operation {
                    Operation::Types => EnumerationKind::Types,
                    Operation::Names => EnumerationKind::Names {
                        type_argument: args.rdx,
                    },
                    Operation::Languages => EnumerationKind::Languages {
                        type_argument: args.rdx,
                        name_argument: args.r8,
                        context: args.get(4, memory).map_err(ExitReason::MemoryFault)?,
                        scratch,
                    },
                };
                match prepare(&runtime, &state, encoding, kind, args, memory) {
                    Ok(start) => {
                        kind.store_stack_argument(memory)?;
                        Ok(start)
                    }
                    Err(error) => reply(&state, teb, Err(error), 0).map(CallbackStart::Return),
                }
            },
        );
    }
}
