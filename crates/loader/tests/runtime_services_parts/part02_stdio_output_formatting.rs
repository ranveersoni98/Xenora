/// `__acrt_iob_func` (corecrt_wstdio.h) is what `stdin`, `stdout` and
/// `stderr` expand to: indices 0, 1 and 2. A `FILE` is one pointer wide.
#[test]
fn standard_streams_are_three_stable_file_objects() {
    let (mut guest, streams) = stdio_guest();
    let mut sorted = streams;
    sorted.sort_unstable();
    assert!(sorted[0] != 0 && sorted[1] - sorted[0] >= 8 && sorted[2] - sorted[1] >= 8);
    // Each call returns the same object, and the index is an unsigned int.
    for (index, stream) in streams.into_iter().enumerate() {
        let index = index as u64;
        assert_eq!(guest.call("__acrt_iob_func", &[index]), stream);
        assert_eq!(
            guest.call("__acrt_iob_func", &[0xFFFF_FFFF_0000_0000 | index]),
            stream
        );
    }
    // There is no fourth standard stream.
    for index in [3, 4, 0x8000_0000, 0xFFFF_FFFF] {
        assert_eq!(
            guest.run("__acrt_iob_func", &[index]).1,
            LIMIT,
            "{index:#x}"
        );
    }
    // Asking for a stream writes nothing to it.
    assert!(guest.state.standard_output().is_empty());
    assert!(guest.state.standard_error().is_empty());
}

