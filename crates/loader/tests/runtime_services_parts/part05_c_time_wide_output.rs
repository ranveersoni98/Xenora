/// The C time services of package 5 of #459. The expectations are the
/// civil calendar itself: 2001-09-09 01:46:40 UTC is the second
/// 1_000_000_000, and 1970-01-01 was a Thursday.
#[test]
fn c_time_breaks_down_and_composes_the_injected_clock() {
    let (mut guest, _) = stdio_guest();
    // 1_000_000_000 seconds after the epoch.
    guest.memory.write_u64(LINE, 1_000_000_000).unwrap();
    let tm = guest.call("_gmtime64", &[LINE]);
    assert_ne!(tm, 0);
    fn field(guest: &Guest, tm: u64, index: u64) -> i32 {
        guest.memory.read_u32(tm + 4 * index).unwrap() as i32
    }
    macro_rules! field {
        ($index:expr) => {
            field(&guest, tm, $index)
        };
    }
    assert_eq!(field!(0), 40, "tm_sec");
    assert_eq!(field!(1), 46, "tm_min");
    assert_eq!(field!(2), 1, "tm_hour");
    assert_eq!(field!(3), 9, "tm_mday");
    assert_eq!(field!(4), 8, "tm_mon: September is 8");
    assert_eq!(field!(5), 101, "tm_year: 2001 is 101");
    assert_eq!(field!(6), 0, "tm_wday: a Sunday");
    assert_eq!(field!(7), 251, "tm_yday");
    assert_eq!(field!(8), 0, "tm_isdst: the clock is UTC");
    // The same address answers `_localtime64`: the machine's local time is
    // UTC, and one static buffer serves both, as the CRT keeps one.
    assert_eq!(guest.call("_localtime64", &[LINE]), tm);
    // The epoch itself: Thursday, January 1, 1970.
    guest.memory.write_u64(LINE, 0).unwrap();
    assert_eq!(guest.call("_gmtime64", &[LINE]), tm);
    assert_eq!(field!(6), 4, "the epoch was a Thursday");
    // Negative and post-3000 times are EINVAL with a null return.
    guest.memory.write_u64(LINE, u64::MAX).unwrap();
    assert_eq!(guest.call("_gmtime64", &[LINE]), 0);
    assert_eq!(guest.errno(), 22);
    guest.memory.write_u64(LINE, 32_535_216_000).unwrap();
    assert_eq!(guest.call("_gmtime64", &[LINE]), 0);
    assert_eq!(guest.errno(), 22);

    // `mktime` composes what `gmtime` breaks down, normalizes the fields in
    // place, and fills the weekday.
    guest.memory.write_u64(LINE, 1_000_000_000).unwrap();
    guest.call("_gmtime64", &[LINE]);
    // Copy the static tm into scratch memory mktime can normalize.
    let mut fields = [0u8; 36];
    guest.memory.read_bytes(tm, &mut fields).unwrap();
    guest.memory.write_bytes(LINE + 0x100, &fields).unwrap();
    let made = guest.call("_mktime64", &[LINE + 0x100]);
    assert_eq!(made, 1_000_000_000);
    // A month of 13 normalizes into the next year.
    guest.memory.write_u32(LINE + 0x100 + 16, 13).unwrap();
    guest.memory.write_u32(LINE + 0x100 + 20, 100).unwrap();
    let made = guest.call("_mktime64", &[LINE + 0x100]);
    // February of 2001, day 9, same time of day.
    guest.memory.write_u64(LINE, made).unwrap();
    guest.call("_gmtime64", &[LINE]);
    assert_eq!(field!(4), 1, "month 13 of 2000 is February 2001");
    assert_eq!(field!(5), 101);
    // 1969 is outside the CRT's range.
    guest.memory.write_u32(LINE + 0x100 + 20, 69).unwrap();
    assert_eq!(guest.call("_mktime64", &[LINE + 0x100]), u64::MAX);
    assert_eq!(guest.errno(), 22);
}

