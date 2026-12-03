// SPDX-License-Identifier: GPL-3.0-or-later

//! Paging-file-backed memory mappings through the guest import table.

mod support;

use support::*;

const KERNEL32: &str = "kernel32.dll";
const MAPPING_API: &str = "api-ms-win-core-memory-l1-1-0.dll";

const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "CreateFileMappingA"),
    (KERNEL32, "MapViewOfFile"),
    (KERNEL32, "UnmapViewOfFile"),
    (KERNEL32, "FlushViewOfFile"),
    (KERNEL32, "CreateProcessA"),
    (KERNEL32, "CloseHandle"),
    (KERNEL32, "GetLastError"),
];

const VIEW_IMPORTS: [&[(&str, &str)]; 3] = [
    &imports_for_view(KERNEL32, "MapViewOfFile"),
    &imports_for_view(KERNEL32, "MapViewOfFileEx"),
    &imports_for_view(MAPPING_API, "MapViewOfFile"),
];

const fn imports_for_view(
    dll: &'static str,
    view: &'static str,
) -> [(&'static str, &'static str); 5] {
    [
        (dll, view),
        (KERNEL32, "CreateFileMappingA"),
        (KERNEL32, "UnmapViewOfFile"),
        (KERNEL32, "CloseHandle"),
        (KERNEL32, "GetLastError"),
    ]
}

const INVALID_FILE: u64 = u64::MAX;

#[test]
fn shared_memory_mappings_are_zeroed_views_the_program_releases() {
    let mut guest = Guest::new(IMPORTS, &[]);

    // A paging-file-backed object opens and its view reads as zero.
    let object = guest.call("CreateFileMappingA", &[INVALID_FILE, 0, 4, 0, 4096, 0]);
    assert_ne!(object, 0);
    let view = guest.call("MapViewOfFile", &[object, 2, 0, 0, 0]);
    assert_ne!(view, 0);
    assert_eq!(guest.u64_at(view), 0);
    // The memory is usable and unmaps once.
    guest.memory.write_u64(view, 42).unwrap();
    assert_eq!(guest.u64_at(view), 42);
    assert_eq!(guest.call("UnmapViewOfFile", &[view]), 1);
    assert_eq!(guest.call("UnmapViewOfFile", &[view]), 0);
    // The object closes through the uniform handle path.
    assert_eq!(guest.call("CloseHandle", &[object]), 1);

    // An unallocated non-INVALID_HANDLE file argument is rejected as invalid.
    assert_eq!(
        guest.call("CreateFileMappingA", &[0x2000, 0, 4, 0, 4096, 0]),
        0
    );
    assert_eq!(guest.error(), 6);
    // A zero size is the documented file-invalid answer.
    assert_eq!(
        guest.call("CreateFileMappingA", &[INVALID_FILE, 0, 4, 0, 0, 0]),
        0
    );
    assert_eq!(guest.error(), 1006);
    // A bogus object cannot map.
    assert_eq!(guest.call("MapViewOfFile", &[0xdead, 2, 0, 0, 0]), 0);
    assert_eq!(guest.error(), 6);
}

#[test]
fn copy_on_write_views_keep_writes_private_to_the_view() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let cow = guest.call("CreateFileMappingA", &[INVALID_FILE, 0, 4, 0, 4096, 0]);
    assert_ne!(cow, 0);
    let view = guest.call("MapViewOfFile", &[cow, 1, 0, 0, 0]);
    assert_ne!(view, 0);
    guest.memory.write_u64(view + 16, 99).unwrap();
    assert_eq!(guest.call("FlushViewOfFile", &[view, 4096]), 1);
    assert_eq!(guest.u64_at(view + 16), 99);
    assert_eq!(guest.call("UnmapViewOfFile", &[view]), 1);

    // Neither the flush nor the unmap wrote the private copy back.
    let fresh = guest.call("MapViewOfFile", &[cow, 1, 0, 0, 0]);
    assert_ne!(fresh, 0);
    assert_eq!(guest.u64_at(fresh + 16), 0);
    assert_eq!(guest.call("UnmapViewOfFile", &[fresh]), 1);
    assert_eq!(guest.call("CloseHandle", &[cow]), 1);

    // A PAGE_WRITECOPY object accepts the exact copy access and refuses a
    // write access this model cannot keep private by protection enforcement.
    let writecopy = guest.call("CreateFileMappingA", &[INVALID_FILE, 0, 8, 0, 4096, 0]);
    assert_ne!(writecopy, 0);
    assert_eq!(guest.call("MapViewOfFile", &[writecopy, 2, 0, 0, 0]), 0);
    assert_eq!(guest.error(), 87);
    let copy = guest.call("MapViewOfFile", &[writecopy, 1, 0, 0, 0]);
    assert_ne!(copy, 0);
    assert_eq!(guest.call("UnmapViewOfFile", &[copy]), 1);
    assert_eq!(guest.call("CloseHandle", &[writecopy]), 1);

    // The ordinary read/write object still reconciles through its backing.
    let shared = guest.call("CreateFileMappingA", &[INVALID_FILE, 0, 4, 0, 4096, 0]);
    assert_ne!(shared, 0);
    let first = guest.call("MapViewOfFile", &[shared, 2, 0, 0, 0]);
    guest.memory.write_u64(first + 16, 42).unwrap();
    assert_eq!(guest.call("UnmapViewOfFile", &[first]), 1);
    let second = guest.call("MapViewOfFile", &[shared, 2, 0, 0, 0]);
    assert_eq!(guest.u64_at(second + 16), 42);
    assert_eq!(guest.call("UnmapViewOfFile", &[second]), 1);
    assert_eq!(guest.call("CloseHandle", &[shared]), 1);
}

