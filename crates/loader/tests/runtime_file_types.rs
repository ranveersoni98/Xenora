// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic guest calls for the file type, flush and ANSI-query forms.
//! Expectations use Microsoft's public contracts:
//! https://learn.microsoft.com/windows/win32/api/fileapi/nf-fileapi-getfiletype
//! https://learn.microsoft.com/windows/win32/api/fileapi/nf-fileapi-flushfilebuffers
//! https://learn.microsoft.com/windows/win32/api/fileapi/nf-fileapi-arefileapisansi
//!
//! FILE_TYPE_CHAR for the console handles is a Xenora-hosted-console fact, not a
//! claim about every Windows console host.

mod support;

use support::{Guest, SCRATCH};

const KERNEL32: &str = "kernel32.dll";
const FILE_API: &str = "api-ms-win-core-file-l1-1-0.dll";
const FILE_API_2: &str = "api-ms-win-core-file-l2-1-0.dll";

const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "GetLastError"),
    (KERNEL32, "GetStdHandle"),
    (KERNEL32, "CreateFileW"),
    (KERNEL32, "CloseHandle"),
    (KERNEL32, "CreateEventW"),
    (KERNEL32, "GetFileType"),
    (KERNEL32, "FlushFileBuffers"),
    (KERNEL32, "AreFileApisANSI"),
    (KERNEL32, "GetLogicalDrives"),
    (KERNEL32, "GetDriveTypeA"),
    (KERNEL32, "GetDiskFreeSpaceA"),
    (KERNEL32, "GetDiskFreeSpaceW"),
    (KERNEL32, "GetDiskFreeSpaceExW"),
    (KERNEL32, "SetHandleInformation"),
    (KERNEL32, "GetFileSize"),
    (KERNEL32, "GetFileSizeEx"),
    (KERNEL32, "SetFilePointerEx"),
    (KERNEL32, "SetEndOfFile"),
    (KERNEL32, "GetFileInformationByHandle"),
    (KERNEL32, "WriteFile"),
    (KERNEL32, "MoveFileExA"),
    (KERNEL32, "LockFileEx"),
    (KERNEL32, "UnlockFileEx"),
    (KERNEL32, "ReadFile"),
    (KERNEL32, "CreateFileA"),
    (KERNEL32, "GetFileAttributesA"),
    (KERNEL32, "SetFileAttributesA"),
    (KERNEL32, "MoveFileExW"),
    (KERNEL32, "GetCompressedFileSizeA"),
    ("msvcrt.dll", "_getcwd"),
    ("msvcrt.dll", "_chdir"),
    ("msvcrt.dll", "_fullpath"),
    (KERNEL32, "CreateDirectoryA"),
    (KERNEL32, "FindFirstFileW"),
    (KERNEL32, "FindFirstFileExW"),
    (KERNEL32, "FindFirstFileExA"),
    (KERNEL32, "FindNextFileW"),
    (KERNEL32, "FindFirstFileA"),
    (KERNEL32, "FindNextFileA"),
    (KERNEL32, "FindClose"),
    ("msvcrt.dll", "strstr"),
    ("msvcrt.dll", "strtok"),
    ("msvcrt.dll", "strcspn"),
    ("msvcrt.dll", "strspn"),
    ("msvcrt.dll", "strpbrk"),
    ("msvcrt.dll", "_stricmp"),
    ("msvcrt.dll", "_strnicmp"),
    ("msvcrt.dll", "strcpy"),
    (KERNEL32, "GetFileAttributesExW"),
    (KERNEL32, "GetFileAttributesExA"),
    (KERNEL32, "LockFile"),
    (KERNEL32, "UnlockFile"),
    (KERNEL32, "IsDBCSLeadByteEx"),
    (KERNEL32, "SetFileTime"),
    (KERNEL32, "DeviceIoControl"),
    (KERNEL32, "LoadLibraryExA"),
    (KERNEL32, "SetEnvironmentVariableA"),
    (KERNEL32, "SetEnvironmentVariableW"),
    (KERNEL32, "GetEnvironmentVariableA"),
];

const WIDE: u64 = SCRATCH;
const FILE_TYPE_DISK: u64 = 1;
const FILE_TYPE_CHAR: u64 = 2;
const FILE_TYPE_UNKNOWN: u64 = 0;
const GENERIC_READ: u64 = 0x8000_0000;
const GENERIC_WRITE: u64 = 0x4000_0000;
const CREATE_ALWAYS: u64 = 2;
const OPEN_EXISTING: u64 = 3;
const INVALID_HANDLE_VALUE: u64 = u64::MAX;
const ERROR_INVALID_HANDLE: u64 = 6;
const ERROR_ACCESS_DENIED: u64 = 5;
const ERROR_NOT_LOCKED: u64 = 158;
const ERROR_NOACCESS: u64 = 998;
const STD_OUTPUT_HANDLE: u64 = 0xFFFF_FFF5; // -11

fn wide(guest: &mut Guest, text: &str) -> u64 {
    let units: Vec<u8> = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    guest.memory.write_bytes(WIDE, &units).unwrap();
    WIDE
}

fn create_file(guest: &mut Guest, name: &str, access: u64) -> u64 {
    create_file_disposition(guest, name, access, CREATE_ALWAYS)
}

fn create_file_disposition(guest: &mut Guest, name: &str, access: u64, disposition: u64) -> u64 {
    let name = wide(guest, name);
    guest.call("CreateFileW", &[name, access, 3, 0, disposition, 0, 0])
}

fn last_error(guest: &mut Guest) -> u64 {
    guest.call("GetLastError", &[]) & 0xFFFF_FFFF
}

include!("runtime_file_types_parts/part1.rs");
fn narrow_at(guest: &mut Guest, at: u64, text: &str) -> u64 {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    guest.memory.write_bytes(at, &bytes).unwrap();
    at
}

include!("runtime_file_types_parts/part2.rs");
fn wide_at2(guest: &mut Guest, address: u64, text: &str) {
    for (index, unit) in text.encode_utf16().chain(std::iter::once(0)).enumerate() {
        guest
            .memory
            .write_u16(address + index as u64 * 2, unit)
            .unwrap();
    }
}

include!("runtime_file_types_parts/part3.rs");
include!("runtime_file_types_parts/part4.rs");
include!("runtime_file_types_parts/part5.rs");
include!("runtime_file_types_parts/part6.rs");
include!("runtime_file_types_parts/part7.rs");
