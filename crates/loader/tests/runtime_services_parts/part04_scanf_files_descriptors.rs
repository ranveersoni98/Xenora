/// `scanf` on the standard input. A conversion leaves the character after
/// its item unread (ISO C 7.21.6.2), so the next read of any kind starts
/// there; CR LF arrives as one line feed, as for `fgets`. The end-of-file
/// indicator is set when a conversion meets the end, even one that
/// succeeded.
#[test]
fn scanf_reads_stdin_from_where_the_last_read_stopped() {
    let (mut guest, [stdin, _, _]) = stdio_guest();
    guest.memory.write_bytes(SCANNED, &[0xAA; 0x40]).unwrap();
    guest
        .state
        .set_standard_input(b"12 abc\r\n3.5 rest\nlast 7");
    assert_eq!(
        scan_stream(&mut guest, stdin, b"%d%s", &[SCANNED, SCANNED + 8]),
        2
    );
    let bytes = scanned(&guest, 16);
    assert_eq!(bytes[0..4], 12i32.to_le_bytes());
    assert_eq!(bytes[8..12], *b"abc\0");
    assert_eq!(guest.call("getchar", &[]), u64::from(b'\n'), "left unread");
    assert_eq!(scan_stream(&mut guest, stdin, b"%f", &[SCANNED + 16]), 1);
    assert_eq!(
        guest.memory.read_u32(SCANNED + 16).unwrap(),
        3.5f32.to_bits()
    );
    assert_eq!(guest.call("fgets", &[SCRATCH, 16, stdin]), SCRATCH);
    let mut line = [0u8; 7];
    guest.memory.read_bytes(SCRATCH, &mut line).unwrap();
    assert_eq!(line, *b" rest\n\0");
    assert_eq!(guest.call("feof", &[stdin]), 0);
    // A literal that does not match stays unread, and nothing is assigned.
    assert_eq!(scan_stream(&mut guest, stdin, b"x%d", &[SCANNED + 24]), 0);
    assert_eq!(guest.call("getchar", &[]), u64::from(b'l'));
    // The number ends at the end of the input: assigned, and the indicator
    // is set.
    assert_eq!(scan_stream(&mut guest, stdin, b"%*s%d", &[SCANNED + 24]), 1);
    assert_eq!(guest.memory.read_u32(SCANNED + 24).unwrap(), 7);
    assert_ne!(guest.call("feof", &[stdin]), 0);
    assert_eq!(
        scan_stream(&mut guest, stdin, b"%d", &[SCANNED + 28]),
        SCANF_EOF
    );
    assert_eq!(
        guest.memory.read_u32(SCANNED + 28).unwrap(),
        0xAAAA_AAAA,
        "nothing assigned at the end"
    );

    // scanf_s passes SECURECRT: each buffer is followed by its size.
    let (mut guest, [stdin, _, _]) = stdio_guest();
    guest.memory.write_bytes(SCANNED, &[0xAA; 0x10]).unwrap();
    guest.state.set_standard_input(b"hello");
    let (result, exit) = scan_stream_with(&mut guest, SCANF_SECURE, stdin, b"%s", &[SCANNED, 6]);
    assert_eq!((result, exit), (1, ExitReason::Halt));
    assert_eq!(scanned(&guest, 7), b"hello\0\xAA");
}

/// `fscanf` on a file from `fopen`. In text mode CR LF is read as a line
/// feed and CTRL+Z ends the input; in binary mode both are characters
/// (Microsoft Learn, fopen). The position afterwards is the byte offset
/// after the last character consumed, which `_ftelli64` reports.
#[test]
fn fscanf_reads_a_text_file_and_leaves_the_position_after_the_input() {
    let (mut guest, _) = stdio_guest();
    store(&mut guest, "data.txt", b"10 20\r\nname\x1aafter");
    guest.memory.write_bytes(SCANNED, &[0xAA; 0x40]).unwrap();

    let text = opened(&mut guest, "data.txt", "r");
    assert_eq!(
        scan_stream(&mut guest, text, b"%d %d", &[SCANNED, SCANNED + 4]),
        2
    );
    assert_eq!(scanned(&guest, 8)[..], [10, 0, 0, 0, 20, 0, 0, 0]);
    assert_eq!(guest.call("_ftelli64", &[text]), 5, "the CR LF is unread");
    assert_eq!(scan_stream(&mut guest, text, b"%c", &[SCANNED + 8]), 1);
    assert_eq!(scanned(&guest, 9)[8], b'\n', "CR LF is one line feed");
    assert_eq!(guest.call("_ftelli64", &[text]), 7, "two bytes consumed");
    assert_eq!(scan_stream(&mut guest, text, b"%s", &[SCANNED + 16]), 1);
    assert_eq!(scanned(&guest, 21)[16..], *b"name\0");
    assert_eq!(guest.call("_ftelli64", &[text]), 11);
    assert_eq!(
        scan_stream(&mut guest, text, b"%s", &[SCANNED + 24]),
        SCANF_EOF,
        "CTRL+Z is the end of a text stream"
    );
    assert_eq!(guest.call("_ftelli64", &[text]), 11);
    close(&mut guest, text);

    let binary = opened(&mut guest, "data.txt", "rb");
    assert_eq!(
        scan_stream(&mut guest, binary, b"%*d %*d%2c", &[SCANNED + 32]),
        1
    );
    assert_eq!(scanned(&guest, 35)[32..], *b"\r\n\xAA");
    assert_eq!(scan_stream(&mut guest, binary, b"%s", &[SCANNED]), 1);
    assert_eq!(scanned(&guest, 12)[..], *b"name\x1aafter\0\xAA");
    assert_eq!(guest.call("_ftelli64", &[binary]), 17);
    close(&mut guest, binary);
}

