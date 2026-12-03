// SPDX-License-Identifier: GPL-3.0-or-later

//! Production import-table acceptance for the outstanding Win32 memory
//! lifecycle. These witnesses deliberately express the target behavior; the
//! draft containing them must remain unmerged until runtime integration passes.
//! Expected constants and ABI layouts are from public Microsoft Learn.

mod support;
use support::{Guest, SCRATCH, THREAD_A, THREAD_B, routine};
use xenora_loader::cpu::{ExitReason, Register};
use xenora_loader::memory::MemoryError;

const KERNEL32: &str = "kernel32.dll";
const PAGE: u64 = 4096;
const GRANULARITY: u64 = 65536;
const MEM_COMMIT: u64 = 0x1000;
const MEM_RESERVE: u64 = 0x2000;
const MEM_DECOMMIT: u64 = 0x4000;
const MEM_RELEASE: u64 = 0x8000;
const MEM_FREE: u32 = 0x10000;
const MEM_PRIVATE: u32 = 0x20000;
const MEM_MAPPED: u32 = 0x40000;
const PAGE_READONLY: u64 = 0x02;
const PAGE_READWRITE: u64 = 0x04;
const PAGE_GUARD: u64 = 0x100;
const FILE_MAP_COPY: u64 = 1;
const FILE_MAP_WRITE: u64 = 2;
const FILE_MAP_READ: u64 = 4;
const INVALID_FILE: u64 = u64::MAX;

const VIRTUAL_IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "VirtualAlloc"),
    (KERNEL32, "VirtualFree"),
    (KERNEL32, "VirtualQuery"),
    (KERNEL32, "VirtualProtect"),
];
const VIRTUAL2_IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "VirtualAlloc2"),
    (KERNEL32, "VirtualFree"),
    (KERNEL32, "VirtualQuery"),
];
const MAPPING_IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "CreateFileMappingA"),
    (KERNEL32, "MapViewOfFile"),
    (KERNEL32, "MapViewOfFileEx"),
    (KERNEL32, "FlushViewOfFile"),
    (KERNEL32, "UnmapViewOfFile"),
    (KERNEL32, "CloseHandle"),
    (KERNEL32, "VirtualQuery"),
];
const FILE_IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "CreateFileA"),
    (KERNEL32, "WriteFile"),
    (KERNEL32, "ReadFile"),
    (KERNEL32, "SetFilePointerEx"),
    (KERNEL32, "CreateFileMappingA"),
    (KERNEL32, "MapViewOfFile"),
    (KERNEL32, "FlushViewOfFile"),
    (KERNEL32, "UnmapViewOfFile"),
    (KERNEL32, "CloseHandle"),
];

#[derive(Debug)]
struct BasicInformation {
    base: u64,
    allocation: u64,
    allocation_protection: u32,
    size: u64,
    state: u32,
    protection: u32,
    kind: u32,
}

fn query(guest: &mut Guest, address: u64) -> BasicInformation {
    let output = SCRATCH + 0x100;
    guest.memory.write_bytes(output, &[0xa5; 48]).unwrap();
    assert_eq!(guest.call("VirtualQuery", &[address, output, 48]), 48);
    BasicInformation {
        base: guest.u64_at(output),
        allocation: guest.u64_at(output + 8),
        allocation_protection: guest.u32_at(output + 16),
        size: guest.u64_at(output + 24),
        state: guest.u32_at(output + 32),
        protection: guest.u32_at(output + 36),
        kind: guest.u32_at(output + 40),
    }
}

// Original x86-64 test routines. The pointer is read from the scratch page;
// no host pointer is ever used as a guest address. The load and store operate
// through the ordinary translated checked guest-memory access path.
fn byte_routines() -> Vec<Vec<u8>> {
    let mut prefix = vec![0x48, 0xb8]; // mov rax, imm64
    prefix.extend_from_slice(&SCRATCH.to_le_bytes());
    prefix.extend_from_slice(&[0x48, 0x8b, 0x00]); // mov rax, [rax]
    let mut load = prefix.clone();
    load.extend_from_slice(&[0x0f, 0xb6, 0x00, 0xf4]); // movzx eax, byte [rax]; hlt
    let mut store = prefix;
    store.extend_from_slice(&[0xc6, 0x00, 0x6d, 0xf4]); // mov byte [rax], 0x6d; hlt
    vec![load, store]
}

