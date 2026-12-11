// SPDX-License-Identifier: GPL-3.0-or-later

//! Runtime delay-load binding for PE32+ images.
//!
//! `ResolveDelayLoadedAPI` and `ResolveDelayLoadsFromDll` implement the
//! documented Windows 8 delay-load resolution contract for one importing
//! image. The image's own mapped headers are read from guest memory; the
//! delay-load directory, each descriptor, the delayed name table and the
//! delayed import address table are bounded by the declared `SizeOfImage` and
//! by the committed header and section ranges.
//!
//! Resolution uses the same catalog and trampoline lookup as
//! `GetProcAddress`: built-in host services, their API-set aliases, loaded
//! guest modules, and forwarders between them. A host service DLL without an
//! image handle, such as `xaudio2_9.dll`, resolves through the runtime service
//! keys to the same dynamic trampoline a static import would use, and its data
//! cells are refused. A module that is not loaded is loaded through the
//! provisioned-module store with the same mapping, relocation, import binding,
//! static-TLS preparation and initializer sequence that `LoadLibrary` uses
//! before the first export is resolved.
//!
//! Failure hooks are guest callbacks. Each runs in its own callback frame
//! with a `DELAYLOAD_INFO` record allocated from the guest process heap and
//! released when the caller's resolver invocation finishes. A hook that
//! answers zero falls through to the system failure routine the caller
//! supplied; that routine receives a null procedure name for an ordinal import
//! because the documented signature carries only a string. When no hook answers, the resolver returns zero and leaves the
//! import address table slot unchanged. The resolver itself never raises:
//! the documented helper does that through `DelayLoadFailureHook`, which
//! Xenora also exports.
//!
//! `DelayLoadFailureHook` is the documented default failure hook and never
//! returns. It raises `VcppException(ERROR_SEVERITY_ERROR,
//! ERROR_MOD_NOT_FOUND)` and passes a `DelayLoadInfo` record in
//! `ExceptionInformation[0]`. The record's size and field order follow the
//! public declaration; its DLL and procedure names are the two arguments the
//! hook received, while the descriptor, thunk, module and resolved-procedure
//! fields are zero because the documented hook signature does not carry
//! them. The hook cannot tell a by-ordinal procedure from a name, so the
//! record reports `fImportByName` true: Microsoft assigns the
//! `ERROR_PROC_NOT_FOUND` distinction to the helper, which raises it itself.
//!
//! Public contract: Microsoft Learn's pages for `ResolveDelayLoadedAPI`,
//! `ResolveDelayLoadsFromDll` and `DelayLoadFailureHook`; the MSVC delay-load
//! helper and hook pages for the notification values, `DelayLoadInfo` and hook
//! return rules; and the PE format's delay-load import tables. The
//! `DELAYLOAD_INFO` record follows the field order Microsoft documents for
//! `DelayLoadInfo` under the x64 ABI: size, descriptor, thunk, DLL name,
//! name-or-ordinal descriptor, module base, current procedure and last error.
//! The current-procedure pointer (`pfnCur`) is zero because no procedure was
//! resolved, a host service DLL without an image handle reports a null module
//! base, and the record is 72 bytes. Microsoft's API-set data lists both
//! resolve functions in
//! `api-ms-win-core-delayload-l1-1-1.dll`; the l1-1-0 contract lists
//! `DelayLoadFailureHook` and neither resolve function, so Xenora does not
//! register one there.
//!
//! Unsupported: host-service data cells (the delay-load contract excludes
//! data imports), unloading a delay-loaded DLL, the notification values that
//! the importing image's own helper raises around this call, and the stock
//! MSVC `__delayLoadHelper2` itself. The fixture that exercises the hook
//! links an in-image helper with the documented calling convention; no
//! Microsoft `delayimp.lib` code is used. A guest image's data export is not
//! distinguished from code and would be bound to its address.

use std::sync::Arc;

use crate::cpu::{CpuState, ExitReason};
use crate::import_table::{ImportName, MAX_IMPORTS};
use crate::imports::{
    CallbackStart, CallbackStep, CallbackTask, ImportRegistry, ServiceStatus, Win64Args,
};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};
use crate::module_graph::{normalize_module_reference, validate_file_name};
use crate::module_runtime::RuntimeLoadTask;

use super::ServicesState;
use super::modules::{ModuleServiceContext, RuntimeLoadFailure, RuntimeLoadStart};

/// Most sections a parsed importing image may declare. The Windows loader
/// also rejects images above 96 sections.
const MAX_SECTIONS: usize = 96;
/// Longest module, symbol or output name accepted, in bytes.
const MAX_NAME_LEN: u32 = 4096;
/// Delay descriptor length in the PE format.
const DESCRIPTOR_LEN: u32 = 32;
/// `dlattrRva`: the descriptor's address fields are relative virtual addresses.
const DELAY_RVA_BASED: u32 = 1;
/// Data directory 13 holds the delay-load descriptor table.
const DELAY_DIRECTORY: usize = 13;
/// High bit of an `IMAGE_THUNK_DATA` import-by-ordinal entry.
const ORDINAL_FLAG: u64 = 1 << 63;
/// `IMAGE_ORDINAL` masks off the flag bits.
const ORDINAL_MASK: u64 = 0x7fff_ffff;

const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_DLL_INIT_FAILED: u32 = 1114;
const ERROR_PROC_NOT_FOUND: u32 = 127;
const ERROR_NOT_SUPPORTED: u32 = 259;

/// `dliFailLoadLib` and `dliFailGetProc`, the two notification values a
/// failure hook receives.
const DLI_FAIL_LOAD_LIB: u64 = 3;
const DLI_FAIL_GET_PROC: u64 = 4;

const STATUS_SUCCESS: u32 = 0;
const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
const STATUS_PROCEDURE_NOT_FOUND: u32 = 0xC000_007A;
const STATUS_DLL_NOT_FOUND: u32 = 0xC000_0135;
const STATUS_DLL_INIT_FAILED: u32 = 0xC000_0142;

/// `sizeof(DELAYLOAD_INFO)` on x64, derived from the public declaration.
const DELAYLOAD_INFO_SIZE: usize = 72;
/// `ERROR_MOD_NOT_FOUND`: the delay-load failure the documented hook reports.
const ERROR_MOD_NOT_FOUND: u32 = 126;
/// `EXCEPTION_SEVERITY_ERROR`, the severity a `VcppException` carries.
const ERROR_SEVERITY_ERROR: u32 = 0xC000_0000;
/// `FACILITY_VISUALCPP`, the facility the `VcppException` macro shifts in.
const FACILITY_VISUALCPP: u32 = 0x6d;
/// `VcppException(sev, err) = sev | (FACILITY_VISUALCPP << 16) | err`, the
/// documented macro. For `ERROR_MOD_NOT_FOUND` the code is `0xC06D007E`.
const VCPP_EXCEPTION_MOD_NOT_FOUND: u32 =
    ERROR_SEVERITY_ERROR | (FACILITY_VISUALCPP << 16) | ERROR_MOD_NOT_FOUND;
const _: () = assert!(VCPP_EXCEPTION_MOD_NOT_FOUND == 0xC06D_007E);

/// Why one delayed import could not be read. Every variant describes a
/// malformed importing image or a pointer outside it, so the service answers
/// `ERROR_INVALID_PARAMETER` (or the NTSTATUS equivalent) instead of guessing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DelayLoadError {
    Memory(MemoryError),
    /// An address or length is not backed by the image's committed headers or
    /// sections.
    Unbacked,
    InvalidHeaders,
    DirectoryMissing,
    DescriptorOutsideDirectory,
    DescriptorAttributes,
    DescriptorFieldMissing,
    MalformedName,
    ThunkOutsideTable,
    /// The name table has no entry at this index: the table's zero terminator
    /// or a hole.
    ThunkWithoutImport,
    TooManyImports,
}

impl From<MemoryError> for DelayLoadError {
    fn from(error: MemoryError) -> Self {
        Self::Memory(error)
    }
}

/// The committed ranges of one mapped image, read back from its guest headers.
#[derive(Clone, Debug, PartialEq, Eq)]
struct GuestImage {
    base: u64,
    /// Half-open RVA ranges: the header extent once, then each nonempty
    /// section. They never overlap.
    ranges: Vec<(u32, u32)>,
    delay_rva: u32,
    delay_size: u32,
}

