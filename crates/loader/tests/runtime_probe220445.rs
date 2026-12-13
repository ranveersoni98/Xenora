// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded probe-220445 handlers: file times, locale identity, geographic name
//! and the synthetic XMem surface.
//!
//! Expectations come from the public Microsoft contracts:
//! https://learn.microsoft.com/windows/win32/api/fileapi/nf-fileapi-getfiletime
//! https://learn.microsoft.com/windows/win32/api/fileapi/nf-fileapi-localfiletimetofiletime
//! https://learn.microsoft.com/windows/win32/api/winnls/nf-winnls-localenametolcid
//! https://learn.microsoft.com/windows/win32/api/winnls/nf-winnls-getuserdefaultgeoname
//! https://learn.microsoft.com/windows/win32/api/errhandlingapi/nf-errhandlingapi-unhandledexceptionfilter
//!
//! XMem has no public contract; its partial handlers are Xenora behaviour and
//! are described as synthetic here, not as agreement with Xbox services.

mod support;

use std::sync::Arc;
use support::{Guest, SCRATCH};
use xenora_loader::services::{MockClock, ServicesState};

const KERNEL32: &str = "kernel32.dll";
const FILE_API: &str = "api-ms-win-core-file-l1-1-0.dll";
const ERROR_API: &str = "api-ms-win-core-errorhandling-l1-1-0.dll";
const LOCALIZATION_API: &str = "api-ms-win-core-localization-l1-2-0.dll";
const GEO_API: &str = "api-ms-win-core-localization-l1-2-3.dll";
const XMEM: &str = "xmem.dll";

const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "GetLastError"),
    (KERNEL32, "CreateFileW"),
    (FILE_API, "GetFileTime"),
    (KERNEL32, "LocalFileTimeToFileTime"),
    (ERROR_API, "UnhandledExceptionFilter"),
    (LOCALIZATION_API, "LocaleNameToLCID"),
    (GEO_API, "GetUserDefaultGeoName"),
    (XMEM, "XMemAllocDefault"),
    (XMEM, "XMemFreeDefault"),
    (XMEM, "XMemIsToolsMemAvailable"),
    (XMEM, "XMemGetWorkingSetStatistics"),
];

const GENERIC_WRITE: u64 = 0x4000_0000;
const CREATE_ALWAYS: u64 = 2;
const ERROR_INVALID_HANDLE: u64 = 6;
const ERROR_INVALID_PARAMETER: u64 = 87;
const EN_US_LCID: u64 = 0x0409;
const EPOCH_FILETIME: u64 = 116_444_736_000_000_000;

const WIDE: u64 = SCRATCH;
const NUMBERS: u64 = SCRATCH + 0x200;
const BUFFER: u64 = SCRATCH + 0x400;

fn wide_at(guest: &mut Guest, address: u64, text: &str) {
    let bytes: Vec<u8> = text
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    guest.memory.write_bytes(address, &bytes).unwrap();
}

fn wide(guest: &mut Guest, text: &str) -> u64 {
    wide_at(guest, WIDE, text);
    WIDE
}

#[test]
fn get_file_time_reports_the_tracked_times_and_rejects_bad_handles() {
    // Start the deterministic guest clock at the FILETIME epoch so the stored
    // creation and write times are the documented epoch value.
    let state = ServicesState::new(Arc::new(MockClock::new(EPOCH_FILETIME)));
    let mut guest = Guest::with_state(IMPORTS, &[], state);
    let handle = {
        let name = wide(&mut guest, "probe-times.bin");
        guest.call(
            "CreateFileW",
            &[name, GENERIC_WRITE, 3, 0, CREATE_ALWAYS, 0, 0],
        )
    };
    assert_ne!(handle, u64::MAX);

    for offset in 0..24 {
        guest.memory.write_u8(NUMBERS + offset, 0xAA).unwrap();
    }
    // A null output pointer is allowed and skipped; the write pointer is the
    // third FILETIME argument and must receive the stored write time.
    assert_eq!(
        guest.call("GetFileTime", &[handle, NUMBERS, 0, NUMBERS + 16]),
        1
    );
    assert_eq!(guest.u64_at(NUMBERS), EPOCH_FILETIME);
    assert_eq!(guest.u64_at(NUMBERS + 16), EPOCH_FILETIME);
    assert_eq!(guest.u64_at(NUMBERS + 8), 0xAAAA_AAAA_AAAA_AAAA);

    assert_eq!(
        guest.call("GetFileTime", &[0xDEAD, NUMBERS + 0x40, 0, 0]),
        0
    );
    assert_eq!(guest.call("GetLastError", &[]), ERROR_INVALID_HANDLE);

    // The synthetic timezone is UTC, so the local-to-file conversion is the
    // identity. A null source is a documented invalid parameter.
    guest
        .memory
        .write_u64(NUMBERS + 0x80, EPOCH_FILETIME)
        .unwrap();
    guest.memory.write_u64(NUMBERS + 0x88, 0).unwrap();
    assert_eq!(
        guest.call("LocalFileTimeToFileTime", &[NUMBERS + 0x80, NUMBERS + 0x88]),
        1
    );
    assert_eq!(guest.u64_at(NUMBERS + 0x88), EPOCH_FILETIME);
    assert_eq!(
        guest.call("LocalFileTimeToFileTime", &[0, NUMBERS + 0x88]),
        0
    );
    assert_eq!(guest.call("GetLastError", &[]), ERROR_INVALID_PARAMETER);
}

