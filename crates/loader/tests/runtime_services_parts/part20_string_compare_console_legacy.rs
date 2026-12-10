#[test]
fn the_string_comparison_services_answer_in_byte_order() {
    let mut guest = Guest::new();
    place(&mut guest, SCRATCH, b"Hello");
    place(&mut guest, SCRATCH + 0x10, b"HELLO");
    place(&mut guest, SCRATCH + 0x20, b"world");
    // Wide "AbC" at 0x30 and "aBc" at 0x40.
    for (base, text) in [(0x30u64, "AbC"), (0x40, "aBc")] {
        for (index, unit) in text.encode_utf16().chain([0]).enumerate() {
            guest
                .memory
                .write_u16(SCRATCH + base + index as u64 * 2, unit)
                .unwrap();
        }
    }

    // The lengths count without the terminator, narrow in bytes and wide in units.
    assert_eq!(guest.call("lstrlenA", &[SCRATCH]), 5);
    assert_eq!(guest.call("lstrlenW", &[SCRATCH + 0x30]), 3);

    // lstrcpy copies with the terminator and hands the destination back.
    let copied = guest.call("lstrcpyA", &[SCRATCH + 0x60, SCRATCH + 0x20]);
    assert_eq!(copied, SCRATCH + 0x60);
    assert_eq!(guest_string(&guest.memory, SCRATCH + 0x60), b"world");

    // lstrcmp is ordinal; the case-insensitive form folds ASCII letters.
    assert_eq!(guest.call("lstrcmpA", &[SCRATCH, SCRATCH]) as i32, 0);
    // Ordinal: 'e'(0x65) > 'E'(0x45), so "Hello" sorts after "HELLO".
    assert!((guest.call("lstrcmpA", &[SCRATCH, SCRATCH + 0x10]) as i32) > 0);
    assert!((guest.call("lstrcmpA", &[SCRATCH + 0x10, SCRATCH]) as i32) < 0);

    // The wide form compares UTF-16 units; "aBc" sorts after "AbC" because
    // lowercase ASCII has higher code points than uppercase.
    assert_eq!(
        guest.call("lstrcmpW", &[SCRATCH + 0x30, SCRATCH + 0x30]) as i32,
        0
    );
    assert!((guest.call("lstrcmpW", &[SCRATCH + 0x30, SCRATCH + 0x40]) as i32) < 0);
    assert!((guest.call("lstrcmpW", &[SCRATCH + 0x40, SCRATCH + 0x30]) as i32) > 0);
    assert_eq!(
        guest.call("lstrcmpiA", &[SCRATCH, SCRATCH + 0x10]) as i32,
        0
    );
    assert!((guest.call("lstrcmpiA", &[SCRATCH, SCRATCH + 0x20]) as i32) != 0);

    // CompareString answers 1/2/3 for less/equal/greater, byte order in both
    // widths, the case fold only when asked. -1 counts the terminator.
    let args = [0x0409, 0, SCRATCH, u64::MAX, SCRATCH, u64::MAX];
    assert_eq!(call6(&mut guest, "CompareStringA", &args), 2);
    // Ordinal byte order: 'e'(0x65) sorts after 'E'(0x45), so "Hello" is greater.
    let args = [0x0409, 0, SCRATCH, u64::MAX, SCRATCH + 0x10, u64::MAX];
    assert_eq!(call6(&mut guest, "CompareStringA", &args), 3);
    let args = [0x0409, 1, SCRATCH, u64::MAX, SCRATCH + 0x10, u64::MAX];
    assert_eq!(call6(&mut guest, "CompareStringA", &args), 2);
    let args = [
        0x0409,
        0,
        SCRATCH + 0x30,
        u64::MAX,
        SCRATCH + 0x40,
        u64::MAX,
    ];
    assert_eq!(call6(&mut guest, "CompareStringW", &args), 1); // 'A'<'a' ordinal
    let args = [
        0x0409,
        1,
        SCRATCH + 0x30,
        u64::MAX,
        SCRATCH + 0x40,
        u64::MAX,
    ];
    assert_eq!(call6(&mut guest, "CompareStringW", &args), 2);

    // Failures: another locale, unsupported flags.
    let args = [0x040C, 0, SCRATCH, u64::MAX, SCRATCH, u64::MAX];
    assert_eq!(call6(&mut guest, "CompareStringA", &args), 0);
    assert_eq!(guest.last_error(), 87);
    let args = [0x0409, 4, SCRATCH, u64::MAX, SCRATCH, u64::MAX];
    assert_eq!(call6(&mut guest, "CompareStringA", &args), 0);
    assert_eq!(guest.last_error(), 87);

    // GetStringTypeW classifies ASCII for CT_CTYPE1, terminator included for -1.
    let got = guest.call(
        "GetStringTypeW",
        &[1, SCRATCH + 0x30, u64::MAX, SCRATCH + 0x80],
    );
    assert_eq!(got, 1);
    let upper_alpha = 0x1 | 0x100 | 0x80; // 'A' is upper, alpha, xdigit
    assert_eq!(guest.memory.read_u16(SCRATCH + 0x80).unwrap(), upper_alpha);
    let lower_alpha = 0x2 | 0x100 | 0x80; // 'b' is lower, alpha and a hex digit
    assert_eq!(guest.memory.read_u16(SCRATCH + 0x82).unwrap(), lower_alpha);
    let upper_c = 0x1 | 0x100 | 0x80; // 'C' is upper, alpha and a hex digit
    assert_eq!(guest.memory.read_u16(SCRATCH + 0x84).unwrap(), upper_c);
    // The terminator is classified too for -1: U+0000 is a control character.
    assert_eq!(guest.memory.read_u16(SCRATCH + 0x86).unwrap(), 0x20);
    // CT_CTYPE2 is refused.
    let got = guest.call(
        "GetStringTypeW",
        &[2, SCRATCH + 0x30, u64::MAX, SCRATCH + 0x80],
    );
    assert_eq!(got, 0);
    assert_eq!(guest.last_error(), 87);

    // LCMapStringW maps ASCII case, counts the terminator for -1, answers the
    // required size for a null destination, and fails a small buffer.
    let wrote = call6(
        &mut guest,
        "LCMapStringW",
        &[0x0409, 0x200, SCRATCH + 0x40, u64::MAX, SCRATCH + 0xA0, 8],
    );
    assert_eq!(wrote, 4);
    assert_eq!(
        guest.memory.read_u16(SCRATCH + 0xA0).unwrap(),
        u16::from(b'A')
    );
    assert_eq!(
        guest.memory.read_u16(SCRATCH + 0xA2).unwrap(),
        u16::from(b'B')
    );
    assert_eq!(guest.memory.read_u16(SCRATCH + 0xA6).unwrap(), 0);
    let asked = call6(
        &mut guest,
        "LCMapStringW",
        &[0x0409, 0x100, SCRATCH + 0x40, u64::MAX, 0, 0],
    );
    assert_eq!(asked, 4);
    let small = call6(
        &mut guest,
        "LCMapStringW",
        &[0x0409, 0x200, SCRATCH + 0x40, u64::MAX, SCRATCH + 0xA0, 2],
    );
    assert_eq!(small, 0);
    assert_eq!(guest.last_error(), 122);
    // Sort keys and friends are refused.
    let bad = call6(
        &mut guest,
        "LCMapStringW",
        &[0x0409, 0x400, SCRATCH + 0x40, u64::MAX, SCRATCH + 0xA0, 8],
    );
    assert_eq!(bad, 0);
    assert_eq!(guest.last_error(), 87);
}

