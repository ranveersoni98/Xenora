#[test]
fn multibyte_to_wide_converts_utf8_and_the_ansi_page() {
    let mut guest = Guest::new();
    guest
        .memory
        .map_region(CPBUF, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    // UTF-8 "h\u{e9}\u{20ac}": three characters, five bytes plus terminator.
    let text = place(&mut guest, CPBUF, "h\u{e9}\u{20ac}".as_bytes());
    let asked = call6(
        &mut guest,
        "MultiByteToWideChar",
        &[65001, 0, text, u64::MAX, 0, 0],
    );
    assert_eq!(asked, 4, "the terminator counts under a -1 byte count");
    let out = SCRATCH;
    let wrote = call6(
        &mut guest,
        "MultiByteToWideChar",
        &[65001, 0, text, u64::MAX, out, asked],
    );
    assert_eq!(wrote, 4);
    assert_eq!(guest.memory.read_u16(out).unwrap(), u16::from(b'h'));
    assert_eq!(guest.memory.read_u16(out + 2).unwrap(), 0xE9);
    assert_eq!(guest.memory.read_u16(out + 4).unwrap(), 0x20AC);
    assert_eq!(guest.memory.read_u16(out + 6).unwrap(), 0);
    // A positive byte count converts exactly that many bytes.
    let exact = call6(
        &mut guest,
        "MultiByteToWideChar",
        &[65001, 0, text, 1, out, 8],
    );
    assert_eq!(exact, 1);
    // The ANSI page: byte 0x80 is the euro sign, 0x81 is undefined.
    place(&mut guest, CPBUF + 0x40, &[0x80, 0x81]);
    let ansi = call6(
        &mut guest,
        "MultiByteToWideChar",
        &[1252, 0, CPBUF + 0x40, 2, out, 8],
    );
    assert_eq!(ansi, 2);
    assert_eq!(guest.memory.read_u16(out).unwrap(), 0x20AC);
    assert_eq!(
        guest.memory.read_u16(out + 2).unwrap(),
        0xFFFD,
        "a byte the page leaves undefined is replaced"
    );
    // CP_ACP resolves to UTF-8, the runtime's ANSI page: the ASCII byte
    // converts as itself.
    let pseudo = call6(&mut guest, "MultiByteToWideChar", &[0, 0, CPBUF, 1, out, 8]);
    assert_eq!(pseudo, 1);
    assert_eq!(guest.memory.read_u16(out).unwrap(), u16::from(b'h'));
    // A malformed sequence fails under MB_ERR_INVALID_CHARS and is replaced
    // without it.
    place(&mut guest, CPBUF + 0x80, &[0xFF]);
    let strict = call6(
        &mut guest,
        "MultiByteToWideChar",
        &[65001, 8, CPBUF + 0x80, 1, out, 8],
    );
    assert_eq!(strict, 0);
    assert_eq!(guest.last_error(), 1113, "ERROR_NO_UNICODE_TRANSLATION");
    let lenient = call6(
        &mut guest,
        "MultiByteToWideChar",
        &[65001, 0, CPBUF + 0x80, 1, out, 8],
    );
    assert_eq!(lenient, 1);
    assert_eq!(guest.memory.read_u16(out).unwrap(), 0xFFFD);
    // The failures: an unknown page, a zero byte count, flags past the one
    // documented, and a small output buffer.
    assert_eq!(
        call6(
            &mut guest,
            "MultiByteToWideChar",
            &[99999, 0, text, 1, out, 8]
        ),
        0
    );
    assert_eq!(guest.last_error(), 87, "ERROR_INVALID_PARAMETER");
    assert_eq!(
        call6(
            &mut guest,
            "MultiByteToWideChar",
            &[65001, 0, text, 0, out, 8]
        ),
        0
    );
    assert_eq!(guest.last_error(), 87);
    assert_eq!(
        call6(
            &mut guest,
            "MultiByteToWideChar",
            &[65001, 2, text, 1, out, 8]
        ),
        0
    );
    assert_eq!(guest.last_error(), 1004, "ERROR_INVALID_FLAGS");
    assert_eq!(
        call6(
            &mut guest,
            "MultiByteToWideChar",
            &[65001, 0, text, 4, out, 2]
        ),
        0
    );
    assert_eq!(guest.last_error(), 122, "ERROR_INSUFFICIENT_BUFFER");
}

#[test]
fn wide_char_to_multibyte_converts_utf8_and_marks_defaults() {
    let mut guest = Guest::new();
    guest
        .memory
        .map_region(CPBUF, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    // Wide "h\u{e9}" as units, then a terminator.
    for (index, unit) in [u16::from(b'h'), 0xE9, 0].iter().enumerate() {
        guest
            .memory
            .write_u16(CPBUF + index as u64 * 2, *unit)
            .unwrap();
    }
    let out = SCRATCH;
    let wrote = call6(
        &mut guest,
        "WideCharToMultiByte",
        &[65001, 0, CPBUF, u64::MAX, out, 16, 0, 0],
    );
    assert_eq!(wrote, 4, "h, two bytes for é, and the terminator");
    assert_eq!(guest.memory.read_u8(out).unwrap(), b'h');
    assert_eq!(guest.memory.read_u8(out + 1).unwrap(), 0xC3);
    assert_eq!(guest.memory.read_u8(out + 2).unwrap(), 0xA9);
    assert_eq!(guest.memory.read_u8(out + 3).unwrap(), 0);
    // A character the ANSI page cannot represent becomes the default byte
    // and sets the used-default flag.
    guest.memory.write_u16(CPBUF, 0x4E2D).unwrap();
    guest.memory.write_u16(CPBUF + 2, 0).unwrap();
    let used = SCRATCH + 0x40;
    let ansi = call6(
        &mut guest,
        "WideCharToMultiByte",
        &[1252, 0, CPBUF, u64::MAX, out, 16, 0, used],
    );
    assert_eq!(ansi, 2);
    assert_eq!(guest.memory.read_u8(out).unwrap(), b'?');
    assert_eq!(guest.memory.read_u32(used).unwrap(), 1);
    // The same input fails under WC_ERR_INVALID_CHARS.
    let strict = call6(
        &mut guest,
        "WideCharToMultiByte",
        &[1252, 0x80, CPBUF, u64::MAX, out, 16, 0, 0],
    );
    assert_eq!(strict, 0);
    assert_eq!(guest.last_error(), 1113);
    // UTF-8 refuses the default-character arguments, as documented.
    guest.memory.write_u8(CPBUF + 0x60, b'!').unwrap();
    assert_eq!(
        call6(
            &mut guest,
            "WideCharToMultiByte",
            &[65001, 0, CPBUF, u64::MAX, out, 16, CPBUF + 0x60, 0]
        ),
        0
    );
    assert_eq!(guest.last_error(), 87);
    // A size query answers the bytes needed: three for the character in
    // UTF-8, one for the terminator.
    let asked = call6(
        &mut guest,
        "WideCharToMultiByte",
        &[65001, 0, CPBUF, u64::MAX, 0, 0, 0, 0],
    );
    assert_eq!(asked, 4);
}

#[test]
fn the_codepages_answer_their_numbers() {
    let mut guest = Guest::new();
    assert_eq!(guest.call("GetACP", &[]), 65001);
    assert_eq!(guest.call("GetOEMCP", &[]), 437);
    assert_eq!(guest.call("IsValidCodePage", &[1252]), 1);
    assert_eq!(guest.call("IsValidCodePage", &[437]), 1);
    assert_eq!(guest.call("IsValidCodePage", &[65001]), 1);
    assert_eq!(guest.call("IsValidCodePage", &[0]), 0);
    assert_eq!(guest.call("IsValidCodePage", &[99999]), 0);
    let info = SCRATCH;
    assert_eq!(guest.call("GetCPInfo", &[1252, info]), 1);
    assert_eq!(guest.memory.read_u32(info).unwrap(), 1);
    assert_eq!(guest.call("GetCPInfo", &[65001, info]), 1);
    assert_eq!(guest.memory.read_u32(info).unwrap(), 4);
    assert_eq!(guest.call("GetCPInfo", &[99999, info]), 0);
    assert_eq!(guest.last_error(), 87);
}

#[test]
fn the_locale_is_en_us_and_answers_its_strings() {
    let mut guest = Guest::new();
    guest
        .memory
        .map_region(CPBUF, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    assert_eq!(guest.call("GetSystemDefaultLCID", &[]), 0x0409);
    assert_eq!(guest.call("GetUserDefaultLCID", &[]), 0x0409);
    assert_eq!(guest.call("GetUserDefaultLangID", &[]), 0x0409);
    // The locale name comes as wide units, its count including the
    // terminator, and the size query agrees.
    let asked = guest.call("GetUserDefaultLocaleName", &[0, 0]);
    assert_eq!(asked, 6);
    let wrote = guest.call("GetUserDefaultLocaleName", &[CPBUF, 16]);
    assert_eq!(wrote, 6);
    assert_eq!(guest.memory.read_u16(CPBUF).unwrap(), u16::from(b'e'));
    assert_eq!(guest.memory.read_u16(CPBUF + 6).unwrap(), u16::from(b'U'));
    assert_eq!(guest.memory.read_u16(CPBUF + 10).unwrap(), 0);
    assert_eq!(guest.call("GetUserDefaultLocaleName", &[CPBUF, 4]), 0);
    assert_eq!(guest.last_error(), 122, "ERROR_INSUFFICIENT_BUFFER");
    // LOCALE_SENGLANGUAGE (0x1001) is "English" in every form.
    let wide = guest.call("GetLocaleInfoW", &[0x0409, 0x1001, CPBUF, 32]);
    assert_eq!(wide, 8, "seven letters and the terminator");
    assert_eq!(guest.memory.read_u16(CPBUF).unwrap(), u16::from(b'E'));
    let narrow = guest.call("GetLocaleInfoA", &[0x0409, 0x1001, CPBUF, 32]);
    assert_eq!(narrow, 8);
    assert_eq!(guest.memory.read_u8(CPBUF).unwrap(), b'E');
    assert_eq!(guest.memory.read_u8(CPBUF + 7).unwrap(), 0);
    // The ex form: a null name is the user default, "en-US" any case names
    // the one locale, anything else fails.
    place(&mut guest, CPBUF + 0x40, b"E\0N\0-\0u\0s\0\0\0");
    // The units above were placed as bytes; write them properly as units.
    for (index, unit) in [b'E', b'N', b'-', b'u', b's', 0u8].iter().enumerate() {
        guest
            .memory
            .write_u16(CPBUF + 0x40 + index as u64 * 2, u16::from(*unit))
            .unwrap();
    }
    let ex = guest.call("GetLocaleInfoEx", &[CPBUF + 0x40, 0x005C, CPBUF, 32]);
    assert_eq!(ex, 6, "en-US and its terminator");
    let null_name = guest.call("GetLocaleInfoEx", &[0, 0x000E, CPBUF, 32]);
    assert_eq!(null_name, 2, "the decimal point and its terminator");
    assert_eq!(guest.memory.read_u16(CPBUF).unwrap(), u16::from(b'.'));
    // The failures: another locale, an unknown type, the number form.
    assert_eq!(
        guest.call("GetLocaleInfoW", &[0x040C, 0x1001, CPBUF, 32]),
        0
    );
    assert_eq!(guest.last_error(), 87, "ERROR_INVALID_PARAMETER");
    assert_eq!(
        guest.call("GetLocaleInfoW", &[0x0409, 0x7777, CPBUF, 32]),
        0
    );
    assert_eq!(guest.last_error(), 87);
    assert_eq!(
        guest.call("GetLocaleInfoW", &[0x0409, 0x2000_000E, CPBUF, 32]),
        0
    );
    assert_eq!(guest.last_error(), 87);
    // The size query and the small buffer.
    assert_eq!(guest.call("GetLocaleInfoW", &[0x0409, 0x1001, 0, 0]), 8);
    assert_eq!(guest.call("GetLocaleInfoW", &[0x0409, 0x1001, CPBUF, 4]), 0);
    assert_eq!(guest.last_error(), 122);
}
