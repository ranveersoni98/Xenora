/// `sscanf` reads the guest string and assigns each converted item through
/// the next pointer of the `va_list` (ISO C 7.21.6.2). Expected values are
/// those the standard's conversions define for the input written here.
#[test]
fn sscanf_converts_a_guest_string_and_assigns_through_the_va_list() {
    let mut guest = buffer_guest();
    guest.memory.write_bytes(SCANNED, &[0xAA; 0x80]).unwrap();
    let slots = [
        SCANNED,
        SCANNED + 8,
        SCANNED + 16,
        SCANNED + 32,
        SCANNED + 40,
        SCANNED + 48,
    ];
    let result = scan_string(
        &mut guest,
        b"  -17 0x1F word 2.5 0x1.8p1 tail",
        b"%d %i %s %f %la%n",
        &slots,
    );
    assert_eq!(result, 5);
    let mut bytes = [0u8; 0x40];
    guest.memory.read_bytes(SCANNED, &mut bytes).unwrap();
    assert_eq!(bytes[0..4], (-17i32).to_le_bytes());
    assert_eq!(bytes[4..8], [0xAA; 4], "an int is four bytes");
    assert_eq!(bytes[8..12], 31i32.to_le_bytes());
    assert_eq!(bytes[16..21], *b"word\0");
    assert_eq!(bytes[21], 0xAA);
    assert_eq!(bytes[32..36], 2.5f32.to_bits().to_le_bytes());
    assert_eq!(bytes[40..48], 3.0f64.to_bits().to_le_bytes());
    // %n: the characters read up to it, not counted in the result.
    assert_eq!(bytes[48..52], 27i32.to_le_bytes());

    // The count of `_snscanf` limits the input as its end would, and the
    // terminator ends it before the count.
    let mut guest = buffer_guest();
    let (result, exit) = scan_string_with(
        &mut guest,
        SCANF_OPTIONS,
        Some(b"1234"),
        2,
        b"%d%n",
        &[SCANNED, SCANNED + 4],
    );
    assert_eq!((result, exit), (1, ExitReason::Halt));
    assert_eq!(guest.memory.read_u32(SCANNED).unwrap(), 12);
    assert_eq!(guest.memory.read_u32(SCANNED + 4).unwrap(), 2);
    let (result, _) = scan_string_with(
        &mut guest,
        SCANF_OPTIONS,
        Some(b"56"),
        100,
        b"%d%n",
        &[SCANNED, SCANNED + 4],
    );
    assert_eq!(result, 1);
    assert_eq!(guest.memory.read_u32(SCANNED + 4).unwrap(), 2);

    // Options 0 and the legacy wide-specifier bit change nothing for the
    // narrow functions.
    for options in [0, SCANF_OPTIONS] {
        let mut guest = buffer_guest();
        let (result, exit) = scan_string_with(
            &mut guest,
            options,
            Some(b"x=9"),
            u64::MAX,
            b"x=%u",
            &[SCANNED],
        );
        assert_eq!((result, exit), (1, ExitReason::Halt), "{options:#x}");
        assert_eq!(guest.memory.read_u32(SCANNED).unwrap(), 9);
    }

    // An item is assigned when its conversion completes: the first stays
    // when the second fails to match.
    let mut guest = buffer_guest();
    assert_eq!(
        scan_string(&mut guest, b"8 x", b"%d %d", &[SCANNED, SCANNED + 4]),
        1
    );
    assert_eq!(guest.memory.read_u32(SCANNED).unwrap(), 8);

    // A destination the guest cannot write, and input it cannot read, stop
    // it with a memory fault.
    let mut guest = buffer_guest();
    let (_, exit) = scan_string_with(
        &mut guest,
        SCANF_OPTIONS,
        Some(b"5"),
        u64::MAX,
        b"%d",
        &[0x10],
    );
    assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");
    let format = place(&mut guest, TEXT, b"%d");
    guest.memory.write_u64(STACK_TOP + 32, 0).unwrap();
    guest.memory.write_u64(STACK_TOP + 40, VA_LIST).unwrap();
    let (_, exit) = guest.run(
        "__stdio_common_vsscanf",
        &[SCANF_OPTIONS, 0x10, u64::MAX, format],
    );
    assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");
}