/// The string forms, `clock` and `difftime`, and the identity
/// `FileTimeToLocalFileTime`.
#[test]
fn c_time_formats_and_measures_as_the_crt_does() {
    let (mut guest, _) = stdio_guest();
    guest.memory.write_u64(LINE, 1_000_000_000).unwrap();
    let tm = guest.call("_gmtime64", &[LINE]);
    // `asctime` is the fixed 24-character shape the CRT writes.
    let text = guest.call("asctime", &[tm]);
    assert_ne!(text, 0);
    let mut bytes = [0u8; 26];
    guest.memory.read_bytes(text, &mut bytes).unwrap();
    assert_eq!(&bytes, b"Sun Sep  9 01:46:40 2001\n\0");
    // `_ctime64` of the same second is the same string, in the same buffer.
    assert_eq!(guest.call("_ctime64", &[LINE]), text);
    // Two-digit days pad with a zero, single-digit with a space: check the
    // tenth of September too.
    guest
        .memory
        .write_u64(LINE, 1_000_000_000 + 86_400)
        .unwrap();
    assert_eq!(guest.call("_ctime64", &[LINE]), text);
    guest.memory.read_bytes(text, &mut bytes).unwrap();
    assert_eq!(&bytes[8..10], b"10", "day 10");
    assert_eq!(&bytes[..19], b"Mon Sep 10 01:46:40");
    // `asctime_s` validates the buffer size and empties it on failure.
    let rc = guest.call("asctime_s", &[LINE + 0x200, 26, tm]);
    assert_eq!(rc, 0);
    guest.memory.read_bytes(LINE + 0x200, &mut bytes).unwrap();
    assert_eq!(&bytes[..5], b"Mon S");
    assert_eq!(guest.call("asctime_s", &[LINE + 0x200, 25, tm]), 22);
    assert_eq!(guest.memory.read_u8(LINE + 0x200).unwrap(), 0, "emptied");
    assert_eq!(guest.errno(), 22);
    // `strftime` for the C locale.
    let tm = guest.call("_gmtime64", &[LINE]);
    let format = LINE + 0x400;
    guest
        .memory
        .write_bytes(
            format,
            b"%Y-%m-%d %H:%M:%S %a %A %b %B %j %U %W %w %p %I %x %X %y %% %z %Z\0",
        )
        .unwrap();
    let len = guest.call("strftime", &[LINE + 0x600, 200, format, tm]);
    assert_ne!(len, 0);
    let mut out = vec![0u8; len as usize];
    guest.memory.read_bytes(LINE + 0x600, &mut out).unwrap();
    // 2001-09-10 01:46:40, Monday, the 253rd day, AM.
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "2001-09-10 01:46:40 Mon Monday Sep September 253 36 37 1 AM 01 09/10/01 01:46:40 01 % +0000 UTC"
    );
    // An unknown conversion copies verbatim, and too small a buffer is 0.
    guest.memory.write_bytes(format, b"%Q\0").unwrap();
    assert_eq!(guest.call("strftime", &[LINE + 0x600, 200, format, tm]), 2);
    assert_eq!(guest.call("strftime", &[LINE + 0x600, 2, format, tm]), 0);
    // `clock` reads the injected clock's performance count in milliseconds.
    assert_eq!(guest.call("clock", &[]), 0);
    // `difftime` subtracts. A double returns in XMM0, not the integer
    // register, so the call goes through the floating-point path.
    let diff = math_call(
        &mut guest,
        "_difftime64",
        &[],
        &[2_000_000_000, 1_500_000_000],
    );
    assert_eq!(
        f64::from_bits(diff as u64),
        500_000_000.0,
        "the difference is exact in a double"
    );
    // `FileTimeToLocalFileTime` copies: the machine's local time is UTC.
    guest.memory.write_u64(LINE, 123_456_789).unwrap();
    assert_eq!(guest.call("FileTimeToLocalFileTime", &[LINE, LINE + 8]), 1);
    assert_eq!(guest.memory.read_u64(LINE + 8).unwrap(), 123_456_789);
}

