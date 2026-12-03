// SPDX-License-Identifier: GPL-3.0-or-later
//! Original byte-built PE calls through the public WinRT string API set.
mod support;
use support::{Guest, SCRATCH};
const DLL: &str = "api-ms-win-core-winrt-string-l1-1-0.dll";
const IMPORTS: &[(&str, &str)] = &[
    (DLL, "WindowsCreateString"),
    (DLL, "WindowsDuplicateString"),
    (DLL, "WindowsDeleteString"),
    (DLL, "WindowsGetStringLen"),
    (DLL, "WindowsGetStringRawBuffer"),
    (DLL, "WindowsIsStringEmpty"),
    (DLL, "WindowsCompareStringOrdinal"),
    (DLL, "WindowsConcatString"),
    (DLL, "WindowsTrimStringStart"),
    (DLL, "WindowsTrimStringEnd"),
];
#[test]
fn immutable_embedded_null_string_survives_duplicate_and_releases_exactly_once() {
    let mut guest = Guest::new(IMPORTS, &[]);
    for (index, unit) in [65, 0, 0xd800, 66].into_iter().enumerate() {
        guest
            .memory
            .write_u16(SCRATCH + index as u64 * 2, unit)
            .unwrap();
    }
    assert_eq!(
        guest.call("WindowsCreateString", &[SCRATCH, 4, SCRATCH + 0x100]),
        0
    );
    let handle = guest.memory.read_u64(SCRATCH + 0x100).unwrap();
    assert_ne!(handle, 0);
    guest.memory.write_u16(SCRATCH, 90).unwrap();
    assert_eq!(guest.call("WindowsGetStringLen", &[handle]), 4);
    assert_eq!(guest.call("WindowsIsStringEmpty", &[handle]), 0);
    let buffer = guest.call("WindowsGetStringRawBuffer", &[handle, SCRATCH + 0x110]);
    assert_eq!(guest.memory.read_u32(SCRATCH + 0x110).unwrap(), 4);
    for (index, unit) in [65, 0, 0xd800, 66, 0].into_iter().enumerate() {
        assert_eq!(
            guest.memory.read_u16(buffer + index as u64 * 2).unwrap(),
            unit
        );
    }
    assert_eq!(
        guest.call("WindowsDuplicateString", &[handle, SCRATCH + 0x120]),
        0
    );
    let copy = guest.memory.read_u64(SCRATCH + 0x120).unwrap();
    assert_eq!(guest.call("WindowsDeleteString", &[handle]), 0);
    assert_eq!(guest.call("WindowsGetStringLen", &[copy]), 4);
    assert_eq!(
        guest.call("WindowsCompareStringOrdinal", &[0, copy, SCRATCH + 0x130]),
        0
    );
    assert_eq!(guest.memory.read_u32(SCRATCH + 0x130).unwrap(), u32::MAX);
    assert_eq!(guest.call("WindowsDeleteString", &[copy]), 0);
    assert!(guest.memory.read_u16(buffer).is_err());
}
#[test]
fn empty_null_and_invalid_outputs_follow_the_public_contract() {
    let mut guest = Guest::new(IMPORTS, &[]);
    assert_eq!(guest.call("WindowsCreateString", &[0, 0, SCRATCH]), 0);
    assert_eq!(guest.memory.read_u64(SCRATCH).unwrap(), 0);
    assert_eq!(guest.call("WindowsIsStringEmpty", &[0]), 1);
    let buffer = guest.call("WindowsGetStringRawBuffer", &[0, 0]);
    assert_ne!(buffer, 0);
    assert_eq!(guest.memory.read_u16(buffer).unwrap(), 0);
    assert_eq!(
        guest.call("WindowsCreateString", &[0, 1, SCRATCH]),
        0x80004003
    );
    assert_eq!(guest.call("WindowsCreateString", &[0, 0, 0]), 0x80070057);
    assert_eq!(guest.call("WindowsDuplicateString", &[0, 0]), 0x80070057);
    assert_eq!(
        guest.call("WindowsCompareStringOrdinal", &[0, 0, 0]),
        0x80070057
    );
    assert_eq!(guest.call("WindowsDeleteString", &[0]), 0);
}

#[test]
fn concatenation_and_trim_use_character_sets_and_leave_inputs_alive() {
    let mut guest = Guest::new(IMPORTS, &[]);
    for (i, unit) in [32, 65, 32].into_iter().enumerate() {
        guest
            .memory
            .write_u16(SCRATCH + i as u64 * 2, unit)
            .unwrap();
    }
    assert_eq!(
        guest.call("WindowsCreateString", &[SCRATCH, 3, SCRATCH + 0x100]),
        0
    );
    let text = guest.memory.read_u64(SCRATCH + 0x100).unwrap();
    assert_eq!(
        guest.call("WindowsCreateString", &[SCRATCH, 1, SCRATCH + 0x110]),
        0
    );
    let space = guest.memory.read_u64(SCRATCH + 0x110).unwrap();
    for name in ["WindowsTrimStringStart", "WindowsTrimStringEnd"] {
        assert_eq!(guest.call(name, &[text, space, SCRATCH + 0x120]), 0);
        let trimmed = guest.memory.read_u64(SCRATCH + 0x120).unwrap();
        assert_eq!(guest.call("WindowsGetStringLen", &[trimmed]), 2);
        assert_eq!(guest.call("WindowsDeleteString", &[trimmed]), 0);
        assert_eq!(guest.call(name, &[text, 0, SCRATCH + 0x120]), 0x80070057);
    }
    assert_eq!(
        guest.call("WindowsConcatString", &[text, text, SCRATCH + 0x120]),
        0
    );
    let joined = guest.memory.read_u64(SCRATCH + 0x120).unwrap();
    assert_eq!(guest.call("WindowsGetStringLen", &[joined]), 6);
    assert_eq!(guest.call("WindowsGetStringLen", &[text]), 3);
    for handle in [joined, text, space] {
        assert_eq!(guest.call("WindowsDeleteString", &[handle]), 0);
    }
}
