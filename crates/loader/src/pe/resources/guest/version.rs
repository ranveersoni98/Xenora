// SPDX-License-Identifier: GPL-3.0-or-later

//! Win32 version queries against the explicitly provisioned guest image files.
//! Microsoft Learn documents the Size/Info/Query sequence, the ignored handle,
//! truncation by the supplied byte count, and pointers into the caller's block:
//! <https://learn.microsoft.com/en-us/windows/win32/api/winver/nf-winver-getfileversioninfosizew>
//! <https://learn.microsoft.com/en-us/windows/win32/api/winver/nf-winver-getfileversioninfow>
//! <https://learn.microsoft.com/en-us/windows/win32/api/winver/nf-winver-verqueryvaluew>.
//!
//! Xenora uses one deterministic buffer format for both A and W calls. The
//! original UTF-16 root is followed by NUL-terminated UTF-8 copies of each
//! string value in resource order, matching the guest's narrow-string policy.
//! No MUI merging or host DLL search is performed. An undersized nonempty
//! destination receives only the requested prefix. Query has no length
//! parameter, so callers must obtain the full size before allocating; reads
//! are bounded by the validated root and reconstructed layout, with no
//! out-of-buffer writes or host allocation lifetime exposed to the guest.

use super::{
    ERROR_INVALID_DATA, ERROR_INVALID_PARAMETER, ERROR_NOACCESS, ERROR_RESOURCE_DATA_NOT_FOUND,
    Encoding, ResourceRuntime, WinResult, register_call, select_data,
};
use crate::imports::{ImportRegistry, Win64Args};
use crate::memory::GuestMemory;
use crate::pe::resources::{
    ResourceIdentifier,
    version::{VersionInfo, VersionValue, VersionValueKind},
};
use crate::services::ServicesState;
use std::sync::Arc;

const VERSION_DLL: &str = "version.dll";
const RT_VERSION: ResourceIdentifier = ResourceIdentifier::Id(16);
const VS_VERSION_INFO_ID: ResourceIdentifier = ResourceIdentifier::Id(1);

#[derive(Debug, PartialEq, Eq)]
struct NarrowSlot {
    source_offset: usize,
    offset: usize,
    len: usize,
}

struct VersionBuffer {
    bytes: Vec<u8>,
    narrow: Vec<NarrowSlot>,
}

impl VersionBuffer {
    fn build(raw: &[u8]) -> WinResult<Self> {
        let version = VersionInfo::parse(raw).map_err(|_| ERROR_INVALID_DATA)?;
        Self::from_version(raw, &version)
    }

    fn from_version(raw: &[u8], version: &VersionInfo<'_>) -> WinResult<Self> {
        let mut bytes = raw[..version.byte_len()].to_vec();
        let mut narrow = Vec::new();
        for value in version.string_values().map_err(|_| ERROR_INVALID_DATA)? {
            let units: Vec<u16> = raw[value.offset..value.offset + value.byte_len]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|chunk| u16::from_le_bytes(*chunk))
                .collect();
            let encoded = String::from_utf16(&units).map_err(|_| ERROR_INVALID_DATA)?;
            narrow.push(NarrowSlot {
                source_offset: value.offset,
                offset: bytes.len(),
                len: encoded.len(),
            });
            bytes.extend_from_slice(encoded.as_bytes());
        }
        Ok(Self { bytes, narrow })
    }

    fn narrow_slot(&self, value: VersionValue) -> WinResult<&NarrowSlot> {
        self.narrow
            .iter()
            .find(|slot| slot.source_offset == value.offset)
            .ok_or(ERROR_INVALID_DATA)
    }
}

fn file_version(
    runtime: &ResourceRuntime,
    state: &ServicesState,
    name: &str,
) -> WinResult<VersionBuffer> {
    runtime.with_file(state, name, |file, table, _is_dll| {
        let data = select_data(table, &RT_VERSION, &VS_VERSION_INFO_ID, None)?;
        let raw = data.payload(file).ok_or(ERROR_INVALID_DATA)?;
        VersionBuffer::build(raw)
    })
}

fn get_size(
    runtime: &ResourceRuntime,
    state: &ServicesState,
    args: &Win64Args,
    memory: &mut GuestMemory,
    encoding: Encoding,
) -> WinResult<u64> {
    let name = encoding.read_string(memory, args.rcx)?;
    if args.rdx != 0 {
        memory.write_u32(args.rdx, 0).map_err(|_| ERROR_NOACCESS)?;
    }
    let buffer = file_version(runtime, state, &name)?;
    Ok(buffer.bytes.len() as u64)
}

fn get_info(
    runtime: &ResourceRuntime,
    state: &ServicesState,
    args: &Win64Args,
    memory: &mut GuestMemory,
    encoding: Encoding,
) -> WinResult<u64> {
    let name = encoding.read_string(memory, args.rcx)?;
    let len = args.r8 as u32 as usize;
    let address = args.r9;
    if address == 0 || len == 0 {
        return Err(ERROR_INVALID_PARAMETER);
    }
    let buffer = file_version(runtime, state, &name)?;
    let copy_len = len.min(buffer.bytes.len());
    if !memory.can_write(address, copy_len) {
        return Err(ERROR_NOACCESS);
    }
    memory
        .write_bytes(address, &buffer.bytes[..copy_len])
        .map_err(|_| ERROR_NOACCESS)?;
    Ok(1)
}

