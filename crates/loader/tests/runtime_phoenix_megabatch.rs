// SPDX-License-Identifier: GPL-3.0-or-later

mod support;
use support::{Guest, SCRATCH};

const P: &str = "api-ms-win-crt-private-l1-1-0.dll";

const IMPORTS: &[(&str, &str)] = &[
    (P, "_o_strtol"),
    (P, "_o__wcstoi64"),
    (P, "_o__wcstoui64"),
    (P, "_o_wcstoul"),
    (P, "_o_wcstoull"),
    (P, "_o__errno"),
    ("ucrtbase.dll", "_errno"),
    ("msvcp_win.dll", "??Bios_base@std@@QEBA_NXZ"),
];

fn wide(g: &mut Guest, addr: u64, text: &str) {
    for (i, word) in text.encode_utf16().chain([0]).enumerate() {
        g.memory.write_u16(
            addr + 2 * i as u64, word
        ).unwrap();
    }
}

#[test]
fn private_integer_parsing_and_end_pointers() {
    let mut g = Guest::new(IMPORTS, &[]);
    let end = SCRATCH + 256;

    g.memory.write_bytes(
        SCRATCH, b" -0x2a!\0"
    ).unwrap();

    assert_eq!(
        g.call("_o_strtol", &[SCRATCH, end, 0]) as i32,
        -42
    );

    assert_eq!(
        g.memory.read_u64(end).unwrap(),
        SCRATCH + 6
    );

    wide(&mut g, SCRATCH, "-9223372036854775808");

    assert_eq!(
        g.call("_o__wcstoi64", &[SCRATCH, end, 10]) as i64,
        i64::MIN
    );

    wide(&mut g, SCRATCH, "18446744073709551615");

    assert_eq!(
        g.call("_o__wcstoui64", &[SCRATCH, end, 10]),
        u64::MAX
    );

    wide(&mut g, SCRATCH, "4294967295");

    assert_eq!(
        g.call("_o_wcstoul", &[SCRATCH, end, 10]),
        u32::MAX as u64
    );

    wide(&mut g, SCRATCH, "1234567890123");

    assert_eq!(
        g.call("_o_wcstoull", &[SCRATCH, end, 10]),
        1234567890123
    );
}

#[test]
fn private_integer_overflow_preserves_public_errno() {
    let mut g = Guest::new(IMPORTS, &[]);

    let public = g.call("_errno", &[]);
    let private = g.call("_o__errno", &[]);

    g.memory.write_u32(public, 77).unwrap();

    wide(&mut g, SCRATCH, "18446744073709551616");

    assert_eq!(
        g.call("_o_wcstoull", &[SCRATCH, 0, 10]),
        u64::MAX
    );

    assert_eq!(g.memory.read_u32(private).unwrap(), 34);
    assert_eq!(g.memory.read_u32(public).unwrap(), 77);
}

#[test]
fn ios_boolean_conversion_respects_fail_and_bad_bits() {
    let mut g = Guest::new(IMPORTS, &[]);
    let symbol = "??Bios_base@std@@QEBA_NXZ";

    for (bits, expected) in [
        (0, 1), (1, 1), (2, 0), (4, 0), (7, 0)
    ] {
        g.memory.write_u32(SCRATCH + 16, bits).unwrap();
        assert_eq!(g.call(symbol, &[SCRATCH]), expected);
    }
}

const STREAM_IMPORTS: &[(&str, &str)] = &[
    (
        "msvcp_win.dll",
        "??0?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAA@XZ",
    ),
    (
        "msvcp_win.dll",
        "??1?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAA@XZ",
    ),
    (
        "msvcp_win.dll",
        "?snextc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ",
    ),
];

#[test]
fn snextc_consumes_then_peeks() {
    let mut g = Guest::new(STREAM_IMPORTS, &[]);
    let object = SCRATCH;
    let data = SCRATCH + 512;

    g.call(STREAM_IMPORTS[0].1, &[object]);
    g.memory.write_bytes(data, b"abc").unwrap();

    g.memory.write_u64(object + 40, data).unwrap();
    g.memory.write_u32(object + 72, 3).unwrap();

    assert_eq!(
        g.call(STREAM_IMPORTS[2].1, &[object]),
        b'b' as u64
    );

    assert_eq!(
        g.memory.read_u64(object + 40).unwrap(),
        data + 1
    );

    assert_eq!(
        g.call(STREAM_IMPORTS[2].1, &[object]),
        b'c' as u64
    );

    g.call(STREAM_IMPORTS[1].1, &[object]);
}
