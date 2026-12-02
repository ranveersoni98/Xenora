// SPDX-License-Identifier: GPL-3.0-or-later

//! Explicit byte-range reconciliation through the real guest mapping imports.
//! Xenora's snapshot model is checked at each service boundary. Unmap/spawn
//! still reconcile entire shared snapshots and do not provide live coherence.

mod support;
use support::Guest;

const KERNEL32: &str = "kernel32.dll";
const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "CreateFileMappingA"),
    (KERNEL32, "MapViewOfFile"),
    (KERNEL32, "FlushViewOfFile"),
    (KERNEL32, "UnmapViewOfFile"),
    (KERNEL32, "CloseHandle"),
    (KERNEL32, "GetLastError"),
];
const PAGE: u64 = 4096;
const INVALID_FILE: u64 = u64::MAX;
const SHARED_WRITE: u64 = 2;
const COPY: u64 = 1;

fn create(guest: &mut Guest, size: u64) -> u64 {
    let handle = guest.call("CreateFileMappingA", &[INVALID_FILE, 0, 4, 0, size, 0]);
    assert_ne!(handle, 0);
    handle
}

fn view(guest: &mut Guest, handle: u64, access: u64, size: u64) -> u64 {
    let address = guest.call("MapViewOfFile", &[handle, access, 0, 0, size]);
    assert_ne!(address, 0);
    address
}

fn read(guest: &Guest, address: u64) -> u8 {
    guest.memory.read_u8(address).unwrap()
}

fn write(guest: &mut Guest, address: u64, value: u8) {
    guest.memory.write_u8(address, value).unwrap();
}

fn unmap(guest: &mut Guest, address: u64) {
    assert_eq!(guest.call("UnmapViewOfFile", &[address]), 1);
}

#[test]
fn explicit_disjoint_flushes_merge_without_copying_stale_bytes() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let handle = create(&mut guest, 3 * PAGE);
    let first = view(&mut guest, handle, SHARED_WRITE, 0);
    let second = view(&mut guest, handle, SHARED_WRITE, 0);
    write(&mut guest, first + 8, 0x11);
    write(&mut guest, first + 9, 0x99); // outside the requested span
    write(&mut guest, second + PAGE + 16, 0x22);
    write(&mut guest, second + 2 * PAGE, 0x88); // outside the requested span
    assert_eq!(guest.call("FlushViewOfFile", &[first + 8, 1]), 1);
    assert_eq!(guest.call("FlushViewOfFile", &[second + PAGE + 16, 1]), 1);
    // Inspect a new snapshot before either stale shared view is unmapped.
    // Full-view synchronization is outside this explicit-range assertion.
    let observed = view(&mut guest, handle, COPY, 0);
    assert_eq!(read(&guest, observed + 8), 0x11);
    assert_eq!(read(&guest, observed + 9), 0);
    assert_eq!(read(&guest, observed + PAGE + 16), 0x22);
    assert_eq!(read(&guest, observed + 2 * PAGE), 0);
    unmap(&mut guest, observed);
    unmap(&mut guest, first);
    unmap(&mut guest, second);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
}

#[test]
fn interior_and_zero_length_flushes_preserve_prefix_and_suffix() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let handle = create(&mut guest, 3 * PAGE);
    let initial = view(&mut guest, handle, SHARED_WRITE, 0);
    write(&mut guest, initial, 0x41);
    write(&mut guest, initial + 3 * PAGE - 1, 0x42);
    unmap(&mut guest, initial);
    let first = view(&mut guest, handle, SHARED_WRITE, 0);
    let second = view(&mut guest, handle, SHARED_WRITE, 0);
    // The range straddles a logical page boundary, with sentinels right before
    // and after it demonstrating Xenora's byte-precise snapshot policy.
    write(&mut guest, first + PAGE - 2, 0xa0);
    write(&mut guest, first + PAGE - 1, 0xa1);
    write(&mut guest, first + PAGE, 0xa2);
    write(&mut guest, first + PAGE + 1, 0xa3);
    assert_eq!(guest.call("FlushViewOfFile", &[first + PAGE - 1, 2]), 1);
    let after_first = view(&mut guest, handle, COPY, 0);
    let mut four = [0; 4];
    guest
        .memory
        .read_bytes(after_first + PAGE - 2, &mut four)
        .unwrap();
    assert_eq!(four, [0, 0xa1, 0xa2, 0]);
    assert_eq!(read(&guest, after_first), 0x41);
    assert_eq!(read(&guest, after_first + 3 * PAGE - 1), 0x42);
    unmap(&mut guest, after_first);
    write(&mut guest, second, 0xb0); // must not reach the prefix
    write(&mut guest, second + 2 * PAGE, 0xb1);
    write(&mut guest, second + 3 * PAGE - 1, 0xb2);
    assert_eq!(guest.call("FlushViewOfFile", &[second + 2 * PAGE, 0]), 1);
    let after_second = view(&mut guest, handle, COPY, 0);
    assert_eq!(read(&guest, after_second), 0x41);
    assert_eq!(read(&guest, after_second + PAGE - 1), 0xa1);
    assert_eq!(read(&guest, after_second + PAGE), 0xa2);
    assert_eq!(read(&guest, after_second + 2 * PAGE), 0xb1);
    assert_eq!(read(&guest, after_second + 3 * PAGE - 1), 0xb2);
    unmap(&mut guest, after_second);
    unmap(&mut guest, first);
    unmap(&mut guest, second);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
}

