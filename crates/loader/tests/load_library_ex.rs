// SPDX-License-Identifier: GPL-3.0-or-later

//! Original synthetic PE-backed calls through the ARM64 guest engine.
//! Lifecycle expectations follow Microsoft's public LoadLibraryEx and
//! FreeLibrary documentation.

mod support;

use std::sync::Arc;
use support::{Guest, ROUTINES_RVA, SCRATCH, THREAD_A, build_image};
use xenora_loader::module_store::{ProvisionedModuleLocation, ProvisionedModuleStore};
use xenora_loader::services::{MockClock, ServicesState};
use xenora_loader::{ImportRegistry, MemoryPermissions};

const KERNEL32: &str = "kernel32.dll";
const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "LoadLibraryExA"),
    (KERNEL32, "LoadLibraryExW"),
    (KERNEL32, "FreeLibrary"),
    (KERNEL32, "GetModuleHandleA"),
];
const NAME: u64 = SCRATCH;
const WIDE_NAME: u64 = SCRATCH + 0x40;
const REASON: u64 = SCRATCH + 0x100;
const CALLS: u64 = REASON + 4;
const PREFERRED_BASE: u64 = 0x0000_0180_0010_0000;

// DllMain writes its reason and increments a counter in guest-owned scratch
// memory before returning TRUE. This records real callback execution even
// after the fixture DLL itself has been released.
fn dll() -> Vec<u8> {
    let mut code = vec![0x48, 0xb8]; // mov rax, REASON
    code.extend_from_slice(&REASON.to_le_bytes());
    code.extend_from_slice(&[
        0x89, 0x10, // mov [rax], edx
        0x83, 0x40, 0x04, 0x01, // add dword ptr [rax+4], 1
        0xb8, 1, 0, 0, 0,    // mov eax, 1
        0xc3, // ret
    ]);
    let (mut image, _) = build_image(&[], &[code]);
    image[0x96..0x98].copy_from_slice(&0x2000u16.to_le_bytes());
    image[0xa8..0xac].copy_from_slice(&ROUTINES_RVA.to_le_bytes());
    image[0xb0..0xb8].copy_from_slice(&PREFERRED_BASE.to_le_bytes());
    image
}

#[test]
fn zero_flags_runs_attach_and_detach_while_data_views_do_not() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let mut store = ProvisionedModuleStore::new();
    store
        .insert_at(
            ProvisionedModuleLocation::System,
            "callbacks.dll",
            dll(),
            &ImportRegistry::new(),
        )
        .unwrap();
    state.set_provisioned_modules(store);
    let mut guest = Guest::with_state(IMPORTS, &[], state);
    guest
        .memory
        .map_region(THREAD_A, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    guest
        .memory
        .write_u64(THREAD_A + 0x58, THREAD_A + 0x800)
        .unwrap();
    guest.memory.write_bytes(NAME, b"callbacks.dll\0").unwrap();
    for (index, unit) in "callbacks.dll".encode_utf16().chain([0]).enumerate() {
        guest
            .memory
            .write_u16(WIDE_NAME + 2 * index as u64, unit)
            .unwrap();
    }

    let data = guest.call("LoadLibraryExW", &[WIDE_NAME, 0, 0x800 | 0x20]);
    assert_eq!(data & 3, 2);
    assert_eq!(guest.call("GetModuleHandleA", &[NAME]), 0);
    assert_eq!(guest.memory.read_u32(CALLS).unwrap(), 0);

    let executable = guest.call("LoadLibraryExA", &[NAME, 0, 0]);
    assert_eq!(executable, PREFERRED_BASE);
    assert_eq!(guest.memory.read_u32(REASON).unwrap(), 1);
    assert_eq!(guest.memory.read_u32(CALLS).unwrap(), 1);
    assert_eq!(
        guest.call("LoadLibraryExW", &[WIDE_NAME, 0, 0x2]),
        executable
    );
    assert_eq!(guest.memory.read_u32(CALLS).unwrap(), 1);
    assert_eq!(guest.call("FreeLibrary", &[data]), 1);
    assert_eq!(guest.call("FreeLibrary", &[executable]), 1);
    assert_eq!(guest.memory.read_u32(CALLS).unwrap(), 1);
    assert_eq!(guest.call("FreeLibrary", &[executable]), 1);
    assert_eq!(guest.memory.read_u32(REASON).unwrap(), 0);
    assert_eq!(guest.memory.read_u32(CALLS).unwrap(), 2);
    assert_eq!(guest.call("GetModuleHandleA", &[NAME]), 0);
}

#[test]
fn scoped_search_applies_to_fresh_dependencies_but_reuses_resident_ones() {
    const CHAIN: &[u8] = include_bytes!("../../../fixtures/pe/multidll/xenora_chain.dll");
    const MATH: &[u8] = include_bytes!("../../../fixtures/pe/multidll/xenora_math.dll");
    const MATH_NAME: u64 = SCRATCH + 0x80;

    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let mut store = ProvisionedModuleStore::new();
    let registry = ImportRegistry::new();
    store.insert("xenora_chain.dll", CHAIN, &registry).unwrap();
    store
        .insert_at(
            ProvisionedModuleLocation::System,
            "xenora_math.dll",
            MATH,
            &registry,
        )
        .unwrap();
    state.set_provisioned_modules(store);
    let mut guest = Guest::with_state(IMPORTS, &[], state);
    guest
        .memory
        .map_region(THREAD_A, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    guest
        .memory
        .map_region(THREAD_A + 0x1000, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    guest
        .memory
        .write_u64(THREAD_A + 0x58, THREAD_A + 0x1000)
        .unwrap();
    guest
        .memory
        .write_bytes(NAME, b"xenora_chain.dll\0")
        .unwrap();
    guest
        .memory
        .write_bytes(MATH_NAME, b"xenora_math.dll\0")
        .unwrap();

    assert_eq!(guest.call("LoadLibraryExA", &[NAME, 0, 0x200]), 0);
    assert_eq!(guest.call("GetModuleHandleA", &[NAME]), 0);
    assert_eq!(guest.call("GetModuleHandleA", &[MATH_NAME]), 0);

    let math = guest.call("LoadLibraryExA", &[MATH_NAME, 0, 0x800]);
    assert_ne!(math, 0);
    let chain = guest.call("LoadLibraryExA", &[NAME, 0, 0x200]);
    assert_ne!(chain, 0);
    assert_eq!(guest.call("GetModuleHandleA", &[MATH_NAME]), math);
    assert_eq!(guest.call("FreeLibrary", &[math]), 1);
    assert_eq!(guest.call("GetModuleHandleA", &[MATH_NAME]), math);
    assert_eq!(guest.call("FreeLibrary", &[chain]), 1);
    assert_eq!(guest.call("GetModuleHandleA", &[NAME]), 0);
    assert_eq!(guest.call("GetModuleHandleA", &[MATH_NAME]), 0);

    let chain = guest.call("LoadLibraryExA", &[NAME, 0, 0x1000]);
    assert_ne!(chain, 0);
    assert_ne!(guest.call("GetModuleHandleA", &[MATH_NAME]), 0);
    assert_eq!(guest.call("FreeLibrary", &[chain]), 1);
    assert_eq!(guest.call("GetModuleHandleA", &[MATH_NAME]), 0);
}