/// The result is EOF only for an input failure before the first conversion
/// has completed (ISO C 7.21.6.2p16). A null buffer or format returns -1 and
/// sets `errno` to `EINVAL` (Microsoft Learn, sscanf_s). What neither page
/// defines stops the guest.
#[test]
fn sscanf_returns_eof_only_for_an_input_failure_before_any_conversion() {
    let mut guest = buffer_guest();
    assert_eq!(scan_string(&mut guest, b"", b"%d", &[SCANNED]), SCANF_EOF);
    assert_eq!(
        scan_string(&mut guest, b" \t\n", b"%d", &[SCANNED]),
        SCANF_EOF
    );
    assert_eq!(scan_string(&mut guest, b"x", b"%d", &[SCANNED]), 0);
    assert_eq!(scan_string(&mut guest, b"", b"", &[]), 0);
    assert_eq!(
        scan_string(&mut guest, b"7", b"%d%d", &[SCANNED, SCANNED + 4]),
        1
    );

    // A null buffer, then a null format.
    let mut guest = buffer_guest();
    guest.set_errno(0);
    let (result, exit) =
        scan_string_with(&mut guest, SCANF_OPTIONS, None, u64::MAX, b"%d", &[SCANNED]);
    assert_eq!((result, exit), (SCANF_EOF, ExitReason::Halt));
    assert_eq!(guest.errno(), STDIO_EINVAL);
    let mut guest = buffer_guest();
    guest.set_errno(0);
    let input = place(&mut guest, STRINGS, b"1");
    guest.memory.write_u64(STACK_TOP + 32, 0).unwrap();
    guest.memory.write_u64(STACK_TOP + 40, VA_LIST).unwrap();
    let (cpu, exit) = guest.run(
        "__stdio_common_vsscanf",
        &[SCANF_OPTIONS, input, u64::MAX, 0],
    );
    assert_eq!(
        (cpu.get(Register::Rax) & 0xFFFF_FFFF, exit),
        (SCANF_EOF, ExitReason::Halt)
    );
    assert_eq!(guest.errno(), STDIO_EINVAL);

    // Unknown bits and a locale object are not modelled. The msvcrt
    // compatibility bit is accepted, as the merged string adapter does.
    for options in [0x8, 1 << 40] {
        let mut guest = buffer_guest();
        let (_, exit) =
            scan_string_with(&mut guest, options, Some(b"1"), u64::MAX, b"%d", &[SCANNED]);
        assert_eq!(exit, LIMIT, "{options:#x}");
    }
    let mut guest = buffer_guest();
    let format = place(&mut guest, TEXT, b"%d");
    let input = place(&mut guest, STRINGS, b"1");
    guest.memory.write_u64(VA_LIST, SCANNED).unwrap();
    guest.memory.write_u64(STACK_TOP + 32, 0x1234).unwrap();
    guest.memory.write_u64(STACK_TOP + 40, VA_LIST).unwrap();
    assert_eq!(
        guest
            .run(
                "__stdio_common_vsscanf",
                &[SCANF_OPTIONS, input, u64::MAX, format]
            )
            .1,
        LIMIT
    );

    // ISO C leaves a value the destination cannot hold undefined, and a
    // wide destination outside the ASCII subset of the C locale is refused.
    for (input, format) in [
        (&b"2147483648"[..], &b"%d"[..]),
        (b"-1", b"%hu"),
        (b"\xe9", b"%ls"),
        (b"\xe9", b"%C"),
        (b"1", b"%0d"),
    ] {
        let mut guest = buffer_guest();
        let (_, exit) = scan_string_with(
            &mut guest,
            SCANF_OPTIONS,
            Some(input),
            u64::MAX,
            format,
            &[SCANNED],
        );
        assert_eq!(exit, LIMIT, "{}", String::from_utf8_lossy(format));
    }
}

/// `sscanf_s` passes the secure bit alone. Each `c`, `s` and `[` buffer is
/// followed by its size, "of type unsigned, not size_t", that "includes the
/// terminal null" for a string (Microsoft Learn, scanf_s). For a field that
/// does not fit, the page says only that nothing is written; the guest
/// stops rather than continue on a guessed result.
#[test]
fn secure_sscanf_takes_unsigned_buffer_sizes_and_stops_on_overflow() {
    let mut guest = buffer_guest();
    guest.memory.write_bytes(SCANNED, &[0xAA; 0x40]).unwrap();
    let slots = [SCANNED, JUNK_HIGH | 4, SCANNED + 8, 2, SCANNED + 16];
    let (result, exit) = scan_string_with(
        &mut guest,
        SCANF_SECURE,
        Some(b"abc xy 12"),
        u64::MAX,
        b"%s %2c %d",
        &slots,
    );
    assert_eq!((result, exit), (3, ExitReason::Halt));
    let mut bytes = [0u8; 20];
    guest.memory.read_bytes(SCANNED, &mut bytes).unwrap();
    assert_eq!(bytes[0..5], *b"abc\0\xAA");
    assert_eq!(bytes[8..11], *b"xy\xAA");
    assert_eq!(bytes[16..20], 12i32.to_le_bytes());

    // Too long for its buffer: the earlier item stays assigned, the buffer
    // is untouched, and the guest stops.
    let mut guest = buffer_guest();
    guest.memory.write_bytes(SCANNED, &[0xAA; 0x40]).unwrap();
    let (_, exit) = scan_string_with(
        &mut guest,
        SCANF_SECURE,
        Some(b"5 toolong"),
        u64::MAX,
        b"%d %s",
        &[SCANNED, SCANNED + 8, 4],
    );
    assert_eq!(exit, LIMIT);
    assert_eq!(guest.memory.read_u32(SCANNED).unwrap(), 5);
    assert_eq!(
        guest.memory.read_u64(SCANNED + 8).unwrap(),
        u64::from_le_bytes([0xAA; 8])
    );
}
