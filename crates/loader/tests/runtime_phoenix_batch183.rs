// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use std::sync::Arc;
use support::{Guest, SCRATCH, THREAD_A, build_image, import_slot};
use xenora_loader::module_store::ProvisionedModuleStore;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::{ImportRegistry, MemoryPermissions};
const STL: &str = "msvcp_win.dll";
const COLLATE: &str = "?id@?$collate@D@std@@2V0locale@2@A";
const CTYPE: &str = "?id@?$ctype@D@std@@2V0locale@2@A";
const I: &[(&str, &str)] = &[
    ("kernel32.dll", "LoadLibraryExA"),
    ("kernel32.dll", "FreeLibrary"),
    (STL, COLLATE),
    (STL, CTYPE),
];
const LOAD: &[(&str, &str)] = &[
    ("kernel32.dll", "LoadLibraryExA"),
    ("kernel32.dll", "FreeLibrary"),
];
fn fixture(imports: &[(&str, &str)]) -> (Vec<u8>, Vec<u32>) {
    let (mut bytes, slots) = build_image(imports, &[]);
    bytes[0x96..0x98].copy_from_slice(&0x2000u16.to_le_bytes());
    bytes[0xa8..0xac].copy_from_slice(&0u32.to_le_bytes());
    (bytes, slots)
}
fn guest(imports: &'static [(&'static str, &'static str)], bytes: Vec<u8>) -> Guest {
    let state = ServicesState::new(Arc::new(MockClock::new(0)));
    let mut registry = ImportRegistry::new();
    register_standard_services(
        &mut registry,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    let mut store = ProvisionedModuleStore::new();
    store.insert("locale_probe.dll", bytes, &registry).unwrap();
    state.set_provisioned_modules(store);
    let mut g = Guest::with_state(imports, &[], state);
    g.memory
        .map_region(THREAD_A, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    g.memory
        .write_u64(THREAD_A + 0x58, THREAD_A + 0x800)
        .unwrap();
    g.memory
        .write_bytes(SCRATCH, b"locale_probe.dll\0")
        .unwrap();
    g
}
#[test]
fn static_and_dynamic_locale_imports_share_distinct_persistent_cells() {
    let (image, slots) = fixture(&[(STL, COLLATE), (STL, CTYPE)]);
    let mut g = guest(I, image);
    let c = g.u64_at(import_slot(I, 2));
    let t = g.u64_at(import_slot(I, 3));
    assert_ne!(c, t);
    assert_eq!(g.u64_at(c), 0);
    assert_eq!(g.u64_at(t), 0);
    g.memory.write_u64(c, 17).unwrap();
    let h = g.call("LoadLibraryExA", &[SCRATCH, 0, 0]);
    assert_ne!(h, 0);
    assert_eq!(g.u64_at(h + u64::from(slots[0])), c);
    assert_eq!(g.u64_at(h + u64::from(slots[1])), t);
    assert_eq!(g.u64_at(c), 17);
    assert_eq!(g.call("FreeLibrary", &[h]), 1);
    let h = g.call("LoadLibraryExA", &[SCRATCH, 0, 0]);
    assert_ne!(h, 0);
    assert_eq!(g.u64_at(h + u64::from(slots[0])), c);
    assert_eq!(g.u64_at(c), 17);
}
#[test]
fn dynamically_first_bound_cells_are_writable_and_stable() {
    let (image, slots) = fixture(&[(STL, COLLATE), (STL, CTYPE), (STL, COLLATE)]);
    let mut g = guest(LOAD, image);
    let h = g.call("LoadLibraryExA", &[SCRATCH, 0, 0]);
    assert_ne!(h, 0);
    let c = g.u64_at(h + u64::from(slots[0]));
    let t = g.u64_at(h + u64::from(slots[1]));
    assert_ne!(c, t);
    assert_eq!(g.u64_at(h + u64::from(slots[2])), c);
    assert_eq!(g.u64_at(c), 0);
    g.memory.write_u64(c, 91).unwrap();
    assert_eq!(g.call("FreeLibrary", &[h]), 1);
    assert_eq!(g.u64_at(c), 91);
}
#[test]
fn legacy_host_cached_data_import_still_refuses_runtime_binding() {
    let (image, _) = fixture(&[("msvcp140.dll", "?_Id_cnt@id@locale@std@@0HA")]);
    let mut g = guest(LOAD, image);
    assert_eq!(g.call("LoadLibraryExA", &[SCRATCH, 0, 0]), 0);
}