#[test]
fn the_console_identity_and_standard_handles_round_trip() {
    let mut guest = Guest::new();

    // The three devices answer one fixed pseudo-handle each, distinct.
    let input = guest.call("GetStdHandle", &[0xFFFF_FFF6]);
    let output = guest.call("GetStdHandle", &[0xFFFF_FFF5]);
    let error = guest.call("GetStdHandle", &[0xFFFF_FFF4]);
    assert!(input != 0 && output != 0 && error != 0);
    assert!(input != output && output != error && input != error);
    // An unknown device fails.
    assert_eq!(guest.call("GetStdHandle", &[0xFFFF_FF00]), 0);
    assert_eq!(guest.last_error(), 87);

    // The console code pages are UTF-8, coherent with the process code page.
    assert_eq!(guest.call("GetConsoleCP", &[]), 65001);
    assert_eq!(guest.call("GetConsoleOutputCP", &[]), 65001);

    // The modes round-trip; an unknown handle fails.
    assert_eq!(guest.call("GetConsoleMode", &[output, SCRATCH]), 1);
    let default_mode = guest.memory.read_u32(SCRATCH).unwrap();
    assert_ne!(default_mode, 0);
    assert_eq!(guest.call("SetConsoleMode", &[output, 0x3]), 1);
    assert_eq!(guest.call("GetConsoleMode", &[output, SCRATCH]), 1);
    assert_eq!(guest.memory.read_u32(SCRATCH).unwrap(), 0x3);
    assert_eq!(guest.call("GetConsoleMode", &[0xDEAD, SCRATCH]), 0);
    assert_eq!(guest.last_error(), 6);

    // WriteConsoleA appends bytes to the output capture printf uses, and
    // reports the characters consumed. The fifth argument rides the stack.
    place(&mut guest, SCRATCH, b"console-out");
    guest.memory.write_u64(STACK_TOP + 32, 0).unwrap();
    let wrote = guest.call("WriteConsoleA", &[output, SCRATCH, 11, SCRATCH + 0x40]);
    assert_eq!(wrote, 1);
    assert_eq!(guest.memory.read_u32(SCRATCH + 0x40).unwrap(), 11);

    // WriteConsoleW converts to UTF-8 in the same capture, in order after it.
    for (index, unit) in "widé".encode_utf16().enumerate() {
        guest
            .memory
            .write_u16(SCRATCH + 0x10 + index as u64 * 2, unit)
            .unwrap();
    }
    guest.memory.write_u64(STACK_TOP + 32, 0).unwrap();
    let wrote = guest.call(
        "WriteConsoleW",
        &[output, SCRATCH + 0x10, 4, SCRATCH + 0x40],
    );
    assert_eq!(wrote, 1);
    // é is two UTF-8 bytes: the capture holds the narrow then the wide text.
    let capture = guest.state.standard_output();
    let text = String::from_utf8_lossy(&capture);
    assert!(text.contains("console-out"), "{text}");
    assert!(text.contains("widé"), "{text}");
    assert!(text.find("console-out").unwrap() < text.find("widé").unwrap());

    // WriteConsole to the error handle goes to the error capture instead.
    place(&mut guest, SCRATCH + 0x20, b"err-text");
    guest.memory.write_u64(STACK_TOP + 32, 0).unwrap();
    assert_eq!(
        guest.call("WriteConsoleA", &[error, SCRATCH + 0x20, 8, 0]),
        1
    );
    let capture = guest.state.standard_error();
    assert!(String::from_utf8_lossy(&capture).contains("err-text"));

    // A write through the input handle or an unknown handle fails.
    guest.memory.write_u64(STACK_TOP + 32, 0).unwrap();
    assert_eq!(guest.call("WriteConsoleA", &[input, SCRATCH, 1, 0]), 0);
    assert_eq!(guest.last_error(), 6);

    // ReadConsoleA hands one line back with CR LF restored, counting bytes.
    guest.state.set_standard_input(b"first line\nsecond");
    guest.memory.write_u64(STACK_TOP + 32, 0).unwrap();
    let got = guest.call("ReadConsoleA", &[input, SCRATCH + 0x60, 32, SCRATCH + 0x80]);
    assert_eq!(got, 1);
    assert_eq!(guest.memory.read_u32(SCRATCH + 0x80).unwrap(), 12);
    let mut line = Vec::new();
    for at in 0..12u64 {
        line.push(guest.memory.read_u8(SCRATCH + 0x60 + at).unwrap());
    }
    assert_eq!(line, b"first line\r\n");

    // SetStdHandle stores a replacement and GetStdHandle answers it; a write
    // through the replacement then fails honestly, not silently.
    assert_eq!(guest.call("SetStdHandle", &[0xFFFF_FFF5, 0x5555]), 1);
    assert_eq!(guest.call("GetStdHandle", &[0xFFFF_FFF5]), 0x5555);
    guest.memory.write_u64(STACK_TOP + 32, 0).unwrap();
    assert_eq!(guest.call("WriteConsoleA", &[0x5555, SCRATCH, 1, 0]), 0);
    assert_eq!(guest.last_error(), 6);
}