#[test]
fn locale_name_and_geo_answers_are_bounded() {
    let mut guest = Guest::new(IMPORTS, &[]);

    let en_us = wide(&mut guest, "en-US");
    assert_eq!(guest.call("LocaleNameToLCID", &[en_us]), EN_US_LCID);
    let fr_fr = wide(&mut guest, "fr-FR");
    assert_eq!(guest.call("LocaleNameToLCID", &[fr_fr]), 0);
    assert_eq!(guest.call("LocaleNameToLCID", &[0]), EN_US_LCID);

    // "US" plus a terminator is three UTF-16 code units. A shorter buffer is
    // refused without writing, and the exact capacity receives the name.
    for offset in 0..8 {
        guest.memory.write_u8(BUFFER + offset, 0xAA).unwrap();
    }
    // This bounded implementation does not yet support the Windows size query.
    assert_eq!(guest.call("GetUserDefaultGeoName", &[0, 0]), 0);
    assert_eq!(guest.call("GetUserDefaultGeoName", &[BUFFER, u64::MAX]), 0);
    assert_eq!(guest.call("GetUserDefaultGeoName", &[BUFFER, 2]), 0);
    assert_eq!(guest.u64_at(BUFFER), 0xAAAA_AAAA_AAAA_AAAA);
    assert_eq!(guest.call("GetUserDefaultGeoName", &[BUFFER, 3]), 3);
    assert_eq!(guest.u16_at(BUFFER), u16::from(b'U'));
    assert_eq!(guest.u16_at(BUFFER + 2), u16::from(b'S'));
    assert_eq!(guest.u16_at(BUFFER + 4), 0);
}

#[test]
fn xmem_default_allocation_round_trips_and_frees_once() {
    let mut guest = Guest::new(IMPORTS, &[]);
    assert_eq!(guest.call("XMemIsToolsMemAvailable", &[]), 0);

    let base = guest.call("XMemAllocDefault", &[5000, 0]);
    assert_ne!(base, 0, "a bounded allocation was expected");
    assert_eq!(base % 4096, 0, "the allocation is page aligned");
    guest.memory.write_u64(base, 0x0123_4567_89AB_CDEF).unwrap();
    assert_eq!(guest.u64_at(base), 0x0123_4567_89AB_CDEF);
    // The page granularity extends past the requested size.
    guest.memory.write_u8(base + 4999, 0x5A).unwrap();
    assert_eq!(guest.memory.read_u8(base + 4999).unwrap(), 0x5A);

    // Real ABI is (flags, out): a 0x50-byte modelled Series X working set
    // (10 GiB GPU-optimal + 3.5 GiB standard, nothing transferred yet).
    for offset in 0..0x50 {
        guest.memory.write_u8(BUFFER + offset, 0xAA).unwrap();
    }
    assert_eq!(guest.call("XMemGetWorkingSetStatistics", &[0, BUFFER]), 1);
    assert_eq!(guest.u64_at(BUFFER), 14_495_514_624);
    let title_used = guest.u64_at(BUFFER + 8);
    assert!(title_used >= 8192, "xmem allocation counted: {title_used}");
    assert!(title_used < 14_495_514_624);
    assert_eq!(guest.u64_at(BUFFER + 0x10), 0, "tools_limit unmodelled");
    assert_eq!(
        guest.u64_at(BUFFER + 0x28),
        10_737_418_240,
        "gpu_optimal_limit"
    );
    assert_eq!(guest.call("XMemGetWorkingSetStatistics", &[0, 0]), 0);

    assert_eq!(guest.call("XMemFreeDefault", &[base, 0]), 0);
    // A second release of the same base is a tolerated void no-op: the
    // signature has no error channel and the guest must not be trapped.
    assert_eq!(guest.call("XMemFreeDefault", &[base, 0]), 0);
}

#[test]
fn unhandled_exception_filter_selects_execute_handler_and_faults_on_null() {
    let mut guest = Guest::new(IMPORTS, &[]);
    // The documented Xenora contract (services.txt, errhandlingapi.h
    // UnhandledExceptionFilter): valid EXCEPTION_POINTERS with no guest
    // debugger attached selects EXCEPTION_EXECUTE_HANDLER (1) for the
    // enclosing handler; invalid exception storage faults. The catalog's
    // designated test is runtime_errors::
    // the_error_reporting_tail_answers_its_constant_zero.
    guest.memory.write_u64(SCRATCH, SCRATCH + 0x100).unwrap();
    guest
        .memory
        .write_u64(SCRATCH + 8, SCRATCH + 0x400)
        .unwrap();
    assert_eq!(guest.call("UnhandledExceptionFilter", &[SCRATCH]), 1);
    assert!(matches!(
        guest.fails("UnhandledExceptionFilter", &[0]),
        xenora_loader::cpu::ExitReason::MemoryFault(_)
    ));
}