fn guest_load(guest: &mut Guest, address: u64) -> (u64, ExitReason) {
    guest.memory.write_u64(SCRATCH, address).unwrap();
    let (cpu, reason) = guest.execute(routine(0), 32);
    (cpu.get(Register::Rax), reason)
}

fn guest_store(guest: &mut Guest, address: u64) -> ExitReason {
    guest.memory.write_u64(SCRATCH, address).unwrap();
    let (_, reason) = guest.execute(routine(1), 32);
    reason
}

#[test]
fn positive_control_combined_allocation_and_protection_use_guest_code() {
    let mut guest = Guest::new(VIRTUAL_IMPORTS, &byte_routines());
    let base = guest.call(
        "VirtualAlloc",
        &[0, 2 * PAGE, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE],
    );
    assert_ne!(base, 0);
    assert_eq!(guest_store(&mut guest, base), ExitReason::Halt);
    assert_eq!(guest_load(&mut guest, base), (0x6d, ExitReason::Halt));
    let info = query(&mut guest, base);
    assert_eq!(info.state, MEM_COMMIT as u32);
    assert_eq!(info.kind, MEM_PRIVATE);
    assert_eq!(info.allocation, base);
    let old = SCRATCH + 0x200;
    assert_eq!(
        guest.call("VirtualProtect", &[base, PAGE, PAGE_READONLY, old]),
        1
    );
    assert_eq!(guest.u32_at(old), PAGE_READWRITE as u32);
    assert_eq!(
        guest_store(&mut guest, base),
        ExitReason::MemoryFault(MemoryError::PermissionViolation {
            address: base,
            required: "write"
        })
    );
    assert_eq!(guest_load(&mut guest, base), (0x6d, ExitReason::Halt));
    assert_eq!(guest.call("VirtualFree", &[base, 0, MEM_RELEASE]), 1);
    assert!(guest.memory.read_u8(base).is_err());
}

#[cfg(target_os = "macos")]
fn physical_footprint() -> u64 {
    use std::mem::MaybeUninit;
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
    // SAFETY: the requested structure was populated on success.
    unsafe { usage.assume_init() }.ri_phys_footprint
}

