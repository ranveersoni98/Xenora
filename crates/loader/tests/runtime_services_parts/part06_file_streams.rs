/// What the Gate A2 program does with a file: `fopen` for writing, `fprintf`,
/// `fclose`, `fopen` for reading, `fgets`, `fclose`. `fgets` reads "to and
/// including the first newline character, to the end of the stream, or until
/// the number of characters read is equal to numChars - 1", and returns null
/// at end of file (Microsoft Learn). Expected text is what the test wrote.
#[test]
fn a_file_written_through_a_stream_reads_back_line_by_line() {
    let (mut guest, streams) = stdio_guest();
    let file = opened(&mut guest, "gate-a2.txt", "w");
    assert!(!streams.contains(&file));
    let one = place(&mut guest, STRINGS, b"one");
    let first: &[u8] = b"sum 12345 hex a2 text one\n";
    let count = print(
        &mut guest,
        file,
        b"sum %llu hex %x text %s\n",
        &[12345, 0xa2, one],
    );
    assert_eq!(count, first.len() as u64);
    let second = place(&mut guest, STRINGS + 0x40, b"second line\n");
    assert_eq!(guest.call("fputs", &[second, file]) & 0xFFFF_FFFF, 0);
    write(&mut guest, file, b"third");
    assert_eq!(guest.call("fflush", &[file]) & 0xFFFF_FFFF, 0);
    close(&mut guest, file);
    // File output is not standard output.
    assert!(guest.state.standard_output().is_empty());
    assert!(guest.state.standard_error().is_empty());

    let file = opened(&mut guest, "gate-a2.txt", "r");
    assert_eq!(line(&mut guest, file, 96).as_deref(), Some(first));
    assert_eq!(
        line(&mut guest, file, 96).as_deref(),
        Some(&b"second line\n"[..])
    );
    // The last line has no newline: it ends at the end of the stream.
    assert_eq!(line(&mut guest, file, 96).as_deref(), Some(&b"third"[..]));
    assert_eq!(line(&mut guest, file, 96), None);
    assert_eq!(line(&mut guest, file, 96), None);
    close(&mut guest, file);
    assert_eq!(guest.errno(), 0);
}

/// The access types of the `fopen` page: "r" fails "if the file doesn't
/// exist"; with "w", "if the given file exists, its contents are destroyed";
/// "a" "creates the file if it doesn't exist" and "all write operations occur
/// at the end of the file"; "r+" needs the file to exist; "w+" and "a+" also
/// read. A null or empty name or mode returns null with `EINVAL`.
#[test]
fn fread_reads_whole_items_from_files_and_stdin() {
    let (mut guest, _) = stdio_guest();
    store(&mut guest, "read.bin", b"0123456789abcdef");
    let file = opened(&mut guest, "read.bin", "rb");

    // Four items of four bytes, then a partial read: only whole items count.
    assert_eq!(guest.call("fread", &[TEXT + 0x4000, 4, 4, file]), 4);
    let mut stored = [0u8; 16];
    guest.memory.read_bytes(TEXT + 0x4000, &mut stored).unwrap();
    assert_eq!(&stored, b"0123456789abcdef");
    assert_eq!(guest.call("fread", &[TEXT + 0x4000, 4, 4, file]), 0);
    assert_ne!(guest.call("feof", &[file]) & 0xFFFF_FFFF, 0);

    // A five-byte remainder with four-byte items reads one whole item.
    close(&mut guest, file);
    store(&mut guest, "odd.bin", b"abcde");
    let file = opened(&mut guest, "odd.bin", "rb");
    assert_eq!(guest.call("fread", &[TEXT + 0x4000, 4, 4, file]), 1);
    let mut stored = [0u8; 4];
    guest.memory.read_bytes(TEXT + 0x4000, &mut stored).unwrap();
    assert_eq!(&stored, b"abcd");

    // fread may read stdin, a write-only stream may not be read.
    close(&mut guest, file);
    let file = opened(&mut guest, "writeonly.bin", "wb");
    assert_eq!(guest.call("fread", &[TEXT + 0x4000, 1, 4, file]), 0);
    assert_eq!(guest.errno(), EBADF);
    guest.set_errno(0);
    close(&mut guest, file);

    // A null buffer or stream is EINVAL; no items or no size reads nothing.
    for args in [[0, 1, 4, 1], [TEXT + 0x4000, 1, 4, 0]] {
        let file = opened(&mut guest, "odd.bin", "rb");
        let mut use_args = args;
        use_args[3] = if args[3] == 1 { file } else { 0 };
        assert_eq!(guest.call("fread", &use_args), 0);
        assert_eq!(guest.errno(), EINVAL);
        guest.set_errno(0);
        close(&mut guest, file);
    }

    // fgetc walks the file byte by byte and answers EOF at its end.
    let file = opened(&mut guest, "odd.bin", "rb");
    for expected in b"abcde".iter() {
        assert_eq!(
            guest.call("fgetc", &[file]) & 0xFFFF_FFFF,
            u64::from(*expected)
        );
    }
    assert_eq!(guest.call("fgetc", &[file]) & 0xFFFF_FFFF, 0xFFFF_FFFF);
    close(&mut guest, file);
    assert_eq!(guest.call("fgetc", &[0]) & 0xFFFF_FFFF, 0xFFFF_FFFF);
    assert_eq!(guest.errno(), EINVAL);
    guest.set_errno(0);
}

