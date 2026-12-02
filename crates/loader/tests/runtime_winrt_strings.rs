// SPDX-License-Identifier: GPL-3.0-or-later

//! WinRT HSTRING lifecycle tests. Expected results are the public winstring.h
//! contracts; fixtures use independently written UTF-16 inputs.

mod support;

use support::{Guest, SCRATCH};

const S_OK: u64 = 0;
const E_INVALIDARG: u64 = 0x8007_0057;
const E_POINTER: u64 = 0x8000_4003;
const E_BOUNDS: u64 = 0x8000_000b;

const IMPORTS: &[(&str, &str)] = &[
    ("combase.dll", "WindowsCreateString"),
    ("combase.dll", "WindowsCreateStringReference"),
    ("combase.dll", "WindowsDeleteString"),
    ("combase.dll", "WindowsDuplicateString"),
    ("combase.dll", "WindowsGetStringLen"),
    ("combase.dll", "WindowsGetStringRawBuffer"),
    ("combase.dll", "WindowsIsStringEmpty"),
    ("combase.dll", "WindowsCompareStringOrdinal"),
    ("combase.dll", "WindowsConcatString"),
    ("combase.dll", "WindowsReplaceString"),
    ("combase.dll", "WindowsSubstringWithSpecifiedLength"),
    ("combase.dll", "WindowsSubstring"),
    ("combase.dll", "WindowsPreallocateStringBuffer"),
    ("combase.dll", "WindowsPromoteStringBuffer"),
    ("combase.dll", "WindowsDeleteStringBuffer"),
    ("combase.dll", "WindowsTrimStringStart"),
    ("combase.dll", "WindowsTrimStringEnd"),
    ("combase.dll", "WindowsStringHasEmbeddedNull"),
    ("kernel32.dll", "GetLastError"),
];

fn write_units(guest: &mut Guest, address: u64, units: &[u16]) {
    for (index, unit) in units.iter().enumerate() {
        guest
            .memory
            .write_u16(address + 2 * index as u64, *unit)
            .unwrap();
    }
}

fn units(guest: &Guest, address: u64, len: usize) -> Vec<u16> {
    (0..len)
        .map(|index| guest.memory.read_u16(address + 2 * index as u64).unwrap())
        .collect()
}

#[test]
fn winrt_strings_copy_duplicate_embedded_nulls_and_release_memory() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let source = SCRATCH;
    let output = SCRATCH + 0x40;
    let embedded = [u16::from(b'a'), 0, u16::from(b'b'), 0x20ac];
    write_units(&mut guest, source, &embedded);

    assert_eq!(
        guest.call("WindowsCreateString", &[source, 4, output]),
        S_OK
    );
    let string = guest.u64_at(output);
    assert_ne!(string, 0);
    assert_eq!(guest.call("WindowsGetStringLen", &[string]), 4);
    assert_eq!(guest.call("WindowsIsStringEmpty", &[string]), 0);
    let length_out = SCRATCH + 0x48;
    let raw = guest.call("WindowsGetStringRawBuffer", &[string, length_out]);
    assert_eq!(guest.u32_at(length_out), 4);
    assert_eq!(units(&guest, raw, 5), [embedded.as_slice(), &[0]].concat());
    assert_eq!(
        guest.call("WindowsStringHasEmbeddedNull", &[string, length_out]),
        S_OK
    );
    assert_eq!(guest.u32_at(length_out), 1);

    assert_eq!(
        guest.call("WindowsDuplicateString", &[string, output + 8]),
        S_OK
    );
    assert_eq!(guest.u64_at(output + 8), string);
    assert_eq!(guest.call("WindowsDeleteString", &[string]), S_OK);
    assert!(guest.memory.read_u16(raw).is_ok(), "one reference remains");
    assert_eq!(guest.call("WindowsDeleteString", &[string]), S_OK);
    assert!(
        guest.memory.read_u16(raw).is_err(),
        "last release unmaps backing memory"
    );
    assert_eq!(guest.call("WindowsDeleteString", &[0]), S_OK);
}

#[test]
fn winrt_fast_pass_strings_reference_memory_and_duplicates_copy_it() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let source = SCRATCH;
    let header = SCRATCH + 0x40;
    let output = SCRATCH + 0x80;
    write_units(&mut guest, source, &[u16::from(b'f'), u16::from(b'x'), 0]);

    assert_eq!(
        guest.call("WindowsCreateStringReference", &[source, 2, header, output]),
        S_OK
    );
    let fast = guest.u64_at(output);
    assert_eq!(fast, header);
    assert_eq!(guest.call("WindowsGetStringLen", &[fast]), 2);
    assert_eq!(guest.call("WindowsGetStringRawBuffer", &[fast, 0]), source);

    assert_eq!(
        guest.call("WindowsDuplicateString", &[fast, output + 8]),
        S_OK
    );
    let copy = guest.u64_at(output + 8);
    assert_ne!(copy, fast);
    guest.memory.write_u16(source, u16::from(b'Z')).unwrap();
    let copied_raw = guest.call("WindowsGetStringRawBuffer", &[copy, 0]);
    assert_eq!(guest.u16_at(copied_raw), u16::from(b'f'));
    assert_eq!(guest.call("WindowsDeleteString", &[fast]), S_OK);
    assert_eq!(guest.call("WindowsDeleteString", &[copy]), S_OK);
}

