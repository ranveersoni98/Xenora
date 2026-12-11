// SPDX-License-Identifier: GPL-3.0-or-later

//! Original synthetic PE-backed calls through the ARM64 guest engine.
//! Lifecycle expectations follow Microsoft's public LoadLibraryEx and
//! FreeLibrary documentation.

mod support;

use std::sync::Arc;
use support::{Guest, ROUTINES_RVA, SCRATCH, THREAD_A, build_image};
use xenora_loader::module_store::{ProvisionedModuleLocation, ProvisionedModuleStore};
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::{ImportRegistry, MemoryPermissions, ModuleStoreError};

const KERNEL32: &str = "kernel32.dll";
const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "LoadLibraryExA"),
    (KERNEL32, "LoadLibraryExW"),
    (KERNEL32, "FreeLibrary"),
    (KERNEL32, "GetModuleHandleA"),
    (KERNEL32, "GetLastError"),
    (KERNEL32, "GetProcAddress"),
    (
        "api-ms-win-core-libraryloader-l1-2-0.dll",
        "DisableThreadLibraryCalls",
    ),
    ("xgameruntime.dll", "XAsyncGetStatus"),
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

/// Original byte-built DLL with one PE export and a real DllMain. The
/// export's code returns 42, distinct from any synthetic service result.
fn runtime_image(export: &str, attach_succeeds: bool) -> Vec<u8> {
    const EXPORT_RVA: u32 = 0x13000;
    const EXPORT_RAW: usize = 0x5200;
    let mut entry = vec![0xb8, u8::from(attach_succeeds), 0, 0, 0, 0xc3];
    entry.resize(64, 0x90);
    let (mut image, _) = build_image(&[], &[entry, vec![0xb8, 42, 0, 0, 0, 0xf4]]);
    image[0x96..0x98].copy_from_slice(&0x2000u16.to_le_bytes());
    image[0xa8..0xac].copy_from_slice(&ROUTINES_RVA.to_le_bytes());
    image[0xb0..0xb8].copy_from_slice(&PREFERRED_BASE.to_le_bytes());
    image[0x108..0x10c].copy_from_slice(&EXPORT_RVA.to_le_bytes());
    image[0x10c..0x110].copy_from_slice(&0x200u32.to_le_bytes());
    let put = |image: &mut [u8], offset: usize, value: u32| {
        image[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    };
    put(&mut image, EXPORT_RAW + 12, EXPORT_RVA + 0x80);
    put(&mut image, EXPORT_RAW + 16, 1);
    put(&mut image, EXPORT_RAW + 20, 1);
    put(&mut image, EXPORT_RAW + 24, 1);
    put(&mut image, EXPORT_RAW + 28, EXPORT_RVA + 0x40);
    put(&mut image, EXPORT_RAW + 32, EXPORT_RVA + 0x50);
    put(&mut image, EXPORT_RAW + 36, EXPORT_RVA + 0x60);
    put(&mut image, EXPORT_RAW + 0x40, ROUTINES_RVA + 64);
    put(&mut image, EXPORT_RAW + 0x50, EXPORT_RVA + 0xa0);
    image[EXPORT_RAW + 0x80..EXPORT_RAW + 0x80 + 17].copy_from_slice(b"xgameruntime.dll\0");
    image[EXPORT_RAW + 0xa0..EXPORT_RAW + 0xa0 + export.len()].copy_from_slice(export.as_bytes());
    image
}

#[test]
fn missing_provisioned_module_and_unsupported_flags_report_distinct_errors() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let mut guest = Guest::with_state(IMPORTS, &[], state);
    guest.memory.write_bytes(NAME, b"missing.dll\0").unwrap();

    assert_eq!(guest.call("LoadLibraryExA", &[NAME, 0, 0]), 0);
    assert_eq!(guest.call("GetLastError", &[]), 126);
    assert_eq!(guest.call("LoadLibraryExA", &[NAME, 0, 0x4]), 0);
    assert_eq!(guest.call("GetLastError", &[]), 50);
}