#[test]
fn legacy_function_imports_run_the_same_services() {
    let mut guest = Guest::new();
    // Every legacy import binds: the count assertion in `Guest::new` covers it.
    // `strlen` measures the string the narrow form receives.
    guest.memory.write_bytes(SCRATCH, b"legacy\0").unwrap();
    assert_eq!(guest.call("strlen", &[SCRATCH]), 6);
    // `memcpy` copies and answers the destination.
    assert_eq!(
        guest.call("memcpy", &[SCRATCH + 0x20, SCRATCH, 7]),
        SCRATCH + 0x20
    );
    let mut copied = [0u8; 7];
    guest
        .memory
        .read_bytes(SCRATCH + 0x20, &mut copied)
        .unwrap();
    assert_eq!(&copied, b"legacy\0");
    // `malloc` and `free` round trip.
    let allocation = guest.call("malloc", &[0x40]);
    assert_ne!(allocation, 0);
    guest.call("free", &[allocation]);
    // `strcmp` orders its operands.
    guest
        .memory
        .write_bytes(SCRATCH + 0x40, b"legacy\0")
        .unwrap();
    assert_eq!(guest.call("strcmp", &[SCRATCH, SCRATCH + 0x40]), 0);
    // `memchr` finds the byte and misses the absent one.
    assert_eq!(
        guest.call("memchr", &[SCRATCH, u64::from(b'g'), 6]),
        SCRATCH + 2
    );
    assert_eq!(guest.call("memchr", &[SCRATCH, u64::from(b'z'), 6]), 0);
    // `strchr` finds the terminator itself, as the documentation requires.
    assert_eq!(guest.call("strchr", &[SCRATCH, 0]), SCRATCH + 6);
    // `getenv` misses every name in the empty environment.
    guest.memory.write_bytes(SCRATCH + 0x60, b"PATH\0").unwrap();
    assert_eq!(guest.call("getenv", &[SCRATCH + 0x60]), 0);
}

#[test]
fn legacy_printf_forms_format_and_count() {
    let mut guest = Guest::new();
    // The work area is a heap allocation, larger than the fixture scratch.
    let work = guest.call("malloc", &[0x200]);
    assert_ne!(work, 0);
    // `sprintf` reads its variadic arguments from the calling convention and
    // terminates the text it writes.
    guest.memory.write_bytes(SCRATCH, b"%d-%s\0").unwrap();
    guest.memory.write_bytes(work + 0x40, b"fin\0").unwrap();
    let len = guest.call("sprintf", &[work + 0x80, SCRATCH, 42, work + 0x40]);
    assert_eq!(len, 6);
    let mut text = [0u8; 7];
    guest.memory.read_bytes(work + 0x80, &mut text).unwrap();
    assert_eq!(&text, b"42-fin\0");
    // `_vscprintf` counts the same text through the va_list form: the slots
    // sit contiguously in memory.
    guest.memory.write_u64(work + 0x100, 42).unwrap();
    guest.memory.write_u64(work + 0x108, work + 0x40).unwrap();
    assert_eq!(guest.call("_vscprintf", &[SCRATCH, work + 0x100]), 6);
    // `_vsnprintf` fills what fits and answers -1 when the text does not.
    assert_eq!(
        guest.call("_vsnprintf", &[work + 0x180, 4, SCRATCH, work + 0x100]),
        u64::from(u32::MAX)
    );
    let mut short = [0u8; 4];
    guest.memory.read_bytes(work + 0x180, &mut short).unwrap();
    assert_eq!(&short, b"42-f");
    // Room for the terminator: the text fits and the answer is its length.
    assert_eq!(
        guest.call("_vsnprintf", &[work + 0x180, 7, SCRATCH, work + 0x100]),
        6
    );
    let mut whole = [0u8; 7];
    guest.memory.read_bytes(work + 0x180, &mut whole).unwrap();
    assert_eq!(&whole, b"42-fin\0");
}

