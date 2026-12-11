// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH, routine};
const C: &str = "msvcp_win.dll";
const P: &str = "api-ms-win-crt-private-l1-1-0.dll";
const S: &str = "api-ms-win-security-sddl-l1-1-0.dll";
const A: &str = "api-ms-win-shcore-unicodeansi-l1-1-0.dll";
const I: &[(&str, &str)] = &[
    (C, "_Strcoll"),
    (C, "_Strxfrm"),
    (C, "?_Getcoll@_Locinfo@std@@QEBA?AU_Collvec@@XZ"),
    (C, "??0facet@locale@std@@IEAA@_K@Z"),
    (C, "??1facet@locale@std@@MEAA@XZ"),
    (C, "?is@?$ctype@D@std@@QEBA_NFD@Z"),
    (C, "?tolower@?$ctype@D@std@@QEBADD@Z"),
    (C, "?tolower@?$ctype@D@std@@QEBAPEBDPEADPEBD@Z"),
    (P, "_o__callnewh"),
    (P, "_o__set_new_handler"),
    (S, "ConvertSidToStringSidW"),
    (A, "SHUnicodeToAnsi"),
    ("kernel32.dll", "LocalFree"),
    (
        "api-ms-win-core-processenvironment-l1-1-0.dll",
        "SearchPathW",
    ),
];
fn wide(g: &mut Guest, p: u64, text: &str) {
    for (i, w) in text.encode_utf16().chain([0]).enumerate() {
        g.memory.write_u16(p + i as u64 * 2, w).unwrap();
    }
}
#[test]
fn collation_respects_ranges_and_embedded_zeroes() {
    let mut g = Guest::new(I, &[]);
    let a = SCRATCH;
    let b = a + 128;
    let vec = a + 256;
    let loc = a + 384;
    g.memory.write_bytes(loc, &[0; 64]).unwrap();
    assert_eq!(g.call(I[2].1, &[loc, vec]), vec);
    assert_eq!(g.memory.read_u64(vec + 8).unwrap(), 0);
    g.memory.write_bytes(a, b"a\0c").unwrap();
    g.memory.write_bytes(b, b"a\0d").unwrap();
    assert_eq!(g.call("_Strcoll", &[a, a + 3, b, b + 3, vec]) as i32, -1);
    assert_eq!(g.call("_Strxfrm", &[b, b + 3, a, a + 3, vec]), 3);
    assert_eq!(g.memory.read_u8(b + 2).unwrap(), b'c');
}
#[test]
fn base_facet_and_ctype_table() {
    // Guest scalar virtual callback returns 'z'; range callback returns end.
    let mut g = Guest::new(
        I,
        &[
            vec![0xb8, 0x7a, 0, 0, 0, 0xc3],
            vec![0x4c, 0x89, 0xc0, 0xc3],
        ],
    );
    let p = SCRATCH;
    let table = p + 128;
    let masks = p + 256;
    assert_eq!(g.call(I[3].1, &[p, 7]), p);
    assert_eq!(g.memory.read_u32(p + 8).unwrap(), 7);
    assert_ne!(g.memory.read_u64(p).unwrap(), 0);
    g.call(I[4].1, &[p]);
    g.memory.write_u64(p, table).unwrap();
    g.memory.write_u64(table + 24, routine(0)).unwrap();
    g.memory.write_u64(table + 32, routine(1)).unwrap();
    g.memory.write_u64(p + 24, masks).unwrap();
    g.memory.write_u16(masks + 2 * 65, 1).unwrap();
    assert_eq!(g.call(I[5].1, &[p, 1, 65]), 1);
    assert_eq!(g.call(I[5].1, &[p, 2, 65]), 0);
    assert_eq!(g.call(I[6].1, &[p, 65]), 122);
    assert_eq!(g.call(I[7].1, &[p, p + 900, p + 902]), p + 902);
}
#[test]
fn private_new_handler_invokes_guest_callback() {
    let mut g = Guest::new(I, &[vec![0xb8, 1, 0, 0, 0, 0xc3]]);
    assert_eq!(g.call("_o__callnewh", &[64]), 0);
    assert_eq!(g.call("_o__set_new_handler", &[routine(0)]), 0);
    assert_eq!(g.call("_o__callnewh", &[64]), 1);
    assert_eq!(g.call("_o__set_new_handler", &[0]), routine(0));
    assert_eq!(g.call("_o__callnewh", &[64]), 0);
}
#[test]
fn sid_and_utf8_buffer_contracts() {
    let mut g = Guest::new(I, &[]);
    let a = SCRATCH;
    let b = a + 128;
    g.memory
        .write_bytes(a, &[1, 1, 0, 0, 0, 0, 0, 5, 232, 3, 0, 0])
        .unwrap();
    assert_eq!(g.call("ConvertSidToStringSidW", &[a, b]), 1);
    let p = g.memory.read_u64(b).unwrap();
    for (i, w) in "S-1-5-1000".encode_utf16().chain([0]).enumerate() {
        assert_eq!(g.memory.read_u16(p + 2 * i as u64).unwrap(), w);
    }
    assert_eq!(g.call("LocalFree", &[p]), 0);
    wide(&mut g, a, "AéZ");
    assert_eq!(g.call("SHUnicodeToAnsi", &[a, b, 3]), 2);
    assert_eq!(g.memory.read_u8(b).unwrap(), 65);
    assert_eq!(g.memory.read_u8(b + 1).unwrap(), 0);
    assert_eq!(g.call("SHUnicodeToAnsi", &[a, b, 5]), 5);
}
#[test]
fn search_missing_guest_path_does_not_fabricate_file() {
    let mut g = Guest::new(I, &[]);
    let a = SCRATCH;
    wide(&mut g, a, "C:\\unavailable");
    wide(&mut g, a + 128, "not-present.bin");
    assert_eq!(g.call("SearchPathW", &[a, a + 128, 0, 64, a + 256, 0]), 0);
}