#[test]
fn gaming_runtime_service_identity_cannot_be_replaced_by_a_provisioned_image() {
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    let mut store = ProvisionedModuleStore::new();
    let error = store
        .insert_at(
            ProvisionedModuleLocation::System,
            "xgameruntime.dll",
            dll(),
            &registry,
        )
        .expect_err("service module ownership must remain unambiguous");
    assert!(matches!(
        error,
        ModuleStoreError::ServiceNameCollision { .. }
    ));
    assert!(store.is_empty());
}

#[test]
fn explicit_runtime_image_owns_its_handle_exports_and_unload() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let mut registry = ImportRegistry::new();
    register_standard_services(
        &mut registry,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    let mut store = ProvisionedModuleStore::new();
    store
        .insert_runtime_image(
            "xgameruntime.dll".to_owned(),
            runtime_image("XAsyncGetStatus", true),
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
        .write_u64(THREAD_A + 0x58, THREAD_A + 0x800)
        .unwrap();
    guest
        .memory
        .write_bytes(NAME, b"xgameruntime.dll\0")
        .unwrap();
    for (index, unit) in "xgameruntime.dll".encode_utf16().chain([0]).enumerate() {
        guest
            .memory
            .write_u16(WIDE_NAME + 2 * index as u64, unit)
            .unwrap();
    }
    guest
        .memory
        .write_bytes(SCRATCH + 0x180, b"XAsyncGetStatus\0")
        .unwrap();

    let handle = guest.call("LoadLibraryExW", &[WIDE_NAME, 0, 0x800]);
    assert_eq!(handle, PREFERRED_BASE);
    assert_eq!(guest.call("DisableThreadLibraryCalls", &[handle]), 1);
    let export = guest.call("GetProcAddress", &[handle, SCRATCH + 0x180]);
    assert_eq!(export, handle + u64::from(ROUTINES_RVA) + 64);
    let (cpu, exit) = guest.execute(export, 20);
    assert_eq!(exit, xenora_loader::cpu::ExitReason::Halt);
    assert_eq!(cpu.get(xenora_loader::cpu::Register::Rax), 42);
    assert_eq!(guest.call("XAsyncGetStatus", &[0, 0]), 0x8007_0057);
    assert_eq!(guest.call("FreeLibrary", &[handle]), 1);
    assert_eq!(guest.call("GetModuleHandleA", &[NAME]), 0);
}

#[test]
fn explicit_runtime_image_failed_attach_rolls_back_the_module() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let mut registry = ImportRegistry::new();
    register_standard_services(
        &mut registry,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    let mut store = ProvisionedModuleStore::new();
    store
        .insert_runtime_image(
            "xgameruntime.dll".to_owned(),
            runtime_image("ImageOnly", false),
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
        .write_u64(THREAD_A + 0x58, THREAD_A + 0x800)
        .unwrap();
    guest
        .memory
        .write_bytes(NAME, b"xgameruntime.dll\0")
        .unwrap();
    for (index, unit) in "xgameruntime.dll".encode_utf16().chain([0]).enumerate() {
        guest
            .memory
            .write_u16(WIDE_NAME + 2 * index as u64, unit)
            .unwrap();
    }

    assert_eq!(guest.call("LoadLibraryExW", &[WIDE_NAME, 0, 0x800]), 0);
    assert_eq!(guest.call("GetLastError", &[]), 1114);
    assert_eq!(guest.call("GetModuleHandleA", &[NAME]), 0);
    assert_eq!(guest.call("LoadLibraryExW", &[WIDE_NAME, 0, 0x800]), 0);
    assert_eq!(guest.call("GetLastError", &[]), 1114);
}

#[test]
fn missing_image_export_does_not_fall_back_to_same_name_service() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let mut registry = ImportRegistry::new();
    register_standard_services(
        &mut registry,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    assert!(
        registry
            .resolve(
                "xgameruntime.dll",
                &xenora_loader::import_table::ImportName::Name("XAsyncGetStatus".to_owned())
            )
            .is_some()
    );
    let mut store = ProvisionedModuleStore::new();
    store
        .insert_runtime_image(
            "xgameruntime.dll".to_owned(),
            runtime_image("ImageOnly", true),
            &registry,
        )
        .unwrap();
    let (mut consumer, _) = build_image(&[("xgameruntime.dll", "XAsyncGetStatus")], &[]);
    consumer[0x96..0x98].copy_from_slice(&0x2000u16.to_le_bytes());
    consumer[0xa8..0xac].copy_from_slice(&0u32.to_le_bytes());
    store.insert("consumer.dll", consumer, &registry).unwrap();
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
    guest.memory.write_bytes(NAME, b"consumer.dll\0").unwrap();
    guest
        .memory
        .write_bytes(SCRATCH + 0x180, b"xgameruntime.dll\0")
        .unwrap();

    assert_eq!(guest.call("LoadLibraryExA", &[NAME, 0, 0]), 0);
    assert_eq!(guest.call("GetLastError", &[]), 127);
    assert_eq!(guest.call("GetModuleHandleA", &[NAME]), 0);
    assert_eq!(guest.call("GetModuleHandleA", &[SCRATCH + 0x180]), 0);
}

#[test]
fn dependent_import_binds_to_runtime_image_and_releases_its_reference() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let mut registry = ImportRegistry::new();
    register_standard_services(
        &mut registry,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    let mut store = ProvisionedModuleStore::new();
    store
        .insert_runtime_image(
            "xgameruntime.dll".to_owned(),
            runtime_image("XAsyncGetStatus", true),
            &registry,
        )
        .unwrap();
    let (mut consumer, slots) = build_image(&[("xgameruntime.dll", "XAsyncGetStatus")], &[]);
    consumer[0x96..0x98].copy_from_slice(&0x2000u16.to_le_bytes());
    consumer[0xa8..0xac].copy_from_slice(&0u32.to_le_bytes());
    store.insert("consumer.dll", consumer, &registry).unwrap();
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
    guest.memory.write_bytes(NAME, b"consumer.dll\0").unwrap();
    guest
        .memory
        .write_bytes(SCRATCH + 0x180, b"xgameruntime.dll\0")
        .unwrap();

    let consumer_handle = guest.call("LoadLibraryExA", &[NAME, 0, 0]);
    assert_ne!(consumer_handle, 0);
    let provider_handle = guest.call("GetModuleHandleA", &[SCRATCH + 0x180]);
    assert_eq!(provider_handle, PREFERRED_BASE);
    assert_eq!(
        guest
            .memory
            .read_u64(consumer_handle + u64::from(slots[0]))
            .unwrap(),
        provider_handle + u64::from(ROUTINES_RVA) + 64
    );
    assert_eq!(guest.call("FreeLibrary", &[consumer_handle]), 1);
    assert_eq!(guest.call("GetModuleHandleA", &[NAME]), 0);
    assert_eq!(guest.call("GetModuleHandleA", &[SCRATCH + 0x180]), 0);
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

#[test]
fn multiple_missing_imports_fail_without_publishing_the_consumer() {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let (mut image, _) = build_image(
        &[("missing_one.dll", "First"), ("missing_two.dll", "Second")],
        &[],
    );
    image[0x96..0x98].copy_from_slice(&0x2000u16.to_le_bytes());
    image[0xa8..0xac].copy_from_slice(&0u32.to_le_bytes());
    let mut store = ProvisionedModuleStore::new();
    store
        .insert("consumer.dll", image, &ImportRegistry::new())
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
    guest.memory.write_bytes(NAME, b"consumer.dll\0").unwrap();
    guest.memory.write_u64(SCRATCH + 0x300, 0xfeed1234).unwrap();
    assert_eq!(guest.call("LoadLibraryExA", &[NAME, 0, 0]), 0);
    assert_eq!(guest.call("GetLastError", &[]), 1114);
    assert_eq!(guest.call("GetModuleHandleA", &[NAME]), 0);
    assert_eq!(guest.memory.read_u64(SCRATCH + 0x300).unwrap(), 0xfeed1234);
}