/// `__stdio_common_vfprintf` is what `printf` and `fprintf` call. It returns
/// "the number of characters written" (Microsoft Learn, vfprintf). The
/// standard streams are text-mode streams, where "each line feed is replaced
/// with a carriage return-line feed pair" that "has no effect on the return
/// value" (fwrite). Expected text follows the format specification page.
#[test]
fn formatted_output_reaches_the_captured_standard_streams() {
    let (mut guest, [_, out, err]) = stdio_guest();
    // The calls the Gate A2 program makes, with the options mingw-w64 passes.
    assert_eq!(print(&mut guest, out, b"gate a2: %d arguments\n", &[3]), 21);
    let one = place(&mut guest, STRINGS, b"one");
    assert_eq!(print(&mut guest, out, b"arg %d = %s\n", &[1, one]), 12);
    assert_eq!(
        guest.state.standard_output(),
        b"gate a2: 3 arguments\r\narg 1 = one\r\n"
    );
    assert!(guest.state.standard_error().is_empty());

    // stderr is a separate buffer.
    assert_eq!(print(&mut guest, err, b"%s: %#x\n", &[one, 0xa2]), 10);
    assert_eq!(guest.state.standard_error(), b"one: 0xa2\r\n");
    assert_eq!(guest.state.standard_output().len(), 35);

    // The arguments are 8-byte slots read in order from the va_list: a width
    // from *, an int whose upper half is junk, a 64-bit value, a string with
    // a precision, a character and a pointer.
    let junk = 0xDEAD_BEEF_0000_0000;
    let slots = [
        6,
        junk | 0xFFFF_FFFE,
        u64::MAX,
        one,
        u64::from(b'!'),
        0x1_4000_2000,
    ];
    let (mut fresh, [_, out, _]) = stdio_guest();
    let one = place(&mut fresh, STRINGS, b"one");
    let slots = [slots[0], slots[1], slots[2], one, slots[4], slots[5]];
    let text: &[u8] = b"[%*d] %llu %.2s%c %p";
    // The result is the number of characters in the text below: 50.
    let expected: &[u8] = b"[    -2] 18446744073709551615 on! 0000000140002000";
    assert_eq!(print(&mut fresh, out, text, &slots), 50);
    assert_eq!(expected.len(), 50);
    assert_eq!(fresh.state.standard_output(), expected);

    // A double is one slot of the va_list too: its bits, between an int and
    // a string. 0.1 is not exact, and prints as its nearest decimal.
    let (mut fresh, [_, out, _]) = stdio_guest();
    let one = place(&mut fresh, STRINGS, b"one");
    let slots = [
        7,
        3.25f64.to_bits(),
        one,
        0.1f64.to_bits(),
        (-1e100f64).to_bits(),
    ];
    let text: &[u8] = b"%d %.2f %s %g %e";
    let expected: &[u8] = b"7 3.25 one 0.1 -1.000000e+100";
    assert_eq!(print(&mut fresh, out, text, &slots), 29);
    assert_eq!(expected.len(), 29);
    assert_eq!(fresh.state.standard_output(), expected);

    // The option bits that concern floating point. With the three-digit
    // exponent bit the e style has three; without the standard rounding bit
    // the conversion still prints, rounding ties away from zero instead of
    // to the even digit - and 1.5 at six fractional digits is exact, so the
    // two modes agree here.
    let (mut fresh, [_, out, _]) = stdio_guest();
    let slots = [1.5f64.to_bits()];
    let (count, exit) = print_with(&mut fresh, MINGW_OPTIONS | 0x10, out, b"%e", &slots);
    assert_eq!((count, exit), (13, ExitReason::Halt));
    assert_eq!(fresh.state.standard_output(), b"1.500000e+000");
    for options in [0x04, 0x00, 0x14] {
        let (count, exit) = print_with(&mut fresh, options, out, b" %d", &[7]);
        assert_eq!((count, exit), (2, ExitReason::Halt), "{options:#x}");
        let (count, exit) = print_with(&mut fresh, options, out, b"%f", &slots);
        assert_eq!((count, exit), (8, ExitReason::Halt), "{options:#x}");
    }
    assert_eq!(
        fresh.state.standard_output(),
        b"1.500000e+000 71.500000 71.500000 71.500000"
    );

    // Several line feeds in one call, text with none, and an empty format.
    let (mut guest, [_, out, _]) = stdio_guest();
    assert_eq!(print(&mut guest, out, b"a\n\nb\n", &[]), 5);
    assert_eq!(print(&mut guest, out, b"no newline", &[]), 10);
    assert_eq!(print(&mut guest, out, b"", &[]), 0);
    // A carriage return the program wrote itself is kept as it is.
    assert_eq!(print(&mut guest, out, b"\r\n", &[]), 2);
    assert_eq!(
        guest.state.standard_output(),
        b"a\r\n\r\nb\r\nno newline\r\r\n"
    );

    // The option bits that concern wide functions and floating point change
    // nothing here.
    for options in [0, 0x04, 0x10, 0x20, 0x24, 0x34] {
        let (mut guest, [_, out, _]) = stdio_guest();
        let (count, exit) = print_with(&mut guest, options, out, b"%5.3d|%-4x|", &[7, 255]);
        assert_eq!((count, exit), (11, ExitReason::Halt), "{options:#x}");
        assert_eq!(
            guest.state.standard_output(),
            b"  007|ff  |",
            "{options:#x}"
        );
    }
}

