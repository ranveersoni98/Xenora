#[cfg(test)]
mod tests {
    use super::super::ObjectState;
    use super::{EBADF, EDEADLOCK, EINVAL, EPIPE, FileStreams, parse_mode};
    use crate::memory::GuestMemory;

    /// The object `fopen` returns spans the legacy CRT's 48-byte `_iobuf`,
    /// zeroed: the mingw-w64 CRT expands `getc`/`putc` as macros that
    /// decrement `_cnt` at offset 8 and step `_ptr` at offset 0 in place, so
    /// every byte of the structure the macros touch must be mapped memory
    /// (#1218), and a zero `_cnt` sends every byte through `_filbuf`/`_flsbuf`.
    #[test]
    fn fopen_returns_a_legacy_iobuf_sized_zeroed_object() {
        let mut streams = FileStreams::default();
        let mut drive = ObjectState::default();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x4000, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        let file = streams
            .open(&mut memory, &mut drive, b"target", b"w", false)
            .expect("open");
        // Every byte of the 48-byte `_iobuf` is mapped and zero: `_cnt` at 8
        // for the decrement, `_ptr` at 0 for the step, and the slack the
        // legacy layout documents through `_tmpfname` at 40.
        for offset in 0..48u64 {
            assert_eq!(
                memory.read_u8(file + offset).expect("mapped"),
                0,
                "offset {offset}"
            );
        }
        memory
            .write_u32(file + 8, 1)
            .expect("the macro decrement must be writable");
        assert_eq!(memory.read_u32(file + 8).expect("read"), 1);
    }

    /// A write to a pipe whose read end is gone fails broken exactly as it
    /// does on Windows: the end-of-stream direction was already tracked for
    /// readers, and the read side now mirrors it for writers (#1471).
    #[test]
    fn pipe_writes_break_once_the_last_reader_closes() {
        let mut streams = FileStreams::default();
        let mut drive = ObjectState::default();
        let (read_fd, write_fd) = streams.pipe_create(&mut drive).expect("pipe");
        assert_eq!(
            streams.descriptor_write(&mut drive, write_fd, b"abc"),
            Ok(())
        );
        // The reader still holds its end: writes keep landing in the buffer.
        assert_eq!(streams.descriptor_write(&mut drive, write_fd, b"d"), Ok(()));
        let mut memory = GuestMemory::new();
        assert!(streams.descriptor_close(&mut memory, &mut drive, read_fd));
        assert_eq!(
            streams.descriptor_write(&mut drive, write_fd, b"x"),
            Err(EPIPE)
        );
        // Zero-length writes are the probe the CRT itself uses: they break
        // against the same check rather than reporting success on a pipe no
        // one can ever drain.
        assert_eq!(
            streams.descriptor_write(&mut drive, write_fd, b""),
            Err(EPIPE)
        );
    }

    /// `_locking` holds exclusive byte ranges of the stream at its position:
    /// the exact-range unlock, the conflict across two independent opens of
    /// one file - even the stream's own ranges conflict, as LockFile refuses
    /// the overlap - the `EDEADLOCK` of the collapsed retry window, and the
    /// release that closing the last descriptor of the stream is.
    #[test]
    fn locking_round_trips_conflicts_and_dies_with_the_stream() {
        let mut streams = FileStreams::default();
        let mut drive = ObjectState::default();
        // Round trip at the initial position zero: lock ten bytes, then the
        // exact unlock. A second unlock of the same range is the caller's
        // error, as an unmatched unlock is.
        let fd = streams
            .open_descriptor(&mut drive, b"target", 2 | 0x100, false)
            .expect("open");
        assert_eq!(streams.lock_range(fd, 2, 10), Ok(()));
        assert_eq!(streams.lock_range(fd, 0, 10), Ok(()));
        assert_eq!(streams.lock_range(fd, 0, 10), Err(EINVAL));
        // An invalid mode is the caller's error before anything else.
        assert_eq!(streams.lock_range(fd, 5, 10), Err(EINVAL));
        // Conflict: a second independent open of the same file cannot take
        // an overlapping range - even one byte of overlap - while the
        // non-overlapping tail is free.
        assert_eq!(streams.lock_range(fd, 2, 6), Ok(()));
        let other = streams
            .open_descriptor(&mut drive, b"target", 2, false)
            .expect("open");
        assert_eq!(streams.lock_range(other, 2, 3), Err(EDEADLOCK));
        // Even the holder's own ranges conflict with a new overlapping one,
        // as LockFile refuses the overlap regardless of the handle.
        assert_eq!(streams.lock_range(fd, 2, 1), Err(EDEADLOCK));
        // Closing the holder releases its ranges: the second open can then
        // take what conflicted.
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x4000, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();
        assert!(streams.descriptor_close(&mut memory, &mut drive, fd));
        assert_eq!(streams.lock_range(other, 2, 3), Ok(()));
        // `_commit`: a file-backed descriptor answers success; a number that
        // is no descriptor is EBADF.
        assert_eq!(streams.commit_descriptor(other), Ok(()));
        assert_eq!(streams.commit_descriptor(77), Err(EBADF));
    }