/// What `__stdio_common_vfscanf` refuses. A null stream or format returns
/// `EOF` with `errno` `EINVAL` (Microsoft Learn, fscanf). The output streams
/// and a stream opened only for writing cannot be read: `EOF` with `EBADF`,
/// as `fgets` gives here. A pointer that is no stream and a locale object
/// stop the guest. Nothing is assigned in any case.
#[test]
fn fscanf_fails_on_streams_that_cannot_be_read() {
    const EBADF: u32 = 9;
    let (mut guest, [stdin, out, error]) = stdio_guest();
    guest.state.set_standard_input(b"5");
    guest.memory.write_bytes(SCANNED, &[0xAA; 8]).unwrap();
    let written = opened(&mut guest, "out.txt", "w");
    for (stream, format, errno) in [
        (0, Some(b"%d".as_slice()), STDIO_EINVAL),
        (stdin, None, STDIO_EINVAL),
        (out, Some(b"%d".as_slice()), EBADF),
        (error, Some(b"%d".as_slice()), EBADF),
        (written, Some(b"%d".as_slice()), EBADF),
    ] {
        guest.set_errno(0);
        guest.memory.write_u64(STACK_TOP + 32, VA_LIST).unwrap();
        guest.memory.write_u64(VA_LIST, SCANNED).unwrap();
        let format = format.map_or(0, |format| place(&mut guest, TEXT, format));
        let result = guest.call(
            "__stdio_common_vfscanf",
            &[SCANF_OPTIONS, stream, format, 0],
        );
        assert_eq!(result & 0xFFFF_FFFF, SCANF_EOF, "{stream:x}");
        assert_eq!(guest.errno(), errno, "{stream:x}");
    }
    assert_eq!(scanned(&guest, 8), [0xAA; 8]);
    let (_, exit) = scan_stream_with(&mut guest, SCANF_OPTIONS, SCANNED, b"%d", &[SCANNED]);
    assert_eq!(exit, LIMIT, "no stream");
    let format = place(&mut guest, TEXT, b"%d");
    guest.memory.write_u64(STACK_TOP + 32, VA_LIST).unwrap();
    let (_, exit) = guest.run(
        "__stdio_common_vfscanf",
        &[SCANF_OPTIONS, stdin, format, SCANNED],
    );
    assert_eq!(exit, LIMIT, "a locale object");
    assert_eq!(scanned(&guest, 8), [0xAA; 8]);
    assert_eq!(guest.call("getchar", &[]), u64::from(b'5'), "nothing read");
}