#[test]
fn hexadecimal_float_rounding_follows_the_rounding_mode() {
    // 1.53125 is exactly 0x1.88p+0: at precision 1 the first dropped digit
    // is exactly half a unit of the last kept one. Ties-to-even keeps the
    // even digit 8; the legacy mode rounds away from zero, up to 9. The
    // pre-2015 library never printed hexadecimal floating-point at all, so
    // the legacy answer is Xenora's consistent extension of its documented
    // decimal rounding rule, not measured behavior.
    let (mut fresh, [_, out, _]) = stdio_guest();
    let slots = [1.53125f64.to_bits()];
    let (count, exit) = print_with(&mut fresh, MINGW_OPTIONS, out, b"%.1a", &slots);
    assert_eq!((count, exit), (8, ExitReason::Halt));
    assert_eq!(fresh.state.standard_output(), b"0x1.8p+0");
    let (mut fresh, [_, out, _]) = stdio_guest();
    let (count, exit) = print_with(&mut fresh, MINGW_OPTIONS & !0x20, out, b"%.1a", &slots);
    assert_eq!((count, exit), (8, ExitReason::Halt));
    assert_eq!(fresh.state.standard_output(), b"0x1.9p+0");

    // The halfway case at the leading digit: 1.5 is exactly 0x1.8p+0, and
    // the kept digit 1 is odd, so both modes round it up.
    let (mut fresh, [_, out, _]) = stdio_guest();
    let slots = [1.5f64.to_bits()];
    for options in [MINGW_OPTIONS, MINGW_OPTIONS & !0x20] {
        let before = fresh.state.standard_output().len();
        let (count, exit) = print_with(&mut fresh, options, out, b"%.0A", &slots);
        assert_eq!((count, exit), (6, ExitReason::Halt), "{options:#x}");
        assert_eq!(&fresh.state.standard_output()[before..], b"0X2P+0");
    }
    // 1.25 is 0x1.4p+0: the dropped digit is below half, so both modes
    // round it down.
    let (mut fresh, [_, out, _]) = stdio_guest();
    let slots = [1.25f64.to_bits()];
    for options in [MINGW_OPTIONS, MINGW_OPTIONS & !0x20] {
        let before = fresh.state.standard_output().len();
        let (count, exit) = print_with(&mut fresh, options, out, b"%.0a", &slots);
        assert_eq!((count, exit), (6, ExitReason::Halt), "{options:#x}");
        assert_eq!(&fresh.state.standard_output()[before..], b"0x1p+0");
    }
}

#[test]
fn closing_a_standard_descriptor_succeeds_and_fails_everything_after() {
    let (mut guest, [input, out, err]) = stdio_guest();
    guest.state.set_standard_input(b"abc");
    let fd = guest.call("_fileno", &[input]) & 0xFFFF_FFFF;
    assert_eq!(fd, 0);
    // Closing descriptor 0 succeeds, as the CRT allows it.
    assert_eq!(guest.call("_close", &[0]) & 0xFFFF_FFFF, 0);
    // Every later operation on it fails with EBADF: the descriptor read,
    // the stream reads and the terminal query. A second close has nothing.
    guest.set_errno(0);
    let buf = TEXT + 0x4000;
    assert_eq!(guest.call("_read", &[0, buf, 4]) & 0xFFFF_FFFF, 0xFFFF_FFFF);
    assert_eq!(guest.errno(), EBADF);
    guest.set_errno(0);
    assert_eq!(guest.call("_filbuf", &[input]) & 0xFFFF_FFFF, 0xFFFF_FFFF);
    assert_eq!(guest.errno(), EBADF);
    guest.set_errno(0);
    assert_eq!(guest.call("fgetc", &[input]) & 0xFFFF_FFFF, 0xFFFF_FFFF);
    assert_eq!(guest.errno(), EBADF);
    guest.set_errno(0);
    assert_eq!(guest.call("_isatty", &[0]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.errno(), EBADF);
    assert_eq!(guest.call("_close", &[0]) & 0xFFFF_FFFF, 0xFFFF_FFFF);

    // The same for the output side: closing descriptor 1 succeeds, writes
    // through the descriptor and the stream fail, and nothing is captured.
    assert_eq!(guest.call("_close", &[1]) & 0xFFFF_FFFF, 0);
    guest.memory.write_bytes(buf, b"xy").unwrap();
    guest.set_errno(0);
    assert_eq!(
        guest.call("_write", &[1, buf, 2]) & 0xFFFF_FFFF,
        0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), EBADF);
    guest.set_errno(0);
    assert_eq!(
        guest.call("_flsbuf", &[b'x' as u64, out]) & 0xFFFF_FFFF,
        0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), EBADF);
    assert!(guest.state.standard_output().is_empty());
    // stderr is untouched: its descriptor still writes and captures.
    assert_eq!(guest.call("_write", &[2, buf, 2]) & 0xFFFF_FFFF, 2);
    assert_eq!(guest.state.standard_error(), b"xy");
    let _ = err;
}

