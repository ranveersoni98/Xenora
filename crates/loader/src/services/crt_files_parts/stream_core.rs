impl FileStreams {
    pub(super) fn contains(&self, file: u64) -> bool {
        self.open.contains_key(&file)
    }

    /// The descriptor wiring a spawned child inherits, as the CRT hands the
    /// parent's descriptors to a `_spawnve` child: every descriptor copies,
    /// the pipes share their one state across the machine's processes, and
    /// the `FILE` streams do not carry - they are objects of the parent's
    /// own address space, which the child does not have.
    pub(super) fn inherit_for_spawn(&self) -> FileStreams {
        let closed = self.closed;
        // Kernel-backed and positional descriptors carry: pipes share the
        // one state, wrapped handles name machine-wide objects, aliases and
        // standard wirings are numbers. File-backed descriptors carry as
        // position snapshots of their stream: the parent is suspended for
        // the whole `_P_WAIT`, so the snapshot cannot diverge while the
        // child runs, and the positions the child leaves behind write back
        // when it exits - one advancing position across the two processes,
        // as the shared open file description behaves on Windows.
        let descriptors = self
            .descriptors
            .iter()
            .filter_map(|(fd, descriptor)| {
                let inherited = match descriptor {
                    Descriptor::Alias(other) => Descriptor::Alias(*other),
                    Descriptor::Handle(handle) => Descriptor::Handle(*handle),
                    Descriptor::FileHandle(handle) => Descriptor::FileHandle(Arc::clone(handle)),
                    Descriptor::Standard(fd) => Descriptor::Standard(*fd),
                    Descriptor::Owned(stream) => Descriptor::Owned(stream.clone()),
                    Descriptor::Shared(file) => Descriptor::Owned(self.open.get(file)?.clone()),
                };
                Some((*fd, inherited))
            })
            .collect();
        FileStreams {
            open: BTreeMap::new(),
            temporary_counter: self.temporary_counter,
            descriptors,
            closed,
        }
    }

    /// The positions a finished `_P_WAIT` child left behind, written back
    /// into the streams they were inherited from. The parent was suspended
    /// for the whole run, so no position moved in between; the descriptor
    /// the child wrote through resolves to the same terminal number here
    /// because the wiring copies unchanged. A descriptor the child closed
    /// early writes nothing back, which the comments on the spawn service
    /// note as the remaining simplification.
    pub(super) fn absorb_child_positions(&mut self, child: &FileStreams) {
        let mut writebacks: Vec<(u32, u64)> = Vec::new();
        for (&fd, descriptor) in &child.descriptors {
            let Descriptor::Owned(stream) = descriptor else {
                continue;
            };
            if self.descriptors.contains_key(&fd) {
                writebacks.push((fd, stream.position));
            }
        }
        for (fd, position) in writebacks {
            let Ok(terminal) = self.descriptor_terminal(fd) else {
                continue;
            };
            match self.descriptors.get(&terminal) {
                Some(Descriptor::Owned(_)) => {
                    if let Some(Descriptor::Owned(stream)) = self.descriptors.get_mut(&terminal) {
                        stream.position = position;
                    }
                }
                Some(Descriptor::Shared(file)) => {
                    let file = *file;
                    if let Some(stream) = self.open.get_mut(&file) {
                        stream.position = position;
                    }
                }
                _ => {}
            }
        }
    }

    /// `fopen`. Returns the guest address of a new `FILE` object, or the
    /// `errno` value of the failure.
    pub(super) fn open(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
        name: &[u8],
        mode: &[u8],
        default_binary: bool,
    ) -> Result<u64, u32> {
        // An empty name or mode is an invalid parameter: neither is a mode
        // nor a name the drive accepts. Xenora's choice: so is any other mode
        // it does not open and any other name the drive rejects.
        let mode = parse_mode(mode, default_binary).ok_or(EINVAL)?;
        let path = ObjectState::drive_path(name).ok_or(EINVAL)?;
        if self.open.len() >= MAX_OPEN_STREAMS {
            return Err(EMFILE);
        }
        // Opening follows symlinks exactly as Windows does: the stream
        // references the resolved file, and even a creation through a
        // dangling link creates the target the link names.
        let path = drive.drive_follow(&path, true).unwrap_or(path);
        // A stream open must see a persisted file a previous run left
        // on the host, exactly as a `CreateFile` open does.
        super::files::seed_persisted_guest_subtree_from_env(drive, &path);
        // The NUL device is no drive entry: it exists under every open and
        // creates nothing, exactly as the descriptor open models it.
        let device = is_nul_path(&path);
        let create = if device {
            false
        } else {
            match drive.drive_entry(&path) {
                DriveEntry::Directory => return Err(EACCES),
                DriveEntry::File => false,
                // A link still here survived resolution only by cycling
                // past the reparse limit: nothing opens through it.
                DriveEntry::Link => return Err(ENOENT),
                DriveEntry::Missing { .. } if mode.existing => return Err(ENOENT),
                DriveEntry::Missing { parent: false } => return Err(ENOENT),
                DriveEntry::Missing { parent: true } => true,
            }
        };
        // The FILE object is allocated before the drive is touched, so a
        // failed fopen neither creates a file nor destroys the contents of
        // one. The object spans the legacy CRT's 48-byte `_iobuf`, zeroed:
        // the mingw-w64 CRT the real-world binaries link expands `getc` and
        // `putc` as macros that decrement `_cnt` at offset 8 and step `_ptr`
        // at offset 0 in place, so anything shorter unmaps the first byte
        // past the allocation the macro touches. A zero `_cnt` sends every
        // byte through `_filbuf`/`_flsbuf`, exactly as the unbuffered stream
        // behaves on Windows.
        let file = memory
            .map_heap_allocation(PROCESS_HEAP, 48)
            .map_err(|_| ENOMEM)?;
        if create && !drive.drive_create(&path) {
            memory.release_heap_allocation(PROCESS_HEAP, file);
            return Err(ENOSPC);
        }
        if mode.writable && drive.drive_is_readonly(&path) {
            memory.release_heap_allocation(PROCESS_HEAP, file);
            return Err(EACCES);
        }
        if mode.truncate {
            drive.drive_truncate(&path);
        }
        self.open.insert(
            file,
            FileStream {
                path,
                position: 0,
                readable: mode.readable,
                writable: mode.writable,
                append: mode.append,
                text: mode.text,
                temporary: false,
                eof: false,
                error: false,
                orientation: 0,
                pushback: Vec::new(),
                osfhandle: None,
                locks: Vec::new(),
                pipe: None,
            },
        );
        Ok(file)
    }

    /// `fclose`. False when `file` is not an open stream. A stream
    /// `tmpfile` opened takes its file with it.
    pub(super) fn close(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
        file: u64,
    ) -> bool {
        let Some(stream) = self.open.remove(&file) else {
            return false;
        };
        if stream.temporary {
            drive.drive_remove(&stream.path);
        }
        if let Some(backing) = &stream.pipe {
            // The stream owned the kernel handle exactly as the descriptor
            // did: closing it is the close of one pipe reference.
            let _ = drive.close_pipe_handle(backing.handle);
        }
        self.drop_descriptors_of(file);
        memory.release_heap_allocation(PROCESS_HEAP, file);
        true
    }

    /// A name `tmpnam` and `tmpfile` can use: `tmp` and a decimal counter,
    /// never one the drive holds. The CRT counts from 1 for the lifetime of
    /// the process, and so does this.
    pub(super) fn temporary_name(&mut self, drive: &ObjectState) -> String {
        loop {
            self.temporary_counter += 1;
            let name = format!("tmp{}", self.temporary_counter);
            if matches!(drive.drive_entry(&name), DriveEntry::Missing { .. }) {
                return name;
            }
        }
    }

    /// `tmpfile`: a stream open for reading and writing in binary, on a
    /// file no other stream uses, deleted when the stream closes.
    pub(super) fn open_temporary(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
    ) -> Result<u64, u32> {
        if self.open.len() >= MAX_OPEN_STREAMS {
            return Err(EMFILE);
        }
        // PHOENIX CI: all opened FILEs expose the same unbuffered legacy fields.
        let file = memory
            .map_heap_allocation(PROCESS_HEAP, 48)
            .map_err(|_| ENOMEM)?;
        let path = self.temporary_name(drive);
        if !drive.drive_create(&path) {
            memory.release_heap_allocation(PROCESS_HEAP, file);
            return Err(ENOSPC);
        }
        self.open.insert(
            file,
            FileStream {
                path,
                position: 0,
                readable: true,
                writable: true,
                append: false,
                text: false,
                temporary: true,
                eof: false,
                error: false,
                orientation: 0,
                pushback: Vec::new(),
                osfhandle: None,
                locks: Vec::new(),
                pipe: None,
            },
        );
        Ok(file)
    }

    /// Write to an open stream, in its mode. Returns the `errno` value of a
    /// failure, with nothing written.
    pub(super) fn write(
        &mut self,
        drive: &mut ObjectState,
        file: u64,
        bytes: &[u8],
    ) -> Result<(), u32> {
        let stream = self.open.get_mut(&file).ok_or(EBADF)?;
        if !stream.writable {
            stream.error = true;
            return Err(EBADF);
        }
        if !orient(stream, false) {
            stream.error = true;
            return Err(EBADF);
        }
        self.write_bytes(drive, file, bytes)
    }

    /// The write itself, the orientation already taken care of.
    fn write_bytes(&mut self, drive: &mut ObjectState, file: u64, bytes: &[u8]) -> Result<(), u32> {
        let stream = self.open.get_mut(&file).ok_or(EBADF)?;
        if let Some(backing) = &stream.pipe {
            if !backing.write {
                stream.error = true;
                return Err(EACCES);
            }
            let mut pipe = backing.state.lock().expect("pipe state");
            if !pipe.read_open {
                stream.error = true;
                return Err(EPIPE);
            }
            if pipe.buffer.len() + bytes.len() > PIPE_CAP {
                stream.error = true;
                return Err(ENOSPC);
            }
            pipe.buffer.extend(bytes);
            return Ok(());
        }
        if is_nul_path(&stream.path) {
            // The NUL device discards and reports the write exactly as a file
            // would, position advancing with nothing stored.
            stream.position += bytes.len() as u64;
            return Ok(());
        }
        let stored: Vec<u8> = if stream.text {
            let mut stored = Vec::with_capacity(bytes.len());
            for &byte in bytes {
                if byte == b'\n' {
                    stored.push(b'\r');
                }
                stored.push(byte);
            }
            stored
        } else {
            bytes.to_vec()
        };
        // "All write operations occur at the end of the file."
        if stream.append {
            stream.position = drive.drive_file_len(&stream.path).ok_or(EBADF)?;
        }
        let outcome = match drive.drive_write(&stream.path, stream.position, &stored) {
            Some(true) => {
                stream.position += stored.len() as u64;
                Ok(())
            }
            Some(false) => Err(ENOSPC),
            // The file was deleted or moved while the stream was open.
            None => Err(EBADF),
        };
        if outcome.is_err() {
            stream.error = true;
        }
        outcome
    }

    /// `fgets`: up to `limit` characters, ending after a newline. `None` is
    /// end of file with nothing read.
    /// `fputws` on a file stream: every wide character converts in the C
    /// locale — one byte of the same value, or nothing when it is above
    /// 255, which fails the write. Returns false for an orientation
    /// conflict, as the CRT returns `WEOF` for one.
    pub(super) fn write_wide(
        &mut self,
        drive: &mut ObjectState,
        file: u64,
        wide: &[u16],
    ) -> Result<bool, u32> {
        let stream = self.open.get_mut(&file).ok_or(EBADF)?;
        if !stream.writable {
            return Err(EBADF);
        }
        if !orient(stream, true) {
            return Ok(false);
        }
        let mut bytes = Vec::with_capacity(wide.len());
        for unit in wide {
            let Some(byte) = u8::try_from(*unit).ok() else {
                return Err(EILSEQ);
            };
            bytes.push(byte);
        }
        self.write_bytes(drive, file, &bytes)?;
        Ok(true)
    }

    /// `fgetws` on a file stream: bytes read as `fgets` reads them, every
    /// one zero-extended to its wide character. `None` indicates an empty
    /// read at end of file or an orientation conflict.
    pub(super) fn read_wide_line(
        &mut self,
        drive: &ObjectState,
        file: u64,
        limit: usize,
    ) -> Result<Option<Vec<u16>>, u32> {
        let stream = self.open.get_mut(&file).ok_or(EBADF)?;
        if !orient(stream, true) {
            return Ok(None);
        }
        if !stream.readable {
            // Reading a stream opened without read access is an I/O error the
            // caller observes through the error indicator, not end of file.
            stream.error = true;
            return Err(EBADF);
        }
        // Stream-aware read (see `drive_read_into`): a streamed file's
        // sparse pages hold only its length, so the loop walks a raw
        // window from the host stream instead. In text mode one output
        // byte can consume two raw bytes (CR LF), so the window holds
        // twice the limit plus the byte a trailing CR peeks at; the loop
        // stops at the limit long before the window can run short.
        let len = drive.drive_file_len(&stream.path).ok_or(EBADF)?;
        let start = stream.position.min(len);
        let capacity = if stream.text && limit > 0 {
            limit.saturating_mul(2).saturating_add(1)
        } else {
            limit.max(1)
        };
        let capacity = capacity.min(usize::try_from(len - start).unwrap_or(usize::MAX));
        let raw = drive
            .drive_read_window(&stream.path, start, capacity)
            .ok_or(EBADF)?;
        if limit == 0 {
            let ended = start == len || (stream.text && raw.first() == Some(&CTRL_Z));
            return Ok((!ended).then(Vec::new));
        }
        let mut line = Vec::new();
        let mut at = 0usize;
        while line.len() < limit {
            let Some(mut byte) = raw.get(at).copied() else {
                stream.eof = true;
                break;
            };
            if stream.text {
                if byte == CTRL_Z {
                    stream.eof = true;
                    break;
                }
                if byte == b'\r' && raw.get(at + 1) == Some(&b'\n') {
                    at += 1;
                    byte = b'\n';
                }
            }
            at += 1;
            line.push(u16::from(byte));
            if byte == b'\n' {
                break;
            }
        }
        stream.position = start + at as u64;
        Ok((!line.is_empty()).then_some(line))
    }

    /// The position of a stream: where its next read takes place, or its
    /// next write unless it appends, less the bytes ungetc stacked — the
    /// position indicator steps back one for each byte pushed, never below
    /// zero (ISO C 7.21.7.10).
    pub(super) fn tell(&self, file: u64) -> Result<u64, u32> {
        self.open
            .get(&file)
            .map(|stream| stream.position.saturating_sub(stream.pushback.len() as u64))
            .ok_or(EBADF)
    }

    /// Move a stream to `offset` from the start (`origin` 0), the current
    /// position (1) or the end of the file (2). A position before the start
    /// is `EINVAL`; one past the end is allowed, and a write there fills the
    /// gap with zeros. A stream whose file was deleted fails with `EBADF`.
    /// The raw file bytes and cursor for a formatted byte read.
    pub(super) fn reading(
        &mut self,
        drive: &ObjectState,
        file: u64,
    ) -> Result<(Vec<u8>, usize, bool), u32> {
        let stream = self.open.get_mut(&file).ok_or(EBADF)?;
        if !stream.readable || !orient(stream, false) {
            return Err(EBADF);
        }
        // Stream-aware (see `drive_read_into`): the bytes from the
        // position, with the same total-length bound the whole-file read
        // applied, so the scanner starts at the front of the window.
        let data = drive
            .drive_file_bytes_from(&stream.path, stream.position)
            .ok_or(EBADF)?;
        Ok((data, 0, stream.text))
    }

    /// After a formatted read: the cursor follows the input consumed and
    /// the end-of-file indicator joins the scan's own report, even when
    /// the scanner could not consume any input.
    pub(super) fn finish_scan(&mut self, file: u64, consumed: usize, met_end: bool) {
        if let Some(stream) = self.open.get_mut(&file) {
            stream.position += consumed as u64;
            stream.eof |= met_end;
        }
    }

    pub(super) fn seek(
        &mut self,
        drive: &ObjectState,
        file: u64,
        offset: i64,
        origin: u32,
    ) -> Result<(), u32> {
        let stream = self.open.get_mut(&file).ok_or(EBADF)?;
        let base = match origin {
            0 => 0,
            1 => stream.position,
            2 => drive.drive_file_len(&stream.path).ok_or(EBADF)?,
            _ => return Err(EINVAL),
        };
        let target = i128::from(base) + i128::from(offset);
        if !(0..=i128::from(i64::MAX)).contains(&target) {
            return Err(EINVAL);
        }
        drive.drive_file_len(&stream.path).ok_or(EBADF)?;
        stream.position = target as u64;
        // A successful seek or fsetpos clears the end-of-file indicator
        // (ISO C 7.21.9.2 and 7.21.9.3) and undoes the pushback, as a seek
        // forgets the bytes ungetc stacked (ISO C 7.21.7.10).
        stream.eof = false;
        stream.pushback.clear();
        Ok(())
    }

    /// Read through a FILE stream and set its error indicator if the read fails.
    pub(super) fn read_stream_bytes(
        &mut self,
        drive: &ObjectState,
        file: u64,
        limit: usize,
    ) -> Result<Vec<u8>, u32> {
        self.read_bytes(drive, file, limit).inspect_err(|_| {
            if let Some(stream) = self.open.get_mut(&file) {
                stream.error = true;
            }
        })
    }

    /// Raw bytes from a stream's file, also used by `_read`. Text mode translates
    /// CR LF into one line feed and ends at CTRL+Z, exactly as a line read
    /// does.
    fn read_bytes(&mut self, drive: &ObjectState, file: u64, limit: usize) -> Result<Vec<u8>, u32> {
        let stream = self.open.get_mut(&file).ok_or(EBADF)?;
        if !stream.readable {
            return Err(EBADF);
        }
        let mut bytes = Vec::new();
        // Bytes ungetc pushed come first, the last pushed first, and the
        // position climbs back over them as they are consumed.
        while bytes.len() < limit && !stream.pushback.is_empty() {
            bytes.push(stream.pushback.pop().expect("pushback byte"));
        }
        if let Some(backing) = &stream.pipe {
            if backing.write {
                return Err(EACCES);
            }
            let mut pipe = backing.state.lock().expect("pipe state");
            while bytes.len() < limit {
                let Some(byte) = pipe.buffer.pop_front() else {
                    break;
                };
                bytes.push(byte);
            }
            return Ok(bytes);
        }
        // The NUL device reads end of file from an empty backing, after any
        // pushed-back bytes exactly as a file does.
        let device = is_nul_path(&stream.path);
        if !device {
            // Stream-aware (see `drive_read_into`): walk a raw window
            // from the host stream when the file is streamed, the sparse
            // pages otherwise. Text mode can consume two raw bytes per
            // output byte (CR LF), hence the doubled window there, as in
            // `read_wide_line`.
            let len = drive.drive_file_len(&stream.path).ok_or(EBADF)?;
            let start = stream.position.min(len);
            let capacity = if stream.text {
                limit.saturating_mul(2).saturating_add(1)
            } else {
                limit
            };
            let capacity = capacity.min(usize::try_from(len - start).unwrap_or(usize::MAX));
            let raw = drive
                .drive_read_window(&stream.path, start, capacity)
                .ok_or(EBADF)?;
            let mut at = 0usize;
            while bytes.len() < limit && at < raw.len() {
                let mut byte = raw[at];
                if stream.text {
                    if byte == CTRL_Z {
                        break;
                    }
                    if byte == b'\r' && raw.get(at + 1) == Some(&b'\n') {
                        at += 1;
                        byte = b'\n';
                    }
                }
                at += 1;
                bytes.push(byte);
            }
            stream.position += at as u64;
        }
        Ok(bytes)
    }

    /// The pipe backing of a `_fdopen` pipe stream, for the deferred-child
    /// trigger: the shared state and the end's direction.
    pub(super) fn stream_pipe(
        &self,
        file: u64,
    ) -> Option<(
        std::sync::Arc<std::sync::Mutex<crate::services::files::PipeState>>,
        bool,
    )> {
        let backing = &self.open.get(&file)?.pipe;
        backing
            .as_ref()
            .map(|backing| (std::sync::Arc::clone(&backing.state), backing.write))
    }
}