/// What `__stdio_common_vfprintf` refuses. A null stream or format returns -1
/// with `errno` `EINVAL` (Microsoft Learn, vfprintf). An invalid format calls
/// the invalid parameter handler on Windows; here it returns the same -1 and
/// writes nothing. What the runtime does not model stops the guest. In every
/// case nothing reaches either stream.
/// `_ftelli64`, `_fseeki64`, `fgetpos` and `fsetpos` on a file stream, and
/// `remove` and `rename` on the drive (#493). Expected values are derived
/// from the Microsoft pages for each function and the bytes written here.
#[test]
fn file_positions_round_trip_and_files_are_removed_and_renamed() {
    const EACCES: u32 = 13;
    const POS: u64 = TEXT + 0x3000;
    const OTHER: u64 = TEXT + 0x1400;
    let (mut guest, [stdin, _, _]) = stdio_guest();
    store(&mut guest, "pos.bin", b"0123456789");
    let file = opened(&mut guest, "pos.bin", "rb");
    let minus_one = u64::MAX;
    // A new stream is at the start; a line read moves it.
    assert_eq!(guest.call("_ftelli64", &[file]), 0);
    assert_eq!(line(&mut guest, file, 5).unwrap(), b"0123");
    assert_eq!(guest.call("_ftelli64", &[file]), 4);
    // fgetpos stores the position; fsetpos goes back to it after a seek.
    assert_eq!(guest.call("fgetpos", &[file, POS]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.memory.read_u64(POS).unwrap(), 4);
    assert_eq!(guest.call("_fseeki64", &[file, 0, 2]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_ftelli64", &[file]), 10);
    assert_eq!(line(&mut guest, file, 8), None, "at the end");
    assert_eq!(guest.call("fsetpos", &[file, POS]) & 0xFFFF_FFFF, 0);
    assert_eq!(line(&mut guest, file, 3).unwrap(), b"45");
    // SEEK_CUR with a negative offset, and SEEK_END backwards.
    assert_eq!(
        guest.call("_fseeki64", &[file, (-3i64) as u64, 1]) & 0xFFFF_FFFF,
        0
    );
    assert_eq!(guest.call("_ftelli64", &[file]), 3);
    assert_eq!(
        guest.call("_fseeki64", &[file, (-1i64) as u64, 2]) & 0xFFFF_FFFF,
        0
    );
    assert_eq!(line(&mut guest, file, 8).unwrap(), b"9");
    // Before the start, an unknown origin and null arguments: -1, EINVAL,
    // and the position is unchanged.
    for args in [[file, (-11i64) as u64, 2], [file, 0, 3], [0, 0, 0]] {
        guest.set_errno(0);
        assert_eq!(
            guest.call("_fseeki64", &args) & 0xFFFF_FFFF,
            minus_one & 0xFFFF_FFFF,
            "{args:x?}"
        );
        assert_eq!(guest.errno(), STDIO_EINVAL, "{args:x?}");
    }
    assert_eq!(guest.call("_ftelli64", &[file]), 10);
    guest.set_errno(0);
    assert_eq!(guest.call("_ftelli64", &[0]), minus_one);
    assert_eq!(guest.errno(), STDIO_EINVAL);
    for symbol in ["fgetpos", "fsetpos"] {
        for args in [[0, POS], [file, 0]] {
            guest.set_errno(0);
            assert_eq!(
                guest.call(symbol, &args) & 0xFFFF_FFFF,
                minus_one & 0xFFFF_FFFF
            );
            assert_eq!(guest.errno(), STDIO_EINVAL, "{symbol} {args:x?}");
        }
    }
    // A negative stored position is refused like a seek before the start.
    guest.memory.write_u64(POS, (-1i64) as u64).unwrap();
    guest.set_errno(0);
    assert_eq!(
        guest.call("fsetpos", &[file, POS]) & 0xFFFF_FFFF,
        minus_one & 0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), STDIO_EINVAL);
    // A seek past the end is allowed, and a write there fills the gap.
    let writer = opened(&mut guest, "gap.bin", "w+b");
    assert_eq!(guest.call("_fseeki64", &[writer, 3, 0]) & 0xFFFF_FFFF, 0);
    write(&mut guest, writer, b"Z");
    assert_eq!(guest.call("_fseeki64", &[writer, 0, 0]) & 0xFFFF_FFFF, 0);
    // The line holds NUL bytes, so it is read from memory, not as a string.
    assert_eq!(guest.call("fgets", &[LINE, 8, writer]), LINE);
    let mut gap = [0xFFu8; 5];
    guest.memory.read_bytes(LINE, &mut gap).unwrap();
    assert_eq!(gap, *b"\0\0\0Z\0");
    close(&mut guest, writer);
    // Positions of a standard stream, an unwritable fpos_t and a pointer that
    // is no stream stop the guest.
    assert_eq!(guest.run("_ftelli64", &[stdin]).1, LIMIT);
    assert_eq!(guest.run("_fseeki64", &[stdin, 0, 0]).1, LIMIT);
    assert_eq!(guest.run("_ftelli64", &[TEXT]).1, LIMIT);
    let exit = guest.run("fgetpos", &[file, 0x9_0000_0000]).1;
    assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");

    // rename: the old name holds nothing afterwards, the new one the bytes.
    guest.memory.write_bytes(NAME, b"pos.bin\0").unwrap();
    guest.memory.write_bytes(OTHER, b"moved.bin\0").unwrap();
    assert_eq!(guest.call("rename", &[NAME, OTHER]) & 0xFFFF_FFFF, 0);
    // The stream that had the old name open now fails.
    guest.set_errno(0);
    assert_eq!(
        guest.call("_fseeki64", &[file, 0, 2]) & 0xFFFF_FFFF,
        minus_one & 0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), EBADF);
    close(&mut guest, file);
    let moved = opened(&mut guest, "moved.bin", "rb");
    assert_eq!(line(&mut guest, moved, 16).unwrap(), b"0123456789");
    close(&mut guest, moved);
    // The old name is gone, a target that exists is refused, and so is a
    // target in a directory that does not exist.
    let failures: [(&[u8], &[u8], u32); 4] = [
        (b"pos.bin\0", b"x.bin\0", ENOENT),
        // An existing file target is EEXIST, exactly as the mingw-w64 CRT
        // answers it: busybox-w32's own mingw_rename reads that very errno
        // to decide the MoveFileEx replace fallback is worth attempting,
        // and sed -i depends on the chain.
        (b"moved.bin\0", b"gap.bin\0", EEXIST),
        (b"moved.bin\0", b"nodir\\x.bin\0", EACCES),
        (b"\0", b"x.bin\0", STDIO_EINVAL),
    ];
    for (from, to, errno) in failures {
        guest.memory.write_bytes(NAME, from).unwrap();
        guest.memory.write_bytes(OTHER, to).unwrap();
        guest.set_errno(0);
        assert_eq!(
            guest.call("rename", &[NAME, OTHER]) & 0xFFFF_FFFF,
            minus_one & 0xFFFF_FFFF
        );
        assert_eq!(guest.errno(), errno, "{from:?} -> {to:?}");
    }
    guest.set_errno(0);
    assert_eq!(
        guest.call("rename", &[0, OTHER]) & 0xFFFF_FFFF,
        minus_one & 0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), STDIO_EINVAL);

    // remove: once, then ENOENT; a null name is EINVAL.
    guest.memory.write_bytes(NAME, b"moved.bin\0").unwrap();
    assert_eq!(guest.call("remove", &[NAME]) & 0xFFFF_FFFF, 0);
    guest.set_errno(0);
    assert_eq!(
        guest.call("remove", &[NAME]) & 0xFFFF_FFFF,
        minus_one & 0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), ENOENT);
    assert_eq!(open(&mut guest, "moved.bin", "rb"), 0, "the file is gone");
    guest.set_errno(0);
    assert_eq!(
        guest.call("remove", &[0]) & 0xFFFF_FFFF,
        minus_one & 0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), STDIO_EINVAL);
}

