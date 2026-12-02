// SPDX-License-Identifier: GPL-3.0-or-later

//! Original runtime witnesses for paging-file backing allocation and offset
//! copy snapshots through the standard registered Win32 imports.

mod support;
use support::Guest;

const KERNEL32: &str = "kernel32.dll";
const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "CreateFileMappingA"),
    (KERNEL32, "CreateFileMappingW"),
    (KERNEL32, "MapViewOfFile"),
    (KERNEL32, "MapViewOfFileEx"),
    (KERNEL32, "FlushViewOfFile"),
    (KERNEL32, "UnmapViewOfFile"),
    (KERNEL32, "CloseHandle"),
    (KERNEL32, "GetLastError"),
];
const INVALID_FILE: u64 = u64::MAX;
const GRANULARITY: u64 = 65536;
const PAGE: u64 = 4096;

#[test]
fn zeroed_uninitialized_suffix_survives_partial_view_writeback() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let mapping = guest.call(
        "CreateFileMappingW",
        &[INVALID_FILE, 0, 4, 0, 3 * GRANULARITY, 0],
    );
    assert_ne!(mapping, 0);
    let short = guest.call("MapViewOfFile", &[mapping, 2, 0, 0, PAGE]);
    assert_ne!(short, 0);
    assert_eq!(guest.memory.read_u8(short + PAGE - 1).unwrap(), 0);
    guest.memory.write_u8(short + 17, 0x12).unwrap();
    assert_eq!(guest.call("FlushViewOfFile", &[short, 0]), 1);
    assert_eq!(guest.call("UnmapViewOfFile", &[short]), 1);
    let long = guest.call("MapViewOfFile", &[mapping, 2, 0, 0, 0]);
    assert_ne!(long, 0);
    assert_eq!(guest.memory.read_u8(long + 17).unwrap(), 0x12);
    assert_eq!(guest.memory.read_u8(long + 2 * GRANULARITY).unwrap(), 0);
    guest.memory.write_u8(long + 2 * GRANULARITY, 0x34).unwrap();
    assert_eq!(guest.call("UnmapViewOfFile", &[long]), 1);
    let short = guest.call("MapViewOfFile", &[mapping, 2, 0, 0, PAGE]);
    assert_ne!(short, 0);
    guest.memory.write_u8(short + 17, 0).unwrap();
    assert_eq!(guest.call("UnmapViewOfFile", &[short]), 1);
    let long = guest.call("MapViewOfFile", &[mapping, 2, 0, 0, 0]);
    assert_ne!(long, 0);
    assert_eq!(guest.memory.read_u8(long + 17).unwrap(), 0);
    assert_eq!(guest.memory.read_u8(long + 2 * GRANULARITY).unwrap(), 0x34);
    // The view remains usable after the object handle closes.
    assert_eq!(guest.call("CloseHandle", &[mapping]), 1);
    assert_eq!(guest.call("UnmapViewOfFile", &[long]), 1);
}

#[test]
fn aligned_offset_copy_snapshots_select_backing_bytes_and_remain_private() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let mapping = guest.call(
        "CreateFileMappingA",
        &[INVALID_FILE, 0, 4, 0, 3 * GRANULARITY, 0],
    );
    assert_ne!(mapping, 0);
    let shared = guest.call("MapViewOfFile", &[mapping, 2, 0, 0, 0]);
    assert_ne!(shared, 0);
    guest.memory.write_u8(shared + 5, 11).unwrap();
    guest.memory.write_u8(shared + GRANULARITY + 5, 22).unwrap();
    guest
        .memory
        .write_u8(shared + 2 * GRANULARITY + 5, 33)
        .unwrap();
    assert_eq!(guest.call("FlushViewOfFile", &[shared, 0]), 1);
    for api in ["MapViewOfFile", "MapViewOfFileEx"] {
        let copy = guest.call(api, &[mapping, 1, 0, GRANULARITY, 0, 0]);
        assert_ne!(copy, 0, "{api}");
        assert_eq!(guest.memory.read_u8(copy + 5).unwrap(), 22);
        assert_eq!(guest.memory.read_u8(copy + GRANULARITY + 5).unwrap(), 33);
        guest.memory.write_u8(copy + 5, 99).unwrap();
        assert_eq!(guest.call("FlushViewOfFile", &[copy, 0]), 1);
        assert_eq!(guest.call("UnmapViewOfFile", &[copy]), 1);
        assert_eq!(guest.memory.read_u8(shared + GRANULARITY + 5).unwrap(), 22);
    }
    let third = guest.call(
        "MapViewOfFileEx",
        &[mapping, 1, 0, 2 * GRANULARITY, PAGE, 0],
    );
    assert_ne!(third, 0);
    assert_eq!(guest.memory.read_u8(third + 5).unwrap(), 33);
    assert_eq!(guest.call("UnmapViewOfFile", &[third]), 1);
    assert_eq!(guest.call("UnmapViewOfFile", &[shared]), 1);
    assert_eq!(guest.call("CloseHandle", &[mapping]), 1);
}