impl GuestImage {
    fn parse(memory: &GuestMemory, base: u64, size: u32) -> Result<Self, DelayLoadError> {
        if size < 0x100 {
            return Err(DelayLoadError::InvalidHeaders);
        }
        let dos: [u8; 64] = read_array(memory, base)?;
        if &dos[0..2] != b"MZ" {
            return Err(DelayLoadError::InvalidHeaders);
        }
        let pe_offset = u32::from_le_bytes(dos[0x3c..0x40].try_into().unwrap());
        if pe_offset < 0x40
            || pe_offset % 4 != 0
            || pe_offset.checked_add(24).is_none_or(|end| end > size)
        {
            return Err(DelayLoadError::InvalidHeaders);
        }
        let coff: [u8; 24] = read_array(memory, base + u64::from(pe_offset))?;
        if &coff[0..4] != b"PE\0\0" {
            return Err(DelayLoadError::InvalidHeaders);
        }
        if u16::from_le_bytes(coff[4..6].try_into().unwrap()) != 0x8664 {
            return Err(DelayLoadError::InvalidHeaders);
        }
        let section_count = usize::from(u16::from_le_bytes(coff[6..8].try_into().unwrap()));
        let optional_size = usize::from(u16::from_le_bytes(coff[20..22].try_into().unwrap()));
        if section_count == 0
            || section_count > MAX_SECTIONS
            || !(112..=0x1000).contains(&optional_size)
        {
            return Err(DelayLoadError::InvalidHeaders);
        }
        let optional_at = pe_offset
            .checked_add(24)
            .ok_or(DelayLoadError::InvalidHeaders)?;
        let optional_len = u32::try_from(optional_size).expect("bounded optional header");
        if optional_at
            .checked_add(optional_len)
            .is_none_or(|end| end > size)
        {
            return Err(DelayLoadError::InvalidHeaders);
        }
        let optional: Vec<u8> = read_vec(memory, base + u64::from(optional_at), optional_size)?;
        if u16::from_le_bytes(optional[0..2].try_into().unwrap()) != 0x20b {
            return Err(DelayLoadError::InvalidHeaders);
        }
        let u32_at =
            |offset: usize| u32::from_le_bytes(optional[offset..offset + 4].try_into().unwrap());
        if u32_at(56) != size {
            return Err(DelayLoadError::InvalidHeaders);
        }
        let size_of_headers = u32_at(60);
        if size_of_headers == 0 || size_of_headers > size {
            return Err(DelayLoadError::InvalidHeaders);
        }
        if u32_at(108) as usize <= DELAY_DIRECTORY {
            return Err(DelayLoadError::DirectoryMissing);
        }
        let delay_at = 112 + DELAY_DIRECTORY * 8;
        // A guest can rewrite its own header page and declare a shorter
        // optional header than the delay-directory entry needs; refuse it
        // instead of slicing past the end of the read header.
        if optional_size < delay_at + 8 {
            return Err(DelayLoadError::DirectoryMissing);
        }
        let delay_rva = u32_at(delay_at);
        let delay_size = u32_at(delay_at + 4);
        if delay_rva == 0 || delay_size < DESCRIPTOR_LEN {
            return Err(DelayLoadError::DirectoryMissing);
        }
        if delay_rva
            .checked_add(delay_size)
            .is_none_or(|end| end > size)
        {
            return Err(DelayLoadError::DirectoryMissing);
        }

        let table_len = u32::try_from(section_count)
            .ok()
            .and_then(|count| count.checked_mul(40))
            .ok_or(DelayLoadError::InvalidHeaders)?;
        if optional_at
            .checked_add(optional_len)
            .and_then(|start| start.checked_add(table_len))
            .is_none_or(|end| end > size_of_headers)
        {
            return Err(DelayLoadError::InvalidHeaders);
        }
        let table = read_vec(
            memory,
            base + u64::from(optional_at + optional_len),
            table_len as usize,
        )?;
        let mut ranges = vec![(0, size_of_headers)];
        for index in 0..section_count {
            let at = index * 40;
            let virtual_size = u32::from_le_bytes(table[at + 8..at + 12].try_into().unwrap());
            let virtual_address = u32::from_le_bytes(table[at + 12..at + 16].try_into().unwrap());
            let raw_size = u32::from_le_bytes(table[at + 16..at + 20].try_into().unwrap());
            let length = virtual_size.max(raw_size);
            if length == 0 {
                continue;
            }
            let end = virtual_address
                .checked_add(length)
                .filter(|end| *end <= size)
                .ok_or(DelayLoadError::InvalidHeaders)?;
            ranges.push((virtual_address, end));
        }
        ranges.sort_unstable();
        for pair in ranges.windows(2) {
            if pair[0].1 > pair[1].0 {
                return Err(DelayLoadError::InvalidHeaders);
            }
        }
        Ok(Self {
            base,
            ranges,
            delay_rva,
            delay_size,
        })
    }

    /// Guest address of an RVA whose whole span lies inside one committed
    /// range.
    fn address(&self, rva: u32, len: u32) -> Result<u64, DelayLoadError> {
        let end = rva.checked_add(len).ok_or(DelayLoadError::Unbacked)?;
        self.ranges
            .iter()
            .find(|(start, limit)| rva >= *start && end <= *limit)
            .map(|_| self.base + u64::from(rva))
            .ok_or(DelayLoadError::Unbacked)
    }

    fn read<const N: usize>(
        &self,
        memory: &GuestMemory,
        rva: u32,
    ) -> Result<[u8; N], DelayLoadError> {
        let address = self.address(rva, N as u32)?;
        read_array(memory, address)
    }

    fn cstring(&self, memory: &GuestMemory, rva: u32) -> Result<String, DelayLoadError> {
        let mut bytes = Vec::new();
        for index in 0..=MAX_NAME_LEN {
            let at = rva
                .checked_add(index)
                .ok_or(DelayLoadError::MalformedName)?;
            let byte = self.read::<1>(memory, at)?[0];
            match byte {
                0 if bytes.is_empty() => return Err(DelayLoadError::MalformedName),
                0 => return String::from_utf8(bytes).map_err(|_| DelayLoadError::MalformedName),
                0x20..=0x7e => bytes.push(byte),
                _ => return Err(DelayLoadError::MalformedName),
            }
        }
        Err(DelayLoadError::MalformedName)
    }

    fn descriptor_at(
        &self,
        memory: &GuestMemory,
        address: u64,
    ) -> Result<Descriptor, DelayLoadError> {
        let rva = address
            .checked_sub(self.base)
            .and_then(|offset| u32::try_from(offset).ok())
            .ok_or(DelayLoadError::DescriptorOutsideDirectory)?;
        // The PE format requires DWORD alignment for the descriptor table;
        // the entries themselves are a 32-byte-stride array, so a table that
        // starts at a 4-aligned but not 32-aligned offset is still valid.
        if rva % 4 != 0 {
            return Err(DelayLoadError::DescriptorOutsideDirectory);
        }
        if rva < self.delay_rva
            || rva
                .checked_add(DESCRIPTOR_LEN)
                .is_none_or(|end| end > self.delay_rva + self.delay_size)
        {
            return Err(DelayLoadError::DescriptorOutsideDirectory);
        }
        let fields = self.read::<{ DESCRIPTOR_LEN as usize }>(memory, rva)?;
        if fields == [0; DESCRIPTOR_LEN as usize] {
            return Err(DelayLoadError::DescriptorFieldMissing);
        }
        let attributes = u32::from_le_bytes(fields[0..4].try_into().unwrap());
        if attributes & !DELAY_RVA_BASED != 0 || attributes & DELAY_RVA_BASED == 0 {
            return Err(DelayLoadError::DescriptorAttributes);
        }
        let name_rva = u32::from_le_bytes(fields[4..8].try_into().unwrap());
        let iat_rva = u32::from_le_bytes(fields[12..16].try_into().unwrap());
        let int_rva = u32::from_le_bytes(fields[16..20].try_into().unwrap());
        for value in [name_rva, iat_rva, int_rva] {
            if value == 0 {
                return Err(DelayLoadError::DescriptorFieldMissing);
            }
        }
        self.address(name_rva, 1)?;
        self.address(iat_rva, 8)?;
        self.address(int_rva, 8)?;
        Ok(Descriptor {
            name_rva,
            iat_rva,
            int_rva,
        })
    }

    /// The descriptor, its normalized module name and the guest address of
    /// that name, plus the delayed thunk the caller named. One owner for the
    /// descriptor's own fields, so a resolver invocation reads them once.
    fn delayed_import(
        &self,
        memory: &GuestMemory,
        descriptor_address: u64,
        thunk_address: u64,
    ) -> Result<(Thunk, u64), DelayLoadError> {
        let descriptor = self.descriptor_at(memory, descriptor_address)?;
        let name = self.cstring(memory, descriptor.name_rva)?;
        let name_address = self.address(descriptor.name_rva, 1)?;
        let module = normalize_module_reference(&name);
        validate_file_name(&module).map_err(|_| DelayLoadError::MalformedName)?;
        let thunk = self.thunk_at(memory, &descriptor, thunk_address, module)?;
        Ok((thunk, name_address))
    }

    fn thunk_at(
        &self,
        memory: &GuestMemory,
        descriptor: &Descriptor,
        thunk_address: u64,
        module: String,
    ) -> Result<Thunk, DelayLoadError> {
        let iat_start = self
            .base
            .checked_add(u64::from(descriptor.iat_rva))
            .ok_or(DelayLoadError::ThunkOutsideTable)?;
        let offset = thunk_address
            .checked_sub(iat_start)
            .ok_or(DelayLoadError::ThunkOutsideTable)?;
        if offset % 8 != 0 {
            return Err(DelayLoadError::ThunkOutsideTable);
        }
        let index = u32::try_from(offset / 8).map_err(|_| DelayLoadError::TooManyImports)?;
        if index as usize >= MAX_IMPORTS {
            return Err(DelayLoadError::TooManyImports);
        }
        self.thunk(memory, descriptor, index, module)
    }

    fn thunk(
        &self,
        memory: &GuestMemory,
        descriptor: &Descriptor,
        index: u32,
        module: String,
    ) -> Result<Thunk, DelayLoadError> {
        let offset = index.checked_mul(8).ok_or(DelayLoadError::TooManyImports)?;
        let iat_rva = descriptor
            .iat_rva
            .checked_add(offset)
            .ok_or(DelayLoadError::TooManyImports)?;
        let iat_address = self.address(iat_rva, 8)?;
        let int_rva = descriptor
            .int_rva
            .checked_add(offset)
            .ok_or(DelayLoadError::TooManyImports)?;
        let value = u64::from_le_bytes(self.read::<8>(memory, int_rva)?);
        // A zero entry is the table's terminator, not an import of RVA zero.
        if value == 0 {
            return Err(DelayLoadError::ThunkWithoutImport);
        }
        let (name, name_address) = self.import_name(memory, value)?;
        Ok(Thunk {
            module,
            name,
            name_address,
            iat_address,
        })
    }

    fn import_name(
        &self,
        memory: &GuestMemory,
        value: u64,
    ) -> Result<(ImportName, u64), DelayLoadError> {
        if value & ORDINAL_FLAG != 0 {
            let ordinal = value & ORDINAL_MASK;
            let ordinal = u16::try_from(ordinal)
                .ok()
                .filter(|ordinal| *ordinal != 0)
                .ok_or(DelayLoadError::MalformedName)?;
            return Ok((ImportName::Ordinal(ordinal), 0));
        }
        let rva = u32::try_from(value)
            .ok()
            .filter(|rva| rva >> 31 == 0)
            .ok_or(DelayLoadError::MalformedName)?;
        let _hint = self.read::<2>(memory, rva)?;
        let name_rva = rva.checked_add(2).ok_or(DelayLoadError::MalformedName)?;
        let name = self.cstring(memory, name_rva)?;
        let address = self.address(name_rva, 1)?;
        Ok((ImportName::Name(name), address))
    }

    /// Every delayed thunk one descriptor holds, in name-table order. A zero
    /// name-table entry ends the table.
    fn descriptor_thunks(
        &self,
        memory: &GuestMemory,
        descriptor: &Descriptor,
        module: &str,
    ) -> Result<Vec<Thunk>, DelayLoadError> {
        let mut thunks = Vec::new();
        for index in 0.. {
            if index as usize >= MAX_IMPORTS {
                return Err(DelayLoadError::TooManyImports);
            }
            match self.thunk(memory, descriptor, index, module.to_owned()) {
                Ok(thunk) => thunks.push(thunk),
                Err(DelayLoadError::ThunkWithoutImport) => return Ok(thunks),
                Err(error) => return Err(error),
            }
        }
        unreachable!("the import bound returns first")
    }

