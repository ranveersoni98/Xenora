// SPDX-License-Identifier: GPL-3.0-or-later
//! Synthetic `cabinet.dll` compression handles and bounded Cabinet reader.
//!
//! The Compression API handles are process-local opaque values. Buffer mode
//! uses the public container header produced and consumed by `xenora-compress`;
//! raw block mode passes one bounded block to the codec. Custom allocation
//! routines are refused because Xenora does not call guest memory allocators
//! re-entrantly from these synchronous services.
//!
//! The functions here that start with `fdi_` are the older, bounded FDI reader
//! of the synthetic drive. `FDICreate` with all seven file routines null
//! selects it: `FDIIsCabinet` then accepts a synthetic kernel file handle, and
//! `FDICopy` reads a cabinet stored in the synthetic VFS and extracts its files
//! next to it without calling the notify routine. An FDI context created with
//! real guest routines is served by `cabinet_guest.rs`, which also holds FCI.

use crate::cpu::ExitReason;
use crate::memory::{GuestMemory, MemoryError};
use crate::runtime::ServiceContext;
use crate::services::{GuestObject, ServicesState};
use std::collections::BTreeMap;
use xenora_compress::{Algorithm, CompressError};

pub(crate) const ERROR_INVALID_HANDLE: u32 = 6;
pub(crate) const ERROR_NOT_SUPPORTED: u32 = 50;
pub(crate) const ERROR_INVALID_PARAMETER: u32 = 87;
pub(crate) const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
pub(crate) const ERROR_UNSUPPORTED_TYPE: u32 = 522;
pub(crate) const ERROR_BAD_COMPRESSION_BUFFER: u32 = 997;
const RAW: u32 = 0x2000_0000;
const CLASS_BLOCK_SIZE: u32 = 1;
const CLASS_LEVEL: u32 = 2;

#[derive(Clone, Copy)]
struct CodecHandle {
    algorithm: Algorithm,
    raw: bool,
    decompressor: bool,
    block_size: u32,
    level: u32,
}

impl CodecHandle {
    fn new(algorithm: Algorithm, raw: bool, decompressor: bool) -> Self {
        Self {
            algorithm,
            raw,
            decompressor,
            block_size: 1024 * 1024,
            level: 0,
        }
    }
}

#[derive(Default)]
pub(crate) struct CabinetState {
    next: u64,
    codecs: BTreeMap<u64, CodecHandle>,
    fdi: BTreeMap<u64, bool>,
    /// FDI and FCI contexts whose callers supplied real guest routines.
    pub(super) guest: super::cabinet_guest::GuestCabinets,
}

type Outcome<T> = Result<T, ExitReason>;

fn fail<T>(state: &ServicesState, teb: u64, error: u32, value: T) -> Outcome<T> {
    state.fail(teb, error, value)
}

fn fault() -> ExitReason {
    ExitReason::MemoryFault(MemoryError::Overflow)
}

fn read(memory: &GuestMemory, address: u64, size: u64) -> Result<Vec<u8>, ExitReason> {
    if size == 0 {
        return Ok(Vec::new());
    }
    if address == 0 || size > xenora_compress::MAX_INPUT as u64 {
        return Err(fault());
    }
    let mut out = vec![0; size as usize];
    memory
        .read_bytes(address, &mut out)
        .map_err(ExitReason::MemoryFault)?;
    Ok(out)
}

fn read_narrow_string(memory: &GuestMemory, address: u64) -> Result<Option<String>, ExitReason> {
    if address == 0 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    for index in 0..260u64 {
        let mut byte = [0];
        memory
            .read_bytes(address.checked_add(index).ok_or_else(fault)?, &mut byte)
            .map_err(ExitReason::MemoryFault)?;
        if byte[0] == 0 {
            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
        }
        bytes.push(byte[0]);
    }
    Ok(None)
}

fn write_size(memory: &mut GuestMemory, address: u64, value: usize) -> Outcome<()> {
    if address == 0 {
        return Ok(());
    }
    memory
        .write_bytes(address, &(value as u64).to_le_bytes())
        .map_err(ExitReason::MemoryFault)
}

fn codec(state: &ServicesState, handle: u64, decompressor: bool) -> Option<CodecHandle> {
    let entry = *state
        .cabinet
        .lock()
        .expect("cabinet state")
        .codecs
        .get(&handle)?;
    (entry.decompressor == decompressor).then_some(entry)
}