#[test]
fn oversized_view_requests_fail_without_disturbing_the_mapping() {
    for imports in VIEW_IMPORTS {
        let (dll, symbol) = imports[0];
        let mut guest = Guest::new(imports, &[]);
        let object = guest.call("CreateFileMappingA", &[INVALID_FILE, 0, 4, 0, 4096, 0]);
        assert_ne!(object, 0);
        assert_eq!(guest.call(symbol, &[0xdead, 2, 0, 0, 4097, 0]), 0);
        assert_eq!(guest.error(), 6);
        assert_eq!(guest.call(symbol, &[object, 2, 0, 1, 4097, 0]), 0);
        assert_eq!(guest.error(), 87);
        if symbol == "MapViewOfFileEx" {
            assert_eq!(guest.call(symbol, &[object, 2, 0, 0, 4097, 0x10000]), 0);
            assert_eq!(guest.error(), 87);
        }

        let whole_view = guest.call(symbol, &[object, 2, 0, 0, 0, 0]);
        assert_ne!(whole_view, 0, "{dll}!{symbol}");
        guest.memory.write_u8(whole_view + 4095, 42).unwrap();

        for requested in [4097, u64::MAX] {
            assert_eq!(
                guest.call(symbol, &[object, 2, 0, 0, requested, 0]),
                0,
                "{dll}!{symbol} accepted length {requested}"
            );
            assert_eq!(guest.error(), 87);
        }

        assert_eq!(guest.memory.read_u8(whole_view + 4095).unwrap(), 42);
        assert_eq!(guest.call("UnmapViewOfFile", &[whole_view]), 1);

        let exact_view = guest.call(symbol, &[object, 2, 0, 0, 4096, 0]);
        assert_ne!(exact_view, 0, "{dll}!{symbol}");
        guest.memory.write_u8(exact_view + 4095, 17).unwrap();
        assert_eq!(guest.call("UnmapViewOfFile", &[exact_view]), 1);
        assert_eq!(guest.call("CloseHandle", &[object]), 1);
    }
}

#[test]
fn flushing_checks_the_range_of_a_live_view() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let object = guest.call("CreateFileMappingA", &[INVALID_FILE, 0, 4, 0, 4096, 0]);
    assert_ne!(object, 0);
    let view = guest.call("MapViewOfFile", &[object, 2, 0, 0, 2048]);
    assert_ne!(view, 0);
    guest.memory.write_u64(view + 32, 42).unwrap();

    assert_eq!(guest.call("FlushViewOfFile", &[view + 32, 0]), 1);
    assert_eq!(guest.call("FlushViewOfFile", &[view + 32, 2016]), 1);
    assert_eq!(guest.u64_at(view + 32), 42);
    for args in [[view + 32, 2017], [view + 2048, 0], [view + 32, u64::MAX]] {
        assert_eq!(guest.call("FlushViewOfFile", &args), 0);
        assert_eq!(guest.error(), 87);
    }

    assert_eq!(guest.call("UnmapViewOfFile", &[view]), 1);
    assert_eq!(guest.call("FlushViewOfFile", &[view + 32, 0]), 0);
    assert_eq!(guest.error(), 87);
    assert_eq!(guest.call("CloseHandle", &[object]), 1);
}

#[test]
fn create_process_rejects_an_unavailable_image_without_writing_process_information() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let image = SCRATCH;
    let info = SCRATCH + 0x100;
    let startup = SCRATCH + 0x200;
    let sentinel = [0x5a; 24];
    guest
        .memory
        .write_bytes(image, b"unavailable.exe\0")
        .unwrap();
    guest.memory.write_u32(startup, 104).unwrap();
    guest.memory.write_bytes(info, &sentinel).unwrap();
    assert_eq!(
        guest.call(
            "CreateProcessA",
            &[image, 0, 0, 0, 0, 0, 0, 0, startup, info]
        ),
        0
    );
    assert_eq!(guest.error(), 2); // ERROR_FILE_NOT_FOUND
    let mut output = [0; 24];
    guest.memory.read_bytes(info, &mut output).unwrap();
    assert_eq!(output, sentinel);
}
