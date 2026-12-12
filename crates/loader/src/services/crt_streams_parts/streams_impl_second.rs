impl StandardStreams {
    /// `_filbuf`. The byte as an unsigned char, or EOF at the end or for a
    /// stream that is not open and readable. The standard streams are not
    /// opened files: `stdin` consumes the host-supplied input exactly as
    /// `fgetc` does, and the output streams cannot be read.
    pub(super) fn filbuf(&mut self, drive: &ObjectState, file: u64) -> Outcome<i32> {
        if file == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        // A pointer that is no stream answers EOF with EBADF rather than
        // stopping the guest: the primitive has always failed softly, and
        // the byte-oriented CRT reaches it for every small read.
        let stream = match self.stream(file) {
            std::result::Result::Ok(stream) => stream,
            std::result::Result::Err(_) => return Ok(Err(Failed(-1, EBADF))),
        };
        match stream {
            Stream::Input => {
                if self.opened.closed[0] || !self.input.orient(false) {
                    return Ok(Err(Failed(-1, EBADF)));
                }
                if self.opened.has_descriptor(0) {
                    return match self.opened.descriptor_read(drive, 0, 1) {
                        std::result::Result::Ok(bytes) if !bytes.is_empty() => {
                            Ok(Ok(i32::from(bytes[0])))
                        }
                        std::result::Result::Ok(_) => Ok(Ok(-1)),
                        std::result::Result::Err(errno) => Ok(Err(Failed(-1, errno))),
                    };
                }
                Ok(Ok(match self.input.character() {
                    Some(byte) => i32::from(byte),
                    None => -1,
                }))
            }
            Stream::File(file) => Ok(match self.opened.read_one(drive, file) {
                std::result::Result::Ok(Some(byte)) => Ok(i32::from(byte)),
                std::result::Result::Ok(None) => Ok(-1),
                std::result::Result::Err(errno) => Err(Failed(-1, errno)),
            }),
            _ => Ok(Err(Failed(-1, EBADF))),
        }
    }

    /// `_flsbuf`. The byte written, or EOF for a stream that is not open
    /// and writable. The standard streams are not opened files: a byte for
    /// `stdout` or `stderr` goes through the same capture and text-mode
    /// translation as every other write, and `stdin` cannot be written.
    pub(super) fn flsbuf(&mut self, drive: &mut ObjectState, c: i32, file: u64) -> Outcome<i32> {
        if file == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        let stream = match self.stream(file) {
            std::result::Result::Ok(stream) => stream,
            std::result::Result::Err(_) => return Ok(Err(Failed(-1, EBADF))),
        };
        match stream {
            Stream::Input => Ok(Err(Failed(-1, EBADF))),
            stream @ (Stream::Output | Stream::Error) => {
                match self.write(drive, stream, &[c as u8])? {
                    std::result::Result::Ok(()) => Ok(Ok(i32::from(c as u8))),
                    std::result::Result::Err(errno) => Ok(Err(Failed(-1, errno))),
                }
            }
            Stream::File(file) => Ok(match self.opened.write_one(drive, file, c as u8) {
                std::result::Result::Ok(()) => Ok(i32::from(c as u8)),
                std::result::Result::Err(errno) => Err(Failed(-1, errno)),
            }),
        }
    }

    /// `feof`: the end-of-file indicator of the stream. Only the standard
    /// input can end here; the captured output streams cannot be read, and
    /// file streams do not expose theirs yet.
    /// `feof`: the end-of-file indicator of the stream. The captured output
    /// streams cannot be read and report 0.
    pub(super) fn end_of_file(&mut self, file: u64) -> Outcome<i32> {
        if file == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        match self.stream(file)? {
            Stream::Input => Ok(Ok(i32::from(self.input.eof))),
            Stream::File(file) => Ok(Ok(i32::from(self.opened.end_of_file(file)))),
            Stream::Output | Stream::Error => Ok(Ok(0)),
        }
    }

    /// `ferror`: the error indicator of the stream. The captured streams
    /// report 0, as their writes have no failure mode; a file stream's
    /// indicator is set by failed reads and writes through that stream.
    pub(super) fn error_indicator(&mut self, file: u64) -> Outcome<i32> {
        if file == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        match self.stream(file)? {
            Stream::File(file) => Ok(Ok(i32::from(self.opened.error_flag(file)))),
            Stream::Input | Stream::Output | Stream::Error => Ok(Ok(0)),
        }
    }

    /// `clearerr`: the end-of-file and error indicators off. Nothing is
    /// returned; a null stream only sets `errno` to `EINVAL`, which the
    /// handler does. The captured output streams have no indicators.
    pub(super) fn clear_errors(&mut self, file: u64) -> Result<(), ExitReason> {
        if file == 0 {
            return Ok(());
        }
        match self.stream(file)? {
            Stream::Input => self.input.eof = false,
            Stream::File(file) => {
                self.opened.clear_errors(file);
            }
            Stream::Output | Stream::Error => {}
        }
        Ok(())
    }

    /// `fopen_s`: `fopen` through a pointer, as the secure form. The error
    /// number is the result and `errno` at once, and the pointer holds null
    /// whenever the call does not succeed. A null argument, an empty or
    /// overlong name or mode, or a string it cannot read is `EINVAL`; the
    /// invalid parameter handler is not modelled. An output pointer it
    /// cannot write stops the guest with a fault.
    pub(super) fn open_secure(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
        file: u64,
        name: u64,
        mode: u64,
        default_binary: bool,
    ) -> Outcome<i32> {
        // Null the output, then answer EINVAL as both the result and errno.
        let invalid = |memory: &mut GuestMemory| -> Outcome<i32> {
            memory.write_u64(file, 0).map_err(fault)?;
            Ok(Err(Failed(EINVAL as i32, EINVAL)))
        };
        if file == 0 {
            return Ok(Err(Failed(EINVAL as i32, EINVAL)));
        }
        if name == 0 || mode == 0 {
            return invalid(memory);
        }
        let (Ok(name_bytes), Ok(mode_bytes)) = (
            c_string(memory, name, MAX_NAME + 1),
            c_string(memory, mode, MAX_NAME + 1),
        ) else {
            return invalid(memory);
        };
        if name_bytes.is_empty()
            || mode_bytes.is_empty()
            || name_bytes.len() as u64 > MAX_NAME
            || mode_bytes.len() as u64 > MAX_NAME
        {
            return invalid(memory);
        }
        let Some(name_resolved) = self.resolve_path(&name_bytes) else {
            return invalid(memory);
        };
        match self.opened.open(
            memory,
            drive,
            name_resolved.as_bytes(),
            &mode_bytes,
            default_binary,
        ) {
            Ok(stream) => {
                memory.write_u64(file, stream).map_err(fault)?;
                Ok(Ok(0))
            }
            Err(errno) => {
                memory.write_u64(file, 0).map_err(fault)?;
                Ok(Err(Failed(errno as i32, errno)))
            }
        }
    }

    /// The bytes the guest reads from `stdin`, before any text-mode
    /// replacement. A CR LF pair becomes one line feed; a CR alone stays.
    pub(super) fn set_input(&mut self, bytes: &[u8]) {
        let mut translated = Vec::with_capacity(bytes.len());
        let mut at = 0;
        while at < bytes.len() {
            if bytes[at] == b'\r' && bytes.get(at + 1) == Some(&b'\n') {
                // The CR of a pair is dropped; the LF is pushed next round.
            } else {
                translated.push(bytes[at]);
            }
            at += 1;
        }
        // A refill keeps the orientation: it belongs to the stream, not to
        // the buffer.
        let orientation = self.input.orientation;
        self.input = Input {
            bytes: translated,
            orientation,
            ..Input::default()
        };
    }

    /// Console output: bytes appended to the same capture `fwrite` uses, so
    /// `printf` and `WriteConsole` interleave in order. `error` selects the
    /// error capture instead of the output one.
    pub(super) fn console_write(&mut self, error: bool, bytes: &[u8]) {
        let capture = if error {
            &mut self.error
        } else {
            &mut self.output
        };
        capture.extend_from_slice(bytes);
    }

    /// One console input line: up to `limit` bytes ending after the first
    /// line feed, which the console hands back as CR LF. The input itself
    /// keeps its LF translation; only the console answer gains the CR.
    pub(super) fn console_line(&mut self, limit: usize) -> Vec<u8> {
        let mut line = Vec::new();
        while line.len() + 1 < limit {
            match self.input.raw_character() {
                Some(b'\n') => {
                    line.push(b'\r');
                    line.push(b'\n');
                    break;
                }
                Some(byte) => line.push(byte),
                None => break,
            }
        }
        line
    }

    /// `fflush`. A null stream means every open stream. Nothing is ever held
    /// back, so there is nothing to do.
    pub(super) fn flush(&self, file: u64) -> Result<i32, ExitReason> {
        if file != 0 {
            self.stream(file)?;
        }
        Ok(0)
    }

    /// `setvbuf`. The mode and size are checked as documented and then have
    /// no effect.
    pub(super) fn set_buffer(&self, file: u64, mode: i32, size: u64) -> Outcome<i32> {
        if file == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        self.stream(file)?;
        let valid = match mode {
            // "No buffer is used, regardless of buffer or size."
            IONBF => true,
            // "Allowable range: 2 <= size <= INT_MAX".
            IOFBF | IOLBF => (2..=i32::MAX as u64).contains(&size),
            _ => false,
        };
        Ok(if valid {
            Ok(0)
        } else {
            Err(Failed(-1, EINVAL))
        })
    }

    /// `setbuf`, the legacy reduction of `setvbuf`: a null buffer selects
    /// no buffering, anything else full buffering with the documented 512
    /// of `BUFSIZ`. Output here is never held back either way, so past the
    /// stream validation there is nothing to do - immediate delivery is
    /// the unbuffered end of what every mode permits.
    pub(super) fn set_buffer_legacy(&self, file: u64) -> Outcome<()> {
        if file == 0 {
            return Ok(Err(Failed((), EINVAL)));
        }
        self.stream(file)?;
        Ok(Ok(()))
    }

    /// `fopen`. Returns the new `FILE*`, or null with the `errno` value.
    pub(super) fn open(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
        name: u64,
        mode: u64,
        default_binary: bool,
    ) -> Outcome<u64> {
        // A null name or mode is an invalid parameter, as an empty one is.
        if name == 0 || mode == 0 {
            return Ok(Err(Failed(0, EINVAL)));
        }
        let name = c_string(memory, name, MAX_NAME + 1).map_err(fault)?;
        let mode = c_string(memory, mode, MAX_NAME + 1).map_err(fault)?;
        if name.len() as u64 > MAX_NAME || mode.len() as u64 > MAX_NAME {
            return Ok(Err(Failed(0, EINVAL)));
        }
        let Some(name) = self.resolve_path(&name) else {
            return Ok(Err(Failed(0, EINVAL)));
        };
        Ok(self
            .opened
            .open(memory, drive, name.as_bytes(), &mode, default_binary)
            .map_err(|errno| Failed(0, errno)))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_msvc_file(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
        name: u64,
        flags: u32,
        protection: u32,
        wide: bool,
        default_binary: bool,
    ) -> Outcome<u64> {
        const IN: u32 = 0x01;
        const OUT: u32 = 0x02;
        const ATE: u32 = 0x04;
        const APP: u32 = 0x08;
        const TRUNC: u32 = 0x10;
        const BINARY: u32 = 0x20;

        if name == 0 {
            return Ok(Err(Failed(0, EINVAL)));
        }

        // Only unrestricted sharing is currently supported.
        if protection != 0x40 || flags & !0x3F != 0 {
            return Err(RUNTIME_LIMIT);
        }

        let access = flags & !(ATE | BINARY);

        let mut mode = match access {
            x if x == IN => b"r".to_vec(),
            x if x == OUT || x == OUT | TRUNC => b"w".to_vec(),
            x if x == IN | OUT => b"r+".to_vec(),
            x if x == IN | OUT | TRUNC => b"w+".to_vec(),
            x if x == APP || x == OUT | APP => b"a".to_vec(),
            x if x == IN | APP || x == IN | OUT | APP => b"a+".to_vec(),
            _ => return Ok(Err(Failed(0, EINVAL))),
        };

        if flags & BINARY != 0 {
            mode.push(b'b');
        }

        let path = if wide {
            let Some(Some(path)) = self.drive_name_wide_resolved(memory, name)? else {
                return Ok(Err(Failed(0, EINVAL)));
            };
            path
        } else {
            let bytes = c_string(memory, name, MAX_NAME + 1).map_err(fault)?;

            if bytes.len() as u64 > MAX_NAME {
                return Ok(Err(Failed(0, EINVAL)));
            }

            let Some(path) = self.resolve_path(&bytes) else {
                return Ok(Err(Failed(0, EINVAL)));
            };

            path
        };

        let file = match self
            .opened
            .open(memory, drive, path.as_bytes(), &mode, default_binary)
        {
            Ok(file) => file,
            Err(errno) => return Ok(Err(Failed(0, errno))),
        };

        if flags & ATE != 0
            && let Err(errno) = self.opened.seek(drive, file, 0, 2)
        {
            // Attempt cleanup while preserving the original seek error.
            let _ = self.close(memory, drive, file)?;
            return Ok(Err(Failed(0, errno)));
        }

        Ok(Ok(file))
    }

    /// `tmpfile`: a stream open for reading and writing in binary, deleted
    /// when it closes.
    pub(super) fn open_temporary(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
    ) -> Outcome<u64> {
        Ok(self
            .opened
            .open_temporary(memory, drive)
            .map_err(|errno| Failed(0, errno)))
    }

    /// `tmpnam`: a name no file on the drive holds, into the caller's
    /// buffer, or into a static buffer allocated once when `buffer` is
    /// null, as the CRT does. The buffer is `L_tmpnam` bytes; 260 are
    /// allocated, as the names never come close.
    pub(super) fn temporary_name(
        &mut self,
        memory: &mut GuestMemory,
        drive: &ObjectState,
        buffer: u64,
    ) -> Outcome<u64> {
        let buffer = if buffer == 0 {
            if self.temporary_static == 0 {
                let allocated = memory
                    .map_heap_allocation(PROCESS_HEAP, 260)
                    .map_err(fault)?;
                self.temporary_static = allocated;
            }
            self.temporary_static
        } else {
            buffer
        };
        let mut name = self.opened.temporary_name(drive).into_bytes();
        name.push(0);
        memory.write_bytes(buffer, &name).map_err(fault)?;
        Ok(Ok(buffer))
    }

    /// `fclose`. Returns 0, or `EOF` with `EINVAL` for a null stream. Closing
    /// a standard stream is not modelled.
    pub(super) fn close(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
        file: u64,
    ) -> Outcome<i32> {
        if file == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        match self.stream(file)? {
            Stream::File(file) => {
                self.opened.close(memory, drive, file);
                Ok(Ok(0))
            }
            // Closing a standard stream is legal on Windows - the CRT does
            // not reserve them - and every later operation on the descriptor
            // fails with EBADF, exactly as `_close` of the descriptor itself
            // behaves. awk and other filter applets close their input when
            // it reaches EOF, before exit (#1273).
            Stream::Input => self.close_descriptor(memory, drive, 0),
            Stream::Output => self.close_descriptor(memory, drive, 1),
            Stream::Error => self.close_descriptor(memory, drive, 2),
        }
    }

    /// `_ftelli64`: the position of a file stream, or -1 with `EINVAL` for a
    /// null stream. The standard streams have no position here: telling
    /// one is not modelled and stops the guest.
    pub(super) fn tell(&self, file: u64) -> Outcome<i64> {
        if file == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        match self.stream(file)? {
            Stream::File(file) => Ok(self
                .opened
                .tell(file)
                .map(|position| position as i64)
                .map_err(|errno| Failed(-1, errno))),
            _ => Err(RUNTIME_LIMIT),
        }
    }

    /// `_fseeki64`: 0, or -1 with `EINVAL` for a null stream, an origin
    /// other than `SEEK_SET`, `SEEK_CUR` or `SEEK_END`, or a position before
    /// the start. Seeking a standard stream is not modelled.
    pub(super) fn seek(
        &mut self,
        drive: &ObjectState,
        file: u64,
        offset: i64,
        origin: u32,
    ) -> Outcome<i32> {
        if file == 0 || origin > 2 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        match self.stream(file)? {
            Stream::File(file) => Ok(self
                .opened
                .seek(drive, file, offset, origin)
                .map(|()| 0)
                .map_err(|errno| Failed(-1, errno))),
            _ => Err(RUNTIME_LIMIT),
        }
    }

    /// `fgetpos`: the position into the guest's `fpos_t`, an `__int64` in
    /// the Universal CRT. 0, or -1 with `EINVAL` for a null argument. A
    /// `fpos_t` that cannot be written stops the guest with a fault.
    pub(super) fn get_position(
        &self,
        memory: &mut GuestMemory,
        file: u64,
        position: u64,
    ) -> Outcome<i32> {
        if file == 0 || position == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        match self.tell(file)? {
            Ok(at) => {
                memory.write_u64(position, at as u64).map_err(fault)?;
                Ok(Ok(0))
            }
            Err(Failed(_, errno)) => Ok(Err(Failed(-1, errno))),
        }
    }

    /// `fsetpos`: move to the position a `fpos_t` holds, as `_fseeki64`
    /// from the start does.
    pub(super) fn set_position(
        &mut self,
        memory: &GuestMemory,
        drive: &ObjectState,
        file: u64,
        position: u64,
    ) -> Outcome<i32> {
        if file == 0 || position == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        let at = memory.read_u64(position).map_err(fault)? as i64;
        self.seek(drive, file, at, 0)
    }

    /// `remove`: delete a file. 0, or -1 with `ENOENT` for a name the drive
    /// does not hold or rejects, `EACCES` for a directory, `EINVAL` for a
    /// null name. An open stream does not stop it, as streams take no part
    /// in sharing here; its later operations fail with `EBADF`.
    pub(super) fn remove_file(
        &self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        name: u64,
    ) -> Outcome<i32> {
        let Some(path) = self.drive_name_resolved(memory, name)? else {
            return Ok(Err(Failed(-1, EINVAL)));
        };
        let Some(path) = path else {
            return Ok(Err(Failed(-1, ENOENT)));
        };
        Ok(match drive.drive_entry(&path) {
            // `remove` unlinks the symlink itself, exactly as the reparse
            // point of Windows dies rather than anything it names - the
            // drive remove resolves the matrix.
            DriveEntry::File | DriveEntry::Link => {
                drive.drive_remove(&path);
                Ok(0)
            }
            DriveEntry::Directory => Err(Failed(-1, EACCES)),
            DriveEntry::Missing { .. } => Err(Failed(-1, ENOENT)),
        })
    }

    /// `rename`: give a file a new name. 0, or -1 with `ENOENT` when the old
    /// name holds nothing, `EACCES` when the new name already exists or its
    /// directory does not, `EINVAL` for a null or rejected name. Renaming a
    /// directory is not modelled and stops the guest.
    pub(super) fn rename_file(
        &self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        from: u64,
        to: u64,
    ) -> Outcome<i32> {
        let (Some(from), Some(to)) = (
            self.drive_name_resolved(memory, from)?,
            self.drive_name_resolved(memory, to)?,
        ) else {
            return Ok(Err(Failed(-1, EINVAL)));
        };
        let (Some(from), Some(to)) = (from, to) else {
            return Ok(Err(Failed(-1, EINVAL)));
        };
        match drive.drive_entry(&from) {
            // Renaming a symlink renames the link itself, exactly as the
            // reparse point of Windows moves rather than its target.
            DriveEntry::File | DriveEntry::Link => {}
            DriveEntry::Directory => return Err(RUNTIME_LIMIT),
            DriveEntry::Missing { .. } => return Ok(Err(Failed(-1, ENOENT))),
        }
        Ok(match drive.drive_entry(&to) {
            DriveEntry::Missing { parent: true } => {
                drive.drive_rename(&from, &to);
                Ok(0)
            }
            // The mingw-w64 CRT answers EEXIST for an existing file target:
            // its rename is MoveFile-based, and the error mapping of the
            // refusal is what a guest fallback chain - busybox-w32's own
            // mingw_rename - reads to decide that replacing through
            // MoveFileEx is still worth attempting. A symlink at the target
            // is an existing name exactly as the file is.
            DriveEntry::File | DriveEntry::Link => Err(Failed(-1, EEXIST)),
            _ => Err(Failed(-1, EACCES)),
        })
    }

    /// `fgets`. Returns `buffer`, or null at end of file or on an error.
    pub(super) fn get_line(
        &mut self,
        memory: &mut GuestMemory,
        drive: &ObjectState,
        buffer: u64,
        count: i32,
        file: u64,
    ) -> Outcome<u64> {
        if buffer == 0 || file == 0 || count <= 0 {
            return Ok(Err(Failed(0, EINVAL)));
        }
        // Up to count - 1 characters, and then the terminator.
        let limit = ((count - 1) as u64).min(MAX_TRANSFER) as usize;
        let line = match self.stream(file)? {
            Stream::File(file) => match self.opened.read_line(drive, file, limit) {
                Ok(line) => line,
                Err(errno) => return Ok(Err(Failed(0, errno))),
            },
            Stream::Input => {
                if self.opened.closed[0] || !self.input.orient(false) {
                    return Ok(Err(Failed(0, EBADF)));
                }
                // One byte at a time through the redirection-aware input:
                // when fd 0 names a pipe or a file the stream reads what
                // the descriptor names, exactly as fread does - the CRT's
                // stdin is backed by its descriptor, and busybox's `rev`
                // reads it with plain fgets.
                let mut line = Vec::new();
                while line.len() < limit {
                    match self.input_bytes(drive, 1) {
                        Ok(bytes) if bytes.is_empty() => {
                            self.input.eof = true;
                            break;
                        }
                        Ok(bytes) => {
                            line.push(bytes[0]);
                            if bytes[0] == b'\n' {
                                break;
                            }
                        }
                        Err(errno) => return Ok(Err(Failed(0, errno))),
                    }
                }
                if line.is_empty() { None } else { Some(line) }
            }
            // The output streams cannot be read.
            Stream::Output | Stream::Error => return Ok(Err(Failed(0, EBADF))),
        };
        // End of file with nothing read: null, and the buffer is left alone.
        let Some(mut line) = line else {
            return Ok(Ok(0));
        };
        line.push(0);
        memory.write_bytes(buffer, &line).map_err(fault)?;
        Ok(Ok(buffer))
    }

    /// `fputws`: every wide character of the string written as its byte in
    /// the C locale. `WEOF` (as u32, 0xFFFF) when one is above 255, when the
    /// stream is oriented byte, or when the write itself fails.
    pub(super) fn write_wide_string(
        &mut self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        string: u64,
        file: u64,
    ) -> Outcome<u32> {
        if file == 0 || string == 0 {
            return Ok(Err(Failed(0xFFFF, EINVAL)));
        }
        let mut bytes = Vec::new();
        for at in 0..MAX_TRANSFER / 2 {
            let unit = memory.read_u16(string + at * 2).map_err(fault)?;
            if unit == 0 {
                break;
            }
            let Ok(byte) = u8::try_from(unit) else {
                return Ok(Err(Failed(0xFFFF, crt_files::EILSEQ)));
            };
            bytes.push(byte);
        }
        let stream = self.writable(file)?;
        match stream {
            Stream::File(file) => {
                // The file layer owns conversion and orientation there; hand
                // it the wide units, not the bytes.
                let mut wide = Vec::with_capacity(bytes.len());
                for byte in &bytes {
                    wide.push(u16::from(*byte));
                }
                match self.opened.write_wide(drive, file, &wide) {
                    Ok(true) => Ok(Ok(0)),
                    Ok(false) | Err(_) => Ok(Err(Failed(0xFFFF, EBADF))),
                }
            }
            Stream::Input => Ok(Err(Failed(0xFFFF, EBADF))),
            Stream::Output | Stream::Error => {
                let orientation = if stream == Stream::Output {
                    &mut self.output_orientation
                } else {
                    &mut self.error_orientation
                };
                if *orientation == 0 {
                    *orientation = 2;
                }
                if *orientation == 1 {
                    return Ok(Err(Failed(0xFFFF, EBADF)));
                }
                match self.write_wide_captured(stream, &bytes) {
                    Ok(()) => Ok(Ok(0)),
                    Err(reason) => Err(reason),
                }
            }
        }
    }

    /// The wide write on a captured output: the bytes are already converted;
    /// the capture is text mode, as the byte write is.
    fn write_wide_captured(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), ExitReason> {
        let captured = match stream {
            Stream::Output => &mut self.output,
            Stream::Error => &mut self.error,
            _ => unreachable!(),
        };
        let feeds = bytes.iter().filter(|byte| **byte == b'\n').count();
        if bytes.len() + feeds > MAX_CAPTURED_OUTPUT - captured.len() {
            return Err(RUNTIME_LIMIT);
        }
        for &byte in bytes {
            if byte == b'\n' {
                captured.push(b'\r');
            }
            captured.push(byte);
        }
        Ok(())
    }

    /// `fgetws`: up to `count - 1` wide characters, stopping after a line
    /// feed. Null at end of file, on an orientation conflict, or for the
    /// output streams — `fgetws` answers null to all three, as `fgets` does.
    pub(super) fn read_wide_line(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
        buffer: u64,
        count: u64,
        file: u64,
    ) -> Outcome<u64> {
        if buffer == 0 || file == 0 {
            return Ok(Err(Failed(0, EINVAL)));
        }
        if count == 0 {
            return Ok(Ok(0));
        }
        let limit = ((count - 1).min(MAX_TRANSFER / 2)) as usize;
        let wide: Option<Vec<u16>> = match self.stream(file)? {
            Stream::File(file) => match self.opened.read_wide_line(drive, file, limit) {
                Ok(line) => line,
                Err(errno) => return Ok(Err(Failed(0, errno))),
            },
            Stream::Input => {
                if self.opened.closed[0] || !self.input.orient(true) {
                    None
                } else {
                    let mut line = Vec::new();
                    while line.len() < limit {
                        match self.input_bytes(drive, 1) {
                            Ok(bytes) if bytes.is_empty() => {
                                self.input.eof = true;
                                break;
                            }
                            Ok(bytes) => {
                                line.push(u16::from(bytes[0]));
                                if bytes[0] == b'\n' {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    if line.is_empty() { None } else { Some(line) }
                }
            }
            Stream::Output | Stream::Error => return Ok(Err(Failed(0, EBADF))),
        };
        let Some(mut wide) = wide else {
            return Ok(Ok(0));
        };
        wide.push(0);
        let mut stored = Vec::with_capacity(wide.len() * 2);
        for unit in &wide {
            stored.extend(unit.to_le_bytes());
        }
        memory.write_bytes(buffer, &stored).map_err(fault)?;
        Ok(Ok(buffer))
    }

    /// `putwchar`: one wide character to the standard output, or `WEOF`.
    pub(super) fn wide_character_stdout(&mut self, unit: u32) -> Outcome<u32> {
        let Some(unit16) = u16::try_from(unit).ok() else {
            return Ok(Err(Failed(0xFFFF, EINVAL)));
        };
        let Ok(byte) = u8::try_from(unit16) else {
            return Ok(Err(Failed(0xFFFF, crt_files::EILSEQ)));
        };
        if self.output_orientation == 0 {
            self.output_orientation = 2;
        }
        if self.output_orientation == 1 {
            return Ok(Err(Failed(0xFFFF, EBADF)));
        }
        self.write_wide_captured(Stream::Output, &[byte])?;
        Ok(Ok(u32::from(unit16)))
    }

    /// `fputwc`: one wide character to a stream, or `WEOF`. The conversion
    /// is the C locale's: the byte of the character, nothing above 255.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn print_wide(
        &mut self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        options: u64,
        file: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        if file == 0 || format == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }

        let known =
            KNOWN_OPTIONS & !(LEGACY_VSPRINTF_NULL_TERMINATION | STANDARD_SNPRINTF_BEHAVIOR);

        if options & !known != 0 || locale != 0 {
            return Err(RUNTIME_LIMIT);
        }

        self.writable(file)?;

        let template = wide_format_string(memory, format)?;
        let mut source = WideVaList {
            memory,
            next: arguments,
        };

        let floats = crt_format::Floats {
            three_digit_exponents: options & LEGACY_THREE_DIGIT_EXPONENTS != 0,
            standard_rounding: options & STANDARD_ROUNDING != 0,
        };

        let units = match super::crt_wformat::wformat(&template, &mut source, floats) {
            Err(FormatError::EncodingPartial(_)) => return Err(RUNTIME_LIMIT),
            Ok(units) => units,
            Err(crt_format::FormatError::Invalid) => {
                return Ok(Err(Failed(-1, EINVAL)));
            }
            Err(
                crt_format::FormatError::Unsupported
                | crt_format::FormatError::Encoding
                | crt_format::FormatError::EncodingCharacter
                | crt_format::FormatError::TooLong,
            ) => {
                return Err(RUNTIME_LIMIT);
            }
            Err(crt_format::FormatError::Fault(error)) => {
                return Err(fault(error));
            }
        };

        let count = units.len() as i32;

        for unit in units {
            match self.write_wide_unit(drive, u32::from(unit), file)? {
                Ok(_) => {}
                Err(Failed(_, errno)) => {
                    return Ok(Err(Failed(-1, errno)));
                }
            }
        }

        Ok(Ok(count))
    }

    pub(super) fn write_wide_unit(
        &mut self,
        drive: &mut ObjectState,
        unit: u32,
        file: u64,
    ) -> Outcome<u32> {
        if file == 0 {
            return Ok(Err(Failed(0xFFFF, EINVAL)));
        }
        let Some(unit16) = u16::try_from(unit).ok() else {
            return Ok(Err(Failed(0xFFFF, EINVAL)));
        };
        let Ok(byte) = u8::try_from(unit16) else {
            return Ok(Err(Failed(0xFFFF, crt_files::EILSEQ)));
        };
        let stream = self.writable(file)?;
        match stream {
            Stream::Input => Ok(Err(Failed(0xFFFF, EBADF))),
            Stream::File(file) => match self.opened.write_wide(drive, file, &[unit16]) {
                Ok(true) => Ok(Ok(u32::from(unit16))),
                Ok(false) | Err(_) => Ok(Err(Failed(0xFFFF, EBADF))),
            },
            Stream::Output | Stream::Error => {
                let orientation = if stream == Stream::Output {
                    &mut self.output_orientation
                } else {
                    &mut self.error_orientation
                };
                if *orientation == 0 {
                    *orientation = 2;
                }
                if *orientation == 1 {
                    return Ok(Err(Failed(0xFFFF, EBADF)));
                }
                self.write_wide_captured(stream, &[byte])?;
                Ok(Ok(u32::from(unit16)))
            }
        }
    }

    /// `getwchar`: one wide character from the standard input, or `WEOF` at
    /// the end or on an orientation conflict — both answer `WEOF`.
    pub(super) fn wide_character_stdin(&mut self) -> u32 {
        if !self.input.orient(true) {
            return 0xFFFF;
        }
        match self.input.character() {
            Some(byte) => u32::from(byte),
            None => 0xFFFF,
        }
    }

    pub(super) fn utime_wide(
        &self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        name: u64,
        times: u64,
        now: u64,
    ) -> Outcome<i32> {
        let Some(Some(path)) = self.drive_name_wide_resolved(memory, name)? else {
            return Ok(Err(Failed(-1, EINVAL)));
        };
        let path = drive.drive_follow(&path, true).unwrap_or(path);
        match drive.drive_entry(&path) {
            DriveEntry::File if !drive.drive_is_readonly(&path) => {}
            DriveEntry::File | DriveEntry::Directory => return Ok(Err(Failed(-1, EACCES))),
            _ => return Ok(Err(Failed(-1, ENOENT))),
        }
        let mut stamps = [now; 2];
        if times != 0 {
            for (offset, stamp) in [0, 8].into_iter().zip(&mut stamps) {
                let seconds = memory.read_u64(times + offset).map_err(fault)? as i64;
                let ticks = (i128::from(seconds) + 11_644_473_600) * 10_000_000;
                let Ok(value) = u64::try_from(ticks) else {
                    return Ok(Err(Failed(-1, EINVAL)));
                };
                *stamp = value;
            }
        }
        let key = drive.hardlinks.get(&path).cloned().unwrap_or(path);
        drive.file_times.entry(key).or_insert([now; 3])[1..].copy_from_slice(&stamps);
        Ok(Ok(0))
    }

    /// `_wfopen`: the wide form of `open`; the name and the mode are
    /// UTF-16. Anything beyond ASCII in either is a name or mode the drive
    /// rejects, as a rejected narrow one is.
    pub(super) fn open_wide(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
        name: u64,
        mode: u64,
        default_binary: bool,
    ) -> Outcome<u64> {
        if name == 0 || mode == 0 {
            return Ok(Err(Failed(0, EINVAL)));
        }
        let Some(Some(path)) = self.drive_name_wide_resolved(memory, name)? else {
            return Ok(Err(Failed(0, EINVAL)));
        };
        let mode = wide_ascii(memory, mode, 16).map_err(|_| RUNTIME_LIMIT)?;
        Ok(self
            .opened
            .open(memory, drive, path.as_bytes(), &mode, default_binary)
            .map_err(|errno| Failed(0, errno)))
    }

    /// `_unlink` and `_wunlink`: delete a file. 0, or -1 with `ENOENT` for
    /// a name the drive does not hold, `EACCES` for a directory or a
    /// read-only file, `EINVAL` for a null or rejected name.
    pub(super) fn unlink_file(
        &self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        name: u64,
        wide: bool,
    ) -> Outcome<i32> {
        let resolved = if wide {
            self.drive_name_wide_resolved(memory, name)?
        } else {
            self.drive_name_resolved(memory, name)?
        };
        let Some(Some(path)) = resolved else {
            return Ok(Err(Failed(-1, EINVAL)));
        };
        Ok(match drive.drive_entry(&path) {
            DriveEntry::File | DriveEntry::Link => {
                if drive.drive_remove(&path) {
                    Ok(0)
                } else {
                    Err(Failed(-1, EACCES))
                }
            }
            DriveEntry::Directory => Err(Failed(-1, EACCES)),
            DriveEntry::Missing { .. } => Err(Failed(-1, ENOENT)),
        })
    }

    /// `_access` and `_waccess`: whether the name exists, and whether it
    /// answers the mode bits. 0, or -1 with `ENOENT` for a missing name,
    /// `EACCES` when a write bit meets a read-only file, `EINVAL` for a
    /// null or rejected name or a mode with other bits.
    pub(super) fn access_file(
        &self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        name: u64,
        wide: bool,
        mode: u32,
    ) -> Outcome<i32> {
        if mode & !6 != 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        let resolved = if wide {
            self.drive_name_wide_resolved(memory, name)?
        } else {
            self.drive_name_resolved(memory, name)?
        };
        let Some(Some(path)) = resolved else {
            return Ok(Err(Failed(-1, EINVAL)));
        };
        // `_access` follows symlinks exactly as access on Windows does:
        // the link answers what its target answers, and a dangling one
        // answers nothing.
        let path = drive.drive_follow(&path, true).unwrap_or(path);
        Ok(match drive.drive_entry(&path) {
            DriveEntry::File | DriveEntry::Directory => {
                if mode & 2 != 0 && drive.drive_is_readonly(&path) {
                    Err(Failed(-1, EACCES))
                } else {
                    Ok(0)
                }
            }
            DriveEntry::Link | DriveEntry::Missing { .. } => Err(Failed(-1, ENOENT)),
        })
    }

    /// `_wmkdir`: create a directory. 0, or -1 with `EACCES` when the name
    /// is taken, `ENOENT` when its parent is missing, `EINVAL` for a null
    /// or rejected name.
    pub(super) fn make_dir_wide(
        &self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        name: u64,
    ) -> Outcome<i32> {
        let Some(Some(path)) = self.drive_name_wide_resolved(memory, name)? else {
            return Ok(Err(Failed(-1, EINVAL)));
        };
        match drive.drive_entry(&path) {
            DriveEntry::Missing { parent: true } => {
                if drive.drive_create_dir(&path) {
                    Ok(Ok(0))
                } else {
                    Ok(Err(Failed(-1, ENOSPC)))
                }
            }
            DriveEntry::Missing { parent: false } => Ok(Err(Failed(-1, ENOENT))),
            _ => Ok(Err(Failed(-1, EACCES))),
        }
    }

    /// `_chmod`: the narrow form. Only the read-only bit of the mode means
    /// anything here, exactly as the wide form: the drive's files are
    /// otherwise readable and writable.
    pub(super) fn chmod(
        &self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        name: u64,
        mode: u32,
    ) -> Outcome<i32> {
        let Some(Some(path)) = self.drive_name_resolved(memory, name)? else {
            return Ok(Err(Failed(-1, EINVAL)));
        };
        if drive.drive_chmod(&path, mode & 0x80 == 0) {
            Ok(Ok(0))
        } else {
            Ok(Err(Failed(-1, ENOENT)))
        }
    }

    /// `_wchmod`: the read-only bit of a file. 0, or -1 with `ENOENT` for a
    /// missing file, `EINVAL` for a null or rejected name. The other
    /// permission bits do not exist here: the drive's files are otherwise
    /// readable and writable.
    pub(super) fn chmod_wide(
        &self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        name: u64,
        mode: u32,
    ) -> Outcome<i32> {
        let Some(Some(path)) = self.drive_name_wide_resolved(memory, name)? else {
            return Ok(Err(Failed(-1, EINVAL)));
        };
        if drive.drive_chmod(&path, mode & 0x80 == 0) {
            Ok(Ok(0))
        } else {
            Ok(Err(Failed(-1, ENOENT)))
        }
    }

    /// `_wstat64i32`: the 48-byte stat block of mingw-w64. The drive knows
    /// sizes and the read-only mark; the times answer -1 because it has no
    /// time stamps, the ids answer 0, the link count 1. The mode is the
    /// regular-file or directory bit, read always, write unless read-only.
    pub(super) fn stat_wide(
        &self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
        name: u64,
        output: u64,
        size64: bool,
    ) -> Outcome<i32> {
        let Some(Some(path)) = self.drive_name_wide_resolved(memory, name)? else {
            return Ok(Err(Failed(-1, EINVAL)));
        };
        if output == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        };
        // `stat` follows symlinks exactly as Windows does: the block
        // answers what the target is, and a dangling link answers nothing.
        let path = drive.drive_follow(&path, true).unwrap_or(path);
        let entry = drive.drive_entry(&path);
        let (present, directory, size) = match entry {
            DriveEntry::File => (true, false, drive.drive_file_len(&path).unwrap_or(0)),
            DriveEntry::Directory => (true, true, 0),
            DriveEntry::Link | DriveEntry::Missing { .. } => (false, false, 0),
        };
        if !present {
            return Ok(Err(Failed(-1, ENOENT)));
        }
        let mut block = [0u8; 56];
        let readonly = drive.drive_is_readonly(&path);
        let mut mode: u16 = if directory { 0x4000 } else { 0x8000 } | 0x100;
        if !readonly {
            mode |= 0x80;
        }
        block[6..8].copy_from_slice(&mode.to_le_bytes());
        block[8..10].copy_from_slice(&1i16.to_le_bytes()); // st_nlink
        let (length, times) = if size64 {
            block[24..32].copy_from_slice(&size.to_le_bytes());
            (56, [32, 40, 48])
        } else {
            block[20..24].copy_from_slice(&(size as u32).to_le_bytes());
            (48, [24, 32, 40])
        };
        for slot in times {
            block[slot..slot + 8].copy_from_slice(&(-1i64).to_le_bytes());
        }
        memory
            .write_bytes(output, &block[..length])
            .map_err(fault)?;
        Ok(Ok(0))
    }

    /// `perror`: the message, a colon and a space when there is a message,
    /// then the text for `errno` and a newline, to `stderr`.
    pub(super) fn report(
        &mut self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        message: u64,
        errno: u32,
    ) -> Result<(), ExitReason> {
        let mut text = Vec::new();
        if message != 0 {
            text = c_string(memory, message, MAX_TRANSFER + 1).map_err(fault)?;
            if text.len() as u64 > MAX_TRANSFER {
                return Err(RUNTIME_LIMIT);
            }
        }
        if !text.is_empty() {
            text.extend_from_slice(b": ");
        }
        text.extend_from_slice(crt_files::error_text(errno).as_bytes());
        text.push(b'\n');
        self.write(drive, Stream::Error, &text).map(|_| ())
    }

    /// `_assert`: "Assertion failed: <expression>, file <file>, line <line>"
    /// and a newline on `stderr`, then the process ends with status 3. The
    /// CRT's abort would raise SIGABRT first; no signal handler can exist
    /// here, so the end is immediate. The debug dialog does not exist either:
    /// there is no one to answer it.
    pub(super) fn assert_failure(
        &mut self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        expression: u64,
        file: u64,
        line: u32,
    ) -> Result<(), ExitReason> {
        let read = |address| {
            if address == 0 {
                return Ok(Vec::new());
            }
            c_string(memory, address, MAX_TRANSFER + 1).map_err(fault)
        };
        let expression = read(expression)?;
        let file = read(file)?;
        let mut text = b"Assertion failed: ".to_vec();
        text.extend_from_slice(&expression);
        text.extend_from_slice(b", file ");
        text.extend_from_slice(&file);
        text.extend_from_slice(format!(", line {line}\n").as_bytes());
        // The write is best-effort: even a stderr that cannot take the
        // message does not stop the assertion from ending the process.
        let _ = self.write(drive, Stream::Error, &text)?;
        Err(ExitReason::ProcessExit(3))
    }
}
