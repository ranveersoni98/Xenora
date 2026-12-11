// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use std::sync::Arc;
use support::{Guest, SCRATCH};
use xenora_loader::{
    ImportRegistry,
    imports::ServiceStatus,
    services::{MockClock, ServicesState, register_standard_services},
};
const APP: &str = "api-ms-win-appmodel-runtime-l1-1-0.dll";
const APP3: &str = "api-ms-win-appmodel-runtime-l1-1-3.dll";
const NLS: &str = "api-ms-win-core-localization-l1-2-0.dll";
const LOC: &str = "api-ms-win-crt-locale-l1-1-0.dll";
const RES: &str = "api-ms-win-core-libraryloader-l1-2-0.dll";
const REG: &str = "api-ms-win-core-registry-l1-1-0.dll";
const CALLS: &[(&str, &str)] = &[
    (APP, "GetCurrentPackageFamilyName"),
    (APP, "GetCurrentPackageFullName"),
    (APP, "GetCurrentPackagePath"),
    (APP3, "GetCurrentPackagePath2"),
    (APP, "PackageNameAndPublisherIdFromFamilyName"),
    (APP, "PackageFamilyNameFromFullName"),
    (NLS, "GetUserGeoID"),
    (NLS, "GetGeoInfoW"),
    (NLS, "LCMapStringEx"),
    ("api-ms-win-core-string-l1-1-0.dll", "CompareStringEx"),
    (LOC, "setlocale"),
    (LOC, "___lc_locale_name_func"),
    (LOC, "__pctype_func"),
    (RES, "LoadResource"),
    (RES, "LockResource"),
    (RES, "SizeofResource"),
    ("api-ms-win-core-libraryloader-l1-2-1.dll", "FindResourceW"),
    (REG, "RegOpenCurrentUser"),
    (REG, "RegEnumKeyExW"),
    ("api-ms-win-core-registry-l1-1-1.dll", "RegSetKeyValueW"),
];
fn put(g: &mut Guest, p: u64, s: &str) {
    g.memory
        .write_bytes(
            p,
            &s.encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
}
fn get(g: &Guest, p: u64) -> String {
    let mut v = Vec::new();
    for i in 0..128 {
        let x = g.memory.read_u16(p + 2 * i).unwrap();
        if x == 0 {
            return String::from_utf16(&v).unwrap();
        }
        v.push(x);
    }
    panic!("unterminated");
}
#[test]
fn bindings() {
    let mut r = ImportRegistry::new();
    register_standard_services(
        &mut r,
        Arc::new(ServicesState::new(Arc::new(MockClock::new(0)))),
    );
    for &(m, s) in CALLS {
        assert!(
            r.binding(m, s)
                .is_some_and(|b| b.status != ServiceStatus::Stub),
            "{m}!{s}"
        );
    }
}
#[test]
fn appmodel() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let len = p + 256;
    let dst = p + 512;
    g.memory.write_u32(len, 0).unwrap();
    assert_eq!(g.call("GetCurrentPackageFullName", &[len, 0]), 15700);
    assert_eq!(g.call("GetCurrentPackagePath2", &[0, len, 0]), 15700);
    put(&mut g, p, "Example.App_1.2.3.4_x64__8wekyb3d8bbwe");
    assert_eq!(g.call("PackageFamilyNameFromFullName", &[p, len, 0]), 122);
    assert_eq!(g.call("PackageFamilyNameFromFullName", &[p, len, dst]), 0);
    assert_eq!(get(&g, dst), "Example.App_8wekyb3d8bbwe");
    put(&mut g, p, "bad");
    assert_eq!(g.call("PackageFamilyNameFromFullName", &[p, len, dst]), 87);
}
#[test]
fn nls() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let q = p + 128;
    let dst = p + 256;
    put(&mut g, p, "Abc");
    put(&mut g, q, "abc");
    assert_eq!(g.call("GetUserGeoID", &[16]), 244);
    assert_eq!(g.call("GetGeoInfoW", &[244, 4, dst, 3, 0]), 3);
    assert_eq!(get(&g, dst), "US");
    assert_eq!(
        g.call(
            "LCMapStringEx",
            &[0, 0x200, p, u32::MAX as u64, dst, 4, 0, 0, 0]
        ),
        4
    );
    assert_eq!(get(&g, dst), "ABC");
    assert_eq!(g.call("CompareStringEx", &[0, 1, p, 3, q, 3, 0, 0, 0]), 2);
}
#[test]
fn locale() {
    let mut g = Guest::new(CALLS, &[]);
    let p = g.call("setlocale", &[0, 0]);
    assert_ne!(p, 0);
    assert_eq!(g.memory.read_u8(p).unwrap(), b'C');
    assert_eq!(g.call("setlocale", &[0, 0]), p);
    let n = g.call("___lc_locale_name_func", &[]);
    assert_eq!(g.memory.read_u64(n + 40).unwrap(), 0);
    let t = g.call("__pctype_func", &[]);
    assert_ne!(g.memory.read_u16(t + 2 * b'A' as u64).unwrap() & 1, 0);
    assert_eq!(g.memory.read_u16(t - 2).unwrap(), 0);
}
#[test]
fn invalid_resources() {
    let mut g = Guest::new(CALLS, &[]);
    assert_eq!(g.call("FindResourceW", &[0, 1, 10]), 0);
    assert_eq!(g.call("LoadResource", &[0, 0]), 0);
    assert_eq!(g.call("SizeofResource", &[0, 0]), 0);
    assert_eq!(g.call("LockResource", &[0]), 0);
}
#[test]
fn registry_roundtrip() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let name = p + 128;
    let out = p + 256;
    let value = p + 384;
    let len = p + 512;
    let dst = p + 640;
    // Query, set and enumerate: the batch's original mask 3 lacked
    // KEY_ENUMERATE_SUB_KEYS, which the dedicated registry-enum witness pins
    // as required for enumeration (the Windows contract). The roundtrip
    // premise is repaired, not relaxed: enumeration still fails without it.
    assert_eq!(g.call("RegOpenCurrentUser", &[1 | 2 | 8, out]), 0);
    let h = g.memory.read_u64(out).unwrap();
    put(&mut g, p, "Batch197");
    put(&mut g, name, "Value");
    g.memory.write_u32(value, 42).unwrap();
    assert_eq!(g.call("RegSetKeyValueW", &[h, p, name, 4, value, 4]), 0);
    g.memory.write_u32(len, 32).unwrap();
    assert_eq!(g.call("RegEnumKeyExW", &[h, 0, dst, len, 0, 0, 0, 0]), 0);
    assert_eq!(get(&g, dst), "BATCH197");
}
