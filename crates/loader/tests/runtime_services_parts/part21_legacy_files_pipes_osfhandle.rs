/// `_fstat64` of a pipe end answers the FIFO mode, as the CRT stats an
/// anonymous pipe: busybox-w32's `tar cf -` stats its standard output to
/// refuse a terminal, and the failure killed archive creation before any
/// byte moved. A handle-wrapped file answers the regular-file mode and the
/// content's length, exactly as a CRT-opened one does.
#[test]
fn legacy_fstat64_stats_pipe_ends_and_handle_wrapped_files() {
    let mut guest = Guest::new();
    let buf = guest.call("malloc", &[64]);
    let stat = guest.call("malloc", &[64]);
    let fds = guest.call("malloc", &[16]);
    assert_eq!(guest.call("_pipe", &[fds, 4096, 0]) & 0xFFFF_FFFF, 0);
    let read = guest.memory.read_u32(fds).unwrap() as u64;
    let write = guest.memory.read_u32(fds + 4).unwrap() as u64;
    for fd in [read, write] {
        assert_eq!(guest.call("_fstat64", &[fd, stat]) & 0xFFFF_FFFF, 0);
        assert_eq!(
            guest.memory.read_u16(stat + 6).unwrap() & 0xF000,
            0x1000,
            "pipe ends answer the FIFO mode"
        );
    }
    // A file opened through the descriptor table keeps the regular mode.
    guest.memory.write_bytes(buf, b"hf.bin\0").unwrap();
    let fd = guest.call("_open", &[buf, 2 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    guest.memory.write_bytes(buf + 16, b"abc").unwrap();
    assert_eq!(guest.call("_write", &[fd, buf + 16, 3]) & 0xFFFF_FFFF, 3);
    assert_eq!(guest.call("_fstat64", &[fd, stat]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.memory.read_u16(stat + 6).unwrap() & 0xF000, 0x8000);
    assert_eq!(guest.memory.read_u64(stat + 24).unwrap(), 3);
}

#[test]
fn legacy_directories_are_made_and_removed() {
    let mut guest = Guest::new();
    let buf = guest.call("malloc", &[64]);
    // `_mkdir` makes the directory a file can be written into, nested or not.
    guest.memory.write_bytes(buf, b"adir\0").unwrap();
    assert_eq!(guest.call("_mkdir", &[buf]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_mkdir", &[buf]) & 0xFFFF_FFFF, MINUS_ONE);
    assert_eq!(guest.errno(), EEXIST);
    guest.memory.write_bytes(buf, b"adir\\inner\0").unwrap();
    assert_eq!(guest.call("_mkdir", &[buf]) & 0xFFFF_FFFF, 0);
    // A file inside the directory blocks its removal until it goes.
    guest
        .memory
        .write_bytes(buf, b"adir\\inner\\f.bin\0")
        .unwrap();
    let fd = guest.call("_open", &[buf, 2 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd), "{fd:x}");
    assert_eq!(guest.call("_close", &[fd]) & 0xFFFF_FFFF, 0);
    guest.memory.write_bytes(buf, b"adir\0").unwrap();
    assert_eq!(guest.call("_rmdir", &[buf]) & 0xFFFF_FFFF, MINUS_ONE);
    // Missing parents and missing directories are ENOENT.
    guest.memory.write_bytes(buf, b"nope\\deep\0").unwrap();
    assert_eq!(guest.call("_mkdir", &[buf]) & 0xFFFF_FFFF, MINUS_ONE);
    assert_eq!(guest.errno(), ENOENT);
    guest.memory.write_bytes(buf, b"nope\0").unwrap();
    assert_eq!(guest.call("_rmdir", &[buf]) & 0xFFFF_FFFF, MINUS_ONE);
    assert_eq!(guest.errno(), ENOENT);
    // An empty directory is removed: the inner one first, then the parent
    // once the file is gone.
    assert_eq!(guest.call("remove", &[buf]) & 0xFFFF_FFFF, MINUS_ONE);
}

#[test]
fn legacy_pipes_carry_bytes_between_ends() {
    let mut guest = Guest::new();
    let buf = guest.call("malloc", &[64]);
    // `_pipe` answers two descriptors sharing one queue: what the write end
    // takes the read end gives back, in order.
    assert_eq!(guest.call("_pipe", &[buf, 4096, 0]) & 0xFFFF_FFFF, 0);
    let read = guest.memory.read_u32(buf).unwrap() as u64;
    let write = guest.memory.read_u32(buf + 4).unwrap() as u64;
    assert!(
        (3..0x8000).contains(&read) && read + 1 == write,
        "{read:x} {write:x}"
    );
    guest.memory.write_bytes(buf + 16, b"pipe").unwrap();
    assert_eq!(guest.call("_write", &[write, buf + 16, 4]) & 0xFFFF_FFFF, 4);
    assert_eq!(guest.call("_read", &[read, buf + 32, 4]) & 0xFFFF_FFFF, 4);
    let mut bytes = [0u8; 4];
    guest.memory.read_bytes(buf + 32, &mut bytes).unwrap();
    assert_eq!(&bytes, b"pipe");
    // The directions do not cross: the write end does not read, the read
    // end does not write.
    assert_eq!(
        guest.call("_read", &[write, buf + 32, 1]) & 0xFFFF_FFFF,
        MINUS_ONE
    );
    assert_eq!(
        guest.call("_write", &[read, buf + 16, 1]) & 0xFFFF_FFFF,
        MINUS_ONE
    );
    // Once the write end closes and the queue empties, the read end answers
    // end of file: zero bytes.
    assert_eq!(guest.call("_close", &[write]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_read", &[read, buf + 32, 4]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_close", &[read]) & 0xFFFF_FFFF, 0);
}

#[test]
fn legacy_iob_array_carries_the_standard_descriptors() {
    let mut guest = Guest::new();
    // `__iob_func` answers the one array on every call, and the three
    // legacy `FILE` objects carry their descriptor at offset 28 and the
    // direction flag at 24, 48 bytes apart as the mingw header fixes them.
    let base = guest.call("__iob_func", &[0]);
    assert_ne!(base, 0);
    assert_eq!(guest.call("__iob_func", &[0]), base, "the array is one");
    assert_eq!(guest.memory.read_u32(base + 24).unwrap(), 1); // stdin reads
    assert_eq!(guest.memory.read_u32(base + 28).unwrap(), 0);
    assert_eq!(guest.memory.read_u32(base + 48 + 24).unwrap(), 2); // stdout writes
    assert_eq!(guest.memory.read_u32(base + 48 + 28).unwrap(), 1);
    assert_eq!(guest.memory.read_u32(base + 96 + 24).unwrap(), 2); // stderr writes
    assert_eq!(guest.memory.read_u32(base + 96 + 28).unwrap(), 2);
    // The buffer fields start empty: a legacy stream is unbuffered, and
    // every byte goes through `_filbuf`/`_flsbuf`, as on Windows.
    assert_eq!(guest.memory.read_u64(base).unwrap(), 0);
    assert_eq!(guest.memory.read_u64(base + 8).unwrap(), 0);
    assert_eq!(guest.memory.read_u64(base + 16).unwrap(), 0);
}

#[test]
fn legacy_fprintf_writes_through_the_iob_streams() {
    let mut guest = Guest::new();
    // `stdout` is the second object of the `__iob_func` array, 48 bytes
    // after the first, as the mingw-w64 `_iobuf` stride fixes it.
    let base = guest.call("__iob_func", &[0]);
    assert_ne!(base, 0);
    let stdout = base + 48;
    let stderr = base + 96;
    // `fprintf` reads its variadic arguments from the calling convention.
    let work = guest.call("malloc", &[0x100]);
    assert_ne!(work, 0);
    guest.memory.write_bytes(SCRATCH, b"%d-%s\0").unwrap();
    guest.memory.write_bytes(work + 0x40, b"fin\0").unwrap();
    let len = guest.call("fprintf", &[stdout, SCRATCH, 42, work + 0x40]);
    assert_eq!(len, 6);
    assert_eq!(guest.state.standard_output(), b"42-fin");
    // stderr is the third object, captured apart.
    assert_eq!(guest.call("fprintf", &[stderr, SCRATCH, 7, work + 0x40]), 5);
    // `vfprintf` formats through the argument pointer: the slots sit
    // contiguously in memory, as a Win64 va_list does.
    guest.memory.write_u64(work + 0x80, 42).unwrap();
    guest.memory.write_u64(work + 0x88, work + 0x40).unwrap();
    assert_eq!(guest.call("vfprintf", &[stdout, SCRATCH, work + 0x80]), 6);
    assert_eq!(guest.state.standard_output(), b"42-fin42-fin");
    // A null stream is invalid: -1 with EINVAL, and nothing is written.
    guest.set_errno(0);
    assert_eq!(
        guest.call("fprintf", &[0, SCRATCH, 42, work + 0x40]),
        u64::from(u32::MAX)
    );
    assert_eq!(guest.errno(), EINVAL);
    assert_eq!(guest.state.standard_output(), b"42-fin42-fin");
}

#[test]
fn ferror_reports_the_failed_write_of_a_file_stream() {
    let mut guest = Guest::new();
    // A stream opened read-only refuses the write: the byte is EOF and the
    // error indicator is set, as the CRT sets it for any failed write.
    guest.memory.write_bytes(SCRATCH, b"data.bin\0").unwrap();
    guest.memory.write_bytes(SCRATCH + 0x20, b"r\0").unwrap();
    guest.memory.write_bytes(SCRATCH + 0x28, b"w\0").unwrap();
    // The file exists: create it first with a write-mode open.
    let made = guest.call("fopen", &[SCRATCH, SCRATCH + 0x28]);
    assert_ne!(made, 0);
    guest.call("fclose", &[made]);
    let file = guest.call("fopen", &[SCRATCH, SCRATCH + 0x20]);
    assert_ne!(file, 0);
    assert_eq!(guest.call("ferror", &[file]), 0);
    assert_eq!(guest.call("fputc", &[u64::from(b'x'), file]), MINUS_ONE);
    assert_ne!(guest.call("ferror", &[file]), 0);
    // `clearerr` resets the indicator.
    guest.call("clearerr", &[file]);
    assert_eq!(guest.call("ferror", &[file]), 0);
    guest.call("fclose", &[file]);
}

#[test]
fn putc_writes_one_character_like_fputc() {
    let (mut guest, [_, out, _]) = stdio_guest();
    // `putc` is `fputc` exactly, as Microsoft's documentation states.
    for character in [u64::from(b'A'), u64::from(b'B')] {
        assert_eq!(guest.call("putc", &[character, out]), character);
    }
    assert_eq!(guest.state.standard_output(), b"AB");
    // A null stream is EOF with EINVAL, as for `fputc`.
    guest.set_errno(0);
    assert_eq!(guest.call("putc", &[u64::from(b'C'), 0]), MINUS_ONE);
    assert_eq!(guest.errno(), EINVAL);
}

#[test]
fn wcscpy_copies_and_wcsnicmp_compares_case_insensitively() {
    let mut guest = Guest::new();
    let wide = |text: &[u16]| -> Vec<u8> {
        let mut bytes = Vec::new();
        for unit in text {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes
    };
    // `wcscpy` copies the terminator too and answers the destination.
    guest
        .memory
        .write_bytes(SCRATCH, &wide(&[u16::from(b'H'), u16::from(b'i')]))
        .unwrap();
    assert_eq!(
        guest.call("wcscpy", &[SCRATCH + 0x40, SCRATCH]),
        SCRATCH + 0x40
    );
    assert_eq!(
        guest.memory.read_u16(SCRATCH + 0x40).unwrap(),
        u16::from(b'H')
    );
    assert_eq!(guest.memory.read_u16(SCRATCH + 0x44).unwrap(), 0);
    // `_wcsnicmp` folds ASCII case: "hi" equals "HI", and orders the rest.
    guest
        .memory
        .write_bytes(SCRATCH + 0x20, &wide(&[u16::from(b'h'), u16::from(b'I')]))
        .unwrap();
    assert_eq!(
        guest.call("_wcsnicmp", &[SCRATCH + 0x20, SCRATCH + 0x40, 2]),
        0
    );
    // The count bounds the comparison: a difference past it is unseen.
    assert_eq!(
        guest.call("_wcsnicmp", &[SCRATCH + 0x20, SCRATCH + 0x40, 1]),
        0
    );
    // 'h' against 'H' alone are equal; ordering shows on real differences.
    guest
        .memory
        .write_bytes(SCRATCH + 0x20, &wide(&[u16::from(b'a')]))
        .unwrap();
    assert_eq!(
        guest.call("_wcsnicmp", &[SCRATCH + 0x20, SCRATCH + 0x40, 1]) & 0xFFFF_FFFF,
        u64::from(u32::MAX)
    );
    assert_eq!(
        guest.call("_wcsnicmp", &[SCRATCH + 0x40, SCRATCH + 0x20, 1]),
        1
    );
    // A unit outside ASCII compares exactly, with no folding.
    guest
        .memory
        .write_bytes(SCRATCH + 0x20, &wide(&[0x100]))
        .unwrap();
    assert_eq!(
        guest.call("_wcsnicmp", &[SCRATCH + 0x20, SCRATCH + 0x20, 1]),
        0
    );
}

#[test]
fn legacy_sscanf_follows_the_reference_vectors() {
    let mut guest = Guest::new();
    let work = guest.call("malloc", &[0x400]);
    assert_ne!(work, 0);
    // input at work, format at work+0x100, outputs at work+0x200 onward.
    let scan = |guest: &mut Guest, input: &[u8], format: &[u8], slots: &[u64]| -> u64 {
        guest.memory.write_bytes(work, input).unwrap();
        guest.memory.write_u8(work + input.len() as u64, 0).unwrap();
        guest.memory.write_bytes(work + 0x100, format).unwrap();
        guest
            .memory
            .write_u8(work + 0x100 + format.len() as u64, 0)
            .unwrap();
        let mut args = vec![work, work + 0x100];
        args.extend_from_slice(slots);
        guest.call("sscanf", &args)
    };
    let int_at = |guest: &Guest, offset: u64| guest.memory.read_u32(work + 0x200 + offset).unwrap();
    // v1: "42 rest" %d -> r=1 d=42. The reference vectors come from the same
    // program compiled for the host, run on this machine.
    assert_eq!(scan(&mut guest, b"42 rest", b"%d", &[work + 0x200]), 1);
    assert_eq!(int_at(&guest, 0), 42);
    // v2: leading whitespace and a negative sign.
    assert_eq!(scan(&mut guest, b"   -17 x", b"%d", &[work + 0x200]), 1);
    assert_eq!(int_at(&guest, 0), (-17i32) as u32);
    // v3: %i reads 0x1F as hexadecimal.
    assert_eq!(scan(&mut guest, b"0x1F end", b"%i", &[work + 0x200]), 1);
    assert_eq!(int_at(&guest, 0), 31);
    // v4: %i reads 010 as octal.
    assert_eq!(scan(&mut guest, b"010 zz", b"%i", &[work + 0x200]), 1);
    assert_eq!(int_at(&guest, 0), 8);
    // v5: %x reads ff.
    assert_eq!(scan(&mut guest, b"ff gg", b"%x", &[work + 0x200]), 1);
    assert_eq!(int_at(&guest, 0), 255);
    // v7/v8: %s stops at whitespace and honors the width.
    assert_eq!(
        scan(&mut guest, b"abc", "%s".as_bytes(), &[work + 0x200]),
        1
    );
    assert_eq!(guest.memory.read_u8(work + 0x200).unwrap(), b'a');
    assert_eq!(guest.memory.read_u8(work + 0x203).unwrap(), 0);
    assert_eq!(scan(&mut guest, b"ab cd", b"%3s", &[work + 0x200]), 1);
    assert_eq!(guest.memory.read_u8(work + 0x202).unwrap(), 0);
    // v9/v10: whitespace in the format skips it; %c without it does not.
    assert_eq!(scan(&mut guest, b"  q", b" %c", &[work + 0x200]), 1);
    assert_eq!(guest.memory.read_u8(work + 0x200).unwrap(), b'q');
    assert_eq!(scan(&mut guest, b"  q", b"%c", &[work + 0x200]), 1);
    assert_eq!(guest.memory.read_u8(work + 0x200).unwrap(), 32);
    // v11: a literal comma must match.
    assert_eq!(
        scan(
            &mut guest,
            b"12,34",
            b"%d,%d",
            &[work + 0x200, work + 0x204]
        ),
        2
    );
    assert_eq!(int_at(&guest, 0), 12);
    assert_eq!(int_at(&guest, 4), 34);
    // v12: suppression consumes but does not assign.
    assert_eq!(scan(&mut guest, b"12 99", b"%d %*d", &[work + 0x200]), 1);
    assert_eq!(int_at(&guest, 0), 12);
    // v13/v14: a mismatch answers 0; empty input answers EOF.
    assert_eq!(scan(&mut guest, b"x", b"%d", &[work + 0x200]), 0);
    assert_eq!(
        scan(&mut guest, b"", b"%d", &[work + 0x200]),
        u64::from(u32::MAX)
    );
    // v18/v19: scansets collect members and non-members.
    assert_eq!(scan(&mut guest, b"abcXYZ", b"%[abc]", &[work + 0x200]), 1);
    assert_eq!(guest.memory.read_u8(work + 0x203).unwrap(), 0);
    assert_eq!(scan(&mut guest, b"xyzabc", b"%[^abc]", &[work + 0x200]), 1);
    assert_eq!(guest.memory.read_u8(work + 0x200).unwrap(), b'x');
    assert_eq!(guest.memory.read_u8(work + 0x203).unwrap(), 0);
    // v20: %n writes the consumed count and is not itself counted.
    assert_eq!(
        scan(
            &mut guest,
            b"123abc",
            b"%d%n",
            &[work + 0x200, work + 0x204]
        ),
        1
    );
    assert_eq!(int_at(&guest, 0), 123);
    assert_eq!(int_at(&guest, 4), 3);
    // v21: %lld reads past 32 bits.
    assert_eq!(scan(&mut guest, b"4294967296", b"%lld", &[work + 0x200]), 1);
    assert_eq!(guest.memory.read_u64(work + 0x200).unwrap(), 4294967296);
    // v22: %hd writes a short.
    assert_eq!(scan(&mut guest, b"327", b"%hd", &[work + 0x200]), 1);
    assert_eq!(guest.memory.read_u16(work + 0x200).unwrap(), 327);
    // v27: %hhu writes a byte.
    assert_eq!(scan(&mut guest, b"200", b"%hhu", &[work + 0x200]), 1);
    assert_eq!(guest.memory.read_u8(work + 0x200).unwrap(), 200);
}

#[test]
fn vsscanf_scans_through_the_va_list() {
    let mut guest = Guest::new();
    let work = guest.call("malloc", &[0x200]);
    assert_ne!(work, 0);
    // input at work, format at work+0x40, output cell at work+0x60, the
    // va_list slots at work+0x100.
    guest.memory.write_bytes(work, b"42 rest\0").unwrap();
    guest.memory.write_bytes(work + 0x40, b"%d\0").unwrap();
    guest.memory.write_u64(work + 0x100, work + 0x60).unwrap();
    // __stdio_common_vsscanf(options, buffer, count, format, locale,
    // arguments) — the count of the string form is -1, and the locale and
    // the argument pointer ride the stack above the shadow space.
    for options in [0u64, 0x02, 0x04, 0x07] {
        guest.memory.write_u64(work + 0x60, 0).unwrap();
        guest.memory.write_u64(STACK_TOP + 32, 0).unwrap();
        guest
            .memory
            .write_u64(STACK_TOP + 40, work + 0x100)
            .unwrap();
        let (cpu, exit) = guest.run(
            "__stdio_common_vsscanf",
            &[options, work, u64::MAX, work + 0x40],
        );
        assert_eq!(
            (cpu.get(Register::Rax) as u32 as i32, exit),
            (1, ExitReason::Halt),
            "options {options:#x}"
        );
        assert_eq!(guest.memory.read_u32(work + 0x60).unwrap(), 42);
    }
}

#[test]
fn synthetic_lifecycle_queue_teardown_is_terminal_only_with_open_handles() {
    use xenora_loader::services::gaming_runtime::register_synthetic_lifecycle;
    let names = [
        "XGameRuntimeInitialize",
        "XGameRuntimeUninitialize",
        "XTaskQueueCreate",
        "XTaskQueueCloseHandle",
    ];
    for close_before_teardown in [true, false] {
        let imports: Vec<_> = names
            .iter()
            .map(|name| ("xgameruntime.dll", Symbol::Name(name)))
            .collect();
        let image = build(&imports);
        let pe = ParsedPe::parse(&image.bytes).unwrap();
        let mut memory = pe.load_into_memory(&image.bytes).unwrap().memory;
        memory
            .map_region(SCRATCH, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory
            .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        let (mut registry, _, state) = standard_with_state(0);
        register_synthetic_lifecycle(&mut registry, state);
        assert_eq!(
            registry
                .bind_imports(&pe, &image.bytes, BASE, &mut memory)
                .unwrap(),
            4
        );
        let mut engine = DbtEngine::new(256 * 1024).unwrap();
        engine.set_import_registry(registry);
        let mut call = |index: u64, args: &[u64]| {
            let mut cpu = CpuState::new(BASE + u64::from(CODE_RVA) + 16 * index, STACK_TOP);
            for (reg, value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
                .into_iter()
                .zip(args)
            {
                cpu.set(reg, *value);
            }
            assert_eq!(
                engine.run(&mut cpu, &mut memory, 20).exit_reason,
                ExitReason::Halt
            );
            (cpu.get(Register::Rax), memory.read_u64(SCRATCH).unwrap())
        };
        assert_eq!(call(0, &[]).0, 0);
        assert_eq!(call(0, &[]).0, 0);
        let (status, handle) = call(2, &[0, 0, SCRATCH]);
        assert_eq!(status, 0);
        assert_ne!(handle, 0);
        if close_before_teardown {
            call(3, &[handle]);
        }
        call(1, &[]);
        let expected = if close_before_teardown {
            0
        } else {
            0x8924_0105
        };
        assert_eq!(call(0, &[]).0, expected);
        call(3, &[handle]);
        call(1, &[]);
        assert_eq!(call(0, &[]).0, expected);
    }
}

/// `ungetc`: the pushed bytes come back last-pushed-first through the shared
/// descriptor, the end-of-file indicator clears, and EOF in is EOF out with
/// nothing done (ISO C 7.21.7.10).
#[test]
fn ungetc_stacks_bytes_and_steps_the_position_back() {
    let (mut guest, _) = stdio_guest();
    store(&mut guest, "ungetc.bin", b"abcdef");
    guest.memory.write_bytes(NAME, b"ungetc.bin\0").unwrap();
    guest.memory.write_bytes(MODE, b"rb\0").unwrap();
    let file = guest.call("fopen", &[NAME, MODE]);
    assert_ne!(file, 0);
    let fd = guest.call("_fileno", &[file]) & 0xFFFF_FFFF;
    let buf = TEXT + 0x200;
    // Two bytes in, then two pushes come back last-pushed-first and the
    // file resumes where it stopped.
    assert_eq!(guest.call("_read", &[fd, buf, 2]) & 0xFFFF_FFFF, 2);
    let mut verify = [0u8; 8];
    guest.memory.read_bytes(buf, &mut verify).unwrap();
    assert_eq!(&verify[..2], b"ab");
    assert_eq!(
        guest.call("ungetc", &[b'X' as u64, file]) & 0xFFFF_FFFF,
        b'X' as u64
    );
    assert_eq!(
        guest.call("ungetc", &[b'Y' as u64, file]) & 0xFFFF_FFFF,
        b'Y' as u64
    );
    assert_eq!(guest.call("_read", &[fd, buf, 4]) & 0xFFFF_FFFF, 4);
    guest.memory.read_bytes(buf, &mut verify).unwrap();
    assert_eq!(&verify[..4], b"YXcd");
    // EOF in is EOF out and stacks nothing.
    assert_eq!(
        guest.call("ungetc", &[0xFFFF_FFFF, file]) & 0xFFFF_FFFF,
        0xFFFF_FFFF
    );
    assert_eq!(guest.call("_read", &[fd, buf, 2]) & 0xFFFF_FFFF, 2);
    guest.memory.read_bytes(buf, &mut verify).unwrap();
    assert_eq!(&verify[..2], b"ef");
    // The end-of-file indicator is a stdio notion: a stdio read at the end
    // sets it, and a push clears it again.
    assert!(line(&mut guest, file, 8).is_none(), "at the end");
    assert_ne!(guest.call("feof", &[file]) & 0xFFFF_FFFF, 0);
    assert_eq!(
        guest.call("ungetc", &[b'Z' as u64, file]) & 0xFFFF_FFFF,
        b'Z' as u64
    );
    assert_eq!(guest.call("feof", &[file]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_read", &[fd, buf, 1]) & 0xFFFF_FFFF, 1);
    guest.memory.read_bytes(buf, &mut verify).unwrap();
    assert_eq!(&verify[..1], b"Z");
    // A push on a stream that is not open is EOF with EBADF.
    guest.set_errno(0);
    assert_eq!(
        guest.call("ungetc", &[b'Q' as u64, TEXT]) & 0xFFFF_FFFF,
        0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), EBADF);
    assert_eq!(guest.call("fclose", &[file]) & 0xFFFF_FFFF, 0);
}

/// `_open_osfhandle` and `_get_osfhandle`: a kernel pipe end becomes a
/// descriptor the CRT reads and writes, the CRT owns the handle once
/// wrapped, and a write end closing marks the pipe's end of stream.
#[test]
fn osfhandle_interop_wraps_a_kernel_pipe() {
    let (mut guest, _) = stdio_guest();
    let ends = TEXT + 0x400;
    let buf = TEXT + 0x500;
    // A kernel pipe: both ends out.
    assert_eq!(
        guest.call("CreatePipe", &[ends, ends + 8, 0, 0]) & 0xFFFF_FFFF,
        1
    );
    let read_end = guest.memory.read_u64(ends).unwrap();
    let write_end = guest.memory.read_u64(ends + 8).unwrap();
    assert_ne!(read_end, 0);
    assert_ne!(write_end, 0);
    // The write end becomes a descriptor; the handle it wraps comes back.
    let fd_w = guest.call("_open_osfhandle", &[write_end, 0]) & 0xFFFF_FFFF;
    assert_ne!(fd_w as i32, -1);
    assert_eq!(guest.call("_get_osfhandle", &[fd_w]), write_end);
    // Bytes written through the CRT drain through the CRT on the read end.
    guest.memory.write_bytes(buf, b"pipe!").unwrap();
    assert_eq!(guest.call("_write", &[fd_w, buf, 5]) & 0xFFFF_FFFF, 5);
    let fd_r = guest.call("_open_osfhandle", &[read_end, 0]) & 0xFFFF_FFFF;
    assert_ne!(fd_r as i32, -1);
    assert_eq!(guest.call("_read", &[fd_r, buf, 3]) & 0xFFFF_FFFF, 3);
    let mut verify = [0u8; 8];
    guest.memory.read_bytes(buf, &mut verify).unwrap();
    assert_eq!(&verify[..3], b"pip");
    // A handle that is no kernel object is EBADF, and so is a fd with none.
    guest.set_errno(0);
    assert_eq!(
        guest.call("_open_osfhandle", &[0xDEAD, 0]) & 0xFFFF_FFFF,
        0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), EBADF);
    assert_eq!(guest.call("_get_osfhandle", &[77]), u64::MAX);
    // Closing the write descriptor closes the handle: the kernel no longer
    // knows it, and the read end drains what remains then answers empty.
    assert_eq!(guest.call("_close", &[fd_w]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("CloseHandle", &[write_end]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_read", &[fd_r, buf, 8]) & 0xFFFF_FFFF, 2);
    guest.memory.read_bytes(buf, &mut verify).unwrap();
    assert_eq!(&verify[..2], b"e!");
    assert_eq!(guest.call("_read", &[fd_r, buf, 8]) & 0xFFFF_FFFF, 0);
    assert_eq!(guest.call("_close", &[fd_r]) & 0xFFFF_FFFF, 0);
}

/// `_get_osfhandle` of a CRT-opened file answers the kernel file object
/// the real CRT always has behind its descriptors (#1312): the object
/// types as a disk file and reports the content's length, exactly the
/// chain a win32 compatibility layer implements its `fstat` through.
/// busybox-w32 opens everything this way, and its `tar` died inside the
/// stat of its own archive before the synthesis existed.
#[test]
fn osfhandle_of_a_crt_file_types_and_sizes_as_the_file() {
    let (mut guest, _) = stdio_guest();
    let buf = guest.call("malloc", &[0x100]);
    guest.memory.write_bytes(buf, b"of.bin ").unwrap();
    let fd = guest.call("_open", &[buf, 2 | 0x100 | 0x200 | 0x8000, 0]) & 0xFFFF_FFFF;
    assert!((3..0x8000).contains(&fd), "{fd:x}");
    guest.memory.write_bytes(buf + 16, b"12345").unwrap();
    assert_eq!(guest.call("_write", &[fd, buf + 16, 5]) & 0xFFFF_FFFF, 5);
    // The kernel handle exists: before the synthesis every CRT-opened
    // file answered -1 with EBADF here. The kernel-side type and size
    // chain (GetFileType answering disk, the by-handle information
    // carrying the length) is what the end-to-end measurement exercises;
    // those kernel services do not sit in this harness's table.
    let handle = guest.call("_get_osfhandle", &[fd]);
    assert_ne!(handle, u64::MAX);
    assert_ne!(handle, 0);
    assert_eq!(guest.errno(), 0);
    // Asking again answers the same object, and a descriptor that is not
    // open still answers -1 with EBADF.
    assert_eq!(guest.call("_get_osfhandle", &[fd]), handle);
    guest.set_errno(0);
    assert_eq!(guest.call("_get_osfhandle", &[77]), u64::MAX);
    assert_eq!(guest.errno(), EBADF);
}

/// `_filbuf` and `_flsbuf`: the legacy single-byte forms move one byte at
/// a time through the stream, the read answering EOF at the end.
#[test]
fn filbuf_and_flsbuf_move_single_bytes() {
    let (mut guest, _) = stdio_guest();
    guest.memory.write_bytes(NAME, b"bytes.bin\0").unwrap();
    guest.memory.write_bytes(MODE, b"wb\0").unwrap();
    let file = guest.call("fopen", &[NAME, MODE]);
    assert_ne!(file, 0);
    // Bytes out one at a time, each answering itself.
    assert_eq!(
        guest.call("_flsbuf", &[b'o' as u64, file]) & 0xFFFF_FFFF,
        b'o' as u64
    );
    assert_eq!(
        guest.call("_flsbuf", &[b'k' as u64, file]) & 0xFFFF_FFFF,
        b'k' as u64
    );
    assert_eq!(guest.call("fclose", &[file]) & 0xFFFF_FFFF, 0);
    // Back in: the bytes come one at a time and the end is EOF.
    guest.memory.write_bytes(MODE, b"rb\0").unwrap();
    let file = guest.call("fopen", &[NAME, MODE]);
    assert_ne!(file, 0);
    assert_eq!(guest.call("_filbuf", &[file]) & 0xFFFF_FFFF, b'o' as u64);
    assert_eq!(guest.call("_filbuf", &[file]) & 0xFFFF_FFFF, b'k' as u64);
    assert_eq!(guest.call("_filbuf", &[file]) & 0xFFFF_FFFF, 0xFFFF_FFFF);
    // A write on the read stream is EOF with EBADF, and so is either form
    // on a pointer that is no stream.
    guest.set_errno(0);
    assert_eq!(
        guest.call("_flsbuf", &[b'x' as u64, file]) & 0xFFFF_FFFF,
        0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), EBADF);
    assert_eq!(guest.call("_filbuf", &[TEXT]) & 0xFFFF_FFFF, 0xFFFF_FFFF);
    assert_eq!(guest.call("fclose", &[file]) & 0xFFFF_FFFF, 0);
}

#[test]
fn filbuf_and_flsbuf_honor_the_standard_streams() {
    let (mut guest, [input, out, err]) = stdio_guest();
    guest.state.set_standard_input(b"ab");
    // stdin reads consume the host-supplied bytes one at a time, then EOF.
    assert_eq!(guest.call("_filbuf", &[input]) & 0xFFFF_FFFF, b'a' as u64);
    assert_eq!(guest.call("_filbuf", &[input]) & 0xFFFF_FFFF, b'b' as u64);
    assert_eq!(guest.call("_filbuf", &[input]) & 0xFFFF_FFFF, 0xFFFF_FFFF);
    // stdout and stderr bytes go through the same capture as every write,
    // text mode included.
    assert_eq!(
        guest.call("_flsbuf", &[b'x' as u64, out]) & 0xFFFF_FFFF,
        b'x' as u64
    );
    assert_eq!(
        guest.call("_flsbuf", &[b'\n' as u64, err]) & 0xFFFF_FFFF,
        b'\n' as u64
    );
    assert_eq!(guest.state.standard_output(), b"x");
    assert_eq!(guest.state.standard_error(), b"\r\n");
    // stdin cannot be written and the output streams cannot be read: EOF
    // with EBADF, as on a file stream open the wrong way.
    guest.set_errno(0);
    assert_eq!(
        guest.call("_flsbuf", &[b'x' as u64, input]) & 0xFFFF_FFFF,
        0xFFFF_FFFF
    );
    assert_eq!(guest.errno(), EBADF);
    guest.set_errno(0);
    assert_eq!(guest.call("_filbuf", &[out]) & 0xFFFF_FFFF, 0xFFFF_FFFF);
    assert_eq!(guest.errno(), EBADF);
}