    /// The six access types of the `fopen` page, each alone and with `t` or
    /// `b`, and what the page says of each.
    #[test]
    fn allocation_returns_the_lowest_free_descriptor_including_closed_standard_numbers() {
        let mut streams = FileStreams::default();
        let mut drive = ObjectState::default();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x4000, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();

        // Undisturbed standard descriptors are the standard streams: no
        // allocation may take them, so the first open lands at 3.
        let first = streams
            .open(&mut memory, &mut drive, b"first", b"w", false)
            .expect("first open");
        assert!(first != 0);
        let fd = streams
            .open_descriptor(&mut drive, b"first", 1, false)
            .expect("first descriptor");
        assert_eq!(fd, 3);

        // Once fd 0 is closed, the next open must land on it: the
        // close-then-open redirection idiom depends on the number.
        streams.closed[0] = true;
        let zero = streams
            .open_descriptor(&mut drive, b"first", 0, false)
            .expect("open onto the closed number");
        assert_eq!(zero, 0);

        // The table now carries 0, so the next open skips it and every
        // undisturbed standard number, landing at 4.
        let four = streams
            .open_descriptor(&mut drive, b"first", 0, false)
            .expect("next descriptor");
        assert_eq!(four, 4);

        // `_dup` allocates by the same rule: closing 1 and 2 frees them
        // lowest-first.
        streams.closed[1] = true;
        streams.closed[2] = true;
        let duped = streams.descriptor_duplicate(0).expect("dup");
        assert_eq!(duped, 1);
        let duped = streams.descriptor_duplicate(0).expect("dup");
        assert_eq!(duped, 2);
    }

    #[test]
    fn modes_follow_the_fopen_page() {
        // (mode, readable, writable, append, must exist, truncates)
        for (mode, readable, writable, append, existing, truncate) in [
            ("r", true, false, false, true, false),
            ("w", false, true, false, false, true),
            ("a", false, true, true, false, false),
            ("r+", true, true, false, true, false),
            ("w+", true, true, false, false, true),
            ("a+", true, true, true, false, false),
        ] {
            for (suffix, text) in [("", true), ("t", true), ("b", false)] {
                let mut spellings = vec![format!("{mode}{suffix}")];
                if mode.len() == 2 && !suffix.is_empty() {
                    // "rb+" is the same mode as "r+b".
                    spellings.push(format!("{}{suffix}+", &mode[..1]));
                }
                for spelling in spellings {
                    let parsed = parse_mode(spelling.as_bytes(), false)
                        .unwrap_or_else(|| panic!("{spelling} is a mode"));
                    assert_eq!(
                        (
                            parsed.readable,
                            parsed.writable,
                            parsed.append,
                            parsed.existing,
                            parsed.truncate,
                            parsed.text
                        ),
                        (readable, writable, append, existing, truncate, text),
                        "{spelling}"
                    );
                }
            }
        }
        // "If t or b is prefixed to the argument, the function fails." The
        // other mode characters the page lists are not opened here, and
        // neither is anything that is not a mode.
        for mode in [
            "",
            "t",
            "b",
            "tr",
            "br",
            "+r",
            "x",
            "rw",
            "wr",
            "ra",
            "rbt",
            "rtb",
            "r++",
            "rbb",
            "wtt",
            "wx",
            "w+x",
            "rc",
            "rn",
            "rN",
            "rS",
            "rR",
            "wT",
            "wD",
            "r,ccs=UTF-8",
            "R",
            "W",
            "r ",
            " r",
            "rb+t",
        ] {
            assert!(parse_mode(mode.as_bytes(), false).is_none(), "{mode:?}");
        }
    }
}