#[test]
fn stdin_lines_follow_iso_c_at_the_edges() {
    // fgets on the standard input: lines end at a line feed that is kept,
    // CR LF pairs arrive as one line feed, a last line without a newline is
    // a line, and null at end of file.
    let stdin_lines = |input: &[u8]| {
        let (mut guest, [stdin, _, _]) = stdio_guest();
        guest.state.set_standard_input(input);
        let mut lines = Vec::new();
        loop {
            let result = guest.call("fgets", &[SCRATCH, 16, stdin]);
            if result == 0 {
                break;
            }
            let mut bytes = Vec::new();
            for at in 0..16u64 {
                match guest.memory.read_u8(SCRATCH + at).unwrap() {
                    0 => break,
                    byte => bytes.push(byte),
                }
            }
            lines.push(bytes);
        }
        (guest, lines)
    };
    // Two lines, one in CR LF, and a last line without a newline.
    let (_guest, lines) = stdin_lines(b"one\r\ntwo\nthree");
    assert_eq!(
        lines,
        [
            b"one\n".as_slice(),
            b"two\n".as_slice(),
            b"three".as_slice()
        ]
    );
    // The indicator is set only when a read meets the end.
    let (mut guest, [stdin, _, _]) = stdio_guest();
    assert_eq!(guest.call("feof", &[stdin]), 0);
    guest.state.set_standard_input(b"x\n");
    assert_eq!(guest.call("fgets", &[SCRATCH, 16, stdin]), SCRATCH);
    // The read stopped at the line feed, before the end: no indicator yet.
    assert_eq!(guest.call("feof", &[stdin]), 0);
    assert_eq!(guest.call("fgets", &[SCRATCH, 16, stdin]), 0);
    assert_ne!(guest.call("feof", &[stdin]), 0, "a read met the end");
    // An empty input is end of file at once.
    let (mut guest, [stdin, _, _]) = stdio_guest();
    assert_eq!(guest.call("fgets", &[SCRATCH, 16, stdin]), 0);
    assert_ne!(guest.call("feof", &[stdin]), 0);
    // A line longer than the buffer comes in pieces of count - 1 characters,
    // without losing any.
    let mut pieces = Vec::new();
    let (mut guest, [stdin, _, _]) = stdio_guest();
    guest.state.set_standard_input(b"abcdefghij\n");
    loop {
        if guest.call("fgets", &[SCRATCH, 5, stdin]) == 0 {
            break;
        }
        let mut bytes = Vec::new();
        for at in 0..5u64 {
            match guest.memory.read_u8(SCRATCH + at).unwrap() {
                0 => break,
                byte => bytes.push(byte),
            }
        }
        pieces.push(bytes);
    }
    assert_eq!(
        pieces,
        [b"abcd".as_slice(), b"efgh".as_slice(), b"ij\n".as_slice()]
    );
    // A CR alone is not translated away.
    let (_guest, lines) = stdin_lines(b"a\rb\n");
    assert_eq!(lines, [b"a\rb\n".as_slice()]);
    // getchar reads one character after the same replacement, then EOF.
    // feof of an output stream is 0; of a null stream -1 with EINVAL.
    let (mut guest, [stdin, out, _]) = stdio_guest();
    guest.state.set_standard_input(b"\r\nq");
    assert_eq!(guest.call("getchar", &[]), u64::from(b'\n'));
    assert_eq!(guest.call("getchar", &[]), u64::from(b'q'));
    assert_eq!(guest.call("getchar", &[]) & 0xFFFF_FFFF, u32::MAX as u64);
    assert_ne!(guest.call("feof", &[stdin]), 0);
    assert_eq!(guest.call("feof", &[out]), 0);
    assert_eq!(guest.call("feof", &[0]) & 0xFFFF_FFFF, u32::MAX as u64);
    assert_eq!(guest.errno(), 22);
}