    /// Delayed thunks for one normalized DLL across every descriptor of the
    /// image, in directory order and then name-table order.
    fn thunks_for(
        &self,
        memory: &GuestMemory,
        normalized: &str,
    ) -> Result<Vec<Thunk>, DelayLoadError> {
        let mut thunks = Vec::new();
        let end = self
            .delay_rva
            .checked_add(self.delay_size)
            .ok_or(DelayLoadError::DirectoryMissing)?;
        let mut rva = self.delay_rva;
        while rva
            .checked_add(DESCRIPTOR_LEN)
            .is_some_and(|descriptor_end| descriptor_end <= end)
        {
            let fields = self.read::<{ DESCRIPTOR_LEN as usize }>(memory, rva)?;
            if fields == [0; DESCRIPTOR_LEN as usize] {
                break;
            }
            let descriptor = self.descriptor_at(memory, self.base + u64::from(rva))?;
            let module = self.cstring(memory, descriptor.name_rva)?;
            let module = normalize_module_reference(&module);
            if module == normalized {
                let more = self.descriptor_thunks(memory, &descriptor, &module)?;
                if thunks.len() + more.len() > MAX_IMPORTS {
                    return Err(DelayLoadError::TooManyImports);
                }
                thunks.extend(more);
            }
            rva += DESCRIPTOR_LEN;
        }
        Ok(thunks)
    }
}

fn read_array<const N: usize>(
    memory: &GuestMemory,
    address: u64,
) -> Result<[u8; N], DelayLoadError> {
    let mut out = [0u8; N];
    memory
        .read_bytes(address, &mut out)
        .map_err(DelayLoadError::Memory)?;
    Ok(out)
}

fn read_vec(memory: &GuestMemory, address: u64, len: usize) -> Result<Vec<u8>, DelayLoadError> {
    let mut out = vec![0u8; len];
    memory
        .read_bytes(address, &mut out)
        .map_err(DelayLoadError::Memory)?;
    Ok(out)
}

fn read_guest_cstring(memory: &GuestMemory, address: u64) -> Result<String, DelayLoadError> {
    if address == 0 {
        return Err(DelayLoadError::MalformedName);
    }
    let mut bytes = Vec::new();
    for index in 0..=u64::from(MAX_NAME_LEN) {
        let mut byte = [0u8; 1];
        memory
            .read_bytes(
                address
                    .checked_add(index)
                    .ok_or(DelayLoadError::MalformedName)?,
                &mut byte,
            )
            .map_err(DelayLoadError::Memory)?;
        match byte[0] {
            0 if bytes.is_empty() => return Err(DelayLoadError::MalformedName),
            0 => return String::from_utf8(bytes).map_err(|_| DelayLoadError::MalformedName),
            0x20..=0x7e => bytes.push(byte[0]),
            _ => return Err(DelayLoadError::MalformedName),
        }
    }
    Err(DelayLoadError::MalformedName)
}

/// One parsed delay-load descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Descriptor {
    name_rva: u32,
    iat_rva: u32,
    int_rva: u32,
}

/// One delayed import slot and the name-table entry that describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Thunk {
    /// Normalized module name.
    module: String,
    name: ImportName,
    /// Guest address of the procedure name, zero for an ordinal import. The
    /// system failure routine receives it.
    name_address: u64,
    /// Guest address of the eight-byte import address table slot.
    iat_address: u64,
}

enum Pending {
    None,
    /// A fresh module load whose initializer sequence is still running.
    Load(Box<RuntimeLoadTask>),
    /// A DLL failure hook call, carrying the notification value it received.
    DllHook(u64),
    /// The caller's system failure routine.
    System,
}

/// One `ResolveDelayLoadedAPI` invocation.
struct ResolveTask {
    state: Arc<ServicesState>,
    registry: ModuleServiceContext,
    import: Thunk,
    descriptor_address: u64,
    dll_name_address: u64,
    failure_dll_hook: u64,
    failure_system_hook: u64,
    module: Option<u64>,
    info: u64,
    error: u32,
    pending: Pending,
}

impl ResolveTask {
    fn start(mut self, memory: &mut GuestMemory, teb: u64) -> Result<CallbackStart, ExitReason> {
        let step = self.advance(memory, teb)?;
        Ok(match step {
            CallbackStep::Return(value) => CallbackStart::Return(value),
            CallbackStep::Call { entry, args } => CallbackStart::Call {
                task: Box::new(self),
                entry,
                args,
            },
        })
    }

    fn advance(&mut self, memory: &mut GuestMemory, teb: u64) -> Result<CallbackStep, ExitReason> {
        if self.module.is_none() {
            if let Some(handle) = self.registry.loaded_handle(memory, &self.import.module) {
                self.module = Some(handle);
            } else if let Some(address) = self
                .registry
                .host_service_export(&self.import.module, &self.import.name)
            {
                return self.finish(address, memory, teb);
            } else if self.registry.host_service_owns(&self.import.module) {
                // The service registry owns this DLL, so a fresh guest load is
                // not admissible: the module is present and the procedure is
                // not. Report a procedure failure, not a missing module.
                return self.fail_proc(memory, teb);
            } else {
                return self.load(memory, teb);
            }
        }
        let module = self.module.expect("the module handle is assigned");
        // The data-import refusal applies only when the answer comes from the
        // module the descriptor names; a hook may supply a different module.
        if self.registry.loaded_handle(memory, &self.import.module) == Some(module)
            && self
                .registry
                .is_data_export(&self.import.module, &self.import.name)
        {
            return self.fail_proc(memory, teb);
        }
        match self
            .registry
            .resolve_export(memory, module, &self.import.name)
        {
            Some(address) => self.finish(address, memory, teb),
            None => self.fail_proc(memory, teb),
        }
    }

    fn load(&mut self, memory: &mut GuestMemory, teb: u64) -> Result<CallbackStep, ExitReason> {
        if !self.registry.can_load() || self.state.process_shutdown_started() {
            return self.fail_load(ERROR_NOT_SUPPORTED, memory, teb);
        }
        match self
            .registry
            .begin_load(&self.state, &self.import.module, 0, teb, memory)
        {
            Ok(RuntimeLoadStart::Loaded(handle)) => {
                self.module = Some(handle);
                self.advance(memory, teb)
            }
            Ok(RuntimeLoadStart::Initialize { task, entry, args }) => {
                self.pending = Pending::Load(task);
                Ok(CallbackStep::Call { entry, args })
            }
            Err(RuntimeLoadFailure::Memory(source)) => Err(ExitReason::MemoryFault(source)),
            Err(RuntimeLoadFailure::Code(code)) => self.fail_load(code, memory, teb),
        }
    }

    fn finish(
        &mut self,
        address: u64,
        memory: &mut GuestMemory,
        teb: u64,
    ) -> Result<CallbackStep, ExitReason> {
        self.free_info(memory, teb);
        memory
            .write_u64(self.import.iat_address, address)
            .map_err(ExitReason::MemoryFault)?;
        Ok(CallbackStep::Return(address))
    }

    fn fail_load(
        &mut self,
        code: u32,
        memory: &mut GuestMemory,
        teb: u64,
    ) -> Result<CallbackStep, ExitReason> {
        self.failure(code, DLI_FAIL_LOAD_LIB, memory, teb)
    }

    fn fail_proc(
        &mut self,
        memory: &mut GuestMemory,
        teb: u64,
    ) -> Result<CallbackStep, ExitReason> {
        self.failure(ERROR_PROC_NOT_FOUND, DLI_FAIL_GET_PROC, memory, teb)
    }

    /// The error a failed fresh load reports. The loader records
    /// `ERROR_DLL_INIT_FAILED` for a refusing TLS callback or `DllMain`; a zero
    /// result with no recorded error is still an initialization failure.
    fn load_failure_code(&self, teb: u64) -> u32 {
        match self.state.last_error(teb) {
            0 => ERROR_DLL_INIT_FAILED,
            code => code,
        }
    }

    fn failure(
        &mut self,
        code: u32,
        notification: u64,
        memory: &mut GuestMemory,
        teb: u64,
    ) -> Result<CallbackStep, ExitReason> {
        self.error = code;
        if self.failure_dll_hook != 0 && self.build_info(code, memory) {
            self.state.set_last_error(teb, code);
            self.pending = Pending::DllHook(notification);
            return Ok(CallbackStep::Call {
                entry: self.failure_dll_hook,
                args: [notification, self.info, 0, 0],
            });
        }
        self.system_failure(code, memory, teb)
    }

    fn system_failure(
        &mut self,
        code: u32,
        memory: &mut GuestMemory,
        teb: u64,
    ) -> Result<CallbackStep, ExitReason> {
        self.state.set_last_error(teb, code);
        if self.failure_system_hook == 0 {
            self.free_info(memory, teb);
            return Ok(CallbackStep::Return(0));
        }
        self.pending = Pending::System;
        let procedure = match self.import.name {
            ImportName::Name(_) => self.import.name_address,
            ImportName::Ordinal(_) => 0,
        };
        Ok(CallbackStep::Call {
            entry: self.failure_system_hook,
            args: [self.dll_name_address, procedure, 0, 0],
        })
    }

    /// Allocate and fill the `DELAYLOAD_INFO` record a DLL failure hook
    /// receives. A record is reused for both failure reasons of one
    /// invocation.
    fn build_info(&mut self, code: u32, memory: &mut GuestMemory) -> bool {
        if self.info == 0 {
            let Ok(address) = super::heap::heap_alloc_typed(
                self.state.as_ref(),
                memory,
                PROCESS_HEAP,
                0,
                DELAYLOAD_INFO_SIZE as u64,
            ) else {
                return false;
            };
            if address == 0 {
                return false;
            }
            self.info = address;
        }
        let by_name = u32::from(matches!(self.import.name, ImportName::Name(_)));
        let described = match self.import.name {
            ImportName::Name(_) => self.import.name_address,
            ImportName::Ordinal(ordinal) => u64::from(ordinal),
        };
        let mut info = [0u8; DELAYLOAD_INFO_SIZE];
        // Size, then the descriptor, thunk, and DLL-name pointers.
        info[0..4].copy_from_slice(&(DELAYLOAD_INFO_SIZE as u32).to_le_bytes());
        info[8..16].copy_from_slice(&self.descriptor_address.to_le_bytes());
        info[16..24].copy_from_slice(&self.import.iat_address.to_le_bytes());
        info[24..32].copy_from_slice(&self.dll_name_address.to_le_bytes());
        // TargetApiDescriptor: the flag and its union.
        info[32..36].copy_from_slice(&by_name.to_le_bytes());
        info[40..48].copy_from_slice(&described.to_le_bytes());
        // TargetModuleBase, pfnCur (no procedure is resolved yet), then the
        // last error.
        info[48..56].copy_from_slice(&self.module.unwrap_or(0).to_le_bytes());
        info[64..68].copy_from_slice(&code.to_le_bytes());
        memory.write_bytes(self.info, &info).is_ok()
    }

