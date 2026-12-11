// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH, import_slot, routine};
const P: &str = "api-ms-win-crt-private-l1-1-0.dll";
const STL: &str = "msvcp_win.dll";
const ONCE: &str = "?_Execute_once@std@@YAHAEAUonce_flag@1@P6AHPEAX1PEAPEAX@Z1@Z";
const CAT: &str = "?_Getcat@?$ctype@D@std@@SA_KPEAPEBVfacet@locale@2@PEBV42@@Z";
const CTOR: &str = "??0_Locinfo@std@@QEAA@PEBD@Z";
const ID1: &str = "?id@?$collate@D@std@@2V0locale@2@A";
const ID2: &str = "?id@?$ctype@D@std@@2V0locale@2@A";
const ID_READ: &str = "??Bid@locale@std@@QEAA_KXZ";
const C: &[(&str, &str)] = &[
    (P, "_o_mbstowcs_s"),
    (STL, ID1),
    (STL, ID2),
    (STL, ID_READ),
    (STL, CAT),
    (STL, CTOR),
    (STL, ONCE),
];
fn wide(g: &mut Guest, p: u64, s: &str) {
    for (i, u) in s.encode_utf16().chain([0]).enumerate() {
        g.memory.write_u16(p + i as u64 * 2, u).unwrap();
    }
}
#[test]
fn multibyte_and_locale_data() {
    let mut g = Guest::new(C, &[]);
    let src = SCRATCH;
    let dst = SCRATCH + 64;
    let out = SCRATCH + 128;
    g.memory.write_bytes(src, b"hello\0").unwrap();
    assert_eq!(g.call("_o_mbstowcs_s", &[out, 0, 0, src, 0]), 0);
    assert_eq!(g.u64_at(out), 6);
    assert_eq!(g.call("_o_mbstowcs_s", &[out, dst, 3, src, u64::MAX]), 80);
    assert_eq!(g.u64_at(out), 3);
    assert_eq!(g.u16_at(dst), b'h' as u16);
    assert_eq!(g.u16_at(dst + 2), b'e' as u16);
    assert_eq!(g.u16_at(dst + 4), 0);
    assert_eq!(g.call("_o_mbstowcs_s", &[out, dst, 8, src, 5]), 0);
    assert_eq!(g.u64_at(out), 6);
    let x = g.u64_at(import_slot(C, 1));
    let y = g.u64_at(import_slot(C, 2));
    assert_ne!(x, 0);
    assert_ne!(y, 0);
    assert_ne!(x, y);
    let xid = g.call(ID_READ, &[x]);
    let yid = g.call(ID_READ, &[y]);
    assert_ne!(xid, 0);
    assert_ne!(xid, yid);
    assert_eq!(g.call(ID_READ, &[x]), xid);
    assert_eq!(g.call(CAT, &[0, 0]), 2);
    g.memory.write_bytes(src, b"C\0").unwrap();
    assert_eq!(g.call(CTOR, &[SCRATCH + 256, src]), SCRATCH + 256);
}
#[test]
fn stl_once_reuses_guest_callback_state() {
    // inc dword ptr [rdx]; mov eax,1; ret
    let mut g = Guest::new(C, &[vec![0xff, 0x02, 0xb8, 1, 0, 0, 0, 0xc3]]);
    assert_eq!(g.call(ONCE, &[SCRATCH, routine(0), SCRATCH + 32]), 1);
    assert_eq!(g.call(ONCE, &[SCRATCH, routine(0), SCRATCH + 32]), 1);
    assert_eq!(g.u32_at(SCRATCH + 32), 1);
}
const R: &[(&str, &str)] = &[
    ("advapi32.dll", "RegCreateKeyExW"),
    ("advapi32.dll", "RegSetValueExW"),
    ("advapi32.dll", "RegCloseKey"),
    ("api-ms-win-core-registry-l1-1-0.dll", "RegGetValueW"),
    (
        "api-ms-win-core-registry-l1-1-2.dll",
        "RegQueryMultipleValuesW",
    ),
    ("api-ms-win-core-registry-l2-1-0.dll", "RegDeleteKeyW"),
];
#[test]
fn registry_dword_get_multiple_delete() {
    let mut g = Guest::new(R, &[]);
    let root = 0x80000001;
    let path = SCRATCH;
    let name = SCRATCH + 64;
    let handle = SCRATCH + 128;
    let data = SCRATCH + 144;
    let size = SCRATCH + 160;
    let desc = SCRATCH + 192;
    let buf = SCRATCH + 256;
    wide(&mut g, path, "Phoenix131");
    wide(&mut g, name, "number");
    assert_eq!(
        g.call("RegCreateKeyExW", &[root, path, 0, 0, 0, 3, 0, handle, 0]),
        0
    );
    let key = g.u64_at(handle);
    assert_ne!(key, 0);
    g.memory.write_u32(data, 123).unwrap();
    assert_eq!(g.call("RegSetValueExW", &[key, name, 0, 4, data, 4]), 0);
    g.memory.write_u32(size, 4).unwrap();
    assert_eq!(
        g.call("RegGetValueW", &[root, path, name, 0x10, 0, buf, size]),
        0
    );
    assert_eq!(g.u32_at(buf), 123);
    g.memory.write_u64(desc, name).unwrap();
    g.memory.write_u32(size, 0).unwrap();
    assert_eq!(
        g.call("RegQueryMultipleValuesW", &[key, desc, 1, 0, size]),
        234
    );
    assert_eq!(g.u32_at(size), 4);
    assert_eq!(
        g.call("RegQueryMultipleValuesW", &[key, desc, 1, buf, size]),
        0
    );
    assert_eq!(g.u64_at(desc + 16), buf);
    assert_eq!(g.u32_at(desc + 24), 4);
    assert_eq!(g.u32_at(buf), 123);
    assert_eq!(g.call("RegCloseKey", &[key]), 0);
    assert_eq!(g.call("RegDeleteKeyW", &[root, path]), 0);
    assert_eq!(
        g.call("RegGetValueW", &[root, path, name, 0x10, 0, buf, size]),
        2
    );
}
const W: &[(&str, &str)] = &[
    ("user32.dll", "RegisterClassExA"),
    ("user32.dll", "CreateWindowExA"),
    ("user32.dll", "GetWindowPlacement"),
    ("user32.dll", "DestroyWindow"),
];
#[test]
fn placement_uses_guest_creation_rectangle() {
    let mut g = Guest::new(W, &[vec![0xb8, 1, 0, 0, 0, 0xc3]]);
    let class = SCRATCH;
    let name = SCRATCH + 128;
    let placement = SCRATCH + 256;
    g.memory.write_bytes(name, b"PhoenixPlacement\0").unwrap();
    g.memory.write_u32(class, 80).unwrap();
    g.memory.write_u64(class + 8, routine(0)).unwrap();
    g.memory.write_u64(class + 64, name).unwrap();
    let atom = g.call("RegisterClassExA", &[class]);
    assert_ne!(atom, 0);
    let hwnd = g.call(
        "CreateWindowExA",
        &[0, atom, 0, 0, 10, 20, 100, 200, 0, 0, 0, 0],
    );
    assert_ne!(hwnd, 0);
    g.memory.write_u32(placement, 44).unwrap();
    assert_eq!(g.call("GetWindowPlacement", &[hwnd, placement]), 1);
    for (i, n) in [10, 20, 110, 220].into_iter().enumerate() {
        assert_eq!(g.u32_at(placement + 28 + i as u64 * 4), n);
    }
    assert_eq!(g.call("DestroyWindow", &[hwnd]), 1);
    assert_eq!(g.call("GetWindowPlacement", &[hwnd, placement]), 0);
}