#[test]
fn reserve_commit_decommit_query_and_release_track_original_allocation() {
    let mut guest = Guest::new(VIRTUAL_IMPORTS, &byte_routines());
    // The logical reservation is large; only two pages are committed/touched.
    let bytes = 1 << 30;
    #[cfg(target_os = "macos")]
    let before = physical_footprint();
    let base = guest.call("VirtualAlloc", &[0, bytes, MEM_RESERVE, PAGE_READWRITE]);
    assert_ne!(
        base, 0,
        "reserve-only must succeed without committing payload"
    );
    assert!(base.is_multiple_of(GRANULARITY));
    #[cfg(target_os = "macos")]
    {
        let after = physical_footprint();
        println!("1 GiB reserve-only: footprint before={before}, after={after}");
        // Allow 64 MiB of process overhead; reject physical materialization of
        // the logical GiB. This is a local footprint observation, not a page
        // allocator accounting claim.
        assert!(after.saturating_sub(before) < 64 * 1024 * 1024);
    }
    let reserved = query(&mut guest, base);
    assert_eq!(reserved.base, base);
    assert_eq!(reserved.allocation, base);
    assert_eq!(reserved.allocation_protection, PAGE_READWRITE as u32);
    assert_eq!(reserved.size, bytes);
    assert_eq!(reserved.state, MEM_RESERVE as u32);
    assert!(guest.memory.read_u8(base).is_err());
    assert!(guest.memory.write_u8(base, 1).is_err());

    let first = base + 3 * PAGE;
    let second = first + PAGE;
    assert_eq!(
        guest.call(
            "VirtualAlloc",
            &[first + 17, PAGE, MEM_COMMIT, PAGE_READWRITE]
        ),
        first
    );
    let committed = query(&mut guest, first + 17);
    assert_eq!(committed.base, first);
    assert_eq!(committed.allocation, base);
    assert_eq!(committed.allocation_protection, PAGE_READWRITE as u32);
    assert_eq!(committed.size, 2 * PAGE);
    assert_eq!(committed.state, MEM_COMMIT as u32);
    assert_eq!(committed.protection, PAGE_READWRITE as u32);
    assert_eq!(committed.kind, MEM_PRIVATE);
    assert_eq!(guest_load(&mut guest, first), (0, ExitReason::Halt));
    assert_eq!(guest_load(&mut guest, second), (0, ExitReason::Halt));
    assert_eq!(guest_store(&mut guest, first), ExitReason::Halt);
    assert_eq!(guest_store(&mut guest, second), ExitReason::Halt);
    assert_eq!(
        guest.call("VirtualAlloc", &[first, PAGE, MEM_COMMIT, PAGE_READWRITE]),
        first
    );
    assert_eq!(guest_load(&mut guest, first), (0x6d, ExitReason::Halt));

    assert_eq!(guest.call("VirtualFree", &[first + 1, 1, MEM_DECOMMIT]), 1);
    assert_eq!(query(&mut guest, first).state, MEM_RESERVE as u32);
    assert!(guest.memory.read_u8(first).is_err());
    assert_eq!(query(&mut guest, second).state, MEM_COMMIT as u32);
    assert_eq!(guest_load(&mut guest, second), (0x6d, ExitReason::Halt));
    assert_eq!(
        guest.call("VirtualAlloc", &[first, PAGE, MEM_COMMIT, PAGE_READWRITE]),
        first
    );
    assert_eq!(guest_load(&mut guest, first), (0, ExitReason::Halt));
    // Releasing from an interior page or with a nonzero size must fail.
    assert_eq!(guest.call("VirtualFree", &[first, 0, MEM_RELEASE]), 0);
    assert_eq!(guest.call("VirtualFree", &[base, bytes, MEM_RELEASE]), 0);
    assert_eq!(query(&mut guest, first).state, MEM_COMMIT as u32);
    assert_eq!(guest_load(&mut guest, second), (0x6d, ExitReason::Halt));
    assert_eq!(guest.call("VirtualFree", &[base, 0, MEM_RELEASE]), 1);
    assert_eq!(query(&mut guest, first).state, MEM_FREE);
    assert!(guest.memory.read_u8(first).is_err());
}

#[test]
fn virtualalloc2_honors_address_requirements_and_recovers_after_refusal() {
    let mut guest = Guest::new(VIRTUAL2_IMPORTS, &[]);
    // Public x64 MEM_EXTENDED_PARAMETER is a 16-byte type/value pair;
    // MemExtendedParameterAddressRequirements = 1. Its target has three
    // pointer-sized members, and HighestEndingAddress is inclusive.
    let parameter = SCRATCH + 0x200;
    let requirements = SCRATCH + 0x220;
    let lower = 0x4_0000_0000u64;
    let highest = lower + 0x1ffff;
    guest.memory.write_u64(parameter, 1).unwrap();
    guest.memory.write_u64(parameter + 8, requirements).unwrap();
    guest.memory.write_u64(requirements, lower).unwrap();
    guest.memory.write_u64(requirements + 8, highest).unwrap();
    guest.memory.write_u64(requirements + 16, 0x30000).unwrap();
    let args = [
        0,
        0,
        2 * PAGE,
        MEM_RESERVE | MEM_COMMIT,
        PAGE_READWRITE,
        parameter,
        1,
    ];
    assert_eq!(
        guest.call("VirtualAlloc2", &args),
        0,
        "non-power-of-two alignment must fail"
    );
    assert_eq!(query(&mut guest, lower).state, MEM_FREE);
    guest
        .memory
        .write_u64(requirements + 16, 2 * GRANULARITY)
        .unwrap();
    let base = guest.call("VirtualAlloc2", &args);
    assert_eq!(
        base, lower,
        "only one aligned slot fits the requested range"
    );
    assert!(base + 2 * PAGE - 1 <= highest);
    assert!(base.is_multiple_of(2 * GRANULARITY));
    assert_eq!(query(&mut guest, base).state, MEM_COMMIT as u32);
    assert_eq!(guest.memory.read_u8(base).unwrap(), 0);
    assert_eq!(guest.call("VirtualFree", &[base, 0, MEM_RELEASE]), 1);
}