#[test]
fn fseek_ftell_and_rewind_move_through_file_streams() {
    let (mut guest, _) = stdio_guest();
    store(&mut guest, "seek.bin", b"0123456789abcdef");
    let file = opened(&mut guest, "seek.bin", "rb");

    // ftell starts at zero; SEEK_SET, SEEK_CUR and SEEK_END move as documented.
    assert_eq!(guest.call("ftell", &[file]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("fseek", &[file, 4, 0]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("ftell", &[file]) & 0xFFFF_FFFF, 4);
    assert_eq!(guest.call("fseek", &[file, 2, 1]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("ftell", &[file]) & 0xFFFF_FFFF, 6);
    // SEEK_END minus four: the sign bit of the 32-bit form travels as unsigned.
    assert_eq!(
        guest.call("fseek", &[file, 0xFFFF_FFFC, 2]) & 0xFFFF_FFFF,
        0
    );
    assert_eq!(guest.call("ftell", &[file]) & 0xFFFF_FFFF, 12);
    assert_eq!(guest.call("fgetc", &[file]) & 0xFFFF_FFFF, u64::from(b'c'));

    // Reading past the position the seek set proves the move, and rewind
    // returns to the start while clearing the end-of-file indicator.
    assert_eq!(guest.call("fseek", &[file, 16, 0]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("fgetc", &[file]) & 0xFFFF_FFFF, 0xFFFF_FFFF);
    assert_ne!(guest.call("feof", &[file]) & 0xFFFF_FFFF, 0);
    guest.call("rewind", &[file]);
    assert_eq!(guest.call("ftell", &[file]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("feof", &[file]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("fgetc", &[file]) & 0xFFFF_FFFF, u64::from(b'0'));

    // A bad origin, a null stream and a position before the start are EINVAL.
    for args in [[file, 0, 7], [file, 0xFFFF_FFFF, 0]] {
        assert_eq!(
            guest.call("fseek", &args) & 0xFFFF_FFFF,
            0xFFFF_FFFF,
            "{args:x?}"
        );
        assert_eq!(guest.errno(), EINVAL, "{args:x?}");
        guest.set_errno(0);
    }
    assert_eq!(guest.call("ftell", &[0]) & 0xFFFF_FFFF, 0xFFFF_FFFF);
    assert_eq!(guest.errno(), EINVAL);
    guest.set_errno(0);
    close(&mut guest, file);
}

#[test]
fn fopen_modes_follow_the_documentation() {
    let (mut guest, _) = stdio_guest();
    guest.set_errno(0);
    for mode in ["r", "r+", "rb", "rt"] {
        assert_eq!(open(&mut guest, "missing.txt", mode), 0, "{mode}");
        assert_eq!(guest.errno(), ENOENT, "{mode}");
        guest.set_errno(0);
    }

    // "w" creates the file, and opening it again destroys what it held.
    store(&mut guest, "w.txt", b"old contents\n");
    assert_eq!(lines(&mut guest, "w.txt", "rb"), [b"old contents\n"]);
    let file = opened(&mut guest, "w.txt", "w");
    close(&mut guest, file);
    assert!(lines(&mut guest, "w.txt", "rb").is_empty());

    // "a" creates the file, keeps what it holds and writes at its end.
    for text in [&b"1\n"[..], b"2\n"] {
        let file = opened(&mut guest, "a.txt", "ab");
        write(&mut guest, file, text);
        close(&mut guest, file);
    }
    assert_eq!(lines(&mut guest, "a.txt", "rb"), [b"1\n", b"2\n"]);

    // "r+" keeps the contents and writes from the start.
    store(&mut guest, "plus.txt", b"abcdef\n");
    let file = opened(&mut guest, "plus.txt", "r+b");
    write(&mut guest, file, b"XY");
    // Reading continues where the write left off.
    assert_eq!(line(&mut guest, file, 96).as_deref(), Some(&b"cdef\n"[..]));
    close(&mut guest, file);
    assert_eq!(lines(&mut guest, "plus.txt", "rb"), [b"XYcdef\n"]);

    // "w+" may be read; right after a write it is at the end of the file. A
    // "w" stream may not be read at all.
    let file = opened(&mut guest, "wplus.txt", "w+b");
    write(&mut guest, file, b"data\n");
    assert_eq!(line(&mut guest, file, 96), None);
    assert_eq!(guest.errno(), 0);
    close(&mut guest, file);
    let file = opened(&mut guest, "wplus.txt", "w");
    assert_eq!(line(&mut guest, file, 96), None);
    assert_eq!(guest.errno(), EBADF);
    guest.set_errno(0);
    close(&mut guest, file);

    // "a+" reads from the start (Xenora's choice; ISO C leaves the initial
    // position to the implementation) and still writes at the end.
    store(&mut guest, "aplus.txt", b"one\ntwo\n");
    let file = opened(&mut guest, "aplus.txt", "a+b");
    assert_eq!(line(&mut guest, file, 96).as_deref(), Some(&b"one\n"[..]));
    write(&mut guest, file, b"three\n");
    close(&mut guest, file);
    assert_eq!(
        lines(&mut guest, "aplus.txt", "rb"),
        [&b"one\n"[..], b"two\n", b"three\n"]
    );

    // One file by any spelling the drive accepts: either slash, any case,
    // with or without the drive.
    store(&mut guest, "Name.TXT", b"same\n");
    for name in ["name.txt", "NAME.txt", "C:\\name.txt", "c:/Name.Txt"] {
        assert_eq!(lines(&mut guest, name, "r"), [b"same\n"], "{name}");
    }

    // Null and empty names and modes, modes that are not modes, a name the
    // drive rejects, and a name that is too long.
    guest.set_errno(0);
    let name = place(&mut guest, NAME, b"w.txt");
    let mode = place(&mut guest, MODE, b"r");
    for args in [[0, mode], [name, 0]] {
        assert_eq!(guest.call("fopen", &args), 0, "{args:x?}");
        assert_eq!(guest.errno(), STDIO_EINVAL, "{args:x?}");
        guest.set_errno(0);
    }
    let long = "x".repeat(261);
    for (name, mode) in [
        ("", "r"),
        ("w.txt", ""),
        ("w.txt", "tr"),
        ("w.txt", "br"),
        ("w.txt", "rw"),
        ("w.txt", "rbt"),
        ("w.txt", "r++"),
        ("w.txt", "wx"),
        ("w.txt", "r,ccs=UTF-8"),
        ("w.txt", "R"),
        ("bad*name", "w"),
        ("con", "w"),
        (long.as_str(), "w"),
    ] {
        assert_eq!(open(&mut guest, name, mode), 0, "{name:?} {mode:?}");
        assert_eq!(guest.errno(), STDIO_EINVAL, "{name:?} {mode:?}");
        guest.set_errno(0);
    }
    // `a\..\b` is no invalid name: the dot components resolve lexically
    // ahead of validation, so the path is exactly `b` whether or not `a`
    // ever existed, and the open creates it.
    assert_ne!(open(&mut guest, "a\\..\\b", "w"), 0);
    assert!(lines(&mut guest, "b", "rb").is_empty());
    // A refused "w" destroyed nothing.
    assert_eq!(lines(&mut guest, "plus.txt", "rb"), [b"XYcdef\n"]);
    // A directory that does not exist.
    for mode in ["w", "a", "r"] {
        assert_eq!(open(&mut guest, "nodir\\file.txt", mode), 0, "{mode}");
        assert_eq!(guest.errno(), ENOENT, "{mode}");
        guest.set_errno(0);
    }
}

/// "LF characters are translated to CR-LF combinations on output", "CR-LF
/// combinations are translated into single line feeds on input", and "CTRL+Z
/// is interpreted as an end-of-file character on input" in text mode; binary
/// mode suppresses the translations. Without `t` or `b` the mode is text,
/// the initial `_fmode` (Microsoft Learn, fopen).
#[test]
fn text_and_binary_streams_translate_as_documented() {
    let (mut guest, _) = stdio_guest();
    for mode in ["w", "wt"] {
        let file = opened(&mut guest, "text.txt", mode);
        write(&mut guest, file, b"a\nb\n");
        // fwrite's result did not count the carriage returns.
        close(&mut guest, file);
        // Read back untranslated, the file holds CR-LF pairs.
        assert_eq!(
            lines(&mut guest, "text.txt", "rb"),
            [b"a\r\n", b"b\r\n"],
            "{mode}"
        );
        for read in ["r", "rt"] {
            assert_eq!(lines(&mut guest, "text.txt", read), [b"a\n", b"b\n"]);
        }
    }
    // Formatted output and fputs are translated like fwrite.
    let file = opened(&mut guest, "text.txt", "w");
    assert_eq!(print(&mut guest, file, b"%d\n", &[7]), 2);
    let text = place(&mut guest, STRINGS, b"s\n");
    assert_eq!(guest.call("fputs", &[text, file]) & 0xFFFF_FFFF, 0);
    close(&mut guest, file);
    assert_eq!(lines(&mut guest, "text.txt", "rb"), [b"7\r\n", b"s\r\n"]);

    // Binary output is stored as written.
    store(&mut guest, "binary.bin", b"x\ny");
    assert_eq!(lines(&mut guest, "binary.bin", "rb"), [&b"x\n"[..], b"y"]);

    // CTRL+Z ends a text stream and is data to a binary one. A carriage
    // return that no line feed follows is kept.
    store(&mut guest, "ctrlz.bin", b"one\r\ntw\ro\x1Athree\n");
    assert_eq!(
        lines(&mut guest, "ctrlz.bin", "r"),
        [&b"one\n"[..], b"tw\ro"]
    );
    assert_eq!(
        lines(&mut guest, "ctrlz.bin", "rb"),
        [&b"one\r\n"[..], b"tw\ro\x1Athree\n"]
    );
    // A text stream that begins with CTRL+Z has nothing to read.
    store(&mut guest, "empty.bin", b"\x1Arest");
    assert!(lines(&mut guest, "empty.bin", "r").is_empty());
}

/// `fgets` stores at most `numChars - 1` characters and a terminator, and
/// "if str or stream is a null pointer, or numChars is less than or equal to
/// zero", sets `errno` to `EINVAL` and returns null (Microsoft Learn).
#[test]
fn fgets_reads_lines_within_its_count() {
    let (mut guest, [input, out, _]) = stdio_guest();
    store(&mut guest, "lines.bin", b"abcdefgh\nxy");
    let file = opened(&mut guest, "lines.bin", "rb");
    assert_eq!(line(&mut guest, file, 4).as_deref(), Some(&b"abc"[..]));
    assert_eq!(line(&mut guest, file, 4).as_deref(), Some(&b"def"[..]));
    assert_eq!(line(&mut guest, file, 2).as_deref(), Some(&b"g"[..]));
    // A count of 1 has room for the terminator only and reads nothing.
    assert_eq!(line(&mut guest, file, 1).as_deref(), Some(&b""[..]));
    // The newline is kept, and reading stops after it. The count is an int.
    let count = 0xFFFF_FFFF_0000_0060;
    assert_eq!(
        line(&mut guest, file, count & 0xFFFF_FFFF).as_deref(),
        Some(&b"h\n"[..])
    );
    guest.memory.write_bytes(LINE, &[UNTOUCHED; 8]).unwrap();
    assert_eq!(guest.call("fgets", &[LINE, count, file]), LINE);
    assert_eq!(
        guest.memory.read_u32(LINE).unwrap(),
        u32::from_le_bytes(*b"xy\0\xEE")
    );
    // At the end of the file every count returns null.
    for count in [96, 2, 1] {
        assert_eq!(line(&mut guest, file, count), None, "{count}");
    }
    assert_eq!(guest.errno(), 0);

    guest.set_errno(0);
    for args in [
        [0, 96, file],
        [LINE, 96, 0],
        [LINE, 0, file],
        [LINE, 0xFFFF_FFFF, file],
        [LINE, 0x8000_0000, file],
    ] {
        assert_eq!(guest.call("fgets", &args), 0, "{args:x?}");
        assert_eq!(guest.errno(), STDIO_EINVAL, "{args:x?}");
        guest.set_errno(0);
    }
    close(&mut guest, file);

    // A stream that was not opened for reading, and standard output.
    let writer = opened(&mut guest, "lines.bin", "ab");
    for stream in [writer, out] {
        assert_eq!(guest.call("fgets", &[LINE, 96, stream]), 0);
        assert_eq!(guest.errno(), EBADF);
        guest.set_errno(0);
    }
    close(&mut guest, writer);
    // A closed stream and a pointer that never was one. Standard input is
    // served since #467: with no input supplied the read is end of file.
    assert_eq!(guest.call("fgets", &[LINE, 96, input]), 0);
    for stream in [writer, TEXT] {
        assert_eq!(
            guest.run("fgets", &[LINE, 96, stream]).1,
            LIMIT,
            "{stream:#x}"
        );
    }
    // A buffer that cannot be written is a fault.
    let file = opened(&mut guest, "lines.bin", "rb");
    let exit = guest.run("fgets", &[0x9_0000_0000, 96, file]).1;
    assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");
}

/// Output to a stream that was opened only for reading fails with the error
/// result of each function, and so does output the drive has no room for.
/// The `errno` values are Xenora's choice: `EBADF` and `ENOSPC`.
#[test]
fn file_output_that_cannot_be_written_fails_and_writes_nothing() {
    let (mut guest, _) = stdio_guest();
    store(&mut guest, "fixed.bin", b"keep\n");
    let file = opened(&mut guest, "fixed.bin", "rb");
    guest.set_errno(0);
    let (count, exit) = print_with(&mut guest, MINGW_OPTIONS, file, b"%d", &[1]);
    assert_eq!((count, exit), (STDIO_MINUS_ONE, ExitReason::Halt));
    assert_eq!(guest.errno(), EBADF);
    guest.set_errno(0);
    let text = place(&mut guest, STRINGS, b"text");
    assert_eq!(guest.call("fwrite", &[text, 1, 4, file]), 0);
    assert_eq!(guest.errno(), EBADF);
    guest.set_errno(0);
    assert_eq!(
        guest.call("fputs", &[text, file]) & 0xFFFF_FFFF,
        STDIO_MINUS_ONE
    );
    assert_eq!(guest.errno(), EBADF);
    guest.set_errno(0);
    close(&mut guest, file);
    assert_eq!(lines(&mut guest, "fixed.bin", "rb"), [b"keep\n"]);

    // The drive holds 16 MiB in all. Fifteen whole megabytes and most of the
    // sixteenth fit beside the five bytes above.
    const CHUNK: u64 = 1 << 20;
    guest
        .memory
        .write_bytes(TEXT, &vec![b'x'; CHUNK as usize])
        .unwrap();
    let file = opened(&mut guest, "big.bin", "wb");
    for _ in 0..15 {
        assert_eq!(guest.call("fwrite", &[TEXT, 1, CHUNK, file]), CHUNK);
    }
    assert_eq!(guest.call("fwrite", &[TEXT, 1, CHUNK - 5, file]), CHUNK - 5);
    assert_eq!(guest.errno(), 0);
    // Not one more byte, through any of the three.
    assert_eq!(guest.call("fwrite", &[TEXT, 1, 1, file]), 0);
    assert_eq!(guest.errno(), ENOSPC);
    guest.set_errno(0);
    let (count, _) = print_with(&mut guest, MINGW_OPTIONS, file, b"y", &[]);
    assert_eq!(count, STDIO_MINUS_ONE);
    assert_eq!(guest.errno(), ENOSPC);
    guest.set_errno(0);
    close(&mut guest, file);
    // Emptying the big file makes room again.
    let file = opened(&mut guest, "big.bin", "wb");
    assert_eq!(guest.call("fwrite", &[TEXT, 1, 1, file]), 1);
    close(&mut guest, file);
}

/// `fclose` "returns 0 if the stream is successfully closed" and, for a null
/// stream, sets `errno` to `EINVAL` and returns `EOF` (Microsoft Learn). At
/// most 64 streams are open at once (Xenora's bound), and the 65th `fopen`
/// fails with `EMFILE`.
#[test]
fn open_streams_are_bounded_and_fclose_releases_them() {
    let (mut guest, [input, out, err]) = stdio_guest();
    store(&mut guest, "shared.bin", b"x\n");
    let mut open_streams: Vec<u64> = (0..64)
        .map(|_| opened(&mut guest, "shared.bin", "rb"))
        .collect();
    let mut distinct = open_streams.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(distinct.len(), 64, "each stream has its own FILE object");
    guest.set_errno(0);
    for mode in ["rb", "wb", "ab"] {
        assert_eq!(open(&mut guest, "shared.bin", mode), 0, "{mode}");
        assert_eq!(guest.errno(), EMFILE, "{mode}");
        guest.set_errno(0);
    }
    // The refused "wb" destroyed nothing, and each stream has its own
    // position.
    assert_eq!(
        line(&mut guest, open_streams[0], 96).as_deref(),
        Some(&b"x\n"[..])
    );
    assert_eq!(line(&mut guest, open_streams[0], 96), None);
    assert_eq!(
        line(&mut guest, open_streams[1], 96).as_deref(),
        Some(&b"x\n"[..])
    );

    // Closing one makes room for one.
    let last = open_streams.pop().unwrap();
    close(&mut guest, last);
    let again = opened(&mut guest, "shared.bin", "rb");
    assert_eq!(open(&mut guest, "shared.bin", "rb"), 0);
    assert_eq!(guest.errno(), EMFILE);
    guest.set_errno(0);

    // fflush and setvbuf accept an open file stream.
    assert_eq!(guest.call("fflush", &[again]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("setvbuf", &[again, 0, 4, 0]) & 0xFFFF_FFFF, 0);

    assert_eq!(guest.call("fclose", &[0]) & 0xFFFF_FFFF, STDIO_MINUS_ONE);
    assert_eq!(guest.errno(), STDIO_EINVAL);
    guest.set_errno(0);
    // A closed stream is no stream to any function, and closing a standard
    // stream is not modelled.
    close(&mut guest, again);
    for symbol in ["fclose", "fflush"] {
        assert_eq!(guest.run(symbol, &[again]).1, LIMIT, "{symbol}");
    }
    let (_, exit) = print_with(&mut guest, MINGW_OPTIONS, again, b"x", &[]);
    assert_eq!(exit, LIMIT);
    // Closing a standard stream is legal: the CRT does not reserve them on
    // Windows. awk closes its input when stdin reaches EOF before exit, and
    // the close marks the descriptor exactly as `_close` of it does (#1273).
    for stream in [input, out, err] {
        assert_eq!(
            guest.call("fclose", &[stream]) & 0xFFFF_FFFF,
            0,
            "{stream:#x}"
        );
    }
    // A second close has nothing to close, and no stream at all stays no
    // stream.
    for stream in [input, out, err] {
        assert_eq!(
            guest.call("fclose", &[stream]) & 0xFFFF_FFFF,
            STDIO_MINUS_ONE,
            "{stream:#x}"
        );
    }
    assert_eq!(guest.run("fclose", &[TEXT]).1, LIMIT);
    guest.set_errno(0);
    for stream in open_streams {
        close(&mut guest, stream);
    }
    assert_eq!(guest.errno(), 0);
}

/// `perror` "prints an error message to stderr": the message "followed by a
/// colon, then by the system error message for the last library call that
/// produced the error, and finally by a newline character"; "if message is a
/// null pointer or a pointer to a null string, perror prints only the system
/// error message". The page's example prints "No such file or directory"
/// for a missing file; the other texts are Xenora's.
#[test]
fn perror_writes_the_message_and_the_error_text_to_stderr() {
    let (mut guest, _) = stdio_guest();
    guest.set_errno(0);
    // The failure the Gate A2 program would report.
    assert_eq!(open(&mut guest, "nosuchf.ile", "r"), 0);
    let message = place(&mut guest, STRINGS, b"perror says open failed");
    guest.call("perror", &[message]);
    assert_eq!(
        guest.state.standard_error(),
        b"perror says open failed: No such file or directory\r\n"
    );
    // perror does not change errno.
    assert_eq!(guest.errno(), ENOENT);
    assert!(guest.state.standard_output().is_empty());

    let empty = place(&mut guest, STRINGS + 0x80, b"");
    let mut expected = guest.state.standard_error();
    for (errno, message, text) in [
        (ENOENT, 0, &b"No such file or directory\r\n"[..]),
        (ENOENT, empty, b"No such file or directory\r\n"),
        (0, message, b"perror says open failed: No error\r\n"),
        (STDIO_EINVAL, 0, b"Invalid argument\r\n"),
        (EBADF, 0, b"Bad file descriptor\r\n"),
        (EMFILE, 0, b"Too many open files\r\n"),
        (ENOSPC, 0, b"No space left on device\r\n"),
        (13, 0, b"Permission denied\r\n"),
        (12, 0, b"Not enough space\r\n"),
        (999, 0, b"Unknown error\r\n"),
    ] {
        guest.set_errno(errno);
        guest.call("perror", &[message]);
        expected.extend_from_slice(text);
        assert_eq!(guest.state.standard_error(), expected, "errno {errno}");
        assert_eq!(guest.errno(), errno);
    }
    // An unreadable message is a fault and prints nothing.
    let exit = guest.run("perror", &[0x9_0000_0000]).1;
    assert!(matches!(exit, ExitReason::MemoryFault(_)), "{exit:?}");
    assert_eq!(guest.state.standard_error(), expected);
}

/// The module and symbol pairs a program built with mingw-w64 14.0.0 (UCRT)
/// imports the four file services by.
#[test]
fn file_services_resolve_as_mingw_w64_imports_them() {
    let (registry, _) = standard(0);
    let named = |name: &str| ImportName::Name(name.to_owned());
    const STDIO: &str = "api-ms-win-crt-stdio-l1-1-0.dll";
    const RUNTIME: &str = "api-ms-win-crt-runtime-l1-1-0.dll";
    for (module, symbol) in [
        (STDIO, "fopen"),
        (STDIO, "fclose"),
        (STDIO, "fgets"),
        (RUNTIME, "perror"),
    ] {
        let service = registry
            .resolve(module, &named(symbol))
            .unwrap_or_else(|| panic!("{module}!{symbol}"));
        let target = registry.resolve("ucrtbase.dll", &named(symbol)).unwrap();
        assert!(std::ptr::eq(service, target), "{symbol}");
        assert_eq!(service.status, ServiceStatus::Partial, "{symbol}");
    }
    assert!(registry.resolve(RUNTIME, &named("fopen")).is_none());
    assert!(registry.resolve(STDIO, &named("perror")).is_none());
}

/// The module and symbol pairs a program built with mingw-w64 14.0.0 (UCRT)
/// imports these six services by, read from such a program's import table.
#[test]
fn standard_stream_services_resolve_as_mingw_w64_imports_them() {
    let (registry, _) = standard(0);
    let named = |name: &str| ImportName::Name(name.to_owned());
    const STDIO: &str = "api-ms-win-crt-stdio-l1-1-0.dll";
    for symbol in [
        "__acrt_iob_func",
        "__stdio_common_vfprintf",
        "fwrite",
        "fputs",
        "fflush",
        "setvbuf",
    ] {
        let service = registry
            .resolve(STDIO, &named(symbol))
            .unwrap_or_else(|| panic!("{symbol}"));
        let target = registry.resolve("ucrtbase.dll", &named(symbol)).unwrap();
        assert!(std::ptr::eq(service, target), "{symbol}");
        assert_eq!(service.status, ServiceStatus::Partial, "{symbol}");
        // Not through the runtime API set, which lists other symbols.
        assert!(
            registry
                .resolve("api-ms-win-crt-runtime-l1-1-0.dll", &named(symbol))
                .is_none(),
            "{symbol}"
        );
    }
}

#[test]
fn last_error_is_set_by_failures_and_by_the_guest() {
    let mut guest = Guest::new();
    assert_eq!(guest.last_error(), 0);
    guest.call("SetLastError", &[0xFFFF_FFFF_8000_0001]);
    assert_eq!(guest.last_error(), 0x8000_0001);
    assert_eq!(guest.call("GetCurrentProcess", &[]), PROCESS);
    assert_eq!(
        guest.last_error(),
        0x8000_0001,
        "success leaves it unchanged"
    );
    guest.call("CloseHandle", &[0x1234]);
    assert_eq!(guest.last_error(), 6);
}
