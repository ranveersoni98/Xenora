// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic guest calls for the CRT `_fullpath` service: GetFullPathName
//! of the narrow form with the CRT contract — errno and a null return
//! instead of GetLastError and zero. Expectations use Microsoft's public
//! documentation:
//! https://learn.microsoft.com/cpp/c-runtime-library/reference/fullpath-wfullpath
//!
//! The synthetic root and the case-folded drive are Xenora facts, not
//! Windows behaviors.

mod support;

use support::{Guest, SCRATCH};

const UCRT: &str = "ucrtbase.dll";

const IMPORTS: &[(&str, &str)] = &[(UCRT, "_fullpath"), (UCRT, "_errno"), (UCRT, "free")];

const INPUT: u64 = SCRATCH;
const BUFFER: u64 = SCRATCH + 0x200;

fn errno(guest: &mut Guest) -> u32 {
    let slot = guest.call("_errno", &[]);
    guest.u32_at(slot)
}

fn narrow_at(guest: &Guest, at: u64) -> String {
    let mut bytes = Vec::new();
    for index in 0..300u64 {
        let byte = guest.memory.read_u8(at + index).unwrap_or(0);
        if byte == 0 {
            break;
        }
        bytes.push(byte);
    }
    String::from_utf8(bytes).unwrap()
}

#[test]
fn the_crt_fullpath_resolves_with_the_errno_contract() {
    let mut guest = Guest::new(IMPORTS, &[]);
    // A relative input resolves against the root in the lowercase display
    // form the case-folded drive uses everywhere.
    guest.memory.write_bytes(INPUT, b"GAME\\Saves\0").unwrap();
    let answer = guest.call("_fullpath", &[BUFFER, INPUT, 260]);
    assert_eq!(answer, BUFFER);
    assert_eq!(narrow_at(&guest, BUFFER), "c:\\game\\saves");
    // A null buffer means the caller wants a heap copy it frees.
    let heap = guest.call("_fullpath", &[0, INPUT, 0]);
    assert_ne!(heap, 0);
    assert_eq!(narrow_at(&guest, heap), "c:\\game\\saves");
    assert_eq!(guest.call("free", &[heap]), 0);
    // A buffer too small sets ERANGE and answers null.
    assert_eq!(guest.call("_fullpath", &[BUFFER, INPUT, 4]), 0);
    assert_eq!(errno(&mut guest), 34, "ERANGE");
    // An empty path sets EINVAL.
    guest.memory.write_bytes(INPUT, b"\0").unwrap();
    assert_eq!(guest.call("_fullpath", &[BUFFER, INPUT, 260]), 0);
    assert_eq!(errno(&mut guest), 22, "EINVAL");
}