#[test]
fn guard_is_consumed_by_a_guest_access_on_one_page_only() {
    let mut guest = Guest::new(VIRTUAL_IMPORTS, &byte_routines());
    let base = guest.call(
        "VirtualAlloc",
        &[0, 2 * PAGE, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE],
    );
    assert_ne!(base, 0);
    assert_eq!(guest_store(&mut guest, base), ExitReason::Halt);
    assert_eq!(guest_store(&mut guest, base + PAGE), ExitReason::Halt);
    assert_eq!(guest_load(&mut guest, base), (0x6d, ExitReason::Halt));
    let old = SCRATCH + 0x200;
    assert_eq!(
        guest.call(
            "VirtualProtect",
            &[base, 2 * PAGE, PAGE_READWRITE | PAGE_GUARD, old]
        ),
        1
    );
    assert_eq!(guest.u32_at(old), PAGE_READWRITE as u32);
    assert_eq!(
        query(&mut guest, base).protection,
        (PAGE_READWRITE | PAGE_GUARD) as u32
    );
    // This low-level DBT witness validates one-shot consumption via the
    // existing checked memory-fault boundary, not the guest SEH status code.
    assert!(matches!(
        guest_load(&mut guest, base).1,
        ExitReason::MemoryFault(_)
    ));
    assert_eq!(query(&mut guest, base).protection, PAGE_READWRITE as u32);
    assert_eq!(
        query(&mut guest, base + PAGE).protection,
        (PAGE_READWRITE | PAGE_GUARD) as u32
    );
    assert_eq!(guest_load(&mut guest, base), (0x6d, ExitReason::Halt));
    assert!(matches!(
        guest_load(&mut guest, base + PAGE).1,
        ExitReason::MemoryFault(_)
    ));
    assert_eq!(
        guest_load(&mut guest, base + PAGE),
        (0x6d, ExitReason::Halt)
    );
    assert_eq!(guest.call("VirtualFree", &[base, 0, MEM_RELEASE]), 1);
}

fn anonymous_mapping(guest: &mut Guest, size: u64) -> u64 {
    let handle = guest.call(
        "CreateFileMappingA",
        &[
            INVALID_FILE,
            0,
            PAGE_READWRITE,
            size >> 32,
            size as u32 as u64,
            0,
        ],
    );
    assert_ne!(handle, 0);
    handle
}

fn mapped_view(guest: &mut Guest, handle: u64, access: u64, offset: u64, length: u64) -> u64 {
    let address = guest.call(
        "MapViewOfFile",
        &[handle, access, offset >> 32, offset as u32 as u64, length],
    );
    assert_ne!(address, 0, "map offset {offset:#x}");
    address
}

fn close(guest: &mut Guest, handle: u64) {
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
}

fn unmap(guest: &mut Guest, address: u64) {
    assert_eq!(guest.call("UnmapViewOfFile", &[address]), 1);
}

#[test]
fn two_shared_views_are_live_across_interleaved_guest_tebs() {
    let mut guest = Guest::new(MAPPING_IMPORTS, &byte_routines());
    let handle = anonymous_mapping(&mut guest, 2 * PAGE);
    guest.on(THREAD_A);
    let first = mapped_view(&mut guest, handle, FILE_MAP_WRITE, 0, 0);
    guest.on(THREAD_B);
    let second = mapped_view(&mut guest, handle, FILE_MAP_WRITE, 0, 0);
    guest.on(THREAD_A);
    assert_eq!(guest_store(&mut guest, first + 17), ExitReason::Halt);
    guest.on(THREAD_B);
    assert_eq!(
        guest_load(&mut guest, second + 17),
        (0x6d, ExitReason::Halt)
    );
    assert_eq!(guest_store(&mut guest, second + PAGE), ExitReason::Halt);
    guest.on(THREAD_A);
    assert_eq!(
        guest_load(&mut guest, first + PAGE),
        (0x6d, ExitReason::Halt)
    );
    assert_eq!(query(&mut guest, first).kind, MEM_MAPPED);
    close(&mut guest, handle);
    unmap(&mut guest, first);
    unmap(&mut guest, second);
}