#[cfg(test)]
mod streamed_read_tests {
    use super::*;
    use crate::memory::GuestMemory;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A streamed (host-backed, CXIII) file reads through the CRT paths
    /// exactly as kernel32 `ReadFile` reads it: `fread` and `_read` see
    /// the host bytes, not `EBADF` from the metadata-only sparse entry,
    /// and text translation still applies over the host window.
    #[test]
    fn crt_reads_see_streamed_host_bytes() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "xenora-crt-stream-{}-{}-{}.rpf",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _cleanup = Cleanup(path.clone());
        let content: &[u8] = b"RPF1hello\r\nworld\x1aTAIL";
        {
            let mut host = std::fs::File::create(&path).unwrap();
            host.write_all(content).unwrap();
        }
        let mut drive = ObjectState::default();
        // Admit the stream exactly as `provision_asset_stream` does: a
        // length-only sparse entry plus the host descriptor.
        drive.drive_create("large.rpf");
        drive
            .files
            .get("large.rpf")
            .unwrap()
            .lock()
            .unwrap()
            .set_len(content.len() as u64);
        drive
            .cxiii_streams
            .insert("large.rpf".to_owned(), std::fs::File::open(&path).unwrap());
        assert!(drive.drive_file_arc("large.rpf").is_none());

        let mut streams = FileStreams::default();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x1000, 0x4000, crate::memory::MemoryPermissions::READ_WRITE)
            .unwrap();

        // `fread` over a binary stream, then a seek and the text line.
        let binary = streams
            .open(&mut memory, &mut drive, b"large.rpf", b"rb", false)
            .expect("fopen rb");
        assert_eq!(
            streams.read_stream_bytes(&drive, binary, 4).unwrap(),
            b"RPF1"
        );
        streams.seek(&drive, binary, 4, 0).unwrap();
        assert_eq!(
            streams.read_stream_bytes(&drive, binary, 5).unwrap(),
            b"hello"
        );
        // The formatted-read window starts at the stream position.
        let (window, at, text) = streams.reading(&drive, binary).unwrap();
        assert_eq!((at, text), (0, false));
        assert!(window.starts_with(b"\r\nworld"));

        let text_stream = streams
            .open(&mut memory, &mut drive, b"large.rpf", b"r", false)
            .expect("fopen r");
        assert_eq!(
            streams.read_line(&drive, text_stream, 64).unwrap(),
            Some(b"RPF1hello\n".to_vec())
        );

        // `_read` over an owned descriptor reads the same host bytes.
        let fd = streams
            .open_descriptor(&mut drive, b"large.rpf", 0x8000, false)
            .expect("_open");
        assert_eq!(streams.descriptor_read(&drive, fd, 4).unwrap(), b"RPF1");
        assert_eq!(streams.descriptor_read(&drive, fd, 2).unwrap(), b"he");

        // Sparse (in-memory) files are unchanged by the streamed path.
        drive.install_drive_file("small.txt", b"in-memory");
        let sparse = streams
            .open(&mut memory, &mut drive, b"small.txt", b"rb", false)
            .expect("fopen sparse");
        assert_eq!(
            streams.read_stream_bytes(&drive, sparse, 9).unwrap(),
            b"in-memory"
        );
    }
}