#[test]
fn legacy_time_pid_mask_and_random_services_run() {
    let mut guest = Guest::new();
    // `_time64` answers the injected clock: the fixture starts at
    // 0x01DA000012345678 100-nanosecond intervals past 1601 and advances a
    // few ticks an operation, so the seconds sit inside the window the two
    // readings around the call bracket.
    guest.call("GetSystemTimeAsFileTime", &[SCRATCH]);
    let before = guest.memory.read_u64(SCRATCH).unwrap();
    let seconds = guest.call("_time64", &[0]);
    guest.call("GetSystemTimeAsFileTime", &[SCRATCH]);
    let after = guest.memory.read_u64(SCRATCH).unwrap();
    let unix = |filetime: u64| (filetime - 116_444_736_000_000_000) / 10_000_000;
    assert!(unix(before) <= seconds && seconds <= unix(after));
    assert_eq!(seconds, 0x652C_E246);
    // The store form writes the same value through a non-null argument.
    let work = guest.call("malloc", &[0x40]);
    assert_eq!(guest.call("_time64", &[work]), seconds);
    assert_eq!(guest.memory.read_u64(work).unwrap(), seconds);
    // `_tzset` is void and leaves no error behind.
    guest.call("_tzset", &[]);
    // `_umask` answers the previous mask: first zero, then the one just set.
    assert_eq!(guest.call("_umask", &[0o022]), 0);
    assert_eq!(guest.call("_umask", &[0o077]), 0o022);
    // `_getpid` answers the hosted process identifier, as GetCurrentProcessId.
    assert_ne!(guest.call("_getpid", &[]), 0);
    // `rand` follows the documented recurrence from its default seed: the
    // published reference sequence of the legacy CRT is 41, 18467, 6334.
    assert_eq!(guest.call("rand", &[]), 41);
    assert_eq!(guest.call("rand", &[]), 18467);
    assert_eq!(guest.call("rand", &[]), 6334);
    // `srand` restarts the sequence: seed 1 is the default state.
    guest.call("srand", &[1]);
    assert_eq!(guest.call("rand", &[]), 41);
}

#[test]
fn legacy_descriptor_seek_and_tell_positions() {
    let (mut guest, [_stdin, _out, _err]) = stdio_guest();
    let buf = TEXT + 0x4000;
    // Open a file in binary, write eight bytes, and measure with the 64-bit
    // forms: the position after the write is 8.
    guest.memory.write_bytes(NAME, b"fd64.bin\0").unwrap();
    let fd = guest.call("_open", &[NAME, 2 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd), "{fd:x}");
    guest.memory.write_bytes(buf, b"abcdefgh").unwrap();
    assert_eq!(guest.call("_write", &[fd, buf, 8]) & 0xFFFF_FFFF, 8);
    assert_eq!(guest.call("_telli64", &[fd]), 8);
    // A negative offset from the end reaches position 6, and a positive one
    // from the start reaches past the end, as seeking permits.
    assert_eq!(guest.call("_lseeki64", &[fd, (-2i64) as u64, 2]), 6);
    assert_eq!(guest.call("_telli64", &[fd]), 6);
    assert_eq!(guest.call("_lseeki64", &[fd, 20, 0]), 20);
    // A position before the start and an unknown origin are -1 with EINVAL.
    assert_eq!(guest.call("_lseeki64", &[fd, (-40i64) as u64, 0]), u64::MAX);
    assert_eq!(guest.errno(), EINVAL);
    assert_eq!(guest.call("_lseeki64", &[fd, 0, 9]), u64::MAX);
    // The standard descriptors cannot be sought.
    assert_eq!(guest.call("_lseeki64", &[0, 0, 1]), u64::MAX);
    assert_eq!(guest.errno(), EBADF);
    // `_setmode` answers the previous translation: the file opened binary.
    assert_eq!(guest.call("_setmode", &[fd, 0x4000]), 0x8000);
    assert_eq!(guest.call("_setmode", &[fd, 0x8000]), 0x4000);
    // A bad descriptor and a bad mode are -1 with their errnos.
    assert_eq!(
        guest.call("_setmode", &[77, 0x4000]) & 0xFFFF_FFFF,
        MINUS_ONE
    );
    assert_eq!(guest.errno(), EBADF);
    assert_eq!(
        guest.call("_setmode", &[fd, 0x2000]) & 0xFFFF_FFFF,
        MINUS_ONE
    );
    assert_eq!(guest.errno(), EINVAL);
}