/// The wide conversions and classification of package 6 of #459. The
/// expectations are the C locale: every byte is the wide character of the
/// same value, a wide character above 255 has no multibyte form, and the
/// classes are the ASCII ones.
#[test]
fn wide_characters_convert_in_the_c_locale() {
    let (mut guest, _) = stdio_guest();
    // `mbstowcs` zero-extends every byte.
    guest.memory.write_bytes(LINE, b"abc\0").unwrap();
    assert_eq!(guest.call("mbstowcs", &[LINE + 0x100, LINE, 8]), 3);
    assert_eq!(
        guest.memory.read_u16(LINE + 0x100).unwrap(),
        u16::from(b'a')
    );
    assert_eq!(
        guest.memory.read_u16(LINE + 0x104).unwrap(),
        u16::from(b'c')
    );
    assert_eq!(
        guest.memory.read_u16(LINE + 0x106).unwrap(),
        0,
        "terminated"
    );
    // Fewer wide slots than bytes: no terminator, the count is the slots.
    assert_eq!(guest.call("mbstowcs", &[LINE + 0x100, LINE, 2]), 2);
    // A null destination is the length query.
    assert_eq!(guest.call("mbstowcs", &[0, LINE, 0]), 3);
    // `wcstombs` is the inverse, failing for a wide character above 255.
    assert_eq!(guest.call("wcstombs", &[LINE + 0x200, LINE + 0x100, 8]), 3);
    assert_eq!(
        &{
            let mut b = [0u8; 3];
            guest.memory.read_bytes(LINE + 0x200, &mut b).unwrap();
            b
        },
        b"abc"
    );
    guest.memory.write_u16(LINE + 0x100, 0x100).unwrap();
    assert_eq!(
        guest.call("wcstombs", &[LINE + 0x200, LINE + 0x100, 8]),
        u64::MAX
    );
    assert_eq!(guest.errno(), 42, "EILSEQ");
    // The single-character forms.
    guest.memory.write_bytes(LINE, b"z\0").unwrap();
    assert_eq!(guest.call("mbtowc", &[LINE + 0x100, LINE, 1]), 1);
    assert_eq!(
        guest.memory.read_u16(LINE + 0x100).unwrap(),
        u16::from(b'z')
    );
    assert_eq!(
        guest.call("mbtowc", &[LINE + 0x100, LINE, 0]),
        0xFFFF_FFFF,
        "-1 as an int"
    );
    assert_eq!(guest.call("wctomb", &[LINE + 0x300, u64::from(b'q')]), 1);
    assert_eq!(guest.memory.read_u8(LINE + 0x300).unwrap(), b'q');
    assert_eq!(
        guest.call("wctomb", &[LINE + 0x300, 0x100]),
        0xFFFF_FFFF,
        "-1 as an int"
    );
    assert_eq!(guest.call("mblen", &[LINE, 1]), 1);
    // The restartable forms advance their source pointer.
    guest.memory.write_bytes(LINE, b"xy\0").unwrap();
    guest.memory.write_u64(LINE + 0x400, LINE).unwrap();
    assert_eq!(
        guest.call("mbsrtowcs", &[LINE + 0x100, LINE + 0x400, 1, 0]),
        1
    );
    assert_eq!(
        guest.memory.read_u64(LINE + 0x400).unwrap(),
        LINE + 1,
        "advanced"
    );
    assert_eq!(
        guest.call("mbsrtowcs", &[LINE + 0x100, LINE + 0x400, 4, 0]),
        1
    );
    assert_eq!(
        guest.memory.read_u64(LINE + 0x400).unwrap(),
        0,
        "consumed the null"
    );

    // The classification is ASCII's, through `iswctype`'s bits.
    assert_eq!(
        guest.call("iswctype", &[u64::from(b'a'), 0x103]),
        1,
        "_ALPHA"
    );
    assert_eq!(
        guest.call("iswctype", &[u64::from(b'a'), 0x4]),
        0,
        "not a digit"
    );
    assert_eq!(guest.call("iswctype", &[u64::from(b'5'), 0x4]), 1, "_DIGIT");
    assert_eq!(
        guest.call("iswctype", &[0xE9, 0x103]),
        0,
        "no class above ASCII"
    );
    assert_eq!(
        guest.call("iswctype", &[u64::from(b' '), 0x40]),
        1,
        "_BLANK"
    );
    // The direct forms answer the same.
    assert_eq!(guest.call("iswalpha", &[u64::from(b'a')]), 1);
    assert_eq!(guest.call("iswalpha", &[u64::from(b'5')]), 0);
    assert_eq!(guest.call("iswspace", &[u64::from(b' ')]), 1);
    assert_eq!(guest.call("iswupper", &[u64::from(b'A')]), 1);
    assert_eq!(guest.call("towupper", &[u64::from(b'a')]), u64::from(b'A'));
    assert_eq!(guest.call("towlower", &[u64::from(b'A')]), u64::from(b'a'));
    assert_eq!(guest.call("towupper", &[u64::from(b'5')]), u64::from(b'5'));

    // `wcsncat` appends at most count units.
    let wide = |units: &[u16]| -> Vec<u8> { units.iter().flat_map(|u| u.to_le_bytes()).collect() };
    let mut start = wide(&[u16::from(b'a'), 0]);
    start.resize(16, 0);
    guest.memory.write_bytes(LINE + 0x500, &start).unwrap();
    let end = wide(&[u16::from(b'b'), u16::from(b'c'), u16::from(b'd'), 0]);
    guest.memory.write_bytes(LINE + 0x600, &end).unwrap();
    assert_eq!(
        guest.call("wcsncat", &[LINE + 0x500, LINE + 0x600, 2]),
        LINE + 0x500
    );
    assert_eq!(
        guest.memory.read_u16(LINE + 0x502).unwrap(),
        u16::from(b'b')
    );
    assert_eq!(
        guest.memory.read_u16(LINE + 0x504).unwrap(),
        u16::from(b'c')
    );
    assert_eq!(
        guest.memory.read_u16(LINE + 0x506).unwrap(),
        0,
        "terminated after count"
    );

    // `_wcsdup` copies.
    let dup = guest.call("_wcsdup", &[LINE + 0x600]);
    assert_ne!(dup, 0);
    assert_eq!(guest.memory.read_u16(dup).unwrap(), u16::from(b'b'));
    assert_eq!(guest.memory.read_u16(dup + 6).unwrap(), 0);
}