#[test]
fn aligned_shared_offsets_alias_and_copy_on_write_is_page_local() {
    let mut guest = Guest::new(MAPPING_IMPORTS, &[]);
    let handle = anonymous_mapping(&mut guest, 3 * GRANULARITY);
    let full = mapped_view(&mut guest, handle, FILE_MAP_WRITE, 0, 0);
    let tail = mapped_view(&mut guest, handle, FILE_MAP_WRITE, GRANULARITY, 0);
    let private = mapped_view(&mut guest, handle, FILE_MAP_COPY, GRANULARITY, 2 * PAGE);
    guest.memory.write_u8(full + GRANULARITY + 5, 0x31).unwrap();
    assert_eq!(guest.memory.read_u8(tail + 5).unwrap(), 0x31);
    assert_eq!(guest.memory.read_u8(private + 5).unwrap(), 0x31);
    guest.memory.write_u8(private + 6, 0x42).unwrap();
    guest.memory.write_u8(tail + 5, 0x53).unwrap();
    guest.memory.write_u8(tail + PAGE, 0x64).unwrap();
    assert_eq!(guest.memory.read_u8(private + 5).unwrap(), 0x31);
    assert_eq!(guest.memory.read_u8(private + 6).unwrap(), 0x42);
    assert_eq!(guest.memory.read_u8(full + GRANULARITY + 6).unwrap(), 0);
    assert_eq!(guest.memory.read_u8(private + PAGE).unwrap(), 0x64);
    // Existing Xenora policy reports success for a private flush; no private
    // page may reach the shared backing.
    assert_eq!(guest.call("FlushViewOfFile", &[private, 0]), 1);
    assert_eq!(guest.memory.read_u8(tail + 6).unwrap(), 0);
    unmap(&mut guest, private);
    unmap(&mut guest, tail);
    unmap(&mut guest, full);
    close(&mut guest, handle);
}

#[test]
fn placed_views_use_exact_aligned_address_and_recover_after_unmap() {
    let mut guest = Guest::new(MAPPING_IMPORTS, &[]);
    let handle = anonymous_mapping(&mut guest, GRANULARITY);
    let base = 0x4_0000_0000;
    let args = [handle, FILE_MAP_WRITE, 0, 0, PAGE, base];
    assert_eq!(guest.call("MapViewOfFileEx", &args), base);
    assert_eq!(
        guest.call("MapViewOfFileEx", &args),
        0,
        "occupied placement must fail"
    );
    assert_eq!(
        guest.call(
            "MapViewOfFileEx",
            &[handle, FILE_MAP_WRITE, 0, 0, PAGE, base + PAGE]
        ),
        0
    );
    unmap(&mut guest, base);
    assert_eq!(guest.call("MapViewOfFileEx", &args), base);
    unmap(&mut guest, base);
    close(&mut guest, handle);
}

#[test]
fn read_only_view_enforces_permission_on_guest_access() {
    let mut guest = Guest::new(MAPPING_IMPORTS, &byte_routines());
    let handle = anonymous_mapping(&mut guest, PAGE);
    let writable = mapped_view(&mut guest, handle, FILE_MAP_WRITE, 0, PAGE);
    assert_eq!(guest_store(&mut guest, writable), ExitReason::Halt);
    assert_eq!(guest.call("FlushViewOfFile", &[writable, 0]), 1);
    let readonly = mapped_view(&mut guest, handle, FILE_MAP_READ, 0, PAGE);
    assert_eq!(guest_load(&mut guest, readonly), (0x6d, ExitReason::Halt));
    assert_eq!(
        guest_store(&mut guest, readonly),
        ExitReason::MemoryFault(MemoryError::PermissionViolation {
            address: readonly,
            required: "write"
        })
    );
    assert_eq!(query(&mut guest, readonly).protection, PAGE_READONLY as u32);
    unmap(&mut guest, readonly);
    unmap(&mut guest, writable);
    close(&mut guest, handle);
}