    fn free_info(&mut self, memory: &mut GuestMemory, teb: u64) {
        if self.info != 0 {
            let _ = super::heap::heap_free_typed(
                self.state.as_ref(),
                memory,
                teb,
                PROCESS_HEAP,
                0,
                self.info,
            );
            self.info = 0;
        }
    }

    fn stub(&mut self, memory: &mut GuestMemory, teb: u64) -> Result<CallbackStep, ExitReason> {
        self.state.set_last_error(teb, self.error);
        self.free_info(memory, teb);
        Ok(CallbackStep::Return(0))
    }
}

impl CallbackTask for ResolveTask {
    fn resume(
        &mut self,
        result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let pending = std::mem::replace(&mut self.pending, Pending::None);
        match pending {
            Pending::Load(mut task) => match task.resume(result, teb, memory)? {
                CallbackStep::Call { entry, args } => {
                    self.pending = Pending::Load(task);
                    Ok(CallbackStep::Call { entry, args })
                }
                // A zero answer is a failed initializer, not module handle 0.
                // The loader records its own error; report it as a load
                // failure so a dliFailLoadLib hook can recover.
                CallbackStep::Return(0) => {
                    let code = self.load_failure_code(teb);
                    self.fail_load(code, memory, teb)
                }
                CallbackStep::Return(handle) => {
                    self.module = Some(handle);
                    self.advance(memory, teb)
                }
            },
            Pending::DllHook(notification) => {
                if notification == DLI_FAIL_LOAD_LIB && result != 0 {
                    self.module = Some(result);
                    self.advance(memory, teb)
                } else if notification == DLI_FAIL_GET_PROC && result != 0 {
                    self.finish(result, memory, teb)
                } else {
                    self.system_failure(self.error, memory, teb)
                }
            }
            Pending::System => {
                if result != 0 {
                    self.finish(result, memory, teb)
                } else {
                    self.stub(memory, teb)
                }
            }
            Pending::None => Err(ExitReason::ServiceAbiViolation),
        }
    }
}

/// One `ResolveDelayLoadsFromDll` invocation.
struct BatchTask {
    state: Arc<ServicesState>,
    registry: ModuleServiceContext,
    thunks: Vec<Thunk>,
    module: Option<u64>,
    pending: Option<Box<RuntimeLoadTask>>,
}

impl BatchTask {
    fn start(mut self, memory: &mut GuestMemory, teb: u64) -> Result<CallbackStart, ExitReason> {
        let step = self.advance(memory, teb)?;
        Ok(match step {
            CallbackStep::Return(value) => CallbackStart::Return(value),
            CallbackStep::Call { entry, args } => CallbackStart::Call {
                task: Box::new(self),
                entry,
                args,
            },
        })
    }

    fn advance(&mut self, memory: &mut GuestMemory, teb: u64) -> Result<CallbackStep, ExitReason> {
        if self.thunks.is_empty() {
            return Ok(CallbackStep::Return(u64::from(STATUS_DLL_NOT_FOUND)));
        }
        let module_name = self.thunks[0].module.clone();
        if self.module.is_none() {
            if let Some(handle) = self.registry.loaded_handle(memory, &module_name) {
                self.module = Some(handle);
            } else if self.registry.host_service_owns(&module_name) {
                return self.bind_host_services(memory);
            } else if !self.registry.can_load() || self.state.process_shutdown_started() {
                return Ok(CallbackStep::Return(u64::from(STATUS_DLL_NOT_FOUND)));
            } else {
                match self
                    .registry
                    .begin_load(&self.state, &module_name, 0, teb, memory)
                {
                    Ok(RuntimeLoadStart::Loaded(handle)) => self.module = Some(handle),
                    Ok(RuntimeLoadStart::Initialize { task, entry, args }) => {
                        self.pending = Some(task);
                        return Ok(CallbackStep::Call { entry, args });
                    }
                    Err(RuntimeLoadFailure::Memory(source)) => {
                        return Err(ExitReason::MemoryFault(source));
                    }
                    Err(RuntimeLoadFailure::Code(_)) => {
                        return Ok(CallbackStep::Return(u64::from(STATUS_DLL_NOT_FOUND)));
                    }
                }
            }
        }
        let module = self.module.expect("the module handle is assigned");
        // Resolve every entry before the first write, so a missing export
        // leaves the whole table unchanged.
        let mut resolved = Vec::with_capacity(self.thunks.len());
        for thunk in &self.thunks {
            if self.registry.is_data_export(&thunk.module, &thunk.name) {
                return Ok(CallbackStep::Return(u64::from(STATUS_PROCEDURE_NOT_FOUND)));
            }
            match self.registry.resolve_export(memory, module, &thunk.name) {
                Some(address) => resolved.push((thunk.iat_address, address)),
                None => return Ok(CallbackStep::Return(u64::from(STATUS_PROCEDURE_NOT_FOUND))),
            }
        }
        for (slot, address) in resolved {
            memory
                .write_u64(slot, address)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(CallbackStep::Return(u64::from(STATUS_SUCCESS)))
    }

    /// Bind every thunk of a host service DLL before the first write, so a
    /// missing export leaves the whole delayed table unchanged.
    fn bind_host_services(&self, memory: &mut GuestMemory) -> Result<CallbackStep, ExitReason> {
        let mut resolved = Vec::with_capacity(self.thunks.len());
        for thunk in &self.thunks {
            match self
                .registry
                .host_service_export(&thunk.module, &thunk.name)
            {
                Some(address) => resolved.push((thunk.iat_address, address)),
                None => return Ok(CallbackStep::Return(u64::from(STATUS_PROCEDURE_NOT_FOUND))),
            }
        }
        for (slot, address) in resolved {
            memory
                .write_u64(slot, address)
                .map_err(ExitReason::MemoryFault)?;
        }
        Ok(CallbackStep::Return(u64::from(STATUS_SUCCESS)))
    }
}

impl CallbackTask for BatchTask {
    fn resume(
        &mut self,
        result: u64,
        teb: u64,
        memory: &mut GuestMemory,
    ) -> Result<CallbackStep, ExitReason> {
        let Some(mut task) = self.pending.take() else {
            return Err(ExitReason::ServiceAbiViolation);
        };
        match task.resume(result, teb, memory)? {
            CallbackStep::Call { entry, args } => {
                self.pending = Some(task);
                Ok(CallbackStep::Call { entry, args })
            }
            // A refusing initializer is a load failure, not a missing export.
            CallbackStep::Return(0) => {
                let status = if self.state.last_error(teb) == ERROR_DLL_INIT_FAILED {
                    STATUS_DLL_INIT_FAILED
                } else {
                    STATUS_DLL_NOT_FOUND
                };
                Ok(CallbackStep::Return(u64::from(status)))
            }
            CallbackStep::Return(handle) => {
                self.module = Some(handle);
                self.advance(memory, teb)
            }
        }
    }
}

/// `kernel32.dll!ResolveDelayLoadedAPI`, also exported as
/// `api-ms-win-core-delayload-l1-1-1.dll` and `kernelbase.dll`.
///
/// Argument 5 (`ThunkAddress`) and the reserved argument 6 (`Flags`) follow
/// the Microsoft x64 convention: the generated adapter reads them from the
/// caller's stack. `Flags` must be zero.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_delay_loaded_api(
    state: &Arc<ServicesState>,
    registry: &ModuleServiceContext,
    memory: &mut GuestMemory,
    teb: u64,
    _scratch: u64,
    parent_base: u64,
    descriptor: u64,
    failure_dll_hook: u64,
    failure_system_hook: u64,
    thunk: u64,
    flags: u32,
) -> Result<CallbackStart, ExitReason> {
    if flags != 0 {
        state.set_last_error(teb, ERROR_INVALID_PARAMETER);
        return Ok(CallbackStart::Return(0));
    }
    let Some(size) = registry.image_size(memory, parent_base) else {
        state.set_last_error(teb, ERROR_INVALID_PARAMETER);
        return Ok(CallbackStart::Return(0));
    };
    // The descriptor and thunk cells must live inside the parent image: a
    // resolution driven by out-of-image memory would patch memory the image
    // does not own, so the runtime refuses at the boundary instead of
    // failing gracefully.
    let inside = |at: u64, len: u64| {
        at >= parent_base
            && at
                .checked_add(len - 1)
                .is_some_and(|end| end < parent_base + u64::from(size))
    };
    if std::env::var_os("XENORA_PROBE").is_some() {
        eprintln!(
            "[probe] resolve parent={parent_base:#x} size={size:#x} desc={descriptor:#x} thunk={thunk:#x} flags={flags}"
        );
    }
    if !inside(descriptor, 32) || !inside(thunk, 8) {
        return Err(ExitReason::IllegalInstruction(0xfe));
    }
    let Some(image) = GuestImage::parse(memory, parent_base, size).ok() else {
        state.set_last_error(teb, ERROR_INVALID_PARAMETER);
        return Ok(CallbackStart::Return(0));
    };
    let Ok((import, dll_name_address)) = image.delayed_import(memory, descriptor, thunk) else {
        state.set_last_error(teb, ERROR_INVALID_PARAMETER);
        return Ok(CallbackStart::Return(0));
    };
    let task = ResolveTask {
        state: Arc::clone(state),
        registry: registry.clone(),
        import,
        descriptor_address: descriptor,
        dll_name_address,
        failure_dll_hook,
        failure_system_hook,
        module: None,
        info: 0,
        error: 0,
        pending: Pending::None,
    };
    task.start(memory, teb)
}