#[test]
fn formatted_output_refuses_what_it_cannot_print_correctly() {
    let (mut guest, [input, out, _]) = stdio_guest();
    let quiet = |guest: &Guest| {
        assert!(guest.state.standard_output().is_empty());
        assert!(guest.state.standard_error().is_empty());
    };

    // Null stream, null format.
    guest.set_errno(0);
    let format = place(&mut guest, TEXT, b"text");
    guest.memory.write_u64(STACK_TOP + 32, VA_LIST).unwrap();
    for args in [[MINGW_OPTIONS, 0, format, 0], [MINGW_OPTIONS, out, 0, 0]] {
        let result = guest.call("__stdio_common_vfprintf", &args);
        assert_eq!(result & 0xFFFF_FFFF, STDIO_MINUS_ONE, "{args:x?}");
        assert_eq!(guest.errno(), STDIO_EINVAL, "{args:x?}");
        guest.set_errno(0);
    }
    quiet(&guest);

    // %n is disabled by default, and a character with no meaning as a type
    // is invalid. The text before it is not written.
    for format in [&b"count%n"[..], b"before %d then %y", b"%", b"100%"] {
        let (count, exit) = print_with(&mut guest, MINGW_OPTIONS, out, format, &[1, 2]);
        assert_eq!((count, exit), (STDIO_MINUS_ONE, ExitReason::Halt));
        assert_eq!(guest.errno(), STDIO_EINVAL);
        guest.set_errno(0);
    }
    quiet(&guest);

    // Wide characters and strings are modelled with the measured
    // Windows-1252 default conversion (crt_format.rs): an unreadable
    // wide-string pointer faults exactly like an unreadable %s. The valid
    // wide cases are exercised after the quiet/errno checks below, so this
    // section's no-output expectation is unchanged.
    for format in [&b"%ls"[..], b"%S"] {
        let (_, exit) = print_with(&mut guest, MINGW_OPTIONS, out, format, &[1]);
        assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");
    }
    // Option bits that change how the format is read or that belong to the
    // buffer functions, and unknown bits.
    for options in [0x01, 0x02, 0x08, 0x40, 0x25, 1 << 32, u64::MAX] {
        let (_, exit) = print_with(&mut guest, options, out, b"x", &[]);
        assert_eq!(exit, LIMIT, "{options:#x}");
    }
    // A locale object.
    let format = place(&mut guest, TEXT, b"x");
    let args = [MINGW_OPTIONS, out, format, STRINGS];
    assert_eq!(guest.run("__stdio_common_vfprintf", &args).1, LIMIT);
    // stdin, and pointers that are no stream: beside a FILE object, inside
    // one, and elsewhere.
    for stream in [input, out + 1, out + 24, out - 16, TEXT, 8] {
        let (_, exit) = print_with(&mut guest, MINGW_OPTIONS, stream, b"x", &[]);
        assert_eq!(exit, LIMIT, "{stream:#x}");
    }
    // Unreadable memory is a fault at the address that could not be read.
    let unmapped = 0x9_0000_0000;
    let (_, exit) = print_with(&mut guest, MINGW_OPTIONS, out, b"%s", &[unmapped]);
    assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");
    guest.memory.write_u64(STACK_TOP + 32, unmapped).unwrap();
    for args in [
        [MINGW_OPTIONS, out, format, 0],
        [MINGW_OPTIONS, out, unmapped, 0],
    ] {
        let format_reads_arguments = place(&mut guest, TEXT, b"%d");
        assert_eq!(format_reads_arguments, format);
        let exit = guest.run("__stdio_common_vfprintf", &args).1;
        assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");
    }
    quiet(&guest);
    // None of the stops set errno.
    assert_eq!(guest.errno(), 0);

    // Valid wide conversions print: %ls reads a UTF-16LE string and %lc a
    // wide character, both converted with the measured default encoding.
    let wide = place_wide(&mut guest, STRINGS, "hi");
    let (count, exit) = print_with(&mut guest, MINGW_OPTIONS, out, b"%ls", &[wide]);
    assert_eq!((count, exit), (2, ExitReason::Halt));
    let (count, exit) = print_with(&mut guest, MINGW_OPTIONS, out, b"%lc", &[u64::from(b'A')]);
    assert_eq!((count, exit), (1, ExitReason::Halt));
    assert_eq!(guest.state.standard_output(), b"hiA");

    // A guest that never asked for its streams has none to write to.
    let mut fresh = Guest::new();
    fresh
        .memory
        .map_region(TEXT, TEXT_LEN, MemoryPermissions::READ_WRITE)
        .unwrap();
    let (_, exit) = print_with(&mut fresh, MINGW_OPTIONS, out, b"x", &[]);
    assert_eq!(exit, LIMIT);
}