#[test]
fn the_nul_device_is_open_read_and_written_through_the_crt() {
    let (mut guest, [_, _, _]) = stdio_guest();
    let buf = TEXT + 0x4000;
    // `_open` of the device names succeeds for reading and writing alike,
    // in any directory position and with the extension the name rules strip.
    for name in [b"nul\0".as_slice(), b"NUL.TXT\0", b"dev\\nul\0"] {
        guest.memory.write_bytes(NAME, name).unwrap();
        let fd = guest.call("_open", &[NAME, 2 | 0x8000, 0]) & 0xFFFF_FFFF;
        assert!((3..0x8000).contains(&fd), "{fd:x} for {name:?}");
        // A write discards and reports the count.
        guest.memory.write_bytes(buf, b"noise").unwrap();
        assert_eq!(guest.call("_write", &[fd, buf, 5]) & 0xFFFF_FFFF, 5);
        // A read is end of file: a zero count, no error.
        assert_eq!(guest.call("_read", &[fd, buf, 8]) & 0xFFFF_FFFF, 0);
        assert_eq!(guest.call("_close", &[fd]) & 0xFFFF_FFFF, 0);
    }
    // The device is no drive file: `_access` of the plain name misses it,
    // exactly as the drive has no such entry.
    guest.memory.write_bytes(NAME, b"nul\0").unwrap();
    guest.set_errno(0);
    assert_eq!(
        guest.call("_access", &[NAME, 0]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    // A component after the device name cannot resolve, and the other DOS
    // device names stay rejected.
    for bad in [b"nul\\child\0".as_slice(), b"con\0", b"com1\0"] {
        guest.memory.write_bytes(NAME, bad).unwrap();
        guest.set_errno(0);
        let fd = guest.call("_open", &[NAME, 2, 0]) & 0xFFFF_FFFF;
        assert_eq!(fd, (-1i32) as u32 as u64, "{bad:?}");
    }
}

#[test]
fn snprintf_writes_inside_the_buffer_and_returns_the_would_be_length() {
    let one_slot = &[42];
    // A fit: the text, its terminator, and the result is the length. The
    // guard byte after the terminator is not touched.
    let mut guest = buffer_guest();
    guest.memory.write_bytes(SCRATCH, &[0xAA; 0x20]).unwrap();
    let result = buffer_print(&mut guest, STANDARD, SCRATCH + 4, 8, b"<%d>", one_slot);
    assert_eq!(result, 4);
    assert_eq!(
        buffer_bytes(&guest, SCRATCH, 16),
        *b"\xaa\xaa\xaa\xaa<42>\x00\xaa\xaa\xaa\xaa\xaa\xaa\xaa"
    );

    // An exact fit: the terminator is the last byte of the buffer.
    let mut guest = buffer_guest();
    assert_eq!(
        buffer_print(&mut guest, STANDARD, SCRATCH, 5, b"<%d>", one_slot),
        4
    );
    assert_eq!(buffer_bytes(&guest, SCRATCH, 5), *b"<42>\x00");

    // One byte short, and more: the terminator is still written, over the
    // last character, and the result is the length the text would have.
    let mut guest = buffer_guest();
    assert_eq!(
        buffer_print(&mut guest, STANDARD, SCRATCH, 4, b"<%d>", one_slot),
        4
    );
    assert_eq!(buffer_bytes(&guest, SCRATCH, 4), *b"<42\x00");
    let mut guest = buffer_guest();
    assert_eq!(
        buffer_print(&mut guest, STANDARD, SCRATCH, 2, b"<%d>", one_slot),
        4
    );
    assert_eq!(buffer_bytes(&guest, SCRATCH, 2), *b"<\x00");

    // A zero count writes nothing, not even the terminator, and still
    // returns the length. A null buffer with a zero count is the size query.
    let mut guest = buffer_guest();
    guest.memory.write_bytes(SCRATCH, &[0xAA; 4]).unwrap();
    assert_eq!(
        buffer_print(&mut guest, STANDARD, SCRATCH, 0, b"<%d>", one_slot),
        4
    );
    assert_eq!(buffer_bytes(&guest, SCRATCH, 4), [0xAA; 4]);
    let mut guest = buffer_guest();
    assert_eq!(
        buffer_print(&mut guest, STANDARD, 0, 0, b"<%d>", one_slot),
        4
    );

    // sprintf passes the standard bit with a count of SIZE_MAX: no
    // truncation is possible, as the formatter itself is bounded.
    let mut guest = buffer_guest();
    assert_eq!(
        buffer_print(&mut guest, STANDARD, SCRATCH, u64::MAX, b"<%d>", one_slot),
        4
    );
    assert_eq!(buffer_bytes(&guest, SCRATCH, 5), *b"<42>\x00");

    // A null buffer with a nonzero count, or a null format: -1 with EINVAL.
    let mut guest = buffer_guest();
    assert_eq!(
        buffer_print(&mut guest, STANDARD, 0, 8, b"<%d>", one_slot),
        u32::MAX as u64
    );
    assert_eq!(guest.errno(), 22);
    let mut guest = buffer_guest();
    assert_eq!(buffer_print(&mut guest, STANDARD, SCRATCH, 8, b"", &[]), 0);
    assert_eq!(buffer_bytes(&guest, SCRATCH, 1), *b"\x00");
}

#[test]
fn legacy_snprintf_truncates_without_a_terminator_and_returns_minus_one() {
    let one_slot = &[42];
    // Microsoft's _snprintf page: len < count stores len characters, appends
    // the terminator and returns len.
    let mut guest = buffer_guest();
    assert_eq!(
        buffer_print(&mut guest, LEGACY, SCRATCH, 6, b"<%d>", one_slot),
        4
    );
    assert_eq!(buffer_bytes(&guest, SCRATCH, 6), *b"<42>\x00\x00");
    // An exact fit returns the length and leaves the next byte untouched.
    let mut guest = buffer_guest();
    guest.memory.write_bytes(SCRATCH, &[0xAA; 5]).unwrap();
    assert_eq!(
        buffer_print(&mut guest, LEGACY, SCRATCH, 4, b"<%d>", one_slot),
        4
    );
    assert_eq!(buffer_bytes(&guest, SCRATCH, 5), *b"<42>\xAA");
    // A shorter buffer stores count characters and returns a negative value.
    for count in [3u64, 1] {
        let mut guest = buffer_guest();
        guest.memory.write_bytes(SCRATCH, &[0xAA; 8]).unwrap();
        assert_eq!(
            buffer_print(&mut guest, LEGACY, SCRATCH, count, b"<%d>", one_slot),
            u32::MAX as u64,
            "count {count}"
        );
        let expect: Vec<u8> = b"<42>".iter().copied().take(count as usize).collect();
        assert_eq!(
            buffer_bytes(&guest, SCRATCH, count as usize),
            expect,
            "count {count}"
        );
        assert_eq!(
            buffer_bytes(&guest, SCRATCH, 8)[count as usize],
            0xAA,
            "count {count}"
        );
    }
    // Truncation is no errno error: the guest's errno is left alone.
    let mut guest = buffer_guest();
    guest.set_errno(42);
    assert_eq!(
        buffer_print(&mut guest, LEGACY, SCRATCH, 2, b"<%d>", one_slot),
        u32::MAX as u64
    );
    assert_eq!(guest.errno(), 42);
    // An empty result exactly fits zero bytes, with no memory access.
    let mut guest = buffer_guest();
    let unmapped = 0x1000;
    assert!(guest.memory.read_u8(unmapped).is_err());
    assert_eq!(buffer_print(&mut guest, LEGACY, unmapped, 0, b"", &[]), 0);
    assert_eq!(
        buffer_print(&mut guest, LEGACY, unmapped, 0, b"<%d>", one_slot),
        u32::MAX as u64
    );
    let mut guest = buffer_guest();
    guest.set_errno(42);
    assert_eq!(buffer_print(&mut guest, LEGACY, 0, 0, b"<%d>", one_slot), 4);
    assert_eq!(guest.errno(), 42);
    assert_eq!(
        buffer_print(&mut guest, LEGACY, 0, 4, b"<%d>", one_slot),
        u32::MAX as u64
    );
    assert_eq!(guest.errno(), 22);
    // Both behaviour bits at once contradict each other and stop the guest.
    let mut guest = buffer_guest();
    let (_, exit) = buffer_print_with(
        &mut guest,
        "__stdio_common_vsprintf",
        STANDARD | 0x1,
        SCRATCH,
        8,
        b"x",
        &[],
    );
    assert_eq!(exit, LIMIT);
}

#[test]
fn secure_sprintf_empties_the_buffer_and_reports_the_error() {
    let one_slot = &[42];
    // sprintf_s passes neither behaviour bit. A fit writes the text and its
    // terminator and returns the length; the exact fit included.
    for count in [6u64, 5] {
        let mut guest = buffer_guest();
        let (result, exit) = buffer_print_with(
            &mut guest,
            "__stdio_common_vsprintf_s",
            MINGW_OPTIONS,
            SCRATCH,
            count,
            b"<%d>",
            one_slot,
        );
        assert_eq!((result, exit), (4, ExitReason::Halt), "count {count}");
        assert_eq!(
            buffer_bytes(&guest, SCRATCH, 5),
            *b"<42>\x00",
            "count {count}"
        );
    }
    // A buffer too small for the text and its terminator becomes the empty
    // string, the result is -1 and errno is ERANGE.
    let mut guest = buffer_guest();
    guest.memory.write_bytes(SCRATCH, b"abcdef\x00").unwrap();
    let (result, exit) = buffer_print_with(
        &mut guest,
        "__stdio_common_vsprintf_s",
        MINGW_OPTIONS,
        SCRATCH,
        4,
        b"<%d>",
        one_slot,
    );
    assert_eq!((result, exit), (u32::MAX as u64, ExitReason::Halt));
    assert_eq!(guest.errno(), 34);
    assert_eq!(buffer_bytes(&guest, SCRATCH, 7), *b"\x00bcdef\x00");
    // A null buffer or format or a zero count: -1 with EINVAL.
    let mut guest = buffer_guest();
    for (buffer, count) in [(0, 8), (SCRATCH, 0)] {
        let (result, exit) = buffer_print_with(
            &mut guest,
            "__stdio_common_vsprintf_s",
            MINGW_OPTIONS,
            buffer,
            count,
            b"<%d>",
            one_slot,
        );
        assert_eq!((result, exit), (u32::MAX as u64, ExitReason::Halt));
        assert_eq!(guest.errno(), 22);
    }
    // An invalid format empties the buffer too.
    let mut guest = buffer_guest();
    guest.memory.write_bytes(SCRATCH, b"abcdef\x00").unwrap();
    let (result, exit) = buffer_print_with(
        &mut guest,
        "__stdio_common_vsprintf_s",
        MINGW_OPTIONS,
        SCRATCH,
        8,
        b"%n",
        &[SCRATCH],
    );
    assert_eq!((result, exit), (u32::MAX as u64, ExitReason::Halt));
    assert_eq!(guest.errno(), 22);
    assert_eq!(buffer_bytes(&guest, SCRATCH, 7), *b"\x00bcdef\x00");
}

#[test]
fn sprintf_faults_inside_the_buffer_stop_the_guest_and_nothing_leaves_it() {
    // A buffer that is not mapped at all: the write faults and the guest
    // stops instead of losing the text.
    let mut guest = buffer_guest();
    let (_, exit) = buffer_print_with(
        &mut guest,
        "__stdio_common_vsprintf",
        STANDARD,
        0x10,
        8,
        b"<%d>",
        &[42],
    );
    assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");
    // If the payload fits in mapped storage but its terminator does not,
    // the checked write faults before it changes any payload bytes.
    for (service, options) in [
        ("__stdio_common_vsprintf", STANDARD),
        ("__stdio_common_vsprintf", LEGACY),
        ("__stdio_common_vsprintf_s", MINGW_OPTIONS),
    ] {
        let mut guest = buffer_guest();
        let buffer = TEXT + TEXT_LEN as u64 - 4;
        assert!(guest.memory.read_u8(buffer + 4).is_err());
        guest.memory.write_bytes(buffer, &[0xAA; 4]).unwrap();
        let (_, exit) = buffer_print_with(&mut guest, service, options, buffer, 5, b"<%d>", &[42]);
        assert!(
            matches!(exit, ExitReason::MemoryFault(_)),
            "{service}: {exit:?}"
        );
        assert_eq!(buffer_bytes(&guest, buffer, 4), [0xAA; 4]);
    }
    // A truncated write touches neither the byte before the buffer nor the
    // first byte past it.
    let mut guest = buffer_guest();
    guest.memory.write_bytes(SCRATCH, &[0xAA; 0x20]).unwrap();
    let result = buffer_print(&mut guest, STANDARD, SCRATCH + 1, 3, b"<%d>", &[42]);
    assert_eq!(result, 4);
    let bytes = buffer_bytes(&guest, SCRATCH, 8);
    assert_eq!(bytes[0], 0xAA);
    assert_eq!(&bytes[1..4], b"<4\x00");
    assert_eq!(bytes[4], 0xAA);
    // And the legacy form, which writes up to count characters.
    let mut guest = buffer_guest();
    guest.memory.write_bytes(SCRATCH, &[0xAA; 0x20]).unwrap();
    let result = buffer_print(&mut guest, LEGACY, SCRATCH + 1, 2, b"<%d>", &[42]);
    assert_eq!(result, u32::MAX as u64);
    let bytes = buffer_bytes(&guest, SCRATCH, 8);
    assert_eq!(bytes[0], 0xAA);
    assert_eq!(&bytes[1..3], b"<4");
    assert_eq!(bytes[3], 0xAA);
}

#[test]
fn puts_writes_the_line_to_the_captured_stdout() {
    let (mut guest, _) = stdio_guest();
    let text = place(&mut guest, STRINGS, b"a line");
    let (cpu, exit) = guest.run("puts", &[text]);
    assert_eq!(
        (cpu.get(Register::Rax) & 0xFFFF_FFFF, exit),
        (0, ExitReason::Halt)
    );
    // The newline is written in text mode like any other output.
    assert_eq!(guest.state.standard_output(), b"a line\r\n");
    // A null string is EOF with EINVAL.
    let (cpu, exit) = guest.run("puts", &[0]);
    assert_eq!(
        (cpu.get(Register::Rax) & 0xFFFF_FFFF, exit),
        (u32::MAX as u64, ExitReason::Halt)
    );
}

#[test]
fn vfprintf_s_and_putchar_write_to_the_streams() {
    let (mut guest, [_, out, _]) = stdio_guest();
    let one = place(&mut guest, STRINGS, b"one");
    let slots = [7, one];
    let format = place(&mut guest, TEXT, b"%d %s\n");
    for (index, slot) in slots.iter().enumerate() {
        guest
            .memory
            .write_u64(VA_LIST + 8 * index as u64, *slot)
            .unwrap();
    }
    guest.memory.write_u64(STACK_TOP + 32, VA_LIST).unwrap();
    let (cpu, exit) = guest.run(
        "__stdio_common_vfprintf_s",
        &[MINGW_OPTIONS, out, format, 0],
    );
    assert_eq!(
        (cpu.get(Register::Rax) & 0xFFFF_FFFF, exit),
        (6, ExitReason::Halt)
    );
    // putchar returns its character and writes it. A line feed is written in
    // text mode, as in any other output.
    for character in [u64::from(b'A'), u64::from(b'\n')] {
        let (cpu, exit) = guest.run("putchar", &[character]);
        assert_eq!(
            (cpu.get(Register::Rax) & 0xFFFF_FFFF, exit),
            (character, ExitReason::Halt)
        );
    }
    assert_eq!(guest.state.standard_output(), b"7 one\r\nA\r\n");
    // A null format is invalid in the secure form too: -1 with EINVAL.
    let (cpu, exit) = guest.run("__stdio_common_vfprintf_s", &[MINGW_OPTIONS, out, 0, 0]);
    assert_eq!(
        (cpu.get(Register::Rax) & 0xFFFF_FFFF, exit),
        (u32::MAX as u64, ExitReason::Halt)
    );
    assert_eq!(guest.errno(), 22);
}