/// `kernel32.dll!ResolveDelayLoadsFromDll`, also exported as
/// `api-ms-win-core-delayload-l1-1-1.dll` and `kernelbase.dll`.
///
/// Resolves every delayed import the parent image lists for one DLL. The
/// documented statuses are success and `STATUS_DLL_NOT_FOUND`; a listed
/// import whose export is missing answers `STATUS_PROCEDURE_NOT_FOUND`, which
/// is Xenora's choice where the page is silent. The reserved `Flags`
/// argument must be zero.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_delay_loads_from_dll(
    state: &Arc<ServicesState>,
    registry: &ModuleServiceContext,
    memory: &mut GuestMemory,
    teb: u64,
    _scratch: u64,
    parent_base: u64,
    target_dll: u64,
    flags: u32,
) -> Result<CallbackStart, ExitReason> {
    if flags != 0 {
        return Ok(CallbackStart::Return(u64::from(STATUS_INVALID_PARAMETER)));
    }
    let Some(image) = registry
        .image_size(memory, parent_base)
        .and_then(|size| GuestImage::parse(memory, parent_base, size).ok())
    else {
        return Ok(CallbackStart::Return(u64::from(STATUS_INVALID_PARAMETER)));
    };
    let normalized = match read_guest_cstring(memory, target_dll) {
        Ok(name) => normalize_module_reference(&name),
        Err(_) => return Ok(CallbackStart::Return(u64::from(STATUS_INVALID_PARAMETER))),
    };
    if validate_file_name(&normalized).is_err() {
        return Ok(CallbackStart::Return(u64::from(STATUS_INVALID_PARAMETER)));
    }
    let thunks = match image.thunks_for(memory, &normalized) {
        Ok(thunks) => thunks,
        Err(_) => return Ok(CallbackStart::Return(u64::from(STATUS_INVALID_PARAMETER))),
    };
    if thunks.is_empty() {
        return Ok(CallbackStart::Return(u64::from(STATUS_DLL_NOT_FOUND)));
    }
    let task = BatchTask {
        state: Arc::clone(state),
        registry: registry.clone(),
        thunks,
        module: None,
        pending: None,
    };
    task.start(memory, teb)
}

/// `kernel32.dll!DelayLoadFailureHook`, which Microsoft also lists as an
/// export of `kernelbase.dll`, `api-ms-win-core-delayload-l1-1-0.dll` and
/// `api-ms-win-core-delayload-l1-1-1.dll`. OneCore's `mincoredload.dll` and
/// `minkernelbase.dll` are not registered, as for every other API here.
///
/// The documented default failure hook never returns. It raises
/// `VcppException(ERROR_SEVERITY_ERROR, ERROR_MOD_NOT_FOUND)` and passes a
/// `DelayLoadInfo` record through the exception's first information slot.
/// Xenora's dispatcher copies that record into the exception itself, so it
/// stays valid for the whole handler search and unwind and needs no guest
/// allocation.
///
/// The record can only carry what the hook received: the two names. The
/// descriptor, thunk, module base and resolved procedure are zero, and the
/// last error is `ERROR_MOD_NOT_FOUND`. `fImportByName` is true because the
/// documented parameter is the procedure name; a by-ordinal thunk passes its
/// ordinal through the same argument, which the hook cannot distinguish, and
/// the documented helper is the one that raises `ERROR_PROC_NOT_FOUND` for a
/// failed `GetProcAddress`.
pub(crate) fn delay_load_failure_hook(
    args: &Win64Args,
    cpu: &mut CpuState,
    memory: &mut GuestMemory,
) -> Result<(), ExitReason> {
    let info = delay_load_info(args.rcx, args.rdx);
    crate::exceptions::raise_record_with_payload(
        VCPP_EXCEPTION_MOD_NOT_FOUND,
        0,
        &info,
        cpu,
        memory,
    )
}

/// The 72-byte `DelayLoadInfo` Microsoft documents, filled with the two names
/// the hook received and the failure it reports. Field offsets follow the
/// public declaration: size, descriptor, thunk, DLL name, the by-name flag and
/// its procedure-name union, module base, current procedure and last error.
fn delay_load_info(dll_name: u64, proc_name: u64) -> [u8; DELAYLOAD_INFO_SIZE] {
    let mut info = [0u8; DELAYLOAD_INFO_SIZE];
    info[0..4].copy_from_slice(&(DELAYLOAD_INFO_SIZE as u32).to_le_bytes());
    info[24..32].copy_from_slice(&dll_name.to_le_bytes());
    info[32..36].copy_from_slice(&1u32.to_le_bytes());
    info[40..48].copy_from_slice(&proc_name.to_le_bytes());
    info[64..68].copy_from_slice(&ERROR_MOD_NOT_FOUND.to_le_bytes());
    info
}

/// Narrow ASCII name for the provisioned-hook consultation. Returns `None`
/// when the bytes are not a printable bounded string, so real failure-info
/// arguments never produce a spurious lookup key.
fn provisioned_name(memory: &GuestMemory, address: u64) -> Option<String> {
    let mut name = String::new();
    for index in 0..260u64 {
        let unit = memory.read_u8(address.checked_add(index)?).ok()?;
        if unit == 0 {
            return (!name.is_empty()).then_some(name);
        }
        if !(0x20..=0x7e).contains(&unit) {
            return None;
        }
        name.push(char::from(unit));
    }
    None
}