fn create(
    context: &mut ServiceContext<'_>,
    algorithm_raw: u32,
    routines: u64,
    output: u64,
    decompressor: bool,
) -> Outcome<bool> {
    if routines != 0 || output == 0 {
        return fail(context.state, context.teb, ERROR_INVALID_PARAMETER, false);
    }
    let raw = algorithm_raw & RAW != 0;
    let Some(algorithm) = Algorithm::from_raw(algorithm_raw & !RAW) else {
        return fail(context.state, context.teb, ERROR_INVALID_PARAMETER, false);
    };
    let mut cabinet = context.state.cabinet.lock().expect("cabinet state");
    cabinet.next = cabinet.next.checked_add(1).ok_or_else(fault)?;
    let handle = 0x4342_0000_0000 + cabinet.next;
    cabinet
        .codecs
        .insert(handle, CodecHandle::new(algorithm, raw, decompressor));
    drop(cabinet);
    context
        .memory
        .write_bytes(output, &handle.to_le_bytes())
        .map_err(ExitReason::MemoryFault)?;
    Ok(true)
}

pub(crate) fn create_compressor(
    context: &mut ServiceContext<'_>,
    algorithm: u32,
    routines: u64,
    output: u64,
) -> Outcome<bool> {
    create(context, algorithm, routines, output, false)
}

pub(crate) fn create_decompressor(
    context: &mut ServiceContext<'_>,
    algorithm: u32,
    routines: u64,
    output: u64,
) -> Outcome<bool> {
    create(context, algorithm, routines, output, true)
}

fn close(context: &mut ServiceContext<'_>, handle: u64, decompressor: bool) -> Outcome<bool> {
    let mut cabinet = context.state.cabinet.lock().expect("cabinet state");
    if cabinet
        .codecs
        .remove(&handle)
        .is_some_and(|h| h.decompressor == decompressor)
    {
        Ok(true)
    } else {
        drop(cabinet);
        fail(context.state, context.teb, ERROR_INVALID_HANDLE, false)
    }
}