/// `fwrite` "returns the number of full items the function writes" and, for a
/// null buffer or stream, sets `errno` to `EINVAL` and returns 0. `fputs`
/// returns "a nonnegative value if it's successful", copies no terminating
/// null, and returns `EOF` with `EINVAL` for a null pointer (Microsoft Learn).
#[test]
fn fwrite_and_fputs_write_to_the_captured_standard_streams() {
    let (mut guest, [input, out, err]) = stdio_guest();
    let text = place(&mut guest, TEXT, b"cleanup ran\nxyz");
    // Twelve items of one byte, then three items of four bytes to stderr.
    assert_eq!(guest.call("fwrite", &[text, 1, 12, out]), 12);
    assert_eq!(guest.call("fwrite", &[text, 4, 3, err]), 3);
    assert_eq!(guest.state.standard_output(), b"cleanup ran\r\n");
    assert_eq!(guest.state.standard_error(), b"cleanup ran\r\n");
    // No items or no size writes nothing and returns 0.
    for (size, count) in [(0, 5), (5, 0), (0, 0)] {
        assert_eq!(guest.call("fwrite", &[text, size, count, out]), 0);
    }
    assert_eq!(guest.state.standard_output().len(), 13);
    // A byte of zero is data to fwrite.
    assert_eq!(guest.call("fwrite", &[text + 14, 1, 2, out]), 2);
    assert_eq!(guest.state.standard_output()[13..], [b'z', 0]);

    guest.set_errno(0);
    for args in [[0, 1, 4, out], [text, 1, 4, 0]] {
        assert_eq!(guest.call("fwrite", &args), 0, "{args:x?}");
        assert_eq!(guest.errno(), STDIO_EINVAL, "{args:x?}");
        guest.set_errno(0);
    }
    // stdin, another pointer, more than this runtime transfers at once, a
    // product that overflows, and unreadable memory.
    for args in [
        [text, 1, 4, input],
        [text, 1, 4, TEXT],
        [text, 1, (1 << 20) + 1, out],
        [text, 1 << 33, 1 << 33, out],
    ] {
        assert_eq!(guest.run("fwrite", &args).1, LIMIT, "{args:x?}");
    }
    let exit = guest.run("fwrite", &[0x9_0000_0000, 1, 4, out]).1;
    assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");
    assert_eq!(guest.state.standard_output().len(), 15);
    assert_eq!(guest.errno(), 0);

    // fputs writes up to the terminator and not the terminator itself.
    let (mut guest, [input, out, err]) = stdio_guest();
    let text = place(&mut guest, TEXT, b"cleanup ran\n");
    assert_eq!(guest.call("fputs", &[text, out]) & 0xFFFF_FFFF, 0);
    let empty = place(&mut guest, STRINGS, b"");
    assert_eq!(guest.call("fputs", &[empty, out]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("fputs", &[text + 8, err]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.state.standard_output(), b"cleanup ran\r\n");
    assert_eq!(guest.state.standard_error(), b"ran\r\n");
    guest.set_errno(0);
    for args in [[0, out], [text, 0]] {
        assert_eq!(guest.call("fputs", &args) & 0xFFFF_FFFF, STDIO_MINUS_ONE);
        assert_eq!(guest.errno(), STDIO_EINVAL, "{args:x?}");
        guest.set_errno(0);
    }
    for args in [[text, input], [text, TEXT]] {
        assert_eq!(guest.run("fputs", &args).1, LIMIT, "{args:x?}");
    }
    let exit = guest.run("fputs", &[0x9_0000_0000, out]).1;
    assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");
    assert_eq!(guest.state.standard_output().len(), 13);
}

/// `fflush` "returns 0 if the buffer was successfully flushed", and a null
/// stream means every open stream. `setvbuf` "returns 0 if successful"; for a
/// null stream or a mode or size that is not valid it returns -1 and sets
/// `errno` to `EINVAL`. The modes are `_IOFBF` (0), `_IOLBF` (0x40) and
/// `_IONBF` (4), and the size must be from 2 to `INT_MAX` unless the mode is
/// `_IONBF` (Microsoft Learn; values from stdio.h).
#[test]
fn fflush_and_setvbuf_return_their_documented_results() {
    let (mut guest, [input, out, err]) = stdio_guest();
    for stream in [0, input, out, err] {
        assert_eq!(
            guest.call("fflush", &[stream]) & 0xFFFF_FFFF,
            0,
            "{stream:#x}"
        );
    }
    for stream in [TEXT, out + 4, 16] {
        assert_eq!(guest.run("fflush", &[stream]).1, LIMIT, "{stream:#x}");
    }

    const INT_MAX: u64 = 0x7FFF_FFFF;
    let junk = 0xFFFF_FFFF_0000_0000;
    guest.set_errno(0);
    for (args, result) in [
        // The call the mingw-w64 startup makes: stderr, unbuffered.
        ([err, 0, 4, 0], 0),
        // No buffer is used, regardless of buffer or size.
        ([out, TEXT, 4, 1], 0),
        ([out, 0, 4, u64::MAX], 0),
        ([out, 0, 0, 4096], 0),
        ([out, TEXT, 0, 2], 0),
        ([input, 0, 0x40, INT_MAX], 0),
        // The mode is an int.
        ([out, 0, junk | 0x40, 2], 0),
        // A size outside 2 to INT_MAX, and modes that are not one of the three.
        ([out, 0, 0, 1], STDIO_MINUS_ONE),
        ([out, 0, 0, 0], STDIO_MINUS_ONE),
        ([out, 0, 0x40, INT_MAX + 1], STDIO_MINUS_ONE),
        ([out, 0, 1, 4096], STDIO_MINUS_ONE),
        ([out, 0, 0x44, 4096], STDIO_MINUS_ONE),
        ([out, 0, 0xFFFF_FFFF, 4096], STDIO_MINUS_ONE),
        ([0, 0, 4, 0], STDIO_MINUS_ONE),
    ] {
        assert_eq!(
            guest.call("setvbuf", &args) & 0xFFFF_FFFF,
            result,
            "{args:x?}"
        );
        let errno = if result == 0 { 0 } else { STDIO_EINVAL };
        assert_eq!(guest.errno(), errno, "{args:x?}");
        guest.set_errno(0);
    }
    assert_eq!(guest.run("setvbuf", &[TEXT, 0, 4, 0]).1, LIMIT);

    // `setbuf` is the legacy reduction: the buffer pointer only chooses
    // between full and no buffering, and both are accepted for a real
    // stream because output is never held back either way.
    guest.set_errno(0);
    for stream in [input, out, err] {
        guest.call("setbuf", &[stream, TEXT]);
        assert_eq!(guest.errno(), 0, "{stream:#x}");
        guest.call("setbuf", &[stream, 0]);
        assert_eq!(guest.errno(), 0, "{stream:#x}");
    }
    // A null stream is errno EINVAL through the void return; a pointer
    // that is no stream stops the guest, as it does for `setvbuf`.
    guest.call("setbuf", &[0, TEXT]);
    assert_eq!(guest.errno(), STDIO_EINVAL);
    guest.set_errno(0);
    assert_eq!(guest.run("setbuf", &[TEXT, 0]).1, LIMIT);

    // Neither function holds output back or lets any through.
    assert!(guest.state.standard_output().is_empty());
    assert_eq!(print(&mut guest, out, b"now", &[]), 3);
    assert_eq!(guest.state.standard_output(), b"now");
}

/// Each captured stream keeps at most `MAX_CAPTURED_OUTPUT` bytes, counted
/// after the text-mode replacement, and a write that would pass it stops the
/// guest and adds nothing.
#[test]
fn captured_output_is_bounded() {
    let (mut guest, [_, out, err]) = stdio_guest();
    const CHUNK: u64 = 1 << 20;
    assert_eq!(MAX_CAPTURED_OUTPUT as u64, 16 * CHUNK);
    guest
        .memory
        .write_bytes(TEXT, &vec![b'x'; CHUNK as usize])
        .unwrap();
    for _ in 0..15 {
        assert_eq!(guest.call("fwrite", &[TEXT, 1, CHUNK, out]), CHUNK);
    }
    assert_eq!(guest.call("fwrite", &[TEXT, 1, CHUNK - 2, out]), CHUNK - 2);
    // Two bytes of room: a line feed takes both.
    guest.memory.write_bytes(TEXT, b"\n\nxx").unwrap();
    assert_eq!(guest.run("fwrite", &[TEXT, 1, 2, out]).1, LIMIT);
    assert_eq!(guest.run("fwrite", &[TEXT + 1, 1, 2, out]).1, LIMIT);
    assert_eq!(guest.state.standard_output().len(), MAX_CAPTURED_OUTPUT - 2);
    assert_eq!(guest.call("fwrite", &[TEXT, 1, 1, out]), 1);
    assert_eq!(guest.state.standard_output().len(), MAX_CAPTURED_OUTPUT);
    assert_eq!(guest.run("fwrite", &[TEXT + 2, 1, 1, out]).1, LIMIT);
    assert_eq!(guest.state.standard_output().len(), MAX_CAPTURED_OUTPUT);
    // The other stream has its own room.
    assert_eq!(guest.call("fwrite", &[TEXT + 2, 1, 2, err]), 2);
    assert_eq!(guest.state.standard_error(), b"xx");
}
