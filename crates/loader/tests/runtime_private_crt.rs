// SPDX-License-Identifier: GPL-3.0-or-later

mod support;
use support::{Guest, SCRATCH};

const PRIVATE: &str = "api-ms-win-crt-private-l1-1-0.dll";

const IMPORTS: &[(&str, &str)] = &[
    (PRIVATE, "_o_toupper"),
    (PRIVATE, "_o__stricmp"),
    (PRIVATE, "_o__wcsnicmp"),
    (PRIVATE, "_o_rand"),
    ("ucrtbase.dll", "rand"),
    ("ucrtbase.dll", "srand"),
];

#[test]
fn private_crt_c_locale() {
    let mut g = Guest::new(IMPORTS, &[]);

    assert_eq!(g.call("_o_toupper", &[97]), 65);
    assert_eq!(g.call("_o_toupper", &[65]), 65);

    g.memory.write_bytes(SCRATCH, b"Xenora\0").unwrap();
    g.memory.write_bytes(SCRATCH + 32, b"xENORA\0").unwrap();

    assert_eq!(
        g.call("_o__stricmp", &[SCRATCH, SCRATCH + 32]),
        0
    );

    for (i, word) in [65u16, 66, 0].into_iter().enumerate() {
        g.memory.write_u16(SCRATCH + 2*i as u64, word).unwrap();
    }

    for (i, word) in [97u16, 98, 0].into_iter().enumerate() {
        g.memory.write_u16(SCRATCH + 32 + 2*i as u64, word).unwrap();
    }

    assert_eq!(
        g.call("_o__wcsnicmp", &[SCRATCH, SCRATCH + 32, 2]),
        0
    );
}

#[test]
fn private_rand_has_independent_state() {
    let mut g = Guest::new(IMPORTS, &[]);

    g.call("srand", &[1]);

    assert_eq!(g.call("_o_rand", &[]), 41);
    assert_eq!(g.call("rand", &[]), 41);
    assert_eq!(g.call("_o_rand", &[]), 18467);

    g.call("srand", &[1]);

    assert_eq!(g.call("rand", &[]), 41);
    assert_eq!(g.call("_o_rand", &[]), 6334);
}