#[test]
fn legacy_descriptor_duplication_shares_the_position() {
    let (mut guest, [_stdin, _out, _err]) = stdio_guest();
    let buf = TEXT + 0x4000;
    guest.memory.write_bytes(NAME, b"dup.bin\0").unwrap();
    let fd = guest.call("_open", &[NAME, 2 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd), "{fd:x}");
    // `_dup` answers the lowest free descriptor, and a seek through the
    // original moves the position the duplication reads at.
    let copy = guest.call("_dup", &[fd]) & 0xFFFF_FFFF;
    assert_eq!(copy, fd + 1);
    guest.memory.write_bytes(buf, b"abcdefgh").unwrap();
    assert_eq!(guest.call("_write", &[fd, buf, 8]) & 0xFFFF_FFFF, 8);
    assert_eq!(guest.call("_lseeki64", &[fd, 4, 0]), 4);
    let mut bytes = [0u8; 4];
    assert_eq!(guest.call("_read", &[copy, buf, 4]) & 0xFFFF_FFFF, 4);
    guest.memory.read_bytes(buf, &mut bytes).unwrap();
    assert_eq!(&bytes, b"efgh", "the position is shared");
    // Closing the original keeps the file open through the duplication.
    assert_eq!(guest.call("_close", &[fd]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_lseeki64", &[copy, 0, 0]), 0);
    // `_dup2` rewires the target, closing whatever it was, and a target that
    // already is the descriptor is itself.
    assert_eq!(guest.call("_dup2", &[copy, copy]) & 0xFFFF_FFFF, copy);
    assert_eq!(guest.call("_dup2", &[copy, 9]) & 0xFFFF_FFFF, 9);
    assert_eq!(guest.call("_read", &[9, buf, 2]) & 0xFFFF_FFFF, 2);
    // A duplication of nothing and a bad target are -1 with EBADF.
    assert_eq!(guest.call("_dup", &[77]) & 0xFFFF_FFFF, MINUS_ONE);
    assert_eq!(guest.errno(), EBADF);
    assert_eq!(guest.call("_dup2", &[77, 10]) & 0xFFFF_FFFF, MINUS_ONE);
}

/// `_dup2` over a standard descriptor rewires it for real: the CRT table is
/// authoritative, the console fast path only answers while the table does
/// not carry the descriptor. Writes through a rewired stdout land in the
/// file, seeks work as the file's do, and closing the duplication leaves
/// the slot dead - the console does not come back, exactly as the CRT's
/// closed table entry does not resurrect the standard handle.
#[test]
fn dup2_over_a_standard_descriptor_rewires_the_table() {
    let (mut guest, [_stdin, _out, _err]) = stdio_guest();
    let buf = TEXT + 0x4000;
    guest.memory.write_bytes(NAME, b"redir.bin\0").unwrap();
    let fd = guest.call("_open", &[NAME, 2 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd), "{fd:x}");
    // stdout becomes the file: a write through descriptor 1 lands in it.
    assert_eq!(guest.call("_dup2", &[fd, 1]) & 0xFFFF_FFFF, 1);
    guest.memory.write_bytes(buf, b"redirected").unwrap();
    assert_eq!(guest.call("_write", &[1, buf, 10]) & 0xFFFF_FFFF, 10);
    // The position is the file's: a seek back and a read through the
    // original descriptor prove the bytes took the file path.
    assert_eq!(guest.call("_lseeki64", &[1, 0, 0]), 0);
    let mut bytes = [0u8; 10];
    assert_eq!(guest.call("_read", &[fd, buf, 10]) & 0xFFFF_FFFF, 10);
    guest.memory.read_bytes(buf, &mut bytes).unwrap();
    assert_eq!(&bytes, b"redirected");
    // stdin rewires the same way: the file feeds descriptor 0.
    assert_eq!(guest.call("_dup2", &[fd, 0]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_lseeki64", &[fd, 0, 0]), 0);
    let mut bytes = [0u8; 4];
    assert_eq!(guest.call("_read", &[0, buf, 4]) & 0xFFFF_FFFF, 4);
    guest.memory.read_bytes(buf, &mut bytes).unwrap();
    assert_eq!(&bytes, b"redi");
    // Closing the rewired stdout succeeds and the slot stays dead: no write
    // reaches the console through it again.
    assert_eq!(guest.call("_close", &[1]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_write", &[1, buf, 1]) & 0xFFFF_FFFF, MINUS_ONE);
    assert_eq!(guest.errno(), EBADF);
    // stderr was never rewired and still writes to its stream.
    guest.memory.write_bytes(buf, b"e").unwrap();
    assert_eq!(guest.call("_write", &[2, buf, 1]) & 0xFFFF_FFFF, 1);
}

/// `fgets` on stdin honors a redirection exactly as `fread` does: the CRT's
/// stdin is backed by descriptor 0, so when `_dup2` rewires the descriptor
/// onto a file the stream reads what the file holds. The regression form is
/// busybox's `rev` answering nothing for piped input while a file argument
/// read fine.
#[test]
fn fgets_reads_stdin_through_the_rewired_descriptor() {
    let (mut guest, [stdin, _out, _err]) = stdio_guest();
    let buf = TEXT + 0x4000;
    guest.memory.write_bytes(NAME, b"stdinredir.bin ").unwrap();
    let fd = guest.call("_open", &[NAME, 2 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd), "{fd:x}");
    guest.memory.write_bytes(buf, b"first\nsecond\n").unwrap();
    assert_eq!(guest.call("_write", &[fd, buf, 13]) & 0xFFFF_FFFF, 13);
    assert_eq!(guest.call("_dup2", &[fd, 0]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_lseeki64", &[0, 0, 0]), 0);
    // The lines arrive in order, terminator included, exactly as fread
    // would hand them.
    assert_eq!(guest.call("fgets", &[buf, 16, stdin]), buf);
    let mut line = [0u8; 7];
    guest.memory.read_bytes(buf, &mut line).unwrap();
    assert_eq!(&line[..6], b"first\n");
    assert_eq!(guest.call("fgets", &[buf, 16, stdin]), buf);
    let mut line = [0u8; 8];
    guest.memory.read_bytes(buf, &mut line).unwrap();
    assert_eq!(&line[..7], b"second\n");
    // The end of the file is the end of the stream: null, and feof set.
    assert_eq!(guest.call("fgets", &[buf, 16, stdin]), 0);
    assert_ne!(guest.call("feof", &[stdin]), 0);
}

/// The close-then-open redirection idiom, exactly as busybox `tsort` runs
/// it for its file argument: close descriptor 0, then open the file and
/// have the allocation land on the freed number. The reopened slot answers
/// the stream layer again - the CRT's lowio slot is simply live once a new
/// descriptor occupies it, and the closed mark of the standard stream does
/// not follow it. The regression form is `tsort FILE` answering nothing
/// while the same input on stdin sorted fine.
#[test]
fn a_file_opened_onto_a_closed_standard_descriptor_feeds_stdin() {
    let (mut guest, [stdin, _out, _err]) = stdio_guest();
    let buf = TEXT + 0x4000;
    guest.memory.write_bytes(NAME, b"tsortlike.bin\0").unwrap();
    // Seed the file before the dance, through an ordinary descriptor.
    let seed = guest.call("_open", &[NAME, 2 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&seed), "{seed:x}");
    guest.memory.write_bytes(buf, b"alpha\n").unwrap();
    assert_eq!(guest.call("_write", &[seed, buf, 6]) & 0xFFFF_FFFF, 6);
    assert_eq!(guest.call("_close", &[seed]) & 0xFFFF_FFFF, 0);
    // The idiom itself: stdin closes, then the open lands on the freed 0.
    assert_eq!(guest.call("_close", &[0]) & 0xFFFF_FFFF, 0);
    let fd = guest.call("_open", &[NAME, 0x8000, 0]) & 0xFFFF_FFFF;
    assert_eq!(fd, 0, "the allocation takes the freed standard number");
    // The stream layer reads it as stdin: the line arrives whole.
    assert_eq!(guest.call("fgets", &[buf, 16, stdin]), buf);
    let mut line = [0u8; 6];
    guest.memory.read_bytes(buf, &mut line).unwrap();
    assert_eq!(&line, b"alpha\n");
    // And closing it ends the slot dead again: the standard stream does
    // not come back underneath a closed reallocation.
    assert_eq!(guest.call("_close", &[0]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("fgets", &[buf, 16, stdin]), 0);
}

/// The exact sequence a shell runs for output redirection: save stdout,
/// rewire it onto the file, close the file's own descriptor, then write
/// through stdout. The close of the original hands the stream to the
/// duplication - the write still reaches the file.
#[test]
fn closing_the_original_descriptor_keeps_the_rewired_stdout() {
    let (mut guest, [_stdin, _out, _err]) = stdio_guest();
    let buf = TEXT + 0x4000;
    guest.memory.write_bytes(NAME, b"redir2.bin\0").unwrap();
    let fd = guest.call("_open", &[NAME, 2 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd), "{fd:x}");
    assert_eq!(guest.call("_dup2", &[fd, 1]) & 0xFFFF_FFFF, 1);
    assert_eq!(guest.call("_close", &[fd]) & 0xFFFF_FFFF, 0);
    guest.memory.write_bytes(buf, b"redirected").unwrap();
    assert_eq!(guest.call("_write", &[1, buf, 10]) & 0xFFFF_FFFF, 10);
    // and the bytes prove they took the file path, position shared.
    assert_eq!(guest.call("_lseeki64", &[1, 0, 0]), 0);
    let mut bytes = [0u8; 10];
    assert_eq!(guest.call("_read", &[1, buf, 10]) & 0xFFFF_FFFF, 10);
    guest.memory.read_bytes(buf, &mut bytes).unwrap();
    assert_eq!(&bytes, b"redirected");
}

/// `_dup` of a standard descriptor copies it as the CRT's table copies the
/// standard handles: the shell's save-redirect-restore frame. The copy
/// answers as the stream itself from whatever number it hangs on, closing
/// it removes only the copy, and duplicating it back restores the original
/// descriptor exactly as the shell restores it.
#[test]
fn dup_of_a_standard_descriptor_frames_a_redirection() {
    let (mut guest, [_stdin, _out, _err]) = stdio_guest();
    let buf = TEXT + 0x4000;
    guest.memory.write_bytes(NAME, b"frame.bin\0").unwrap();
    let fd = guest.call("_open", &[NAME, 2 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd), "{fd:x}");
    // save: stdout duplicates where it used to fail.
    let save = guest.call("_dup", &[1]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&save), "{save:x}");
    // redirect: stdout becomes the file.
    assert_eq!(guest.call("_dup2", &[fd, 1]) & 0xFFFF_FFFF, 1);
    guest.memory.write_bytes(buf, b"in-file").unwrap();
    assert_eq!(guest.call("_write", &[1, buf, 7]) & 0xFFFF_FFFF, 7);
    assert!(guest.state.standard_output().is_empty());
    // restore: the copy rewires back, and stdout is the console again.
    assert_eq!(guest.call("_dup2", &[save, 1]) & 0xFFFF_FFFF, 1);
    guest.memory.write_bytes(buf, b"on-console").unwrap();
    assert_eq!(guest.call("_write", &[1, buf, 10]) & 0xFFFF_FFFF, 10);
    assert_eq!(guest.state.standard_output(), b"on-console");
    // the file holds only what its redirection captured.
    assert_eq!(guest.call("_lseeki64", &[fd, 0, 0]), 0);
    let mut bytes = [0u8; 7];
    assert_eq!(guest.call("_read", &[fd, buf, 7]) & 0xFFFF_FFFF, 7);
    guest.memory.read_bytes(buf, &mut bytes).unwrap();
    assert_eq!(&bytes, b"in-file");
    // closing the copy removes it alone: stdout answers as before.
    assert_eq!(guest.call("_close", &[save]) & 0xFFFF_FFFF, 0);
    guest.memory.write_bytes(buf, b"!").unwrap();
    assert_eq!(guest.call("_write", &[1, buf, 1]) & 0xFFFF_FFFF, 1);
    // stdin duplicates as well, and the copy consumes the standard input.
    let input = guest.call("_dup", &[0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&input), "{input:x}");
    assert!(guest.call("_read", &[input, buf, 1]) & 0xFFFF_FFFF <= 1);
    // a duplication of nothing is still nothing.
    assert_eq!(guest.call("_dup", &[77]) & 0xFFFF_FFFF, MINUS_ONE);
    assert_eq!(guest.errno(), EBADF);
}

#[test]
fn legacy_strdup_and_ldexp_run() {
    let mut guest = Guest::new();
    let text = guest.call("malloc", &[32]);
    guest.memory.write_bytes(text, b"copy me\0").unwrap();
    let copy = guest.call("_strdup", &[text]);
    assert_ne!(copy, 0);
    assert_ne!(copy, text);
    let mut bytes = [0u8; 8];
    guest.memory.read_bytes(copy, &mut bytes).unwrap();
    assert_eq!(&bytes, b"copy me\0");
    // The copy is a heap allocation `free` releases.
    assert_eq!(guest.call("free", &[copy]), 0);
    // `ldexp` takes its exponent in RDX and the value in XMM0: the scaling is
    // exact, 1.5 * 2^4 = 24 and the minimum subnormal is 1.0 scaled by -1074.
    let mut scaled = |bits: u64, exponent: i32| {
        guest.xmm[0] = u128::from(bits);
        let (cpu, exit) = guest.run("ldexp", &[0xDEAD_BEEF, exponent as u64]);
        assert_eq!(exit, ExitReason::Halt);
        cpu.xmm[0] as u64
    };
    assert_eq!(scaled(0x3FF8_0000_0000_0000, 4), 0x4038_0000_0000_0000); // 1.5 -> 24
    assert_eq!(scaled(0x3FF0_0000_0000_0000, -1074), 1); // 1.0 -> min subnormal
    assert_eq!(scaled(0x3FF0_0000_0000_0000, -1075), 0); // underflows to zero
    assert_eq!(scaled(0x7FF0_0000_0000_0000, -5), 0x7FF0_0000_0000_0000); // inf stays
}

#[test]
fn legacy_create_and_temporary_names_run() {
    let mut guest = Guest::new();
    let buf = guest.call("malloc", &[64]);
    // `_creat` makes a writable file the descriptor table serves, truncating
    // an existing one.
    guest.memory.write_bytes(buf, b"cr.bin\0").unwrap();
    let fd = guest.call("_creat", &[buf, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd), "{fd:x}");
    assert_eq!(guest.call("_write", &[fd, buf, 4]) & 0xFFFF_FFFF, 4);
    assert_eq!(guest.call("_close", &[fd]) & 0xFFFF_FFFF, 0);
    // `_mktemp` rewrites the trailing X run into a free name: the letter
    // first, then the counter's digits, and a second call differs.
    guest.memory.write_bytes(buf, b"tmpXXXXXX\0").unwrap();
    assert_eq!(guest.call("_mktemp", &[buf]), buf);
    let mut first = [0u8; 10];
    guest.memory.read_bytes(buf, &mut first).unwrap();
    assert_eq!(&first[..4], b"tmpa", "{first:?}");
    // Once the name is taken a fresh template answers the next candidate.
    let fd = guest.call("_creat", &[buf, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd));
    assert_eq!(guest.call("_close", &[fd]) & 0xFFFF_FFFF, 0);
    guest.memory.write_bytes(buf, b"tmpXXXXXX\0").unwrap();
    assert_eq!(guest.call("_mktemp", &[buf]), buf);
    let mut second = [0u8; 10];
    guest.memory.read_bytes(buf, &mut second).unwrap();
    assert_ne!(&first[..9], &second[..9], "the taken name is skipped");
    // A template without the X run is null with EINVAL.
    guest.memory.write_bytes(buf, b"plain\0").unwrap();
    assert_eq!(guest.call("_mktemp", &[buf]), 0);
    assert_eq!(guest.errno(), EINVAL);
    assert_eq!(guest.call("_mktemp", &[0]), 0);
}

#[test]
fn legacy_fdopen_wraps_a_descriptor() {
    let mut guest = Guest::new();
    let buf = guest.call("malloc", &[64]);
    guest.memory.write_bytes(buf, b"fd.bin\0").unwrap();
    let fd = guest.call("_open", &[buf, 2 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd), "{fd:x}");
    // `_fdopen` moves the descriptor's state into a stream: writes through
    // the stream move the position the descriptor reads at, as one file.
    guest.memory.write_bytes(buf + 16, b"rb\0").unwrap();
    let file = guest.call("_fdopen", &[fd, buf + 16]);
    assert_ne!(file, 0);
    guest.memory.write_bytes(buf + 32, b"abcdefgh").unwrap();
    assert_eq!(guest.call("_write", &[fd, buf + 32, 8]) & 0xFFFF_FFFF, 8);
    assert_eq!(guest.call("_lseeki64", &[fd, 0, 0]), 0);
    assert_eq!(guest.call("fgets", &[buf + 40, 5, file]), buf + 40);
    let mut bytes = [0u8; 4];
    guest.memory.read_bytes(buf + 40, &mut bytes).unwrap();
    assert_eq!(&bytes, b"abcd");
    // `fclose` takes the descriptor with it: the fd is no longer open.
    assert_eq!(guest.call("fclose", &[file]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_close", &[fd]) & 0xFFFF_FFFF, MINUS_ONE);
    // A bad mode string and a standard-stream descriptor are null with EINVAL.
    guest.memory.write_bytes(buf + 16, b"zz\0").unwrap();
    let fd = guest.call("_open", &[buf, 0, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd));
    assert_eq!(guest.call("_fdopen", &[fd, buf + 16]), 0);
    assert_eq!(guest.errno(), EINVAL);
    assert_eq!(guest.call("_close", &[fd]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_fdopen", &[0, buf + 16]), 0);
}

#[test]
fn legacy_fstat64_fills_the_legacy_structure() {
    let mut guest = Guest::new();
    let buf = guest.call("malloc", &[64]);
    let stat = guest.call("malloc", &[64]);
    guest.memory.write_bytes(buf, b"st.bin\0").unwrap();
    let fd = guest.call("_open", &[buf, 2 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd), "{fd:x}");
    guest.memory.write_bytes(buf + 16, b"12345678").unwrap();
    assert_eq!(guest.call("_write", &[fd, buf + 16, 8]) & 0xFFFF_FFFF, 8);
    // The structure answers the mode of a regular file and the length of the
    // content, at the offsets the cross-compiler fixes.
    assert_eq!(guest.call("_fstat64", &[fd, stat]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.memory.read_u16(stat + 6).unwrap() & 0xF000, 0x8000);
    assert_eq!(guest.memory.read_u64(stat + 24).unwrap(), 8);
    assert_eq!(
        guest.memory.read_u64(stat + 32).unwrap(),
        0,
        "no time model"
    );
    // A descriptor that is not open is -1 with EBADF; a null buffer EINVAL.
    assert_eq!(guest.call("_fstat64", &[77, stat]) & 0xFFFF_FFFF, MINUS_ONE);
    assert_eq!(guest.errno(), EBADF);
    assert_eq!(guest.call("_fstat64", &[fd, 0]) & 0xFFFF_FFFF, MINUS_ONE);
    assert_eq!(guest.errno(), EINVAL);
}

/// `_fmode` controls the default translation of `_open`, exactly as the
/// CRT documents: an open whose flags say neither `_O_BINARY` nor `_O_TEXT`
/// translates newlines when the variable is text and not when it is binary
/// (#1312). busybox-w32 links the binary default into the CRT cell at
/// startup, and the exact-size copies of its `tar` depend on the byte
/// counts matching. The control case pins the initial text default, so the
/// pair proves the variable itself acts.
#[test]
fn fmode_controls_the_default_translation_of_open() {
    let mut guest = Guest::new();
    let buf = guest.call("malloc", &[0x100]);
    let write_two = |guest: &mut Guest, name: &[u8]| {
        guest.memory.write_bytes(buf, name).unwrap();
        guest.memory.write_u8(buf + name.len() as u64, 0).unwrap();
        let fd = guest.call("_open", &[buf, 1 | 0x100 | 0x200, 0]) & 0xFFFF_FFFF;
        assert!((3..0x8000).contains(&fd), "{fd:x}");
        guest.memory.write_bytes(buf + 32, b"x\n").unwrap();
        assert_eq!(guest.call("_write", &[fd, buf + 32, 2]) & 0xFFFF_FFFF, 2);
        assert_eq!(guest.call("_close", &[fd]) & 0xFFFF_FFFF, 0);
    };
    let raw_len = |guest: &mut Guest, name: &[u8]| -> u64 {
        // Reading the file back through an explicitly binary descriptor
        // counts the bytes the drive really carries.
        guest.memory.write_bytes(buf, name).unwrap();
        guest.memory.write_u8(buf + name.len() as u64, 0).unwrap();
        let fd = guest.call("_open", &[buf, 0x8000, 0]) & 0xFFFF_FFFF;
        assert!((3..0x8000).contains(&fd), "{fd:x}");
        let mut total = 0;
        loop {
            let n = guest.call("_read", &[fd, buf + 32, 16]) & 0xFFFF_FFFF;
            if n == 0 || n == MINUS_ONE {
                break;
            }
            total += n;
        }
        total
    };
    // The documented initial value is text: the newline pair grows a CR.
    write_two(&mut guest, b"tm1.bin");
    assert_eq!(
        raw_len(&mut guest, b"tm1.bin"),
        3,
        "text default translates"
    );
    // Binary selected: the same open writes the bytes exactly.
    let mode_ptr = guest.call("__p__fmode", &[]);
    assert_ne!(mode_ptr, 0);
    guest.memory.write_u32(mode_ptr, 0x8000).unwrap();
    write_two(&mut guest, b"tm2.bin");
    assert_eq!(
        raw_len(&mut guest, b"tm2.bin"),
        2,
        "binary default is exact"
    );
    // An explicit `_O_BINARY` flag overrides even a text variable, and an
    // explicit `_O_TEXT` overrides a binary one.
    guest.memory.write_u32(mode_ptr, 0x4000).unwrap();
    guest.memory.write_bytes(buf, b"tm3.bin\0").unwrap();
    let fd = guest.call("_open", &[buf, 1 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    guest.memory.write_bytes(buf + 32, b"x\n").unwrap();
    assert_eq!(guest.call("_write", &[fd, buf + 32, 2]) & 0xFFFF_FFFF, 2);
    assert_eq!(guest.call("_close", &[fd]) & 0xFFFF_FFFF, 0);
    assert_eq!(raw_len(&mut guest, b"tm3.bin"), 2, "the flag wins");
}
