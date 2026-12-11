// SPDX-License-Identifier: GPL-3.0-or-later

//! Proposed XMem call-shape witnesses from the Oracle audit. The Microsoft
//! Learn statistics page is NDA gated, so its signature and structure layout
//! require accessible primary evidence before these tests certify a contract.
//! https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/xmem/functions/xmemgetworkingsetstatistics

mod support;

use support::{Guest, SCRATCH};

const IMPORTS: &[(&str, &str)] = &[
    ("xmem.dll", "XMemGetWorkingSetStatistics"),
    ("xmem.dll", "XMemFree"),
    ("xmem.dll", "XMemFreeDefault"),
];

#[test]
#[ignore = "pending correction of XMemGetWorkingSetStatistics in the claimed service registry"]
fn working_set_flags_are_not_treated_as_an_output_pointer() {
    let mut guest = Guest::new(IMPORTS, &[]);
    guest
        .memory
        .write_u64(SCRATCH, 0xfeed_face_cafe_beef)
        .unwrap();
    // Oracle reports RCX as flags and RDX as output. The primary page is
    // inaccessible, so this remains a proposed, ignored regression witness.
    assert_eq!(guest.call("XMemGetWorkingSetStatistics", &[1, SCRATCH]), 0);
    assert_eq!(guest.u64_at(SCRATCH), 0xfeed_face_cafe_beef);
}

#[test]
#[ignore = "pending null-pointer handling in the claimed service registry"]
fn freeing_null_is_a_no_op_for_both_public_entry_points() {
    let mut guest = Guest::new(IMPORTS, &[]);
    assert_eq!(guest.call("XMemFree", &[0, 0]), 0);
    assert_eq!(guest.call("XMemFreeDefault", &[0, 0]), 0);
}