fn query_value(args: &Win64Args, memory: &mut GuestMemory, encoding: Encoding) -> WinResult<u64> {
    let block = args.rcx;
    if block == 0 || args.r8 == 0 || args.r9 == 0 {
        return Err(ERROR_INVALID_PARAMETER);
    }
    let path = encoding.read_string(memory, args.rdx)?;
    let len = usize::from(memory.read_u16(block).map_err(|_| ERROR_NOACCESS)?);
    let mut raw = vec![0; len];
    memory
        .read_bytes(block, &mut raw)
        .map_err(|_| ERROR_NOACCESS)?;
    let version = VersionInfo::parse(&raw).map_err(|_| ERROR_INVALID_DATA)?;
    let value = version
        .query(&path)
        .map_err(|_| ERROR_INVALID_DATA)?
        .ok_or(ERROR_RESOURCE_DATA_NOT_FOUND)?;
    let (offset, count) = match (value.kind, encoding) {
        (VersionValueKind::Binary, _) => (value.offset, value.byte_len),
        (VersionValueKind::Utf16, Encoding::Wide) => (value.offset, value.byte_len / 2),
        (VersionValueKind::Utf16, Encoding::Ansi) => {
            let buffer = VersionBuffer::from_version(&raw, &version)?;
            let slot = buffer.narrow_slot(value)?;
            let expected = &buffer.bytes[slot.offset..slot.offset + slot.len];
            let address = block
                .checked_add(slot.offset as u64)
                .ok_or(ERROR_NOACCESS)?;
            let mut actual = vec![0; slot.len];
            memory
                .read_bytes(address, &mut actual)
                .map_err(|_| ERROR_NOACCESS)?;
            if actual != expected {
                return Err(ERROR_INVALID_DATA);
            }
            (slot.offset, slot.len)
        }
    };
    let pointer = block.checked_add(offset as u64).ok_or(ERROR_NOACCESS)?;
    if !memory.can_write(args.r8, 8) || !memory.can_write(args.r9, 4) {
        return Err(ERROR_NOACCESS);
    }
    memory
        .write_u64(args.r8, pointer)
        .map_err(|_| ERROR_NOACCESS)?;
    memory
        .write_u32(args.r9, count as u32)
        .map_err(|_| ERROR_NOACCESS)?;
    Ok(1)
}

pub(super) fn register(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    runtime: &Arc<ResourceRuntime>,
) {
    for (size, info, query, encoding) in [
        (
            "GetFileVersionInfoSizeA",
            "GetFileVersionInfoA",
            "VerQueryValueA",
            Encoding::Ansi,
        ),
        (
            "GetFileVersionInfoSizeW",
            "GetFileVersionInfoW",
            "VerQueryValueW",
            Encoding::Wide,
        ),
    ] {
        register_call(
            registry,
            state,
            runtime,
            VERSION_DLL,
            size,
            move |runtime, state, args, _, memory| get_size(runtime, state, args, memory, encoding),
        );
        register_call(
            registry,
            state,
            runtime,
            VERSION_DLL,
            info,
            move |runtime, state, args, _, memory| get_info(runtime, state, args, memory, encoding),
        );
        register_call(
            registry,
            state,
            runtime,
            VERSION_DLL,
            query,
            move |_, _, args, _, memory| query_value(args, memory, encoding),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(bytes: &mut [u8], offset: usize, values: &[u16]) {
        for (index, word) in values.iter().enumerate() {
            let at = offset + index * 2;
            bytes[at..at + 2].copy_from_slice(&word.to_le_bytes());
        }
    }

    fn key(bytes: &mut [u8], offset: usize, key: &str) {
        words(bytes, offset, &key.encode_utf16().collect::<Vec<_>>());
    }

    // Independently laid-out version resource with two localized values and
    // no fixed-file information. The first uses non-ASCII UTF-16 code units.
    fn raw_resource() -> Vec<u8> {
        let mut bytes = vec![0; 152];
        words(&mut bytes, 0, &[152, 0, 0]);
        key(&mut bytes, 6, "VS_VERSION_INFO");
        words(&mut bytes, 40, &[112, 0, 1]);
        key(&mut bytes, 46, "StringFileInfo");
        words(&mut bytes, 76, &[76, 0, 1]);
        key(&mut bytes, 82, "040904B0");
        words(&mut bytes, 100, &[28, 4, 1]);
        key(&mut bytes, 106, "Title");
        words(&mut bytes, 120, &[0xe9, 0xd83c, 0xdf3f, 0]);
        words(&mut bytes, 128, &[24, 2, 1]);
        key(&mut bytes, 134, "Other");
        words(&mut bytes, 148, &[0x42, 0]);
        bytes
    }

    #[test]
    fn narrow_slots_follow_the_unchanged_resource_in_disk_order() {
        let mut raw = raw_resource();
        raw.extend_from_slice(&[0x55; 4]);
        let buffer = VersionBuffer::build(&raw).unwrap();
        assert_eq!(&buffer.bytes[..152], &raw[..152]);
        assert_eq!(&buffer.bytes[152..], b"\xc3\xa9\xf0\x9f\x8c\xbf\0B\0");
        assert_eq!(
            buffer.narrow,
            [
                NarrowSlot {
                    source_offset: 120,
                    offset: 152,
                    len: 7,
                },
                NarrowSlot {
                    source_offset: 148,
                    offset: 159,
                    len: 2,
                },
            ]
        );
        let version = VersionInfo::parse(&buffer.bytes).unwrap();
        let title = version
            .query("\\StringFileInfo\\040904b0\\Title")
            .unwrap()
            .unwrap();
        let slot = buffer.narrow_slot(title).unwrap();
        assert_eq!(
            &buffer.bytes[slot.offset..slot.offset + slot.len],
            "é🌿\0".as_bytes()
        );
    }
}
