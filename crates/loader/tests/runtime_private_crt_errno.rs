// SPDX-License-Identifier: GPL-3.0-or-later

mod support;
use support::{Guest, SCRATCH};

const P: &str = "api-ms-win-crt-private-l1-1-0.dll";

const IMPORTS: &[(&str, &str)] = &[
    (P, "_o__errno"),
    (P, "_o__set_errno"),
    (P, "_o_atol"),
    (P, "_o__wtoi"),
    (P, "_o__wcsicmp"),
    ("ucrtbase.dll", "_errno"),
];

#[test]
fn private_errno_and_integer_conversions() {
    let mut g = Guest::new(IMPORTS, &[]);

    let public = g.call("_errno", &[]);
    let private = g.call("_o__errno", &[]);

    assert_ne!(private, public);
    assert_eq!(g.call("_o__errno", &[]), private);

    g.memory.write_u32(public, 77).unwrap();
    assert_eq!(g.call("_o__set_errno", &[12]), 0);

    assert_eq!(g.memory.read_u32(private).unwrap(), 12);
    assert_eq!(g.memory.read_u32(public).unwrap(), 77);

    g.memory.write_bytes(SCRATCH, b" -1234abc\0").unwrap();

    assert_eq!(
        g.call("_o_atol", &[SCRATCH]) as i32,
        -1234
    );

    g.memory.write_bytes(SCRATCH, b"99999999999\0").unwrap();

    assert_eq!(
        g.call("_o_atol", &[SCRATCH]) as i32,
        i32::MAX
    );

    assert_eq!(g.memory.read_u32(private).unwrap(), 34);
    assert_eq!(g.memory.read_u32(public).unwrap(), 77);

    for (i, word) in "-2147483649".encode_utf16()
        .chain([0]).enumerate()
    {
        g.memory.write_u16(
            SCRATCH + 2 * i as u64, word
        ).unwrap();
    }

    assert_eq!(
        g.call("_o__wtoi", &[SCRATCH]) as i32,
        i32::MIN
    );

    for (address, text) in [
        (SCRATCH, "XeNoRa"),
        (SCRATCH + 64, "xenora"),
    ] {
        for (i, word) in text.encode_utf16()
            .chain([0]).enumerate()
        {
            g.memory.write_u16(
                address + 2 * i as u64, word
            ).unwrap();
        }
    }

    assert_eq!(
        g.call("_o__wcsicmp", &[SCRATCH, SCRATCH + 64]),
        0
    );
}