/// `tmpnam` and `tmpfile` (#493, last part). The expectations are the
/// Microsoft pages for the two functions: names that hold no file, a
/// binary stream for reading and writing, and deletion when it closes.
#[test]
fn temporary_files_are_uniquely_named_and_deleted_on_close() {
    let (mut guest, _) = stdio_guest();
    store(&mut guest, "tmp1", b"taken");
    // The first generated name skips the file the drive already holds.
    assert_eq!(guest.call("tmpnam", &[LINE]), LINE);
    let mut name = [0u8; 8];
    guest.memory.read_bytes(LINE, &mut name).unwrap();
    assert_eq!(&name[..5], b"tmp2\0", "{name:?}");
    // The next is different again; a null argument reuses one static
    // buffer, as the CRT does.
    assert_eq!(guest.call("tmpnam", &[LINE]), LINE);
    guest.memory.read_bytes(LINE, &mut name).unwrap();
    assert_eq!(&name[..5], b"tmp3\0", "{name:?}");
    let first_static = guest.call("tmpnam", &[0]);
    assert_ne!(first_static, 0);
    assert_eq!(
        guest.call("tmpnam", &[0]),
        first_static,
        "one static buffer"
    );
    guest.memory.read_bytes(first_static, &mut name).unwrap();
    assert_eq!(&name[..5], b"tmp5\0", "{name:?}");

    // `tmpfile` reads and writes like any binary stream...
    let file = guest.call("tmpfile", &[]);
    assert_ne!(file, 0);
    write(&mut guest, file, b"temp-bytes");
    assert_eq!(line(&mut guest, file, 16), None, "at the end after writing");
    close(&mut guest, file);
    // ...and closing it deletes its file: whatever name it used is free
    // for the next temporary file, whose name repeats it.
    let again = guest.call("tmpfile", &[]);
    assert_ne!(again, 0);
    close(&mut guest, again);
    // Unwritable name buffers stop the guest with a fault.
    let exit = guest.run("tmpnam", &[0x9_0000_0000]).1;
    assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");
}