/// Register the documented failure-hook export. It is a context service, like
/// `kernel32.dll!RaiseException`, because it drives the exception dispatcher
/// and never returns a value through the ordinary Win64 return slot. A guest
/// hook provisioned through the provider surface answers first: the entry is
/// validated as executable memory and the service emulates the ordinary
/// return the delayed-import helper expects.
pub(crate) fn register(registry: &mut ImportRegistry, state: &Arc<ServicesState>) {
    let st = Arc::clone(state);
    registry.register_context_service_with(
        "kernel32.dll",
        "DelayLoadFailureHook",
        ServiceStatus::Partial,
        move |args, cpu, memory| {
            let provisioned = provisioned_name(memory, args.rcx).and_then(|dll| {
                let proc = if args.rdx <= u64::from(u16::MAX) {
                    format!("#{}", args.rdx)
                } else {
                    provisioned_name(memory, args.rdx)?
                };
                st.phoenix_delay_hook(&dll, &proc)
            });
            if let Some(entry) = provisioned {
                memory
                    .fetch_instruction_byte(entry)
                    .map_err(ExitReason::MemoryFault)?;
                let rsp = cpu.get(crate::cpu::Register::Rsp);
                let ret = memory.read_u64(rsp).map_err(ExitReason::MemoryFault)?;
                cpu.set(crate::cpu::Register::Rsp, rsp.wrapping_add(8));
                cpu.rip = ret;
                cpu.set(crate::cpu::Register::Rax, entry);
                return Ok(());
            }
            delay_load_failure_hook(args, cpu, memory)
        },
    );
    for module in [
        "kernelbase.dll",
        "api-ms-win-core-delayload-l1-1-0.dll",
        "api-ms-win-core-delayload-l1-1-1.dll",
    ] {
        registry.alias(module, "kernel32.dll", "DelayLoadFailureHook");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export_table::ExportTarget;
    use crate::imports::{
        IMPORT_TRAMPOLINE_BASE_VA, IMPORT_TRAMPOLINE_STRIDE, ImportRegistry, Win64Args,
    };
    use crate::memory::{MainImage, MemoryPermissions};
    use crate::module_graph::{ModuleGraph, PackageModule};
    use crate::module_store::ProvisionedModuleStore;
    use crate::pe::ParsedPe;
    use crate::services::{MockClock, register_standard_services};

    /// The static delay fixture: one ordinary import, two delay descriptors,
    /// a named import and an ordinal import.
    const FIXTURE: &[u8] = include_bytes!("../../../../fixtures/pe/delay-imports.exe");
    /// A real compiler-linked provider DLL whose `DllMain` answers TRUE and
    /// which exports `DelayNamed` by name and `DelayOrdinal` as ordinal 7.
    const PROVIDER: &[u8] =
        include_bytes!("../../../../fixtures/pe/delay-runtime/xenora_delay.dll");
    const BASE: u64 = 0x1_4000_0000;
    const STACK: u64 = 0x8_0000;
    const STACK_TOP: u64 = STACK + 0x800;
    const TEB: u64 = 0x1000;
    const DESCRIPTOR: u64 = BASE + 0x2200;
    const IAT_A: u64 = BASE + 0x3000;
    const IAT_B: u64 = BASE + 0x3020;
    const DLL_A: u64 = BASE + 0x2130;
    const NAME_A: u64 = BASE + 0x2172;
    const DLL_B: u64 = BASE + 0x2150;
    const NAME_B: u64 = BASE + 0x2192;
    /// Where the fixture's first delayed slot starts out pointing.
    const STUB_A: u64 = BASE + 0x1010;
    const HOOK: u64 = 0xAAAA;
    const SYSTEM: u64 = 0xBBBB;

    struct Setup {
        memory: GuestMemory,
        registry: ImportRegistry,
        state: Arc<ServicesState>,
    }

    fn setup() -> Setup {
        setup_with_image(FIXTURE.to_vec())
    }

    /// Map the fixture with its declared optional-header size replaced. The
    /// section layout still comes from the pristine fixture, so the mutation
    /// changes only what the resolver reads back from guest memory.
    fn setup_with_optional_size(optional_size: u16) -> Setup {
        let mut image = FIXTURE.to_vec();
        image[0x94..0x96].copy_from_slice(&optional_size.to_le_bytes());
        setup_with_image(image)
    }

    fn setup_with_image(image: Vec<u8>) -> Setup {
        let pe = ParsedPe::parse(FIXTURE).expect("the delay fixture parses");
        let mut memory = GuestMemory::default();
        memory
            .map_region_with_data(
                BASE,
                pe.size_of_headers as usize,
                MemoryPermissions::READ_ONLY,
                &image[..pe.size_of_headers as usize],
            )
            .expect("mapped headers");
        for section in &pe.sections {
            let start = section.raw_data_ptr as usize;
            let end = start + section.raw_data_size as usize;
            let length = section.virtual_size.max(section.raw_data_size) as usize;
            memory
                .map_region_with_data(
                    BASE + u64::from(section.virtual_address),
                    length,
                    MemoryPermissions::READ_WRITE,
                    &image[start..end],
                )
                .expect("mapped section");
        }
        memory
            .map_region_with_data(STACK, 0x1000, MemoryPermissions::READ_WRITE, &[])
            .expect("mapped stack");
        // A fresh load runs the new image's initializer on the calling
        // thread's stack, which it reads from the TEB.
        memory
            .map_region_with_data(TEB, 0x1000, MemoryPermissions::READ_WRITE, &[])
            .expect("mapped TEB");
        memory
            .write_u64(TEB + 0x58, TEB + 0x800)
            .expect("TEB stack pointer");
        memory.main_image = Some(MainImage {
            base: BASE,
            size: pe.size_of_image,
            entry_point: BASE + u64::from(pe.entry_point_rva),
        });
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(17))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        Setup {
            memory,
            registry,
            state,
        }
    }

    fn write_str(memory: &mut GuestMemory, address: u64, value: &str) {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        memory.write_bytes(address, &bytes).expect("guest string");
    }

    fn read_u32_at(memory: &GuestMemory, address: u64) -> u32 {
        let mut bytes = [0u8; 4];
        memory.read_bytes(address, &mut bytes).expect("guest dword");
        u32::from_le_bytes(bytes)
    }

    fn read_u64_at(memory: &GuestMemory, address: u64) -> u64 {
        memory.read_u64(address).expect("guest qword")
    }

    /// Call `ResolveDelayLoadedAPI` for one delayed slot, with arguments 5
    /// and 6 read from the documented x64 stack slots, as the generated
    /// adapter does.
    fn call_resolve_at(
        setup: &mut Setup,
        thunk: u64,
        dll_hook: u64,
        system_hook: u64,
    ) -> CallbackStart {
        setup
            .memory
            .write_u64(STACK_TOP + 40, thunk)
            .expect("argument 5");
        setup
            .memory
            .write_u64(STACK_TOP + 48, 0)
            .expect("argument 6");
        let args = Win64Args {
            rcx: BASE,
            rdx: DESCRIPTOR,
            r8: dll_hook,
            r9: system_hook,
            rsp: STACK_TOP,
        };
        let thunk = args.get(4, &setup.memory).expect("the thunk on the stack");
        let flags = args.get(5, &setup.memory).expect("the flags on the stack") as u32;
        let context = ModuleServiceContext::new(&setup.registry);
        resolve_delay_loaded_api(
            &setup.state,
            &context,
            &mut setup.memory,
            TEB,
            0,
            args.rcx,
            args.rdx,
            args.r8,
            args.r9,
            thunk,
            flags,
        )
        .expect("a resolver invocation")
    }

    fn call_resolve(setup: &mut Setup, dll_hook: u64, system_hook: u64) -> CallbackStart {
        call_resolve_at(setup, IAT_A, dll_hook, system_hook)
    }

    /// The registry's documented trampoline layout, from `imports.rs`, not the
    /// resolver's own output.
    fn trampoline_for(setup: &Setup, module: &str, symbol: &str) -> u64 {
        let index = setup
            .registry
            .service_index(module, symbol)
            .expect("a registered host service");
        IMPORT_TRAMPOLINE_BASE_VA + index as u64 * IMPORT_TRAMPOLINE_STRIDE
    }

    fn trampoline(setup: &Setup, symbol: &str) -> u64 {
        trampoline_for(setup, "kernel32.dll", symbol)
    }

    /// Drive the detach calls a refused attach schedules before it answers.
    /// Detach results are ignored, so every one answers success.
    fn finish_unwind(
        task: &mut dyn CallbackTask,
        mut step: CallbackStep,
        setup: &mut Setup,
    ) -> CallbackStep {
        for _ in 0..8 {
            match step {
                CallbackStep::Call { .. } => {
                    step = task
                        .resume(1, TEB, &mut setup.memory)
                        .expect("detach answer");
                }
                CallbackStep::Return(_) => return step,
            }
        }
        panic!("the refused attach did not finish its detach sequence")
    }

    /// The provider's export RVA, read independently from the module graph's
    /// export table rather than from the resolver's result.
    fn provider_export_rva(symbol: &str) -> u32 {
        let package = [PackageModule {
            file_name: "xenora_delay.dll",
            bytes: PROVIDER,
        }];
        let graph = ModuleGraph::build(&package).expect("the provider graph");
        graph.modules()[0]
            .exports
            .as_ref()
            .expect("the provider exports")
            .entries
            .iter()
            .find(|export| export.names.iter().any(|name| name == symbol))
            .and_then(|export| match &export.target {
                ExportTarget::ExportRva(rva) => Some(*rva),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{symbol} is an RVA export"))
    }

    /// The provider DLL with its entry point replaced by `xor eax, eax; ret`,
    /// so its genuine `DllMain` answers FALSE without breaking the image.
    fn refusing_provider() -> Vec<u8> {
        let pe = ParsedPe::parse(PROVIDER).expect("the provider parses");
        let entry = pe.entry_point_rva;
        let section = pe
            .sections
            .iter()
            .find(|section| {
                let length = section.virtual_size.max(section.raw_data_size);
                entry >= section.virtual_address && entry - section.virtual_address < length
            })
            .expect("the entry point section");
        let at = section.raw_data_ptr as usize + (entry - section.virtual_address) as usize;
        let mut image = PROVIDER.to_vec();
        image[at..at + 3].copy_from_slice(&[0x31, 0xc0, 0xc3]);
        image
    }

    #[test]
    fn a_named_host_service_patches_the_delayed_slot() {
        let mut setup = setup();
        write_str(&mut setup.memory, DLL_A, "kernel32.dll");
        write_str(&mut setup.memory, NAME_A, "GetCurrentProcessId");
        let expected = trampoline(&setup, "GetCurrentProcessId");
        let start = call_resolve(&mut setup, 0, 0);
        let CallbackStart::Return(address) = start else {
            panic!("a host service resolves without a guest callback")
        };
        assert_eq!(address, expected);
        assert_eq!(read_u64_at(&setup.memory, IAT_A), expected);
        assert_eq!(setup.state.last_error(TEB), 0);
    }

    #[test]
    fn a_host_service_dll_outside_kernel32_patches_the_slot() {
        let mut setup = setup();
        // A registered service DLL with no image handle in the catalog: a
        // static import of the same symbol binds a dynamic trampoline, so a
        // delayed import must reach the same address without loading a guest
        // image under that identity.
        write_str(&mut setup.memory, DLL_A, "xaudio2_9.dll");
        write_str(&mut setup.memory, NAME_A, "XAudio2Create");
        let expected = trampoline_for(&setup, "xaudio2_9.dll", "XAudio2Create");
        let start = call_resolve(&mut setup, 0, 0);
        let CallbackStart::Return(address) = start else {
            panic!("a host service DLL without an image handle resolves directly")
        };
        assert_eq!(address, expected);
        assert_eq!(read_u64_at(&setup.memory, IAT_A), expected);
        let context = ModuleServiceContext::new(&setup.registry);
        assert_eq!(
            context.loaded_handle(&setup.memory, "xaudio2_9.dll"),
            None,
            "the host service DLL is not a guest image"
        );
    }

    #[test]
    fn an_api_set_alias_of_a_host_service_patches_the_slot() {
        let mut setup = setup();
        write_str(&mut setup.memory, DLL_A, "api-ms-win-core-synch-l1-2-0.dll");
        write_str(&mut setup.memory, NAME_A, "Sleep");
        let expected = trampoline_for(&setup, "api-ms-win-core-synch-l1-2-0.dll", "Sleep");
        let start = call_resolve(&mut setup, 0, 0);
        let CallbackStart::Return(address) = start else {
            panic!("an API-set alias resolves without a guest callback")
        };
        assert_eq!(address, expected);
        assert_eq!(read_u64_at(&setup.memory, IAT_A), expected);
    }

    #[test]
    fn the_batch_entry_binds_every_thunk_of_one_dll() {
        let mut setup = setup();
        write_str(&mut setup.memory, DLL_B, "kernel32.dll");
        write_str(&mut setup.memory, NAME_B, "GetCurrentThreadId");
        let expected = trampoline(&setup, "GetCurrentThreadId");
        let context = ModuleServiceContext::new(&setup.registry);
        let start = resolve_delay_loads_from_dll(
            &setup.state,
            &context,
            &mut setup.memory,
            TEB,
            0,
            BASE,
            DLL_B,
            0,
        )
        .expect("a batch invocation");
        let CallbackStart::Return(status) = start else {
            panic!("binding host services needs no guest callback")
        };
        assert_eq!(status, u64::from(STATUS_SUCCESS));
        assert_eq!(read_u64_at(&setup.memory, IAT_B), expected);
        assert_eq!(read_u64_at(&setup.memory, IAT_A), STUB_A);

        let start = resolve_delay_loads_from_dll(
            &setup.state,
            &context,
            &mut setup.memory,
            TEB,
            0,
            BASE,
            DLL_A,
            0,
        )
        .expect("a batch invocation");
        let CallbackStart::Return(status) = start else {
            panic!("an unlisted DLL answers directly")
        };
        assert_eq!(status, u64::from(STATUS_DLL_NOT_FOUND));
    }

    #[test]
    fn the_batch_entry_binds_a_host_service_outside_kernel32() {
        let mut setup = setup();
        write_str(&mut setup.memory, DLL_B, "xaudio2_9.dll");
        write_str(&mut setup.memory, NAME_B, "XAudio2Create");
        let expected = trampoline_for(&setup, "xaudio2_9.dll", "XAudio2Create");
        let before_a = read_u64_at(&setup.memory, IAT_A);
        let context = ModuleServiceContext::new(&setup.registry);
        let start = resolve_delay_loads_from_dll(
            &setup.state,
            &context,
            &mut setup.memory,
            TEB,
            0,
            BASE,
            DLL_B,
            0,
        )
        .expect("a batch invocation");
        let CallbackStart::Return(status) = start else {
            panic!("binding a host service needs no guest callback")
        };
        assert_eq!(status, u64::from(STATUS_SUCCESS));
        assert_eq!(read_u64_at(&setup.memory, IAT_B), expected);
        assert_eq!(read_u64_at(&setup.memory, IAT_A), before_a);
    }

    #[test]
    fn a_batch_with_a_missing_export_leaves_every_slot_unchanged() {
        let mut setup = setup();
        write_str(&mut setup.memory, DLL_B, "kernel32.dll");
        write_str(&mut setup.memory, NAME_B, "NoSuchHostProcedure");
        let before = read_u64_at(&setup.memory, IAT_B);
        let context = ModuleServiceContext::new(&setup.registry);
        let start = resolve_delay_loads_from_dll(
            &setup.state,
            &context,
            &mut setup.memory,
            TEB,
            0,
            BASE,
            DLL_B,
            0,
        )
        .expect("a batch invocation");
        let CallbackStart::Return(status) = start else {
            panic!("a missing export answers the batch directly")
        };
        assert_eq!(status, u64::from(STATUS_PROCEDURE_NOT_FOUND));
        assert_eq!(read_u64_at(&setup.memory, IAT_B), before);
    }

    #[test]
    fn a_dll_failure_hook_can_supply_the_module() {
        let mut setup = setup();
        let start = call_resolve(&mut setup, HOOK, SYSTEM);
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = start
        else {
            panic!("a load failure reaches the DLL failure hook")
        };
        assert_eq!(entry, HOOK);
        assert_eq!(args[0], DLI_FAIL_LOAD_LIB);
        let info = args[1];
        assert_ne!(info, 0, "the hook receives a DELAYLOAD_INFO record");
        assert_eq!(read_u32_at(&setup.memory, info), DELAYLOAD_INFO_SIZE as u32);
        assert_eq!(read_u64_at(&setup.memory, info + 8), DESCRIPTOR);
        assert_eq!(read_u64_at(&setup.memory, info + 16), IAT_A);
        assert_eq!(read_u64_at(&setup.memory, info + 24), DLL_A);
        assert_eq!(read_u32_at(&setup.memory, info + 32), 1);
        assert_eq!(read_u64_at(&setup.memory, info + 40), NAME_A);
        assert_eq!(read_u64_at(&setup.memory, info + 48), 0);
        // ERROR_MOD_NOT_FOUND from the missing provisioned module.
        assert_eq!(read_u32_at(&setup.memory, info + 64), 126);
        assert_eq!(setup.state.last_error(TEB), 126);

        let CallbackStep::Call {
            entry: system_entry,
            args: system_args,
        } = task.resume(0, TEB, &mut setup.memory).expect("hook answer")
        else {
            panic!("a declined load falls through to the system routine")
        };
        assert_eq!(system_entry, SYSTEM);
        assert_eq!(system_args[0], DLL_A);
        assert_eq!(system_args[1], NAME_A);

        let CallbackStep::Return(address) = task
            .resume(BASE + 0x999, TEB, &mut setup.memory)
            .expect("system answer")
        else {
            panic!("the system routine's answer binds the slot")
        };
        assert_eq!(address, BASE + 0x999);
        assert_eq!(read_u64_at(&setup.memory, IAT_A), BASE + 0x999);
    }

    #[test]
    fn a_hook_module_without_the_export_asks_again_for_the_procedure() {
        let mut setup = setup();
        let start = call_resolve(&mut setup, HOOK, 0);
        let CallbackStart::Call { mut task, .. } = start else {
            panic!("a load failure reaches the DLL failure hook")
        };
        let context = ModuleServiceContext::new(&setup.registry);
        let kernel32 = context
            .loaded_handle(&setup.memory, "kernel32.dll")
            .expect("kernel32 is resident");
        let CallbackStep::Call {
            entry,
            args: get_proc,
        } = task
            .resume(kernel32, TEB, &mut setup.memory)
            .expect("hook answer")
        else {
            panic!("a missing procedure reaches the hook a second time")
        };
        assert_eq!(entry, HOOK);
        assert_eq!(get_proc[0], DLI_FAIL_GET_PROC);
        assert_eq!(
            read_u32_at(&setup.memory, get_proc[1] + 64),
            ERROR_PROC_NOT_FOUND
        );
        assert_eq!(read_u64_at(&setup.memory, get_proc[1] + 48), kernel32);
        let CallbackStep::Return(value) = task
            .resume(0, TEB, &mut setup.memory)
            .expect("declined procedure")
        else {
            panic!("no failure stub is installed")
        };
        assert_eq!(value, 0);
        assert_eq!(read_u64_at(&setup.memory, IAT_A), STUB_A);
    }

    #[test]
    fn an_ordinal_import_reports_its_ordinal_to_the_failure_hook() {
        let mut setup = setup();
        write_str(&mut setup.memory, DLL_A, "kernel32.dll");
        // The fixture's second delayed entry imports ordinal 7, which kernel32
        // does not export.
        let start = call_resolve_at(&mut setup, IAT_A + 8, HOOK, SYSTEM);
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = start
        else {
            panic!("a missing ordinal reaches the DLL failure hook")
        };
        assert_eq!(entry, HOOK);
        assert_eq!(args[0], DLI_FAIL_GET_PROC);
        let info = args[1];
        assert_eq!(read_u32_at(&setup.memory, info + 32), 0);
        assert_eq!(read_u64_at(&setup.memory, info + 40), 7);
        assert_eq!(read_u32_at(&setup.memory, info + 64), ERROR_PROC_NOT_FOUND);

        let CallbackStep::Call {
            entry: system_entry,
            args: system_args,
        } = task.resume(0, TEB, &mut setup.memory).expect("hook answer")
        else {
            panic!("a declined ordinal falls through to the system routine")
        };
        assert_eq!(system_entry, SYSTEM);
        assert_eq!(system_args[0], DLL_A);
        assert_eq!(
            system_args[1], 0,
            "an ordinal import has no procedure-name string"
        );
        let CallbackStep::Return(value) = task
            .resume(0, TEB, &mut setup.memory)
            .expect("system answer")
        else {
            panic!("no failure stub is installed")
        };
        assert_eq!(value, 0);
        assert_eq!(read_u64_at(&setup.memory, IAT_A + 8), BASE + 0x1018);
    }

    #[test]
    fn the_batch_entry_binds_every_thunk_of_one_descriptor() {
        let mut setup = setup();
        write_str(&mut setup.memory, DLL_A, "kernel32.dll");
        write_str(&mut setup.memory, NAME_A, "GetCurrentProcessId");
        // Point the fixture's ordinal entry at a named import for the same
        // DLL, in free .rdata after the descriptor terminator.
        const LINK_NAME: u64 = BASE + 0x2260;
        write_str(&mut setup.memory, LINK_NAME + 2, "GetCurrentThreadId");
        setup
            .memory
            .write_u64(BASE + 0x2108, LINK_NAME - BASE)
            .expect("name-table entry");
        let first = trampoline(&setup, "GetCurrentProcessId");
        let second = trampoline(&setup, "GetCurrentThreadId");
        let context = ModuleServiceContext::new(&setup.registry);
        let start = resolve_delay_loads_from_dll(
            &setup.state,
            &context,
            &mut setup.memory,
            TEB,
            0,
            BASE,
            DLL_A,
            0,
        )
        .expect("a batch invocation");
        let CallbackStart::Return(status) = start else {
            panic!("binding host services needs no guest callback")
        };
        assert_eq!(status, u64::from(STATUS_SUCCESS));
        assert_eq!(read_u64_at(&setup.memory, IAT_A), first);
        assert_eq!(read_u64_at(&setup.memory, IAT_A + 8), second);
        assert_eq!(read_u64_at(&setup.memory, IAT_A + 16), 0);
    }

    #[test]
    fn a_fresh_guest_module_is_initialized_before_its_export_is_bound() {
        let mut setup = setup();
        write_str(&mut setup.memory, DLL_A, "xenora_delay.dll");
        write_str(&mut setup.memory, NAME_A, "DelayNamed");
        let provider = ParsedPe::parse(PROVIDER).expect("the provider parses");
        let named_rva = provider_export_rva("DelayNamed");
        let mut store = ProvisionedModuleStore::new();
        store
            .insert("xenora_delay.dll", PROVIDER.to_vec(), &setup.registry)
            .expect("provisioned provider");
        setup.state.set_provisioned_modules(store);

        let start = call_resolve(&mut setup, 0, 0);
        let CallbackStart::Call {
            mut task,
            entry,
            args,
        } = start
        else {
            panic!("a fresh load runs the new image's DllMain before binding")
        };
        let handle = args[0];
        assert_eq!(args[1], 1, "DLL_PROCESS_ATTACH");
        assert_eq!(args[2], 0, "reserved argument");
        assert_eq!(
            entry,
            handle + u64::from(provider.entry_point_rva),
            "the first initializer is the provider's DllMain"
        );

        // The guest would execute DllMain here; its TRUE answer completes the
        // load. The provider's entry writes its attach marker at run time and
        // is exercised end to end by the CLI delay-runtime fixture.
        let step = task
            .resume(1, TEB, &mut setup.memory)
            .expect("DllMain answer");
        let CallbackStep::Return(address) = step else {
            panic!("a successful DllMain completes the load")
        };
        assert_eq!(read_u64_at(&setup.memory, IAT_A), address);
        assert_eq!(address, handle + u64::from(named_rva));
        let context = ModuleServiceContext::new(&setup.registry);
        assert_eq!(
            context.loaded_handle(&setup.memory, "xenora_delay.dll"),
            Some(handle)
        );
        assert_eq!(setup.state.last_error(TEB), 0);
    }

    #[test]
    fn a_refusing_initializer_is_a_load_failure() {
        let mut setup = setup();
        write_str(&mut setup.memory, DLL_A, "xenora_delay.dll");
        write_str(&mut setup.memory, NAME_A, "DelayNamed");
        let mut store = ProvisionedModuleStore::new();
        store
            .insert("xenora_delay.dll", refusing_provider(), &setup.registry)
            .expect("provisioned refusing module");
        setup.state.set_provisioned_modules(store);

        let start = call_resolve(&mut setup, 0, 0);
        let CallbackStart::Call { mut task, .. } = start else {
            panic!("a fresh load runs the new image's DllMain before binding")
        };
        let step = task
            .resume(0, TEB, &mut setup.memory)
            .expect("DllMain answer");
        let CallbackStep::Return(value) = finish_unwind(task.as_mut(), step, &mut setup) else {
            panic!("a refusing initializer answers without a hook")
        };
        assert_eq!(value, 0);
        assert_eq!(setup.state.last_error(TEB), ERROR_DLL_INIT_FAILED);
        assert_eq!(read_u64_at(&setup.memory, IAT_A), STUB_A);
    }

    #[test]
    fn a_batch_refusing_initializer_answers_dll_init_failed() {
        let mut setup = setup();
        write_str(&mut setup.memory, DLL_B, "xenora_delay.dll");
        write_str(&mut setup.memory, NAME_B, "DelayNamed");
        let mut store = ProvisionedModuleStore::new();
        store
            .insert("xenora_delay.dll", refusing_provider(), &setup.registry)
            .expect("provisioned refusing module");
        setup.state.set_provisioned_modules(store);
        let before = read_u64_at(&setup.memory, IAT_B);

        let context = ModuleServiceContext::new(&setup.registry);
        let start = resolve_delay_loads_from_dll(
            &setup.state,
            &context,
            &mut setup.memory,
            TEB,
            0,
            BASE,
            DLL_B,
            0,
        )
        .expect("a batch invocation");
        let CallbackStart::Call { mut task, .. } = start else {
            panic!("a fresh load runs the new image's DllMain before binding")
        };
        let step = task
            .resume(0, TEB, &mut setup.memory)
            .expect("DllMain answer");
        let CallbackStep::Return(status) = finish_unwind(task.as_mut(), step, &mut setup) else {
            panic!("a refusing initializer answers the batch directly")
        };
        assert_eq!(status, u64::from(STATUS_DLL_INIT_FAILED));
        assert_eq!(read_u64_at(&setup.memory, IAT_B), before);
    }

    #[test]
    fn invalid_parameters_leave_the_slot_unwritten() {
        let mut setup = setup();
        let context = ModuleServiceContext::new(&setup.registry);
        let start = resolve_delay_loaded_api(
            &setup.state,
            &context,
            &mut setup.memory,
            TEB,
            0,
            BASE,
            DESCRIPTOR,
            0,
            0,
            IAT_A,
            1,
        )
        .expect("a resolver invocation");
        assert!(matches!(start, CallbackStart::Return(0)));
        assert_eq!(setup.state.last_error(TEB), ERROR_INVALID_PARAMETER);
        assert_eq!(read_u64_at(&setup.memory, IAT_A), STUB_A);

        let start = resolve_delay_loaded_api(
            &setup.state,
            &context,
            &mut setup.memory,
            TEB,
            0,
            0x1234,
            DESCRIPTOR,
            0,
            0,
            IAT_A,
            0,
        )
        .expect("a resolver invocation");
        assert!(matches!(start, CallbackStart::Return(0)));
        assert_eq!(setup.state.last_error(TEB), ERROR_INVALID_PARAMETER);

        let start = resolve_delay_loaded_api(
            &setup.state,
            &context,
            &mut setup.memory,
            TEB,
            0,
            BASE,
            DESCRIPTOR,
            0,
            0,
            IAT_A - 8,
            0,
        )
        .expect("a resolver invocation");
        assert!(matches!(start, CallbackStart::Return(0)));
        assert_eq!(setup.state.last_error(TEB), ERROR_INVALID_PARAMETER);

        let start = resolve_delay_loads_from_dll(
            &setup.state,
            &context,
            &mut setup.memory,
            TEB,
            0,
            BASE,
            DLL_A,
            1,
        )
        .expect("a batch invocation");
        let CallbackStart::Return(status) = start else {
            panic!("a reserved flag answers directly")
        };
        assert_eq!(status, u64::from(STATUS_INVALID_PARAMETER));
    }

    #[test]
    fn a_batch_fresh_guest_module_is_initialized_before_binding() {
        let mut setup = setup();
        write_str(&mut setup.memory, DLL_B, "xenora_delay.dll");
        write_str(&mut setup.memory, NAME_B, "DelayNamed");
        let named_rva = provider_export_rva("DelayNamed");
        let mut store = ProvisionedModuleStore::new();
        store
            .insert("xenora_delay.dll", PROVIDER.to_vec(), &setup.registry)
            .expect("provisioned provider");
        setup.state.set_provisioned_modules(store);
        let before_a = read_u64_at(&setup.memory, IAT_A);

        let context = ModuleServiceContext::new(&setup.registry);
        let start = resolve_delay_loads_from_dll(
            &setup.state,
            &context,
            &mut setup.memory,
            TEB,
            0,
            BASE,
            DLL_B,
            0,
        )
        .expect("a batch invocation");
        let CallbackStart::Call { mut task, args, .. } = start else {
            panic!("a fresh batch load runs the new image's DllMain before binding")
        };
        let handle = args[0];
        assert_eq!(args[1], 1, "DLL_PROCESS_ATTACH");
        let step = task
            .resume(1, TEB, &mut setup.memory)
            .expect("DllMain answer");
        let CallbackStep::Return(status) = step else {
            panic!("a successful DllMain completes the batch")
        };
        assert_eq!(status, u64::from(STATUS_SUCCESS));
        assert_eq!(
            read_u64_at(&setup.memory, IAT_B),
            handle + u64::from(named_rva)
        );
        assert_eq!(read_u64_at(&setup.memory, IAT_A), before_a);
    }

    #[test]
    fn the_generated_adapter_reads_thunk_and_flags_from_the_win64_stack() {
        let mut setup = setup();
        write_str(&mut setup.memory, DLL_A, "kernel32.dll");
        write_str(&mut setup.memory, NAME_A, "GetCurrentProcessId");
        let expected = trampoline(&setup, "GetCurrentProcessId");
        setup.memory.write_u64(STACK_TOP + 40, IAT_A).unwrap();
        setup.memory.write_u64(STACK_TOP + 48, 0).unwrap();
        let args = Win64Args {
            rcx: BASE,
            rdx: DESCRIPTOR,
            r8: 0,
            r9: 0,
            rsp: STACK_TOP,
        };
        let start = setup
            .registry
            .start_callback_task(
                "kernel32.dll",
                &ImportName::Name("ResolveDelayLoadedAPI".to_owned()),
                &args,
                TEB,
                &mut setup.memory,
                0,
            )
            .expect("the generated adapter");
        let CallbackStart::Return(address) = start else {
            panic!("the generated adapter resolves without a guest callback")
        };
        assert_eq!(address, expected);
        assert_eq!(read_u64_at(&setup.memory, IAT_A), expected);

        // The adapter also reads the reserved sixth argument from the stack.
        setup.memory.write_u64(STACK_TOP + 48, 1).unwrap();
        let start = setup
            .registry
            .start_callback_task(
                "kernel32.dll",
                &ImportName::Name("ResolveDelayLoadedAPI".to_owned()),
                &args,
                TEB,
                &mut setup.memory,
                0,
            )
            .expect("the generated adapter");
        assert!(matches!(start, CallbackStart::Return(0)));
        assert_eq!(setup.state.last_error(TEB), ERROR_INVALID_PARAMETER);
    }

    #[test]
    fn a_short_optional_header_is_invalid_parameter_not_a_host_panic() {
        // A guest can make its header page writable and claim a 112-byte
        // optional header. The delay-directory entry lies at offset 216, so
        // the parser must refuse the image instead of slicing past the end of
        // the header it read.
        let mut setup = setup_with_optional_size(112);
        let start = call_resolve(&mut setup, 0, 0);
        assert!(matches!(start, CallbackStart::Return(0)));
        assert_eq!(setup.state.last_error(TEB), ERROR_INVALID_PARAMETER);
        assert_eq!(read_u64_at(&setup.memory, IAT_A), STUB_A);
    }

    #[test]
    fn descriptor_and_delayload_info_sizes_match_the_documented_layout() {
        assert_eq!(DESCRIPTOR_LEN, 32);
        assert_eq!(DELAYLOAD_INFO_SIZE, 72);
    }

    #[test]
    fn the_failure_hook_raises_vcpp_exception_mod_not_found() {
        // The documented hook never returns. With no handler installed, the
        // dispatcher's default action ends the guest with the exception code,
        // which is the observable contract a caller depends on.
        let mut memory = GuestMemory::default();
        let stack = 0x0000_0000_0002_0000;
        memory
            .map_region(stack, 0x8000, MemoryPermissions::READ_WRITE)
            .expect("mapped stack");
        // A zero return address is the end of the synthetic stack, so the
        // search has no frame to enter and reaches the default action.
        let rsp = stack + 0x4000;
        memory.write_u64(rsp, 0).expect("return address");
        let args = Win64Args {
            rcx: stack + 0x100,
            rdx: stack + 0x200,
            r8: 0,
            r9: 0,
            rsp,
        };
        let mut cpu = CpuState::new(0, rsp);
        assert_eq!(
            delay_load_failure_hook(&args, &mut cpu, &mut memory).unwrap_err(),
            ExitReason::ProcessExit(VCPP_EXCEPTION_MOD_NOT_FOUND)
        );
        assert_eq!(VCPP_EXCEPTION_MOD_NOT_FOUND, 0xC06D_007E);
    }

    #[test]
    fn the_delay_load_info_record_matches_the_documented_layout() {
        let dll = 0x0000_0000_1234_5000;
        let proc_name = 0x0000_0000_1234_6000;
        let info = delay_load_info(dll, proc_name);
        let word = |range: std::ops::Range<usize>| {
            let mut bytes = [0u8; 8];
            bytes[..range.len()].copy_from_slice(&info[range]);
            u64::from_le_bytes(bytes)
        };
        assert_eq!(word(0..4), u64::from(DELAYLOAD_INFO_SIZE as u32));
        assert_eq!(word(8..16), 0, "pidd: the hook is not given one");
        assert_eq!(word(16..24), 0, "ppfn: the hook is not given one");
        assert_eq!(word(24..32), dll);
        assert_eq!(word(32..36), 1, "fImportByName");
        assert_eq!(word(40..48), proc_name);
        assert_eq!(word(48..56), 0, "hmodCur: the hook is not given one");
        assert_eq!(word(56..64), 0, "pfnCur: no procedure was resolved");
        assert_eq!(word(64..68), u64::from(ERROR_MOD_NOT_FOUND));
    }

    #[test]
    fn the_failure_hook_resolves_in_every_documented_module() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, state);
        for module in [
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-delayload-l1-1-0.dll",
            "api-ms-win-core-delayload-l1-1-1.dll",
        ] {
            let descriptor = registry
                .resolve(module, &ImportName::Name("DelayLoadFailureHook".to_owned()))
                .unwrap_or_else(|| panic!("{module} exports DelayLoadFailureHook"));
            assert_eq!(descriptor.module, "kernel32.dll");
            assert_eq!(descriptor.status, ServiceStatus::Partial);
        }
    }
}
