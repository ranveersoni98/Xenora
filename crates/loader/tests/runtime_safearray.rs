// SPDX-License-Identifier: GPL-3.0-or-later

mod support;
use support::{Guest, SCRATCH};

const IMPORTS: &[(&str, &str)] = &[
    ("oleaut32.dll", "SafeArrayCreateVector"),
    ("oleaut32.dll", "SafeArrayGetLBound"),
    ("oleaut32.dll", "SafeArrayGetUBound"),
    ("oleaut32.dll", "SafeArrayPutElement"),
    ("oleaut32.dll", "SafeArrayGetElement"),
    ("oleaut32.dll", "SafeArrayDestroy"),
];

#[test]
fn scalar_array_lifecycle() {
    let mut g = Guest::new(IMPORTS, &[]);

    // VT_I4, lower bound -2, four elements.
    let array = g.call(
        "SafeArrayCreateVector",
        &[3, (-2i32) as u32 as u64, 4],
    );

    assert_ne!(array, 0);

    assert_eq!(
        g.call("SafeArrayGetLBound", &[array, 1, SCRATCH]),
        0
    );
    assert_eq!(
        g.memory.read_u32(SCRATCH).unwrap() as i32,
        -2
    );

    assert_eq!(
        g.call("SafeArrayGetUBound", &[array, 1, SCRATCH]),
        0
    );
    assert_eq!(g.memory.read_u32(SCRATCH).unwrap(), 1);

    g.memory.write_u32(SCRATCH, 0).unwrap();
    g.memory.write_u32(SCRATCH + 8, 12345).unwrap();

    assert_eq!(
        g.call(
            "SafeArrayPutElement",
            &[array, SCRATCH, SCRATCH + 8]
        ),
        0
    );

    assert_eq!(
        g.call(
            "SafeArrayGetElement",
            &[array, SCRATCH, SCRATCH + 16]
        ),
        0
    );

    assert_eq!(
        g.memory.read_u32(SCRATCH + 16).unwrap(),
        12345
    );

    g.memory.write_u32(SCRATCH, 99).unwrap();

    assert_eq!(
        g.call(
            "SafeArrayGetElement",
            &[array, SCRATCH, SCRATCH + 16]
        ) as u32,
        0x8002000b
    );

    assert_eq!(g.call("SafeArrayDestroy", &[array]), 0);
}