#[test]
fn winrt_string_buffers_promote_validate_and_delete_deterministically() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let chars_out = SCRATCH;
    let handle_out = SCRATCH + 8;
    assert_eq!(
        guest.call(
            "WindowsPreallocateStringBuffer",
            &[5, chars_out, handle_out]
        ),
        S_OK
    );
    let chars = guest.u64_at(chars_out);
    let buffer = guest.u64_at(handle_out);
    assert_ne!(chars, 0);
    assert_ne!(buffer, 0);
    write_units(&mut guest, chars, b"hello".map(u16::from).as_slice());
    assert_eq!(
        guest.u16_at(chars + 10),
        0,
        "preallocation supplies the terminator"
    );

    let string_out = SCRATCH + 0x10;
    assert_eq!(
        guest.call("WindowsPromoteStringBuffer", &[buffer, string_out]),
        S_OK
    );
    let string = guest.u64_at(string_out);
    assert_eq!(string, buffer);
    assert_eq!(guest.call("WindowsGetStringLen", &[string]), 5);
    assert_eq!(
        guest.call("WindowsDeleteStringBuffer", &[buffer]),
        E_INVALIDARG
    );
    assert_eq!(guest.call("WindowsDeleteString", &[string]), S_OK);
    assert!(
        guest.memory.read_u16(chars).is_err(),
        "promoted storage is released"
    );

    assert_eq!(
        guest.call(
            "WindowsPreallocateStringBuffer",
            &[1, chars_out, handle_out]
        ),
        S_OK
    );
    let chars = guest.u64_at(chars_out);
    let buffer = guest.u64_at(handle_out);
    guest.memory.write_u16(chars, u16::from(b'x')).unwrap();
    guest.memory.write_u16(chars + 2, u16::from(b'!')).unwrap();
    assert_eq!(
        guest.call("WindowsPromoteStringBuffer", &[buffer, string_out]),
        E_INVALIDARG
    );
    assert_eq!(guest.u64_at(string_out), 0);
    assert_eq!(guest.call("WindowsDeleteStringBuffer", &[buffer]), S_OK);
}

#[test]
fn winrt_string_concatenation_comparison_and_trimming_use_utf16_units() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let out = SCRATCH + 0x100;
    let source = SCRATCH;
    write_units(&mut guest, source, &[u16::from(b'a'), 0, u16::from(b'b')]);
    assert_eq!(guest.call("WindowsCreateString", &[source, 3, out]), S_OK);
    let first = guest.u64_at(out);
    write_units(
        &mut guest,
        source + 0x20,
        &[u16::from(b'c'), u16::from(b'd')],
    );
    assert_eq!(
        guest.call("WindowsCreateString", &[source + 0x20, 2, out + 8]),
        S_OK
    );
    let second = guest.u64_at(out + 8);

    assert_eq!(
        guest.call("WindowsConcatString", &[first, second, out + 0x10]),
        S_OK
    );
    let joined = guest.u64_at(out + 0x10);
    assert_eq!(guest.call("WindowsGetStringLen", &[joined]), 5);
    let raw = guest.call("WindowsGetStringRawBuffer", &[joined, 0]);
    assert_eq!(
        units(&guest, raw, 6),
        [
            u16::from(b'a'),
            0,
            u16::from(b'b'),
            u16::from(b'c'),
            u16::from(b'd'),
            0
        ]
    );

    assert_eq!(
        guest.call("WindowsCompareStringOrdinal", &[first, second, out + 0x18]),
        S_OK
    );
    assert_eq!(guest.u32_at(out + 0x18) as i32, -1);
    assert_eq!(
        guest.call("WindowsCompareStringOrdinal", &[joined, joined, out + 0x18]),
        S_OK
    );
    assert_eq!(guest.u32_at(out + 0x18), 0);

    write_units(
        &mut guest,
        source + 0x40,
        &[u16::from(b'x'), u16::from(b'y')],
    );
    assert_eq!(
        guest.call("WindowsCreateString", &[source + 0x40, 2, out + 0x20]),
        S_OK
    );
    let trim_chars = guest.u64_at(out + 0x20);
    write_units(
        &mut guest,
        source + 0x60,
        &[
            u16::from(b'x'),
            u16::from(b'y'),
            u16::from(b'a'),
            u16::from(b'y'),
            u16::from(b'x'),
        ],
    );
    assert_eq!(
        guest.call("WindowsCreateString", &[source + 0x60, 5, out + 0x28]),
        S_OK
    );
    let padded = guest.u64_at(out + 0x28);
    assert_eq!(
        guest.call("WindowsTrimStringStart", &[padded, trim_chars, out + 0x30]),
        S_OK
    );
    let start = guest.u64_at(out + 0x30);
    assert_eq!(guest.call("WindowsGetStringLen", &[start]), 3);
    assert_eq!(
        guest.call("WindowsTrimStringEnd", &[padded, trim_chars, out + 0x38]),
        S_OK
    );
    let end = guest.u64_at(out + 0x38);
    assert_eq!(guest.call("WindowsGetStringLen", &[end]), 3);

    for string in [first, second, joined, trim_chars, padded, start, end] {
        assert_eq!(guest.call("WindowsDeleteString", &[string]), S_OK);
    }
}