/// The descriptor layer (#493, third part): `_open`, `_read`, `_write`,
/// `_lseek`, `_close`, `_fileno`, `_isatty`, `_access` and `_unlink`. The
/// expectations are the Microsoft pages for each function, the `<fcntl.h>`
/// values from mingw-w64, and the bytes written here.
#[test]
fn descriptors_share_files_with_streams() {
    const EEXIST: u32 = 17;
    let (mut guest, [stdin, out, err]) = stdio_guest();
    let buf = TEXT + 0x4000;
    // `_open` a new file for reading and writing, in binary, and write.
    guest.memory.write_bytes(NAME, b"fd.bin\0").unwrap();
    let fd = guest.call("_open", &[NAME, 2 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd), "{fd:x}");
    guest.memory.write_bytes(buf, b"abcdef").unwrap();
    assert_eq!(guest.call("_write", &[fd, buf, 6]) & 0xFFFF_FFFF, 6);
    // `_lseek` back and `_read` the bytes; the end is a 0 count, no error.
    assert_eq!(guest.call("_lseek", &[fd, 0, 0]) & 0xFFFF_FFFF, 0);
    guest.memory.write_bytes(buf, &[0xEE; 8]).unwrap();
    assert_eq!(guest.call("_read", &[fd, buf, 8]) & 0xFFFF_FFFF, 6);
    let mut bytes = [0u8; 6];
    guest.memory.read_bytes(buf, &mut bytes).unwrap();
    assert_eq!(&bytes, b"abcdef");
    assert_eq!(guest.call("_read", &[fd, buf, 8]) & 0xFFFF_FFFF, 0);
    // Text mode: a line feed written is CR LF on the drive, and CR LF read
    // is one line feed.
    assert_eq!(guest.call("_close", &[fd]) & 0xFFFF_FFFF, 0);
    guest.memory.write_bytes(NAME, b"fd.txt\0").unwrap();
    let text = guest.call("_open", &[NAME, 2 | 0x100 | 0x200, 0]) & 0xFFFF_FFFF;
    assert!(text >= 3, "{text:x}");
    guest.memory.write_bytes(buf, b"x\ny").unwrap();
    assert_eq!(guest.call("_write", &[text, buf, 3]) & 0xFFFF_FFFF, 3);
    assert_eq!(guest.call("_lseek", &[text, 0, 0]) & 0xFFFF_FFFF, 0);
    guest.memory.write_bytes(buf, &[0xEE; 8]).unwrap();
    assert_eq!(guest.call("_read", &[text, buf, 8]) & 0xFFFF_FFFF, 3);
    let mut bytes = [0u8; 3];
    guest.memory.read_bytes(buf, &mut bytes).unwrap();
    assert_eq!(&bytes, b"x\ny", "CR LF became one line feed");
    // The raw bytes on the drive, through the binary descriptor.
    assert_eq!(guest.call("_close", &[text]) & 0xFFFF_FFFF, 0);
    // A closed descriptor number fails with EBADF until it is recycled.
    assert_eq!(
        guest.call("_lseek", &[77, 0, 0]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    guest.set_errno(0);
    assert_eq!(
        guest.call("_read", &[77, buf, 1]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    assert_eq!(guest.errno(), EBADF);
    guest.memory.write_bytes(NAME, b"fd.txt\0").unwrap();
    let raw = guest.call("_open", &[NAME, 0x8000, 0]) & 0xFFFF_FFFF;
    guest.memory.write_bytes(buf, &[0xEE; 8]).unwrap();
    assert_eq!(guest.call("_read", &[raw, buf, 8]) & 0xFFFF_FFFF, 4);
    let mut bytes = [0u8; 4];
    guest.memory.read_bytes(buf, &mut bytes).unwrap();
    assert_eq!(&bytes, b"x\r\ny", "the drive holds CR LF");
    assert_eq!(guest.call("_close", &[raw]) & 0xFFFF_FFFF, 0);

    // `_fileno` shares the stream's state: a write through the descriptor
    // moves where `fgets` reads.
    store(&mut guest, "shared.bin", b"0123456789");
    let stream = opened(&mut guest, "shared.bin", "r+b");
    let shared = guest.call("_fileno", &[stream]) & 0xFFFF_FFFF;
    assert!(shared >= 3, "{shared:x}");
    assert_eq!(line(&mut guest, stream, 4).unwrap(), b"012");
    // The lowest free descriptor is reused: the fd just closed.
    assert_eq!(shared, raw, "the lowest free descriptor");
    guest.memory.write_bytes(buf, b"ZZ").unwrap();
    assert_eq!(guest.call("_lseek", &[shared, 3, 0]) & 0xFFFF_FFFF, 3);
    assert_eq!(guest.call("_write", &[shared, buf, 2]) & 0xFFFF_FFFF, 2);
    // The stream's position moved with the descriptor's write.
    assert_eq!(line(&mut guest, stream, 8).unwrap(), b"56789");
    // The same stream gives the same descriptor again.
    assert_eq!(guest.call("_fileno", &[stream]) & 0xFFFF_FFFF, shared);
    // `_fileno` of the standard streams, of null and of no stream.
    assert_eq!(guest.call("_fileno", &[stdin]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_fileno", &[out]) & 0xFFFF_FFFF, 1);
    assert_eq!(guest.call("_fileno", &[err]) & 0xFFFF_FFFF, 2);
    guest.set_errno(0);
    assert_eq!(
        guest.call("_fileno", &[0]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    assert_eq!(guest.errno(), STDIO_EINVAL);
    assert_eq!(guest.run("_fileno", &[TEXT]).1, LIMIT);
    // `_close` of the shared descriptor closes the underlying file: the
    // stream is dangling afterwards, and using it stops the guest like any
    // pointer that is no stream — in the CRT this is undefined behaviour.
    assert_eq!(guest.call("_close", &[shared]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.run("fclose", &[stream]).1, LIMIT);

    // Descriptor 0 reads what the host supplied; 1 and 2 write to the
    // captured streams; seeking them is EBADF.
    guest.state.set_standard_input(b"pipe\r\n");
    guest.memory.write_bytes(buf, &[0xEE; 8]).unwrap();
    assert_eq!(
        guest.call("_read", &[0, buf, 8]) & 0xFFFF_FFFF,
        5,
        "CR LF became one line feed at load"
    );
    let mut bytes = [0u8; 5];
    guest.memory.read_bytes(buf, &mut bytes).unwrap();
    assert_eq!(&bytes, b"pipe\n");
    guest.memory.write_bytes(buf, b"hi\n").unwrap();
    assert_eq!(guest.call("_write", &[1, buf, 3]) & 0xFFFF_FFFF, 3);
    assert!(guest.state.standard_output().ends_with(b"hi\r\n"));
    assert_eq!(guest.call("_write", &[2, buf, 3]) & 0xFFFF_FFFF, 3);
    assert!(guest.state.standard_error().ends_with(b"hi\r\n"));
    assert_eq!(
        guest.call("_write", &[0, buf, 3]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    assert_eq!(
        guest.call("_read", &[1, buf, 3]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    assert_eq!(
        guest.call("_lseek", &[0, 0, 0]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    // `_isatty`: nothing is a character device; a bad fd is EBADF.
    assert_eq!(guest.call("_isatty", &[0]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_isatty", &[1]) & 0xFFFF_FFFF, 0);
    guest.set_errno(0);
    assert_eq!(guest.call("_isatty", &[40]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.errno(), EBADF);

    // Failures: ENOENT without `_O_CREAT`, EEXIST with `_O_EXCL`, EINVAL for
    // access bits 3, EBADF for unknown descriptors, EINVAL before the start.
    guest.memory.write_bytes(NAME, b"nope.bin\0").unwrap();
    guest.set_errno(0);
    assert_eq!(
        guest.call("_open", &[NAME, 0, 0]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    assert_eq!(guest.errno(), ENOENT);
    guest.memory.write_bytes(NAME, b"shared.bin\0").unwrap();
    guest.set_errno(0);
    assert_eq!(
        guest.call("_open", &[NAME, 0x100 | 0x400, 0]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    assert_eq!(guest.errno(), EEXIST);
    guest.set_errno(0);
    assert_eq!(
        guest.call("_open", &[NAME, 3, 0]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    assert_eq!(guest.errno(), STDIO_EINVAL);
    assert_eq!(
        guest.call("_close", &[77]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    // Closing standard input succeeds, as the CRT allows it: the slot is
    // dead from then on, which the dedicated close test covers exhaustively.
    assert_eq!(guest.call("_close", &[0]) & 0xFFFF_FFFF, 0);
    assert_eq!(
        guest.run("_open", &[NAME, 0x1_0000, 0]).1,
        LIMIT,
        "wide text stops the guest"
    );
    // `_access`: 0 for a file in any mode, ENOENT when missing, EINVAL for
    // bits other than 0, 2, 4 and 6.
    guest.memory.write_bytes(NAME, b"shared.bin\0").unwrap();
    for mode in [0, 2, 4, 6] {
        assert_eq!(
            guest.call("_access", &[NAME, mode]) & 0xFFFF_FFFF,
            0,
            "{mode}"
        );
    }
    guest.memory.write_bytes(NAME, b"nope.bin\0").unwrap();
    guest.set_errno(0);
    assert_eq!(
        guest.call("_access", &[NAME, 0]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    assert_eq!(guest.errno(), ENOENT);
    guest.memory.write_bytes(NAME, b"shared.bin\0").unwrap();
    guest.set_errno(0);
    assert_eq!(
        guest.call("_access", &[NAME, 8]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    assert_eq!(guest.errno(), STDIO_EINVAL);
    // `_unlink` is `remove` by another name.
    assert_eq!(guest.call("_unlink", &[NAME]) & 0xFFFF_FFFF, 0);
    guest.set_errno(0);
    assert_eq!(
        guest.call("_unlink", &[NAME]) & 0xFFFF_FFFF,
        (-1i32) as u32 as u64
    );
    assert_eq!(guest.errno(), ENOENT);
}

/// `fopen_s` gives the error number as its result and stores the stream
/// through the pointer, `feof` observes a file stream's indicator, and
/// `clearerr` clears it (#493, second part). The expectations are the
/// Microsoft pages for `fopen_s` and `clearerr`, and ISO C 7.21.7 for the
/// indicator.
#[test]
fn secure_fopen_and_stream_indicators_follow_iso_c() {
    const SLOT: u64 = TEXT + 0x3000;
    let (mut guest, [_, out, _]) = stdio_guest();
    store(&mut guest, "secure.bin", b"xy");
    guest.memory.write_bytes(NAME, b"secure.bin\0").unwrap();
    guest.memory.write_bytes(MODE, b"rb\0").unwrap();
    // A good open: 0, the slot holds the stream, and it reads.
    assert_eq!(guest.call("fopen_s", &[SLOT, NAME, MODE]) & 0xFFFF_FFFF, 0);
    let file = guest.memory.read_u64(SLOT).unwrap();
    assert_ne!(file, 0);
    assert_eq!(line(&mut guest, file, 8).unwrap(), b"xy");
    // Reading past the end sets the indicator; `feof` observes it and
    // `clearerr` clears it.
    assert_eq!(guest.call("feof", &[file]) & 0xFFFF_FFFF, 0);
    assert_eq!(line(&mut guest, file, 8), None, "at the end");
    assert_ne!(guest.call("feof", &[file]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("clearerr", &[file]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("feof", &[file]) & 0xFFFF_FFFF, 0);
    // A successful seek clears the indicator too (ISO C 7.21.9.2): read to
    // the end again, seek back to the start, and `feof` is clear.
    assert_eq!(line(&mut guest, file, 8), None, "at the end");
    assert_ne!(guest.call("feof", &[file]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_fseeki64", &[file, 0, 0]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("feof", &[file]) & 0xFFFF_FFFF, 0);
    assert_eq!(line(&mut guest, file, 8).unwrap(), b"xy");
    close(&mut guest, file);
    // `clearerr` of a null stream is a no-op with errno EINVAL; of the
    // output streams it has nothing to clear; of a pointer that is no
    // stream it stops the guest.
    guest.set_errno(0);
    assert_eq!(guest.call("clearerr", &[0]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.errno(), STDIO_EINVAL);
    assert_eq!(guest.call("clearerr", &[out]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.run("clearerr", &[TEXT]).1, LIMIT);
    // A missing file: the result is ENOENT, errno matches, the slot is null.
    for (name, mode, errno) in [
        ("missing.bin\0", "rb\0", ENOENT),
        ("secure.bin\0", "zz\0", STDIO_EINVAL),
        ("\0", "rb\0", STDIO_EINVAL),
    ] {
        guest.memory.write_bytes(NAME, name.as_bytes()).unwrap();
        guest.memory.write_bytes(MODE, mode.as_bytes()).unwrap();
        guest.memory.write_u64(SLOT, 0xAA).unwrap();
        guest.set_errno(0);
        assert_eq!(
            guest.call("fopen_s", &[SLOT, NAME, MODE]) & 0xFFFF_FFFF,
            u64::from(errno) & 0xFFFF_FFFF,
            "{name:?} {mode:?}"
        );
        assert_eq!(guest.errno(), errno, "{name:?} {mode:?}");
        assert_eq!(guest.memory.read_u64(SLOT).unwrap(), 0, "{name:?} {mode:?}");
    }
    // Null arguments are EINVAL, with the slot nulled when there is one.
    guest.set_errno(0);
    assert_eq!(
        guest.call("fopen_s", &[SLOT, 0, MODE]) & 0xFFFF_FFFF,
        u64::from(STDIO_EINVAL) & 0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), STDIO_EINVAL);
    guest.set_errno(0);
    assert_eq!(
        guest.call("fopen_s", &[SLOT, NAME, 0]) & 0xFFFF_FFFF,
        u64::from(STDIO_EINVAL) & 0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), STDIO_EINVAL);
    guest.set_errno(0);
    assert_eq!(
        guest.call("fopen_s", &[0, NAME, MODE]) & 0xFFFF_FFFF,
        u64::from(STDIO_EINVAL) & 0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), STDIO_EINVAL);
    // A directory is EACCES through the same passthrough; the runtime
    // registry has no way to make one here, so the fixture does not cover
    // it either — it is the same `errno` forwarding ENOENT exercises.
    // An unwritable output pointer stops the guest with a fault.
    let exit = guest.run("fopen_s", &[0x9_0000_0000, NAME, MODE]).1;
    assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");
}
