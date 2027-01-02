impl StandardStreams {
    /// The streams a spawned child inherits: the descriptor wiring copies,
    /// so the pipes the parent created are the child's own, while the
    /// captured output starts empty for the parent to collect as the CRT
    /// recombines a child's console writes. The input copies its unread
    /// bytes: a console child's stdin is the same console's, and a pipe
    /// rewired onto descriptor 0 already bypasses it either way.
    /// The child's inherited pipe references count, as handle inheritance
    /// adds to the kernel object's count.
    /// `CreateProcess` standard wiring, forwarded to the descriptor table.
    pub(super) fn wire_handle_as_fd(&mut self, fd: u32, handle: u64) {
        self.opened.wire_handle_as_fd(fd, handle);
    }

    pub(super) fn count_inherited_pipe_references(
        &self,
        drive: &mut super::ObjectState,
        reserved_standard_handles: &[u64],
    ) {
        self.opened
            .count_inherited_pipe_references(drive, reserved_standard_handles);
    }

    /// The dead child's pipe ends close, as process exit closes its table.
    pub(super) fn close_pipe_ends_for_exit(&mut self, drive: &mut super::ObjectState) {
        self.opened.close_pipe_ends_for_exit(drive);
    }

    /// The positions a finished `_P_WAIT` child left behind, written back
    /// into the streams they were inherited from.
    pub(super) fn absorb_child_positions(&mut self, child: &StandardStreams) {
        self.opened.absorb_child_positions(&child.opened);
    }

    /// The process working directory, cloned: the kernel file surface
    /// resolves its own paths against it, exactly as Windows shares the
    /// one current directory between the CRT and the kernel.
    pub(super) fn working_directory(&self) -> String {
        self.cwd.clone()
    }

    /// The working directory by reference, for a caller that resolves
    /// within the borrow and needs no owned copy.
    pub(super) fn working_directory_ref(&self) -> &str {
        &self.cwd
    }

    /// `_chdir`'s replacement working directory, already validated against
    /// the drive's directories.
    pub(super) fn set_working_directory(&mut self, cwd: String) {
        self.cwd = cwd;
    }

    /// A guest file name as the drive stores it, resolved against the
    /// working directory first exactly as the CRT resolves relative paths
    /// on Windows: absolute input passes through unchanged, so a path the
    /// caller already resolved is safe to resolve again.
    pub(super) fn resolve_path(&self, name: &[u8]) -> Option<String> {
        let text = std::str::from_utf8(name).ok()?;
        // The readers hand over folded paths, so the folded entry point
        // takes the fast path for them and falls back to the CRT oracle
        // for a direct caller's raw name.
        let resolved = super::crt::resolve_directory_folded(&self.cwd, text);
        ObjectState::drive_path(resolved.as_bytes())
    }

    pub(super) fn inherit_for_spawn(&self) -> StandardStreams {
        StandardStreams {
            opened: self.opened.inherit_for_spawn(),
            input: Input {
                bytes: self.input.bytes[self.input.position..].to_vec(),
                orientation: self.input.orientation,
                eof: self.input.eof,
                ..Input::default()
            },
            cwd: self.cwd.clone(),
            ..StandardStreams::default()
        }
    }

    pub(super) fn output(&self) -> &[u8] {
        &self.output
    }

    pub(super) fn error(&self) -> &[u8] {
        &self.error
    }

    /// `__acrt_iob_func`: the `FILE` object of `stdin` (0), `stdout` (1) or
    /// `stderr` (2). The three are allocated together from the process heap
    /// on first use.
    pub(super) fn file(&mut self, memory: &mut GuestMemory, index: u32) -> Result<u64, ExitReason> {
        if index > 2 {
            return Err(RUNTIME_LIMIT);
        }
        let base = match self.files {
            Some(base) => base,
            None => {
                let base = memory
                    .map_heap_allocation(PROCESS_HEAP, (3 * FILE_BYTES) as usize)
                    .map_err(fault)?;
                // These standard streams use unbuffered output. Its two-byte
                // backing storage is the stream's own _charbuf field, while
                // the available count remains zero between operations.
                for stream in 0..3u64 {
                    let at = base + FILE_BYTES * stream;
                    memory.write_u64(at, at + 28).map_err(fault)?;
                    memory.write_u64(at + 8, at + 28).map_err(fault)?;
                    memory.write_u32(at + 32, 2).map_err(fault)?;
                    memory
                        .write_u32(at + 20, 0x2400 | if stream == 0 { 1 } else { 2 })
                        .map_err(fault)?;
                    memory.write_u32(at + 24, stream as u32).map_err(fault)?;
                }
                self.files = Some(base);
                base
            }
        };
        Ok(base + FILE_BYTES * u64::from(index))
    }

    /// PHOENIX CI: layout-aware stream fields.
    /// Return addresses, not values, in the UCRT accessor's base/ptr/count
    /// order. Opened streams retain the legacy unbuffered iobuf representation.
    pub(super) fn standard_buffer_fields(&self, file: u64) -> Result<[u64; 3], ExitReason> {
        if let Some(base) = self.files {
            if [0, FILE_BYTES, FILE_BYTES * 2].contains(&file.wrapping_sub(base)) {
                return Ok([file + 8, file, file + 16]);
            }
        }
        if self.opened.contains(file) || self.legacy_stream(file).is_some() {
            return Ok([file + 16, file, file + 8]);
        }
        Err(RUNTIME_LIMIT)
    }

    /// `__iob_func`: the legacy CRT's array of three 48-byte `_iobuf`
    /// objects, allocated once. The direction flag sits at offset 24 and the
    /// file descriptor at 28, as the mingw-w64 header fixes them; the buffer
    /// fields stay zero, so a legacy stream is unbuffered and every byte
    /// goes through `_filbuf`/`_flsbuf`, exactly as on Windows.
    pub(super) fn materialize_legacy_files(
        &mut self,
        memory: &mut GuestMemory,
    ) -> Result<u64, ExitReason> {
        if let Some(base) = self.legacy_files {
            return Ok(base);
        }
        let base = memory
            .map_heap_allocation(PROCESS_HEAP, 3 * LEGACY_FILE_BYTES as usize)
            .map_err(fault)?;
        for index in 0..3u64 {
            let entry = base + LEGACY_FILE_BYTES * index;
            let flags: u32 = if index == 0 { 1 } else { 2 }; // _IOREAD / _IOWRT
            memory.write_u32(entry + 24, flags).map_err(fault)?;
            memory.write_u32(entry + 28, index as u32).map_err(fault)?;
        }
        self.legacy_files = Some(base);
        Ok(base)
    }

    /// The standard stream a pointer into the legacy `__iob_func` array is,
    /// when it is exactly one of the three objects.
    fn legacy_stream(&self, file: u64) -> Option<Stream> {
        let base = self.legacy_files?;
        let offset = file.wrapping_sub(base);
        if offset % LEGACY_FILE_BYTES != 0 {
            return None;
        }
        match offset / LEGACY_FILE_BYTES {
            0 => Some(Stream::Input),
            1 => Some(Stream::Output),
            2 => Some(Stream::Error),
            _ => None,
        }
    }

    /// Which stream a non-null `FILE*` is: a standard stream, or one `fopen`
    /// returned. Any other pointer is no stream.
    fn stream(&self, file: u64) -> Result<Stream, ExitReason> {
        match self.files.map(|base| file.wrapping_sub(base)) {
            Some(0) => Ok(Stream::Input),
            Some(offset) if offset == FILE_BYTES => Ok(Stream::Output),
            Some(offset) if offset == 2 * FILE_BYTES => Ok(Stream::Error),
            _ if self.opened.contains(file) => Ok(Stream::File(file)),
            _ => self.legacy_stream(file).ok_or(RUNTIME_LIMIT),
        }
    }

    /// A stream that may be written. Writing `stdin` is not modelled.
    fn writable(&self, file: u64) -> Result<Stream, ExitReason> {
        match self.stream(file)? {
            Stream::Input => Err(RUNTIME_LIMIT),
            stream => Ok(stream),
        }
    }

    /// Write to a stream. A standard stream is captured in text mode: each
    /// line feed becomes a carriage return and a line feed. A file stream can
    /// fail, with the `errno` value in the inner result and nothing written.
    fn write(
        &mut self,
        drive: &mut ObjectState,
        stream: Stream,
        bytes: &[u8],
    ) -> Result<Result<(), u32>, ExitReason> {
        // A closed standard descriptor fails every later write, as on
        // Windows after `_close` of it succeeds.
        let mark = match stream {
            Stream::Output => Some(1),
            Stream::Error => Some(2),
            _ => None,
        };
        if mark.is_some_and(|fd| self.opened.closed[fd]) {
            return Ok(Err(EBADF));
        }
        // A standard stream writes through its descriptor, exactly as the
        // CRT's streams write through 1 and 2: when the table carries the
        // number - a redirection `_dup2` put it there - the ordinary
        // descriptor machinery answers rather than the captured output.
        if let Some(fd) = mark
            && self.opened.has_descriptor(fd as u32)
            && self.opened.standard_terminal(fd as u32).is_none()
        {
            return Ok(self.opened.descriptor_write(drive, fd as u32, bytes));
        }
        let orientation = match stream {
            Stream::Output => &mut self.output_orientation,
            Stream::Error => &mut self.error_orientation,
            Stream::Input => return Err(RUNTIME_LIMIT),
            Stream::File(file) => return Ok(self.opened.write(drive, file, bytes)),
        };
        if *orientation == 0 {
            *orientation = 1;
        }
        // A byte write on a wide-oriented output writes nothing, as the CRT
        // answers the conflict.
        if *orientation == 2 {
            return Ok(Err(EBADF));
        }
        let captured = match stream {
            Stream::Output => &mut self.output,
            Stream::Error => &mut self.error,
            Stream::Input | Stream::File(_) => unreachable!(),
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
        Ok(Ok(()))
    }

    /// `__stdio_common_vfprintf`. Returns the number of characters written,
    /// before the text-mode replacement.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn print(
        &mut self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        options: u64,
        file: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        // A null stream or format: the function returns -1 and sets errno.
        if file == 0 || format == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        let stream = self.writable(file)?;
        let text = match formatted(memory, options, format, locale, arguments, false)? {
            // Xenora's choice for when execution continues after the invalid
            // parameter handler: nothing is written and the result is that of
            // a null format.
            Formatted::Invalid => return Ok(Err(Failed(-1, EINVAL))),
            Formatted::EncodingPartial(_) | Formatted::Encoding => {
                return Ok(Err(Failed(-1, EILSEQ)));
            }
            Formatted::EncodingCharacter => return Ok(Err(Failed(0, EILSEQ))),
            Formatted::Text(text) => text,
        };
        // "A negative value if an output error occurs."
        Ok(match self.write(drive, stream, &text)? {
            Ok(()) => Ok(text.len() as i32),
            Err(errno) => Err(Failed(-1, errno)),
        })
    }

    /// Write already formatted text to a stream the way `fprintf` does:
    /// the character count, or -1 with the errno of the failed write.
    pub(super) fn write_formatted(
        &mut self,
        drive: &mut ObjectState,
        file: u64,
        text: &[u8],
    ) -> Outcome<i32> {
        let stream = self.writable(file)?;
        Ok(match self.write(drive, stream, text)? {
            Ok(()) => Ok(text.len() as i32),
            Err(errno) => Err(Failed(-1, errno)),
        })
    }

    /// `putchar`: `fputc` to `stdout`. Returns the character, or `EOF` with
    /// `errno` set.
    pub(super) fn put_character_stdout(
        &mut self,
        drive: &mut ObjectState,
        character: i32,
    ) -> Outcome<i32> {
        let byte = [character as u8];
        Ok(match self.write(drive, Stream::Output, &byte)? {
            Ok(()) => Ok(i32::from(character as u8)),
            Err(errno) => Err(Failed(-1, errno)),
        })
    }

    /// `puts`: the string and a newline to `stdout`. Returns a nonnegative
    /// value (zero here), or `EOF` with `errno` set.
    pub(super) fn put_line_stdout(
        &mut self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        text: u64,
    ) -> Outcome<i32> {
        if text == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        let mut bytes = c_string(memory, text, MAX_TRANSFER + 1).map_err(fault)?;
        if bytes.len() as u64 > MAX_TRANSFER {
            return Err(RUNTIME_LIMIT);
        }
        bytes.push(b'\n');
        Ok(match self.write(drive, Stream::Output, &bytes)? {
            Ok(()) => Ok(0),
            Err(errno) => Err(Failed(-1, errno)),
        })
    }

    /// `fwrite`. Returns the number of whole items written.
    pub(super) fn write_items(
        &mut self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        buffer: u64,
        size: u64,
        count: u64,
        file: u64,
    ) -> Outcome<u64> {
        if buffer == 0 || file == 0 {
            return Ok(Err(Failed(0, EINVAL)));
        }
        let stream = self.writable(file)?;
        let Some(length) = size
            .checked_mul(count)
            .filter(|bytes| *bytes <= MAX_TRANSFER)
        else {
            return Err(RUNTIME_LIMIT);
        };
        if length == 0 {
            return Ok(Ok(0));
        }
        let mut bytes = vec![0; length as usize];
        memory.read_bytes(buffer, &mut bytes).map_err(fault)?;
        // Fewer items than `count` means an error. A failed write here
        // writes none of them.
        Ok(match self.write(drive, stream, &bytes)? {
            Ok(()) => Ok(count),
            Err(errno) => Err(Failed(0, errno)),
        })
    }

    /// `fputs`. Writes the string without its terminator and returns a
    /// nonnegative value, here 0; `EOF` is -1.
    pub(super) fn put_string(
        &mut self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        text: u64,
        file: u64,
    ) -> Outcome<i32> {
        if text == 0 || file == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        let stream = self.writable(file)?;
        let bytes = c_string(memory, text, MAX_TRANSFER + 1).map_err(fault)?;
        if bytes.len() as u64 > MAX_TRANSFER {
            return Err(RUNTIME_LIMIT);
        }
        Ok(match self.write(drive, stream, &bytes)? {
            Ok(()) => Ok(0),
            Err(errno) => Err(Failed(-1, errno)),
        })
    }

    /// `fputc`. Writes the character converted to `unsigned char` to the
    /// stream and returns it, or `EOF` with `errno` set.
    pub(super) fn put_character(
        &mut self,
        drive: &mut ObjectState,
        character: i32,
        file: u64,
    ) -> Outcome<i32> {
        if file == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        let stream = self.writable(file)?;
        let byte = [character as u8];
        Ok(match self.write(drive, stream, &byte)? {
            Ok(()) => Ok(i32::from(character as u8)),
            Err(errno) => Err(Failed(-1, errno)),
        })
    }

    /// `fread`. Reads up to `count` items of `size` bytes from the stream
    /// and returns how many whole items it read, which is fewer at the end
    /// of the file or when a read fails — not an error of its own, so the
    /// indicators separate the two, as the documentation asks. A null buffer
    /// or stream is `EINVAL` with a return of 0. More than this runtime
    /// transfers at once stops the guest, as for `fwrite`.
    /// Bytes of the standard input, honoring a redirection: when fd 0 was
    /// duplicated onto a pipe or file the stream reads what the descriptor
    /// names, as the CRT's stdin is backed by its descriptor. The captured
    /// input bytes answer only while fd 0 is the console's own.
    fn input_bytes(&mut self, drive: &ObjectState, count: usize) -> Result<Vec<u8>, u32> {
        if self.opened.has_descriptor(0) {
            return self.opened.descriptor_read(drive, 0, count);
        }
        Ok(self.input.take_stdio(count))
    }

    /// Raw bytes of the captured standard input for the Win32 handle layer:
    /// `ReadFile` on the console input handle reads exactly what the CRT
    /// streams would, since both name the same device.
    pub(super) fn stdin_bytes(&mut self, count: usize) -> Vec<u8> {
        self.input.take_stdio(count)
    }

    pub(super) fn read_items(
        &mut self,
        memory: &mut GuestMemory,
        drive: &ObjectState,
        buffer: u64,
        size: u64,
        count: u64,
        file: u64,
    ) -> Outcome<u64> {
        if buffer == 0 || file == 0 {
            return Ok(Err(Failed(0, EINVAL)));
        }
        let stream = self.stream(file)?;
        let Some(length) = size
            .checked_mul(count)
            .filter(|bytes| *bytes <= MAX_TRANSFER)
        else {
            return Err(RUNTIME_LIMIT);
        };
        if length == 0 {
            return Ok(Ok(0));
        }
        let bytes = match stream {
            Stream::Input => {
                if self.opened.closed[0] || !self.input.orient(false) {
                    return Ok(Err(Failed(0, EBADF)));
                }
                match self.input_bytes(drive, length as usize) {
                    Ok(bytes) => bytes,
                    Err(errno) => return Ok(Err(Failed(0, errno))),
                }
            }
            Stream::File(file) => match self.opened.read_stream_bytes(drive, file, length as usize)
            {
                Ok(bytes) => {
                    // A short read means the end of the file, as nothing
                    // else shortens it here; the indicator separates it
                    // from an error, which is what `feof` is for.
                    if bytes.len() < length as usize {
                        self.opened.note_end_of_file(file);
                    }
                    bytes
                }
                Err(errno) => return Ok(Err(Failed(0, errno))),
            },
            _ => return Ok(Err(Failed(0, EBADF))),
        };
        if bytes.is_empty() {
            return Ok(Ok(0));
        }
        memory.write_bytes(buffer, &bytes).map_err(fault)?;
        // Only whole items count, and the bytes of a partial one stay in
        // the buffer, as the CRT leaves them.
        Ok(Ok((bytes.len() as u64) / size.max(1)))
    }

    /// `fgetc`. The next byte of the stream as `unsigned char`, or `EOF` at
    /// the end of the file. A null stream is `EINVAL` with a return of
    /// `EOF`; reading a stream open for writing is `EBADF`.
    pub(super) fn read_character_file(&mut self, drive: &ObjectState, file: u64) -> Outcome<i32> {
        if file == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        match self.stream(file)? {
            Stream::Input => {
                if self.opened.closed[0] {
                    return Ok(Err(Failed(-1, EBADF)));
                }
                if self.opened.has_descriptor(0) {
                    return match self.opened.descriptor_read(drive, 0, 1) {
                        Ok(bytes) if !bytes.is_empty() => Ok(Ok(i32::from(bytes[0]))),
                        Ok(_) => Ok(Ok(-1)),
                        Err(errno) => Ok(Err(Failed(-1, errno))),
                    };
                }
                Ok(Ok(match self.input.character() {
                    Some(byte) => i32::from(byte),
                    None => -1,
                }))
            }
            Stream::File(file) => match self.opened.read_stream_bytes(drive, file, 1) {
                Ok(bytes) if !bytes.is_empty() => Ok(Ok(i32::from(bytes[0]))),
                Ok(_) => {
                    self.opened.note_end_of_file(file);
                    Ok(Ok(-1))
                }
                Err(errno) => Ok(Err(Failed(-1, errno))),
            },
            _ => Ok(Err(Failed(-1, EBADF))),
        }
    }

    /// `__stdio_common_vfscanf` and its secure variant read a byte-oriented
    /// stream. The cursor follows input actually consumed and a read that
    /// meets end-of-file sets the existing indicator.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn scan(
        &mut self,
        memory: &mut GuestMemory,
        drive: &ObjectState,
        options: u64,
        file: u64,
        format: u64,
        locale: u64,
        arguments: u64,
    ) -> Outcome<i32> {
        use super::crt_scan::{Bytes, EOF, Request};
        if file == 0 || format == 0 {
            return Ok(Err(Failed(EOF, EINVAL)));
        }
        let stream = self.stream(file)?;
        let request = Request::read(memory, options, format, locale)?;
        let scanned = match stream {
            Stream::Input => {
                if self.opened.closed[0] || !self.input.orient(false) {
                    return Ok(Err(Failed(EOF, EBADF)));
                }
                // The hosted input has already had its CRLFs translated.
                let mut source = InputScan {
                    bytes: &self.input.bytes,
                    position: self.input.position,
                    pushback: self.input.pushback,
                };
                let pending = request.scan(memory, &mut source, arguments);
                let scanned = pending.finish(memory)?;
                self.input.position = source.position;
                self.input.pushback = source.pushback;
                self.input.read_from_stdio |= scanned.consumed != 0;
                self.input.eof |= scanned.met_end;
                scanned
            }
            Stream::File(file) => {
                let (bytes, start, text) = match self.opened.reading(drive, file) {
                    Ok(reading) => reading,
                    Err(errno) => return Ok(Err(Failed(EOF, errno))),
                };
                let mut source = Bytes {
                    bytes: &bytes,
                    at: start,
                    text,
                };
                let pending = request.scan(memory, &mut source, arguments);
                let scanned = pending.finish(memory)?;
                self.opened
                    .finish_scan(file, source.at - start, scanned.met_end);
                scanned
            }
            Stream::Output | Stream::Error => return Ok(Err(Failed(EOF, EBADF))),
        };
        Ok(Ok(scanned.result))
    }

    /// `rewind`: back to the start of the stream, clearing the end-of-file
    /// and error indicators as the documentation requires, which is what
    /// separates it from a bare `fseek` to zero. A standard stream, which
    /// seeking already refuses, is not modelled.
    pub(super) fn rewind_file(&mut self, drive: &ObjectState, file: u64) -> Outcome<()> {
        if file == 0 {
            return Ok(Err(Failed((), EINVAL)));
        }
        match self.stream(file)? {
            Stream::File(file) => match self.opened.seek(drive, file, 0, 0) {
                Ok(()) => {
                    self.opened.clear_errors(file);
                    Ok(Ok(()))
                }
                Err(errno) => Ok(Err(Failed((), errno))),
            },
            _ => Err(RUNTIME_LIMIT),
        }
    }

    /// `_lock_file` and `_unlock_file`. The lock itself does nothing, and
    /// that is a consequence of the execution model rather than a swallowed
    /// error: Xenora's guest scheduler runs one guest thread at a time, so
    /// two guest threads can never hold the same stream at once.
    pub(super) fn lock(&self, file: u64) -> Outcome<i32> {
        if file == 0 {
            return Ok(Err(Failed(-1, EBADF)));
        }
        // A pointer that is no stream is not modelled.
        self.stream(file)?;
        Ok(Ok(0))
    }

    /// A guest block of at least `size` bytes that a service writes into.
    /// The same block is used again until a larger one is needed.
    pub(super) fn message_block(
        &mut self,
        memory: &mut GuestMemory,
        size: u64,
    ) -> Result<u64, ExitReason> {
        if let Some((address, capacity)) = self.scratch.message
            && capacity >= size
        {
            return Ok(address);
        }
        let address = memory
            .map_heap_allocation(PROCESS_HEAP, size.max(1) as usize)
            .map_err(fault)?;
        self.scratch.message = Some((address, size));
        Ok(address)
    }

    /// The guest block `localeconv` returns. It is filled once and stays.
    pub(super) fn locale_block(
        &mut self,
        memory: &mut GuestMemory,
        size: u64,
    ) -> Result<u64, ExitReason> {
        match self.scratch.locale {
            Some(address) => Ok(address),
            None => {
                let address = memory
                    .map_heap_allocation(PROCESS_HEAP, size.max(1) as usize)
                    .map_err(fault)?;
                self.scratch.locale = Some(address);
                Ok(address)
            }
        }
    }

    /// `getchar`: one character from the standard input, or `EOF` at the
    /// end. Text mode is applied when the input is supplied, so a character
    /// here is already after the replacement.
    pub(super) fn character_stdin(&mut self) -> i32 {
        if self.opened.closed[0] || !self.input.orient(false) {
            return -1;
        }
        match self.input.character() {
            Some(byte) => i32::from(byte),
            None => -1,
        }
    }

    /// `_open`. The descriptor, or -1 with `errno`. The wide text modes
    /// `_O_WTEXT`, `_O_U16TEXT` and `_O_U8TEXT` are not modelled and stop
    /// the guest; the hint bits (`_O_NOINHERIT`, `_O_SEQUENTIAL`,
    /// `_O_RANDOM`, `_O_SHORT_LIVED`) change nothing and are accepted.
    pub(super) fn open_descriptor(
        &mut self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        name: u64,
        flags: u32,
        default_binary: bool,
        wide: bool,
    ) -> Outcome<i32> {
        if name == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        if flags & 0x7_0000 != 0 {
            return Err(RUNTIME_LIMIT);
        }
        let path = if wide {
            self.drive_name_wide_resolved(memory, name)?
        } else {
            self.drive_name_resolved(memory, name)?
        };
        let Some(Some(resolved)) = path else {
            return Ok(Err(Failed(-1, EINVAL)));
        };
        Ok(self
            .opened
            .open_descriptor(drive, resolved.as_bytes(), flags, default_binary)
            .map(|fd| fd as i32)
            .map_err(|errno| Failed(-1, errno)))
    }

    /// `_close`. 0, or -1 with `EBADF` for a descriptor that is not open.
    /// Closing a standard descriptor is not modelled and stops the guest.
    /// `_locking`: byte-range locks over the descriptor stream's current
    /// position. See the table's `lock_range` for the contract.
    pub(super) fn lock_descriptor(&mut self, fd: i32, mode: i32, nbytes: i32) -> Outcome<i32> {
        if fd < 0 || nbytes < 0 {
            return Ok(Err(Failed(-1, EBADF)));
        }
        Ok(
            match self
                .opened
                .lock_range(fd as u32, mode as u32, nbytes as u32)
            {
                Ok(()) => Ok(0),
                Err(errno) => Err(Failed(-1, errno)),
            },
        )
    }

    /// `_commit`: the hosted drive is the storage, so a valid file-backed
    /// descriptor has nothing to flush and answers success.
    pub(super) fn commit_descriptor(&mut self, fd: i32) -> Outcome<i32> {
        if fd < 0 {
            return Ok(Err(Failed(-1, EBADF)));
        }
        Ok(match self.opened.commit_descriptor(fd as u32) {
            Ok(()) => Ok(0),
            Err(errno) => Err(Failed(-1, errno)),
        })
    }

    pub(super) fn close_descriptor(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
        fd: i32,
    ) -> Outcome<i32> {
        if fd < 0 {
            return Ok(Err(Failed(-1, EBADF)));
        }
        // A standard descriptor the table carries closes through the
        // ordinary machinery: `_dup2` put it there, and closing it is
        // closing the duplication. One the table does not carry is the
        // standard stream itself, which closes as on Windows - the CRT does
        // not reserve them - and every later operation on it fails with
        // EBADF. A second close has nothing to close and fails.
        let closed = if fd < 3 && !self.opened.has_descriptor(fd as u32) {
            !self.opened.closed[fd as usize]
        } else {
            self.opened.descriptor_close(memory, drive, fd as u32)
        };
        if closed && fd < 3 {
            self.opened.closed[fd as usize] = true;
            if fd == 0 {
                self.input.reset_pushback();
            }
        }
        Ok(if closed {
            Ok(0)
        } else {
            Err(Failed(-1, EBADF))
        })
    }

    /// `_read`. The byte count, or -1 with `errno`. Reading the standard
    /// input consumes what the host supplied; the output descriptors
    /// cannot be read. A buffer it cannot write stops the guest with a
    /// fault.
    pub(super) fn read_descriptor(
        &mut self,
        memory: &mut GuestMemory,
        drive: &ObjectState,
        fd: i32,
        buffer: u64,
        count: u32,
    ) -> Outcome<i32> {
        if buffer == 0 && count != 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        if fd < 0 || count as u64 > MAX_TRANSFER {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        // A duplication of a standard descriptor answers as the standard
        // stream itself, from whatever descriptor number it hangs on.
        if fd >= 0
            && let Some(n) = self.opened.standard_terminal(fd as u32)
        {
            if n != 0 {
                return Ok(Err(Failed(-1, EBADF)));
            }
            let bytes = self.input.take((count as usize).min(1 << 20));
            memory.write_bytes(buffer, &bytes).map_err(fault)?;
            return Ok(Ok(bytes.len() as i32));
        }
        let rewired = (0..3).contains(&fd) && self.opened.has_descriptor(fd as u32);
        let bytes = match fd {
            0 if !rewired && self.opened.closed[0] => return Ok(Err(Failed(-1, EBADF))),
            0 if !rewired => self.input.take((count as usize).min(1 << 20)),
            1 | 2 if !rewired => return Ok(Err(Failed(-1, EBADF))),
            // Pipe ends are wrapped kernel handles: the drain in
            // `descriptor_read` answers what the pipe holds, empty once the
            // write side is done - which in the synchronous process world is
            // the end-of-file a blocked read would reach, since no suspended
            // process can write while this one runs.
            _ => match self
                .opened
                .descriptor_read(drive, fd as u32, count as usize)
            {
                Ok(bytes) => bytes,
                Err(errno) => return Ok(Err(Failed(-1, errno))),
            },
        };
        memory.write_bytes(buffer, &bytes).map_err(fault)?;
        Ok(Ok(bytes.len() as i32))
    }

    /// `_write`. The byte count, or -1 with `errno`. The standard output
    /// and error descriptors write to the captured streams; the input
    /// descriptor cannot be written.
    pub(super) fn write_descriptor(
        &mut self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        fd: i32,
        buffer: u64,
        count: u32,
    ) -> Outcome<i32> {
        if buffer == 0 && count != 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        if fd < 0 || count as u64 > MAX_TRANSFER {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        let mut bytes = vec![0; count as usize];
        memory.read_bytes(buffer, &mut bytes).map_err(fault)?;
        // A duplication of a standard descriptor answers as the standard
        // stream itself, from whatever descriptor number it hangs on.
        if fd >= 0
            && let Some(n) = self.opened.standard_terminal(fd as u32)
        {
            let result = match n {
                0 => Err(EBADF),
                1 => self.write(drive, Stream::Output, &bytes)?,
                _ => self.write(drive, Stream::Error, &bytes)?,
            };
            return Ok(match result {
                Ok(()) => Ok(count as i32),
                Err(errno) => Err(Failed(-1, errno)),
            });
        }
        // A standard descriptor the table carries is no standard stream
        // anymore: `_dup2` rewired it, and the ordinary descriptor machinery
        // answers for it exactly as the CRT's table does.
        let rewired = (0..3).contains(&fd) && self.opened.has_descriptor(fd as u32);
        let result = match fd {
            0 if !rewired => Err(EBADF),
            1 if !rewired && self.opened.closed[1] => Err(EBADF),
            2 if !rewired && self.opened.closed[2] => Err(EBADF),
            1 if !rewired => self.write(drive, Stream::Output, &bytes)?,
            2 if !rewired => self.write(drive, Stream::Error, &bytes)?,
            _ => match self.opened.descriptor_write(drive, fd as u32, &bytes) {
                Ok(()) => Ok(()),
                Err(errno) => Err(errno),
            },
        };
        Ok(match result {
            Ok(()) => Ok(count as i32),
            Err(errno) => Err(Failed(-1, errno)),
        })
    }

    /// `_lseek`. The new position, or -1 with `errno`. The standard
    /// descriptors cannot be sought.
    pub(super) fn seek_descriptor(
        &mut self,
        drive: &ObjectState,
        fd: i32,
        offset: i32,
        origin: i32,
    ) -> Outcome<i32> {
        if fd < 0 {
            return Ok(Err(Failed(-1, EBADF)));
        }
        if fd < 3 && !self.opened.has_descriptor(fd as u32) {
            return Ok(Err(Failed(-1, EBADF)));
        }
        Ok(self
            .opened
            .descriptor_seek(drive, fd as u32, offset, origin as u32)
            .map(|position| position as i32)
            .map_err(|errno| Failed(-1, errno)))
    }
    /// `_lseeki64` (#459). The 64-bit form of the seek above: positions no
    /// 32-bit `long` need hold, the same rejection of the standard
    /// descriptors.
    pub(super) fn seek_descriptor64(
        &mut self,
        drive: &ObjectState,
        fd: i32,
        offset: i64,
        origin: i32,
    ) -> Outcome<i64> {
        if fd < 3 && !self.opened.has_descriptor(fd as u32) {
            return Ok(Err(Failed(-1, EBADF)));
        }
        if origin < 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        Ok(self
            .opened
            .descriptor_seek64(drive, fd as u32, offset, origin as u32)
            .map_err(|errno| Failed(-1, errno)))
    }

    /// `_telli64` (#459): the descriptor's position, a seek of zero from the
    /// current one, with the same rejection of the standard descriptors.
    pub(super) fn tell_descriptor64(&mut self, drive: &ObjectState, fd: i32) -> Outcome<i64> {
        self.seek_descriptor64(drive, fd, 0, 1)
    }

    /// `_creat` is `_open` with exactly `_O_WRONLY | _O_CREAT | _O_TRUNC`, as
    /// the CRT documents it; the permission argument does not act on a drive
    /// without permission bits.
    pub(super) fn create_descriptor(
        &mut self,
        memory: &GuestMemory,
        drive: &mut ObjectState,
        name: u64,
        default_binary: bool,
    ) -> Outcome<i32> {
        self.open_descriptor(memory, drive, name, 1 | 0x100 | 0x200, default_binary, false)
    }

    /// `_mktemp` rewrites the trailing `X` characters of its template into a
    /// name no file of the drive carries, as the CRT rewrites them: a letter
    /// then digits of a counter. Null answers null with `EINVAL` when the
    /// template carries no `X`.
    pub(super) fn make_temporary_name(
        &mut self,
        memory: &mut GuestMemory,
        drive: &ObjectState,
        template: u64,
    ) -> Outcome<u64> {
        if template == 0 {
            return Ok(Err(Failed(0, EINVAL)));
        }
        let bytes = c_string(memory, template, MAX_NAME + 1).map_err(fault)?;
        let xs = bytes.iter().rev().take_while(|&&b| b == b'X').count();
        if xs == 0 || bytes.len() as u64 > MAX_NAME {
            return Ok(Err(Failed(0, EINVAL)));
        }
        let mut name = bytes.clone();
        let stem = name.len() - xs;
        let per_letter = 10_u32.pow((xs - 1) as u32);
        for attempt in 0..26_u32 * per_letter {
            let letter = b'a' + (attempt / per_letter) as u8;
            let digits = format!("{:0width$}", attempt % per_letter, width = xs - 1);
            name.truncate(stem);
            name.push(letter);
            name.extend_from_slice(digits.as_bytes());
            if ObjectState::drive_path(&name)
                .is_some_and(|path| matches!(drive.drive_entry(&path), DriveEntry::Missing { .. }))
            {
                memory
                    .write_bytes(template, &name)
                    .and_then(|()| memory.write_u8(template + name.len() as u64, 0))
                    .map_err(fault)?;
                return Ok(Ok(template));
            }
        }
        Ok(Err(Failed(0, EEXIST)))
    }

    /// `_fstat64` fills the 56-byte legacy structure the mingw header fixes:
    /// device, inode and times are zero — the drive carries none — the mode
    /// is a regular file the CRT reports readable and writable, and the size
    /// is the file's length. The offsets are the ones the cross-compiler
    /// confirms: dev 0, ino 4, mode 6, nlink 8, uid 10, gid 12, rdev 16,
    /// size 24, the three times at 32, 40 and 48.
    pub(super) fn stat_descriptor64(
        &mut self,
        memory: &mut GuestMemory,
        drive: &ObjectState,
        fd: i32,
        buffer: u64,
    ) -> Outcome<i32> {
        if fd < 0 || buffer == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        let (length, kind) = match self.opened.descriptor_stat(drive, fd as u32) {
            Ok(stat) => stat,
            Err(errno) => return Ok(Err(Failed(-1, errno))),
        };
        let mut stat = [0u8; 56];
        stat[6..8].copy_from_slice(&(kind | 0o666).to_le_bytes());
        stat[8..10].copy_from_slice(&1_i16.to_le_bytes()); // one link
        stat[24..32].copy_from_slice(&length.to_le_bytes());
        memory.write_bytes(buffer, &stat).map_err(fault)?;
        Ok(Ok(0))
    }

    /// `_pipe` answers the two descriptors through the caller's array.
    pub(super) fn pipe_create(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut super::ObjectState,
        fds: u64,
    ) -> Outcome<i32> {
        if fds == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        match self.opened.pipe_create(drive) {
            Ok((read, write)) => {
                memory
                    .write_u32(fds, read)
                    .and_then(|()| memory.write_u32(fds + 4, write))
                    .map_err(fault)?;
                Ok(Ok(0))
            }
            Err(errno) => Ok(Err(Failed(-1, errno))),
        }
    }

    /// `_fdopen`: the descriptor becomes the stream's, and the mode string
    /// only has to parse — matching it against the descriptor's access is the
    /// caller's business, as the CRT leaves it undefined.
    pub(super) fn fdopen_stream(
        &mut self,
        memory: &mut GuestMemory,
        drive: &ObjectState,
        fd: i32,
        mode: u64,
    ) -> Outcome<u64> {
        if fd < 0 || mode == 0 {
            return Ok(Err(Failed(0, EINVAL)));
        }
        let bytes = c_string(memory, mode, 16).map_err(fault)?;
        let Some(parsed) = crt_files::parse_mode(&bytes, false) else {
            return Ok(Err(Failed(0, EINVAL)));
        };
        Ok(self
            .opened
            .fdopen_stream(memory, drive, fd as u32, parsed.text)
            .map_err(|errno| Failed(0, errno)))
    }

    /// `_dup` and `_dup2` (#459). The duplication shares the file position,
    /// as the CRT's does; the standard descriptors duplicate as any other.
    pub(super) fn duplicate_descriptor(&mut self, fd: i32) -> Outcome<i32> {
        if fd < 0 {
            return Ok(Err(Failed(-1, EBADF)));
        }
        Ok(self
            .opened
            .descriptor_duplicate(fd as u32)
            .map(|fd| fd as i32)
            .map_err(|errno| Failed(-1, errno)))
    }

    pub(super) fn duplicate_descriptor2(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
        fd: i32,
        target: i32,
    ) -> Outcome<i32> {
        if fd < 0 || target < 0 {
            return Ok(Err(Failed(-1, EBADF)));
        }
        let result = self
            .opened
            .descriptor_duplicate2(memory, drive, fd as u32, target as u32)
            .map(|fd| fd as i32)
            .map_err(|errno| Failed(-1, errno));
        if result.is_ok() && target == 0 && fd != target {
            self.input.reset_pushback();
        }
        Ok(result)
    }

    /// `_setmode` (#459): the text or binary translation of the descriptor's
    /// stream, answering the previous one. The hosted streams are
    /// byte-oriented, so the wide forms are `EINVAL` here, and a descriptor
    /// that is not open is `EBADF`.
    pub(super) fn set_descriptor_mode(&mut self, fd: i32, mode: i32) -> Outcome<i32> {
        if fd < 0 {
            return Ok(Err(Failed(-1, EBADF)));
        }
        Ok(self
            .opened
            .descriptor_set_mode(fd as u32, mode as u32)
            .map(|previous| previous as i32)
            .map_err(|errno| Failed(-1, errno)))
    }

    /// The pipe backing of a `_fdopen` pipe stream, for the deferred-child
    /// trigger in crt.rs.
    pub(super) fn stream_pipe(
        &self,
        file: u64,
    ) -> Option<(
        std::sync::Arc<std::sync::Mutex<super::files::PipeState>>,
        bool,
    )> {
        self.opened.stream_pipe(file)
    }

    /// The stream a shared descriptor reads through, for the same trigger.
    pub(super) fn shared_file_of(&self, fd: u32) -> Option<u64> {
        self.opened.shared_file_of(fd)
    }

    /// `_fileno`. The descriptor of a stream: 0, 1 or 2 for the standard
    /// ones, a shared descriptor for one `fopen` returned. -1 with
    /// `EINVAL` for a null stream; a pointer that is no stream stops the
    /// guest.
    pub(super) fn descriptor_of(&mut self, file: u64) -> Outcome<i32> {
        if file == 0 {
            return Ok(Err(Failed(-1, EINVAL)));
        }
        Ok(match self.stream(file)? {
            Stream::Input => Ok(0),
            Stream::Output => Ok(1),
            Stream::Error => Ok(2),
            Stream::File(file) => self
                .opened
                .descriptor_of(file)
                .map(|fd| fd as i32)
                .map_err(|errno| Failed(-1, errno)),
        })
    }

    /// `_isatty`. Nothing here is a character device: the standard input is
    /// what the host supplied and the output is captured, so the answer is
    /// always 0. An invalid descriptor is 0 with `EBADF` in errno.
    pub(super) fn is_terminal(&mut self, fd: i32) -> Outcome<i32> {
        if fd < 0 {
            return Ok(Err(Failed(0, EBADF)));
        }
        if fd < 3 {
            if self.opened.closed[fd as usize] && !self.opened.has_descriptor(fd as u32) {
                return Ok(Err(Failed(0, EBADF)));
            }
            return Ok(Ok(0));
        }
        Ok(if self.opened.has_descriptor(fd as u32) {
            Ok(0)
        } else {
            Err(Failed(0, EBADF))
        })
    }

    /// `ungetc`. The byte pushed, or -1 with `EBADF` for a stream that is
    /// not open and readable in the byte orientation. EOF in is EOF out
    /// with nothing done, as ISO C 7.21.7.10 says.
    pub(super) fn ungetc(&mut self, c: i32, file: u64) -> Outcome<i32> {
        if c == -1 {
            return Ok(Ok(-1));
        }
        let byte = c as u8;
        if self
            .stream(file)
            .is_ok_and(|stream| stream == Stream::Input)
        {
            if self.opened.closed[0] || self.opened.has_descriptor(0) || self.input.orientation == 2
            {
                return Ok(Err(Failed(-1, EBADF)));
            }
            if !self.input.read_from_stdio || self.input.pushback.is_some() {
                return Ok(Ok(-1));
            }
            self.input.orient(false);
            self.input.pushback = Some(byte);
            self.input.eof = false;
            return Ok(Ok(i32::from(byte)));
        }
        Ok(match self.opened.ungetc_byte(file, byte) {
            std::result::Result::Ok(()) => Ok(i32::from(byte)),
            std::result::Result::Err(errno) => Err(Failed(-1, errno)),
        })
    }

    /// The kernel handle a descriptor wraps, when it wraps one: a pure
    /// lookup for the deferred-child plumbing, as `descriptor_kernel_handle`.
    pub(super) fn descriptor_kernel_handle(&self, fd: u32) -> Option<u64> {
        self.opened.descriptor_kernel_handle(fd)
    }

    /// `_open_osfhandle`: the descriptor number wrapping the kernel handle,
    /// which the CRT takes ownership of. -1 with `EBADF` for a handle that
    /// is no kernel pipe end — the only object this interop knows.
    pub(super) fn open_osfhandle(&mut self, drive: &ObjectState, handle: u64) -> Outcome<i32> {
        Ok(match self.opened.descriptor_open_handle(drive, handle) {
            std::result::Result::Ok(fd) => Ok(fd as i32),
            std::result::Result::Err(errno) => Err(Failed(-1, errno)),
        })
    }

    /// `_get_osfhandle`: the kernel handle a descriptor wraps, as an
    /// `intptr_t`. A CRT-opened file synthesizes the kernel object the real
    /// CRT always has behind its descriptors, lazily (#1312); -1 with
    /// `EBADF` for a descriptor that is no file at all.
    pub(super) fn get_osfhandle(
        &mut self,
        drive: &mut super::ObjectState,
        fd: i32,
    ) -> Outcome<u64> {
        if fd < 0 {
            return Ok(Err(Failed(u64::MAX, EBADF)));
        }
        Ok(match self.opened.descriptor_handle(drive, fd as u32) {
            std::result::Result::Ok(handle) => Ok(handle),
            std::result::Result::Err(errno) => Err(Failed(u64::MAX, errno)),
        })
    }
}