#[test]
fn winrt_substrings_and_replacements_use_utf16_units() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let source = SCRATCH;
    let out = SCRATCH + 0x100;
    let text = [
        u16::from(b'h'),
        u16::from(b'e'),
        u16::from(b'l'),
        u16::from(b'l'),
        u16::from(b'o'),
        0,
        u16::from(b'w'),
        u16::from(b'o'),
        u16::from(b'r'),
        u16::from(b'l'),
        u16::from(b'd'),
    ];
    write_units(&mut guest, source, &text);
    assert_eq!(guest.call("WindowsCreateString", &[source, 11, out]), S_OK);
    let string = guest.u64_at(out);

    assert_eq!(guest.call("WindowsSubstring", &[string, 5, out + 8]), S_OK);
    let suffix = guest.u64_at(out + 8);
    assert_ne!(suffix, 0);
    assert_eq!(guest.call("WindowsGetStringLen", &[suffix]), 6);
    let raw = guest.call("WindowsGetStringRawBuffer", &[suffix, 0]);
    assert_eq!(
        units(&guest, raw, 6),
        [
            0,
            u16::from(b'w'),
            u16::from(b'o'),
            u16::from(b'r'),
            u16::from(b'l'),
            u16::from(b'd')
        ]
    );
    assert_eq!(guest.call("WindowsSubstring", &[string, 11, out + 8]), S_OK);
    assert_eq!(guest.u64_at(out + 8), 0);
    assert_eq!(
        guest.call("WindowsSubstring", &[string, 12, out + 8]),
        E_BOUNDS
    );

    assert_eq!(
        guest.call(
            "WindowsSubstringWithSpecifiedLength",
            &[string, 2, 4, out + 0x10]
        ),
        S_OK
    );
    let middle = guest.u64_at(out + 0x10);
    assert_eq!(guest.call("WindowsGetStringLen", &[middle]), 4);
    let raw = guest.call("WindowsGetStringRawBuffer", &[middle, 0]);
    assert_eq!(
        units(&guest, raw, 4),
        [u16::from(b'l'), u16::from(b'l'), u16::from(b'o'), 0]
    );
    assert_eq!(
        guest.call(
            "WindowsSubstringWithSpecifiedLength",
            &[string, 10, 1, out + 0x18]
        ),
        S_OK
    );
    let tail = guest.u64_at(out + 0x18);
    assert_eq!(guest.call("WindowsGetStringLen", &[tail]), 1);
    assert_eq!(
        guest.call(
            "WindowsSubstringWithSpecifiedLength",
            &[string, 10, 2, out + 0x18]
        ),
        E_BOUNDS
    );
    assert_eq!(
        guest.call(
            "WindowsSubstringWithSpecifiedLength",
            &[string, u64::from(u32::MAX), 1, out + 0x18]
        ),
        E_INVALIDARG
    );

    let repeated = [
        u16::from(b'a'),
        u16::from(b'b'),
        0,
        u16::from(b'a'),
        u16::from(b'b'),
    ];
    write_units(&mut guest, source + 0x40, &repeated);
    assert_eq!(
        guest.call("WindowsCreateString", &[source + 0x40, 5, out + 0x20]),
        S_OK
    );
    let original = guest.u64_at(out + 0x20);
    write_units(&mut guest, source + 0x60, b"ab".map(u16::from).as_slice());
    assert_eq!(
        guest.call("WindowsCreateString", &[source + 0x60, 2, out + 0x28]),
        S_OK
    );
    let needle = guest.u64_at(out + 0x28);
    write_units(&mut guest, source + 0x80, b"xy".map(u16::from).as_slice());
    assert_eq!(
        guest.call("WindowsCreateString", &[source + 0x80, 2, out + 0x30]),
        S_OK
    );
    let replacement = guest.u64_at(out + 0x30);

    assert_eq!(
        guest.call(
            "WindowsReplaceString",
            &[original, needle, replacement, out + 0x38]
        ),
        S_OK
    );
    let replaced = guest.u64_at(out + 0x38);
    assert_ne!(replaced, 0);
    assert_eq!(guest.call("WindowsGetStringLen", &[replaced]), 5);
    let raw = guest.call("WindowsGetStringRawBuffer", &[replaced, 0]);
    assert_eq!(
        units(&guest, raw, 5),
        [
            u16::from(b'x'),
            u16::from(b'y'),
            0,
            u16::from(b'x'),
            u16::from(b'y')
        ]
    );

    assert_eq!(
        guest.call("WindowsReplaceString", &[original, needle, 0, out + 0x40]),
        S_OK
    );
    let removed = guest.u64_at(out + 0x40);
    assert_eq!(guest.call("WindowsGetStringLen", &[removed]), 1);
    let raw = guest.call("WindowsGetStringRawBuffer", &[removed, 0]);
    assert_eq!(units(&guest, raw, 1), [0]);

    write_units(&mut guest, source + 0xa0, b"zz".map(u16::from).as_slice());
    assert_eq!(
        guest.call("WindowsCreateString", &[source + 0xa0, 2, out + 0x48]),
        S_OK
    );
    let absent = guest.u64_at(out + 0x48);
    assert_eq!(
        guest.call(
            "WindowsReplaceString",
            &[original, absent, replacement, out + 0x50]
        ),
        S_OK
    );
    let copied = guest.u64_at(out + 0x50);
    assert_ne!(copied, original);
    assert_eq!(guest.call("WindowsGetStringLen", &[copied]), 5);

    write_units(&mut guest, source + 0xc0, b"aaaa".map(u16::from).as_slice());
    assert_eq!(
        guest.call("WindowsCreateString", &[source + 0xc0, 4, out + 0x58]),
        S_OK
    );
    let overlapping_source = guest.u64_at(out + 0x58);
    write_units(&mut guest, source + 0xe0, b"b".map(u16::from).as_slice());
    assert_eq!(
        guest.call("WindowsCreateString", &[source + 0xe0, 1, out + 0x60]),
        S_OK
    );
    let one = guest.u64_at(out + 0x60);
    write_units(&mut guest, source + 0xf0, b"aa".map(u16::from).as_slice());
    assert_eq!(
        guest.call("WindowsCreateString", &[source + 0xf0, 2, out + 0x78]),
        S_OK
    );
    let overlap_needle = guest.u64_at(out + 0x78);
    assert_eq!(
        guest.call(
            "WindowsReplaceString",
            &[overlapping_source, overlap_needle, one, out + 0x68]
        ),
        S_OK
    );
    let nonoverlap = guest.u64_at(out + 0x68);
    assert_eq!(guest.call("WindowsGetStringLen", &[nonoverlap]), 2);
    let raw = guest.call("WindowsGetStringRawBuffer", &[nonoverlap, 0]);
    assert_eq!(units(&guest, raw, 2), [u16::from(b'b'), u16::from(b'b')]);
    assert_eq!(
        guest.call(
            "WindowsReplaceString",
            &[original, 0, replacement, out + 0x70]
        ),
        E_INVALIDARG
    );
    assert_eq!(guest.u64_at(out + 0x70), 0);

    for handle in [
        string,
        suffix,
        middle,
        tail,
        original,
        needle,
        replacement,
        replaced,
        removed,
        absent,
        copied,
        overlapping_source,
        one,
        overlap_needle,
        nonoverlap,
    ] {
        assert_eq!(guest.call("WindowsDeleteString", &[handle]), S_OK);
    }
}

#[test]
fn winrt_string_apis_reject_invalid_arguments_without_partial_writes() {
    let mut guest = Guest::new(IMPORTS, &[]);
    let out = SCRATCH;
    assert_eq!(guest.call("WindowsCreateString", &[0, 1, out]), E_POINTER);
    assert_eq!(guest.u64_at(out), 0);
    assert_eq!(
        guest.call("WindowsCreateString", &[SCRATCH + 0x20, 1, 0]),
        E_INVALIDARG
    );
    assert_eq!(
        guest.call("WindowsDuplicateString", &[0xdead, 0],),
        E_INVALIDARG
    );
    assert_eq!(
        guest.call("WindowsCompareStringOrdinal", &[0, 0, 0]),
        E_INVALIDARG
    );
    assert_eq!(
        guest.call("WindowsPreallocateStringBuffer", &[1, 0, out]),
        E_POINTER
    );
    assert_eq!(
        guest.call("WindowsTrimStringStart", &[0, 0, out]),
        E_INVALIDARG
    );
    assert_eq!(guest.u64_at(out), 0);
}