pub(crate) fn close_compressor(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<bool> {
    close(context, handle, false)
}
pub(crate) fn close_decompressor(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<bool> {
    close(context, handle, true)
}
pub(crate) fn reset_compressor(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<bool> {
    if codec(context.state, handle, false).is_some() {
        Ok(true)
    } else {
        fail(context.state, context.teb, ERROR_INVALID_HANDLE, false)
    }
}
pub(crate) fn reset_decompressor(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<bool> {
    if codec(context.state, handle, true).is_some() {
        Ok(true)
    } else {
        fail(context.state, context.teb, ERROR_INVALID_HANDLE, false)
    }
}

fn read_dword(memory: &GuestMemory, address: u64) -> Result<u32, ExitReason> {
    let mut bytes = [0; 4];
    memory
        .read_bytes(address, &mut bytes)
        .map_err(ExitReason::MemoryFault)?;
    Ok(u32::from_le_bytes(bytes))
}

fn set_information(
    context: &mut ServiceContext<'_>,
    handle: u64,
    class: u32,
    data: u64,
    size: u64,
    decompressor: bool,
) -> Outcome<bool> {
    if codec(context.state, handle, decompressor).is_none() {
        return fail(context.state, context.teb, ERROR_INVALID_HANDLE, false);
    }
    if data == 0 || size != 4 {
        return fail(context.state, context.teb, ERROR_INVALID_PARAMETER, false);
    }
    let value = read_dword(context.memory, data)?;
    let mut cabinet = context.state.cabinet.lock().expect("cabinet state");
    let Some(entry) = cabinet.codecs.get_mut(&handle) else {
        drop(cabinet);
        return fail(context.state, context.teb, ERROR_INVALID_HANDLE, false);
    };
    match (class, entry.algorithm) {
        (CLASS_BLOCK_SIZE, Algorithm::Lzms) if (65_536..=67_108_864).contains(&value) => {
            entry.block_size = value;
            Ok(true)
        }
        (CLASS_LEVEL, Algorithm::Xpress | Algorithm::XpressHuff) if value <= 1 => {
            entry.level = value;
            Ok(true)
        }
        (CLASS_BLOCK_SIZE | CLASS_LEVEL, _) => {
            drop(cabinet);
            fail(context.state, context.teb, ERROR_NOT_SUPPORTED, false)
        }
        _ => {
            drop(cabinet);
            fail(context.state, context.teb, ERROR_UNSUPPORTED_TYPE, false)
        }
    }
}

fn query_information(
    context: &mut ServiceContext<'_>,
    handle: u64,
    class: u32,
    data: u64,
    size: u64,
    decompressor: bool,
) -> Outcome<bool> {
    let Some(entry) = codec(context.state, handle, decompressor) else {
        return fail(context.state, context.teb, ERROR_INVALID_HANDLE, false);
    };
    if data == 0 || size < 4 {
        return fail(context.state, context.teb, ERROR_INSUFFICIENT_BUFFER, false);
    }
    let value = match (class, entry.algorithm) {
        (CLASS_BLOCK_SIZE, Algorithm::Lzms) => entry.block_size,
        (CLASS_LEVEL, Algorithm::Xpress | Algorithm::XpressHuff) => entry.level,
        (CLASS_BLOCK_SIZE | CLASS_LEVEL, _) => {
            return fail(context.state, context.teb, ERROR_NOT_SUPPORTED, false);
        }
        _ => return fail(context.state, context.teb, ERROR_UNSUPPORTED_TYPE, false),
    };
    context
        .memory
        .write_bytes(data, &value.to_le_bytes())
        .map_err(ExitReason::MemoryFault)?;
    Ok(true)
}

pub(crate) fn set_compressor_information(
    context: &mut ServiceContext<'_>,
    handle: u64,
    class: u32,
    data: u64,
    size: u64,
) -> Outcome<bool> {
    set_information(context, handle, class, data, size, false)
}
pub(crate) fn query_compressor_information(
    context: &mut ServiceContext<'_>,
    handle: u64,
    class: u32,
    data: u64,
    size: u64,
) -> Outcome<bool> {
    query_information(context, handle, class, data, size, false)
}
pub(crate) fn set_decompressor_information(
    context: &mut ServiceContext<'_>,
    handle: u64,
    class: u32,
    data: u64,
    size: u64,
) -> Outcome<bool> {
    set_information(context, handle, class, data, size, true)
}
pub(crate) fn query_decompressor_information(
    context: &mut ServiceContext<'_>,
    handle: u64,
    class: u32,
    data: u64,
    size: u64,
) -> Outcome<bool> {
    query_information(context, handle, class, data, size, true)
}

pub(crate) fn compress(
    context: &mut ServiceContext<'_>,
    handle: u64,
    input: u64,
    input_size: u64,
    output: u64,
    output_size: u64,
    written: u64,
) -> Outcome<bool> {
    let Some(entry) = codec(context.state, handle, false) else {
        return fail(context.state, context.teb, ERROR_INVALID_HANDLE, false);
    };
    let source = read(context.memory, input, input_size)?;
    if entry.raw {
        let block_limit = match entry.algorithm {
            Algorithm::Mszip => 32 * 1024,
            Algorithm::Lzms => entry.block_size as usize,
            Algorithm::Xpress | Algorithm::XpressHuff => xenora_compress::MAX_INPUT,
        };
        if source.len() > block_limit {
            return fail(context.state, context.teb, ERROR_INVALID_PARAMETER, false);
        }
    }
    let encoded = if entry.raw {
        xenora_compress::compress_raw(entry.algorithm, &source)
    } else {
        xenora_compress::compress_buffer(entry.algorithm, &source)
    };
    let encoded = match encoded {
        Ok(x) => x,
        Err(_) => {
            return fail(
                context.state,
                context.teb,
                ERROR_BAD_COMPRESSION_BUFFER,
                false,
            );
        }
    };
    if output == 0 || output_size < encoded.len() as u64 {
        write_size(context.memory, written, encoded.len())?;
        return fail(context.state, context.teb, ERROR_INSUFFICIENT_BUFFER, false);
    }
    context
        .memory
        .write_bytes(output, &encoded)
        .map_err(ExitReason::MemoryFault)?;
    write_size(context.memory, written, encoded.len())?;
    Ok(true)
}

pub(crate) fn decompress(
    context: &mut ServiceContext<'_>,
    handle: u64,
    input: u64,
    input_size: u64,
    output: u64,
    output_size: u64,
    written: u64,
) -> Outcome<bool> {
    let Some(entry) = codec(context.state, handle, true) else {
        return fail(context.state, context.teb, ERROR_INVALID_HANDLE, false);
    };
    let source = read(context.memory, input, input_size)?;
    if !entry.raw {
        let required = match xenora_compress::buffer_uncompressed_size(entry.algorithm, &source) {
            Ok(size) => size,
            Err(_) => {
                return fail(
                    context.state,
                    context.teb,
                    ERROR_BAD_COMPRESSION_BUFFER,
                    false,
                );
            }
        };
        if output == 0 || output_size < required as u64 {
            write_size(context.memory, written, required)?;
            return fail(context.state, context.teb, ERROR_INSUFFICIENT_BUFFER, false);
        }
    }
    let decoded = if entry.raw {
        xenora_compress::decompress_raw(entry.algorithm, &source, output_size as usize, b"")
    } else {
        xenora_compress::decompress_buffer(entry.algorithm, &source, output_size as usize)
    };
    match decoded {
        Ok(bytes) if bytes.len() as u64 <= output_size && output != 0 => {
            context
                .memory
                .write_bytes(output, &bytes)
                .map_err(ExitReason::MemoryFault)?;
            write_size(context.memory, written, bytes.len())?;
            Ok(true)
        }
        Ok(bytes) => {
            write_size(context.memory, written, bytes.len())?;
            fail(context.state, context.teb, ERROR_INSUFFICIENT_BUFFER, false)
        }
        Err(CompressError::OutputTooLarge) => {
            fail(context.state, context.teb, ERROR_INSUFFICIENT_BUFFER, false)
        }
        Err(_) => fail(
            context.state,
            context.teb,
            ERROR_BAD_COMPRESSION_BUFFER,
            false,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fdi_create(
    context: &mut ServiceContext<'_>,
    _alloc: u64,
    _free: u64,
    _open: u64,
    _read: u64,
    _write: u64,
    _close: u64,
    _seek: u64,
    cpu_type: i32,
    _erf: u64,
) -> Outcome<u64> {
    // cpuUNKNOWN (-1) and the public 80286/80386 legacy selectors are accepted
    // as opaque values; modern callers pass cpuUNKNOWN.
    if !(-1..=1).contains(&cpu_type) {
        return Ok(0);
    }
    let mut cabinet = context.state.cabinet.lock().expect("cabinet state");
    cabinet.next = cabinet.next.checked_add(1).ok_or_else(fault)?;
    let handle = 0x4644_4900_0000 + cabinet.next;
    cabinet.fdi.insert(handle, true);
    Ok(handle)
}

pub(crate) fn fdi_destroy(context: &mut ServiceContext<'_>, handle: u64) -> Outcome<bool> {
    Ok(context
        .state
        .cabinet
        .lock()
        .expect("cabinet state")
        .fdi
        .remove(&handle)
        .is_some())
}

fn normalize_vfs_path(text: &str) -> Option<String> {
    let mut path = text.replace('/', "\\").to_ascii_lowercase();
    if let Some(rest) = path.strip_prefix("c:\\") {
        path = rest.to_owned();
    }
    path = path.trim_start_matches('\\').to_owned();
    if path.is_empty()
        || path.len() > 240
        || path.split('\\').any(|part| {
            part.is_empty()
                || part == "."
                || part == ".."
                || part.ends_with([' ', '.'])
                || part
                    .chars()
                    .any(|c| c.is_control() || "\\/:*?\"<>|".contains(c))
        })
    {
        None
    } else {
        Some(path)
    }
}

pub(super) fn read_vfs_file(state: &ServicesState, path: &str) -> Option<Vec<u8>> {
    let key = normalize_vfs_path(path)?;
    state
        .objects
        .lock()
        .expect("guest object state")
        .drive_file_bytes(&key)
}

fn write_vfs_file(state: &ServicesState, path: &str, bytes: &[u8]) -> bool {
    let Some(key) = normalize_vfs_path(path) else {
        return false;
    };
    let mut objects = state.objects.lock().expect("guest object state");
    if objects.drive_file_len(&key).is_none() && !objects.drive_create(&key) {
        return false;
    }
    let Some(storage) = objects.drive_file_arc(&key) else {
        return false;
    };
    drop(objects);
    let mut file = storage.lock().expect("synthetic file");
    if file.write_at(0, bytes).is_err() {
        return false;
    }
    let len = file.len();
    if len > bytes.len() as u64 {
        // SparsePageStorage has no truncation operation in its public API.
        // Install a fresh bounded object through the harness-oriented helper
        // instead of silently leaving stale tail bytes.
        state
            .objects
            .lock()
            .expect("guest object state")
            .install_drive_file(&key, bytes);
    }
    true
}

pub(crate) fn fdi_is_cabinet(
    context: &mut ServiceContext<'_>,
    _fdi: u64,
    file_handle: u64,
    output: u64,
) -> Outcome<bool> {
    if output == 0 {
        return Ok(false);
    }
    let objects = context.state.objects.lock().expect("guest object state");
    let Some(GuestObject::File(file)) = objects.handles.get(&file_handle) else {
        return Ok(false);
    };
    let Some(bytes) = objects.drive_file_bytes(&file.path) else {
        return Ok(false);
    };
    drop(objects);
    let Ok(cabinet) = xenora_compress::cab::parse(&bytes) else {
        return Ok(false);
    };
    // FDICABINETINFO: LONG cbCabinet; USHORT cFolders; USHORT cFiles;
    // USHORT setID; USHORT iCabinet; BOOL fReserve; BOOL hasprev; BOOL
    // hasnext. The reader refuses chained cabinets, so both flags are clear.
    let mut record = [0u8; 24];
    record[0..4].copy_from_slice(&cabinet.cabinet_size.to_le_bytes());
    record[4..6].copy_from_slice(&cabinet.folder_count.to_le_bytes());
    record[6..8].copy_from_slice(&cabinet.file_count.to_le_bytes());
    record[8..10].copy_from_slice(&cabinet.set_id.to_le_bytes());
    record[10..12].copy_from_slice(&cabinet.cabinet_index.to_le_bytes());
    record[12..16].copy_from_slice(&(u32::from(cabinet.has_reserved)).to_le_bytes());
    context
        .memory
        .write_bytes(output, &record)
        .map_err(ExitReason::MemoryFault)?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fdi_copy(
    context: &mut ServiceContext<'_>,
    fdi: u64,
    cabinet_name: u64,
    cabinet_path: u64,
    _flags: i32,
    notify: u64,
    _decrypt: u64,
    _user: u64,
) -> Outcome<bool> {
    if !context
        .state
        .cabinet
        .lock()
        .expect("cabinet state")
        .fdi
        .contains_key(&fdi)
    {
        return fail(context.state, context.teb, ERROR_INVALID_HANDLE, false);
    }
    if notify == 0 {
        return fail(context.state, context.teb, ERROR_INVALID_PARAMETER, false);
    }
    let Some(name) = read_narrow_string(context.memory, cabinet_name)? else {
        return fail(context.state, context.teb, ERROR_INVALID_PARAMETER, false);
    };
    let directory = read_narrow_string(context.memory, cabinet_path)?.unwrap_or_default();
    let source = if directory.is_empty() {
        name.clone()
    } else {
        format!("{}\\{}", directory.trim_end_matches(['\\', '/']), name)
    };
    let Some(bytes) = read_vfs_file(context.state, &source) else {
        return fail(context.state, context.teb, ERROR_INVALID_PARAMETER, false);
    };
    let Ok(cabinet) = xenora_compress::cab::parse(&bytes) else {
        return fail(
            context.state,
            context.teb,
            ERROR_BAD_COMPRESSION_BUFFER,
            false,
        );
    };
    let prefix = source
        .rsplit_once('\\')
        .map(|(prefix, _)| format!("{prefix}\\"))
        .unwrap_or_default();
    for file in &cabinet.files {
        let Ok(data) = cabinet.extract(&file.name) else {
            return fail(context.state, context.teb, ERROR_NOT_SUPPORTED, false);
        };
        let target = format!("{prefix}{}", file.name);
        if !write_vfs_file(context.state, &target, &data) {
            return fail(context.state, context.teb, ERROR_INVALID_PARAMETER, false);
        }
    }
    Ok(true)
}