#[test]
fn invalid_ranges_and_private_flushes_leave_shared_backing_unchanged() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let handle = create(&mut guest, 2 * PAGE + 5);
    let shared = view(&mut guest, handle, SHARED_WRITE, 0);
    let private = view(&mut guest, handle, COPY, 0);
    let last = shared + 2 * PAGE + 4;
    write(&mut guest, last, 0x7a);
    for (address, size) in [(last, 2), (last + 1, 0), (last, u64::MAX)] {
        assert_eq!(guest.call("FlushViewOfFile", &[address, size]), 0);
        assert_eq!(guest.error(), 87); // current Xenora validation policy
    }
    write(&mut guest, private, 0x33);
    write(&mut guest, private + 2 * PAGE + 4, 0x44);
    assert_eq!(guest.call("FlushViewOfFile", &[private, 1]), 1);
    assert_eq!(guest.call("FlushViewOfFile", &[private + 2 * PAGE, 0]), 1);
    let untouched = view(&mut guest, handle, COPY, 0);
    assert_eq!(read(&guest, untouched), 0);
    assert_eq!(read(&guest, untouched + 2 * PAGE + 4), 0);
    unmap(&mut guest, untouched);
    // The final logical byte is in range despite the larger heap page.
    assert_eq!(guest.call("FlushViewOfFile", &[last, 1]), 1);
    let observed = view(&mut guest, handle, COPY, 0);
    assert_eq!(read(&guest, observed + 2 * PAGE + 4), 0x7a);
    assert_eq!(read(&guest, observed), 0);
    unmap(&mut guest, observed);
    unmap(&mut guest, private);
    unmap(&mut guest, shared);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "native footprint measurement; run alone"]
fn bounded_partial_flush_footprint() {
    use std::mem::MaybeUninit;
    fn footprint() -> u64 {
        let mut usage = MaybeUninit::<libc::rusage_info_v4>::zeroed();
        // SAFETY: libproc writes one RUSAGE_INFO_V4 into this buffer.
        let result = unsafe {
            libc::proc_pid_rusage(
                std::process::id() as i32,
                libc::RUSAGE_INFO_V4,
                usage.as_mut_ptr().cast(),
            )
        };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: the requested structure was filled successfully.
        unsafe { usage.assume_init() }.ri_phys_footprint
    }
    let mut guest = Guest::new(IMPORTS, &[]);
    let before = footprint();
    let handle = create(&mut guest, 16 * 1024 * 1024);
    let mapped = view(&mut guest, handle, SHARED_WRITE, 0);
    write(&mut guest, mapped + 64, 0x65);
    let written = footprint();
    assert_eq!(guest.call("FlushViewOfFile", &[mapped + 64, 1]), 1);
    let flushed = footprint();
    let witness = view(&mut guest, handle, COPY, PAGE);
    assert_eq!(read(&guest, witness + 64), 0x65);
    unmap(&mut guest, witness);
    // Full unmap still reconciles the entire shared snapshot.
    unmap(&mut guest, mapped);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    let retired = footprint();
    println!(
        "physical footprint bytes before={before}, written={written}, flushed={flushed}, retired={retired}"
    );
}