#[test]
fn offset_copy_can_straddle_initialized_and_implicit_zero_backing() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let mapping = guest.call(
        "CreateFileMappingA",
        &[INVALID_FILE, 0, 4, 0, 3 * GRANULARITY, 0],
    );
    assert_ne!(mapping, 0);
    let shared = guest.call("MapViewOfFile", &[mapping, 2, 0, 0, GRANULARITY + PAGE]);
    assert_ne!(shared, 0);
    guest
        .memory
        .write_u8(shared + GRANULARITY + 17, 0x56)
        .unwrap();
    assert_eq!(guest.call("UnmapViewOfFile", &[shared]), 1);
    let snapshot = guest.call("MapViewOfFile", &[mapping, 1, 0, GRANULARITY, 0]);
    assert_ne!(snapshot, 0);
    assert_eq!(guest.memory.read_u8(snapshot + 17).unwrap(), 0x56);
    assert_eq!(guest.memory.read_u8(snapshot + PAGE).unwrap(), 0);
    assert_eq!(guest.memory.read_u8(snapshot + GRANULARITY).unwrap(), 0);
    guest.memory.write_u8(snapshot + GRANULARITY, 0x78).unwrap();
    assert_eq!(guest.call("UnmapViewOfFile", &[snapshot]), 1);
    let again = guest.call("MapViewOfFile", &[mapping, 1, 0, GRANULARITY, 0]);
    assert_ne!(again, 0);
    assert_eq!(guest.memory.read_u8(again + 17).unwrap(), 0x56);
    assert_eq!(guest.memory.read_u8(again + GRANULARITY).unwrap(), 0);
    assert_eq!(guest.call("UnmapViewOfFile", &[again]), 1);
    assert_eq!(guest.call("CloseHandle", &[mapping]), 1);
}

#[cfg(target_os = "macos")]
#[test]
fn guest_mapping_budget_rejects_overbooking_and_recovers_on_final_view() {
    use xenora_loader::services::sysinfo::HostCapabilities;
    const MIB: u64 = 1 << 20;
    let capacity = HostCapabilities::detect().physical_memory.unwrap();
    // The production policy covers section capacity only. At most 1 GiB of
    // uninitialized capacity is reserved here and only one 4 KiB view touched.
    let limit = (capacity / 16).min(1024 * MIB);
    assert!(limit >= PAGE);
    let mut guest = Guest::new(IMPORTS, &[]);
    let mut handles = Vec::new();
    let mut remaining = limit;
    while remaining > 0 {
        let size = remaining.min(256 * MIB);
        let mapping = guest.call("CreateFileMappingA", &[INVALID_FILE, 0, 4, 0, size, 0]);
        assert_ne!(mapping, 0, "{size} bytes");
        handles.push((mapping, size));
        remaining -= size;
    }
    assert_eq!(
        guest.call("CreateFileMappingA", &[INVALID_FILE, 0, 4, 0, 1, 0]),
        0
    );
    assert_eq!(guest.error(), 8);
    let (mapping, size) = handles.pop().unwrap();
    assert!(size >= PAGE);
    let view = guest.call("MapViewOfFile", &[mapping, 2, 0, 0, PAGE]);
    assert_ne!(view, 0);
    assert_eq!(guest.call("CloseHandle", &[mapping]), 1);
    assert_eq!(
        guest.call("CreateFileMappingA", &[INVALID_FILE, 0, 4, 0, 1, 0]),
        0
    );
    assert_eq!(guest.error(), 8);
    assert_eq!(guest.call("UnmapViewOfFile", &[view]), 1);
    let recovered = guest.call("CreateFileMappingA", &[INVALID_FILE, 0, 4, 0, size, 0]);
    assert_ne!(recovered, 0);
    assert_eq!(guest.call("CloseHandle", &[recovered]), 1);
    for (handle, _) in handles {
        assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    }
}