const PATH: u64 = SCRATCH + 0x40;
const BUFFER: u64 = SCRATCH + 0x100;
const COUNT: u64 = SCRATCH + 0x200;

fn open_file(guest: &mut Guest, disposition: u64) -> u64 {
    let handle = guest.call(
        "CreateFileA",
        &[PATH, 0xc000_0000, 3, 0, disposition, 0x80, 0],
    );
    assert_ne!(handle, INVALID_FILE);
    assert_ne!(handle, 0);
    handle
}

fn seek(guest: &mut Guest, file: u64, offset: u64) {
    assert_eq!(
        guest.call("SetFilePointerEx", &[file, offset, COUNT + 8, 0]),
        1
    );
    assert_eq!(guest.u64_at(COUNT + 8), offset);
}

fn read_file(guest: &mut Guest, file: u64, expected: &[u8]) {
    guest.memory.write_bytes(BUFFER, &[0xa5; 16]).unwrap();
    assert_eq!(
        guest.call("ReadFile", &[file, BUFFER, expected.len() as u64, COUNT, 0]),
        1
    );
    assert_eq!(guest.u32_at(COUNT), expected.len() as u32);
    let mut bytes = vec![0; expected.len()];
    guest.memory.read_bytes(BUFFER, &mut bytes).unwrap();
    assert_eq!(bytes, expected);
}

fn persistent_offset_witness(offset: u64) {
    let mut guest = Guest::new(FILE_IMPORTS, &[]);
    guest
        .memory
        .write_bytes(PATH, b"C:\\advanced-memory-contract.bin\0")
        .unwrap();
    let file = open_file(&mut guest, 2); // CREATE_ALWAYS
    guest.memory.write_bytes(BUFFER, b"seed").unwrap();
    assert_eq!(guest.call("WriteFile", &[file, BUFFER, 4, COUNT, 0]), 1);
    let size = offset + PAGE;
    let mapping = guest.call(
        "CreateFileMappingA",
        &[file, 0, PAGE_READWRITE, size >> 32, size as u32 as u64, 0],
    );
    assert_ne!(mapping, 0, "file-backed section of logical size {size:#x}");
    let shared = mapped_view(&mut guest, mapping, FILE_MAP_WRITE, offset, PAGE);
    guest.memory.write_bytes(shared + 11, b"data").unwrap();
    assert_eq!(guest.call("FlushViewOfFile", &[shared + 11, 4]), 1);
    let private = mapped_view(&mut guest, mapping, FILE_MAP_COPY, offset, PAGE);
    let mut bytes = [0; 4];
    guest.memory.read_bytes(private + 11, &mut bytes).unwrap();
    assert_eq!(&bytes, b"data");
    guest.memory.write_bytes(private + 11, b"copy").unwrap();
    assert_eq!(guest.call("FlushViewOfFile", &[private + 11, 4]), 1);
    unmap(&mut guest, private);
    unmap(&mut guest, shared);
    close(&mut guest, mapping);
    close(&mut guest, file);
    let reopened = open_file(&mut guest, 3); // OPEN_EXISTING
    read_file(&mut guest, reopened, b"seed");
    seek(&mut guest, reopened, offset + 11);
    read_file(&mut guest, reopened, b"data");
    close(&mut guest, reopened);
}

#[test]
fn reopening_guest_file_sees_shared_but_not_private_mapped_writes() {
    persistent_offset_witness(GRANULARITY);
}

#[test]
#[ignore = "4 GiB logical file witness; run separately after verifying sparse backing"]
fn sparse_file_backed_mapping_preserves_bits_above_four_gibibytes() {
    // One logical page above 4 GiB, with a four-byte write. This witness
    // requires sparse file backing; production must not allocate a dense gap.
    persistent_offset_witness((1 << 32) + GRANULARITY);
}