#[test]
fn invalid_copy_offsets_and_ranges_fail_without_affecting_mapping() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let mapping = guest.call(
        "CreateFileMappingA",
        &[INVALID_FILE, 0, 4, 0, 2 * GRANULARITY, 0],
    );
    assert_ne!(mapping, 0);
    // Error 87 is the runtime's checked invalid-parameter policy. Native
    // Windows error-code equivalence for these cases remains unverified.
    for (high, low, size) in [
        (0, 1, 1),
        (0, PAGE, 1),
        (0, 2 * GRANULARITY, 0),
        (0, GRANULARITY, GRANULARITY + 1),
        (1, 0, PAGE),
    ] {
        assert_eq!(
            guest.call("MapViewOfFile", &[mapping, 1, high, low, size]),
            0
        );
        assert_eq!(guest.error(), 87);
    }
    let shared_tail = guest.call("MapViewOfFile", &[mapping, 2, 0, GRANULARITY, PAGE]);
    assert_ne!(shared_tail, 0);
    assert_eq!(guest.memory.read_u8(shared_tail).unwrap(), 0);
    assert_eq!(guest.call("UnmapViewOfFile", &[shared_tail]), 1);
    let placed = guest.call(
        "MapViewOfFileEx",
        &[mapping, 1, 0, GRANULARITY, PAGE, 0x4_0000_0000],
    );
    assert_eq!(placed, 0x4_0000_0000);
    assert_eq!(guest.memory.read_u8(placed).unwrap(), 0);
    assert_eq!(guest.call("UnmapViewOfFile", &[placed]), 1);
    assert_eq!(
        guest.call(
            "MapViewOfFileEx",
            &[mapping, 1, 0, GRANULARITY, PAGE, 0x10_1000]
        ),
        0
    );
    assert_eq!(guest.error(), 487);
    let good = guest.call("MapViewOfFile", &[mapping, 1, 0, GRANULARITY, PAGE]);
    assert_ne!(good, 0);
    assert_eq!(guest.memory.read_u8(good).unwrap(), 0);
    assert_eq!(guest.call("UnmapViewOfFile", &[good]), 1);
    assert_eq!(guest.call("CloseHandle", &[mapping]), 1);
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "native footprint probe; run alone"]
fn native_mapping_footprint() {
    use std::mem::MaybeUninit;
    fn footprint() -> u64 {
        let mut usage = MaybeUninit::<libc::rusage_info_v4>::zeroed();
        // SAFETY: libproc writes one RUSAGE_INFO_V4 into this buffer.
        let status = unsafe {
            libc::proc_pid_rusage(
                std::process::id() as i32,
                libc::RUSAGE_INFO_V4,
                usage.as_mut_ptr().cast(),
            )
        };
        assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: the requested structure was populated on success.
        unsafe { usage.assume_init() }.ri_phys_footprint
    }
    const MIB: u64 = 1 << 20;
    const SIZE: u64 = 16 * MIB;
    let mut guest = Guest::new(IMPORTS, &[]);
    let before = footprint();
    let mapping = guest.call("CreateFileMappingA", &[INVALID_FILE, 0, 4, 0, SIZE, 0]);
    assert_ne!(mapping, 0);
    let created = footprint();
    let view = guest.call("MapViewOfFile", &[mapping, 2, 0, 0, 0]);
    assert_ne!(view, 0);
    let mapped = footprint();
    for index in 0..16 {
        assert_eq!(guest.memory.read_u8(view + index * MIB).unwrap(), 0);
        guest
            .memory
            .write_u8(view + index * MIB, index as u8 + 1)
            .unwrap();
    }
    for index in 0..16 {
        assert_eq!(
            guest.memory.read_u8(view + index * MIB).unwrap(),
            index as u8 + 1
        );
    }
    let touched = footprint();
    assert_eq!(guest.call("FlushViewOfFile", &[view, 0]), 1);
    let flushed = footprint();
    assert_eq!(guest.call("UnmapViewOfFile", &[view]), 1);
    assert_eq!(guest.call("CloseHandle", &[mapping]), 1);
    let released = footprint();
    println!(
        "physical footprint bytes before={before}, created={created}, mapped={mapped}, touched={touched}, flushed={flushed}, released={released}"
    );
}
