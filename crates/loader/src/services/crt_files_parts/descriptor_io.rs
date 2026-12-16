impl FileStreams {
    /// `_open`. The flags are the `<fcntl.h>` values: the access mode in the
    /// low two bits, `_O_APPEND` 8, `_O_CREAT` 0x100, `_O_TRUNC` 0x200,
    /// `_O_EXCL` 0x400, `_O_TEXT` 0x4000, `_O_BINARY` 0x8000. The wide
    /// text modes stop the guest before this; the hint bits are accepted
    /// and ignored.
    pub(super) fn open_descriptor(
        &mut self,
        drive: &mut ObjectState,
        name: &[u8],
        flags: u32,
        default_binary: bool,
    ) -> Result<u32, u32> {
        let path = ObjectState::drive_path(name).ok_or(EINVAL)?;
        let (readable, writable) = match flags & 3 {
            0 => (true, false),
            1 => (false, true),
            2 => (true, true),
            _ => return Err(EINVAL),
        };
        let append = flags & 0x8 != 0;
        let create = flags & 0x100 != 0;
        let truncate = flags & 0x200 != 0;
        let exclusive = flags & 0x400 != 0;
        // `_O_BINARY` and `_O_TEXT` in the flags fix the translation;
        // without either the descriptor takes the `_fmode` default, as
        // Microsoft Learn documents for `_open`.
        let text = if flags & 0x8000 != 0 {
            false
        } else if flags & 0x4000 != 0 {
            true
        } else {
            !default_binary
        };
        if !writable && truncate {
            return Err(EINVAL);
        }
        // The descriptor open follows symlinks exactly as the stream one
        // does: the resolved file is what the descriptor names.
        let path = drive.drive_follow(&path, true).unwrap_or(path);
        // As the stream open above: a descriptor open sees the file a
        // previous run persisted on the host.
        super::files::seed_persisted_guest_subtree_from_env(drive, &path);
        // The NUL device is no drive entry: it exists under every open,
        // creates nothing and truncates nothing.
        let device = is_nul_path(&path);
        let create = if device {
            false
        } else {
            match drive.drive_entry(&path) {
                DriveEntry::Directory => return Err(EACCES),
                DriveEntry::File => {
                    if create && exclusive {
                        return Err(EEXIST);
                    }
                    false
                }
                // As above: a link here is a cyclic chain, not a file.
                DriveEntry::Link => return Err(ENOENT),
                DriveEntry::Missing { .. } if !create => return Err(ENOENT),
                DriveEntry::Missing { parent: false } => return Err(ENOENT),
                DriveEntry::Missing { parent: true } => true,
            }
        };
        // A full table fails before anything is created or truncated: the
        // EMFILE of the CRT leaves the file as it was.
        if !self.has_descriptor_room() {
            return Err(EMFILE);
        }
        // A writable open of a read-only file fails with EACCES before
        // anything is created or truncated, exactly as the stream open
        // above does: succeeding here would hand back a descriptor at
        // position 0 on an untruncated file whose writes then fail with
        // the wrong errno.
        if writable && !device && drive.drive_is_readonly(&path) {
            return Err(EACCES);
        }
        if create && !device && !drive.drive_create(&path) {
            return Err(ENOSPC);
        }
        if truncate && !device && !drive.drive_truncate(&path) {
            return Err(EACCES);
        }
        let mut stream = FileStream {
            path,
            position: 0,
            readable,
            writable,
            append,
            text,
            temporary: flags & 0x40 != 0,
            eof: false,
            error: false,
            orientation: 0,
            pushback: Vec::new(),
            osfhandle: None,
            locks: Vec::new(),
            pipe: None,
        };
        if append && let Some(len) = drive.drive_file_len(&stream.path) {
            stream.position = len;
        }
        self.insert_descriptor(Descriptor::Owned(stream))
    }

    /// `_read`. The bytes, or the `errno` value. An empty read at the end
    /// is no error.
    pub(super) fn descriptor_read(
        &mut self,
        drive: &ObjectState,
        fd: u32,
        limit: usize,
    ) -> Result<Vec<u8>, u32> {
        // A shared descriptor reads through the stream, indicators included.
        if let Some(Descriptor::Shared(file)) = self.descriptors.get(&fd) {
            let file = *file;
            return self.read_bytes(drive, file, limit);
        }
        if let Some(handle) = self.descriptor_kernel_handle(fd) {
            return handle_read(drive, handle, limit);
        }
        let stream = self.descriptor_stream(fd)?;
        if !stream.readable {
            return Err(EBADF);
        }
        let position_path = stream.path.clone();
        let mut bytes = Vec::new();
        if !is_nul_path(&position_path) {
            // Stream-aware (see `drive_read_into`): kernel32 `ReadFile`
            // reads a streamed file from its host stream, and `_read`
            // reads the same bytes through the doubled text window the
            // stream path uses.
            let len = drive.drive_file_len(&position_path).ok_or(EBADF)?;
            let start = stream.position.min(len);
            let capacity = if stream.text {
                limit.saturating_mul(2).saturating_add(1)
            } else {
                limit
            };
            let capacity = capacity.min(usize::try_from(len - start).unwrap_or(usize::MAX));
            let raw = drive
                .drive_read_window(&position_path, start, capacity)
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

    /// `_write`. Nothing is written when the drive has no room.
    pub(super) fn descriptor_write(
        &mut self,
        drive: &mut ObjectState,
        fd: u32,
        bytes: &[u8],
    ) -> Result<(), u32> {
        if let Some(Descriptor::Shared(file)) = self.descriptors.get(&fd) {
            let file = *file;
            return self.write(drive, file, bytes);
        }
        if let Some(handle) = self.descriptor_kernel_handle(fd) {
            return handle_write(drive, handle, bytes);
        }
        let path = self.descriptor_stream(fd)?.path.clone();
        let stream = self.descriptor_stream(fd)?;
        if !stream.writable {
            return Err(EBADF);
        }
        if is_nul_path(&path) {
            // The NUL device discards and reports the write exactly as a
            // file would, position advancing with nothing stored.
            stream.position += bytes.len() as u64;
            return Ok(());
        }
        let mut stored: Vec<u8> = Vec::new();
        if stream.text {
            for &byte in bytes {
                if byte == b'\n' {
                    stored.push(b'\r');
                }
                stored.push(byte);
            }
        } else {
            stored.extend_from_slice(bytes);
        }
        let position = if stream.append {
            drive.drive_file_len(&path)
        } else {
            Some(stream.position)
        };
        let Some(position) = position else {
            return Err(EBADF);
        };
        // A zero-byte write touches nothing: it must not extend the file to
        // the cursor, as a write of zero bytes has no effect.
        if !stored.is_empty() {
            let written = drive.drive_write(&path, position, &stored).ok_or(EBADF)?;
            if !written {
                return Err(ENOSPC);
            }
        }
        stream.position = position + stored.len() as u64;
        Ok(())
    }

    /// `_lseek`. A position before the start, one that no 32-bit `long` can
    /// hold, or an unknown origin is -1 with `EINVAL`. A seek clears the
    /// end-of-file indicator of a shared stream, as `_fseeki64` does.
    /// A CRT seek is the kernel handle's own `SetFilePointer`, as `_lseek`
    /// on Windows moves the file object the stream is built on: propagate
    /// the position into the synthesized kernel object when one hangs off
    /// the stream, so a handle inherited afterwards starts where the seek
    /// left it rather than where the object's lazily captured birth put it.
    fn sync_osfhandle_position(&self, drive: &ObjectState, fd: u32, position: u64) {
        use std::sync::atomic::Ordering;
        let mut at = fd;
        let osfhandle = loop {
            match self.descriptors.get(&at) {
                Some(Descriptor::Alias(next)) => at = *next,
                Some(Descriptor::Owned(stream)) => break stream.osfhandle,
                Some(Descriptor::Shared(file)) => {
                    break self.open.get(file).and_then(|stream| stream.osfhandle);
                }
                _ => break None,
            }
        };
        let Some(handle) = osfhandle else {
            return;
        };
        if let Some(crate::services::GuestObject::File(file)) = drive.handles.get(&handle) {
            file.position().store(position, Ordering::Relaxed);
        }
    }

    pub(super) fn descriptor_seek(
        &mut self,
        drive: &ObjectState,
        fd: u32,
        offset: i32,
        origin: u32,
    ) -> Result<i64, u32> {
        if origin > 2 {
            return Err(EINVAL);
        }
        // A shared descriptor seeks the stream.
        if let Some(Descriptor::Shared(file)) = self.descriptors.get(&fd) {
            let file = *file;
            self.seek(drive, file, i64::from(offset), origin)?;
            let position = self.tell(file).map(|position| position as i64)?;
            self.sync_osfhandle_position(drive, fd, position as u64);
            return Ok(position);
        }
        if self.descriptor_kernel_handle(fd).is_some() {
            // Seeking a wrapped handle is outside this CRT path.
            return Err(EINVAL);
        }
        let path = self.descriptor_stream(fd)?.path.clone();
        let stream = self.descriptor_stream(fd)?;
        let base = match origin {
            0 => 0,
            1 => stream.position,
            2 => drive.drive_file_len(&path).ok_or(EBADF)?,
            _ => return Err(EINVAL),
        };
        let target = i128::from(base) + i128::from(offset);
        if !(0..=i128::from(i32::MAX)).contains(&target) {
            return Err(EINVAL);
        }
        drive.drive_file_len(&stream.path).ok_or(EBADF)?;
        stream.position = target as u64;
        self.sync_osfhandle_position(drive, fd, target as u64);
        Ok(target as i64)
    }

    /// `_lseeki64`. What `_lseek` does, with a 64-bit offset and positions
    /// no 32-bit `long` need hold: the file model's positions are the
    /// drive's bytes, so the limit is the signed range itself.
    pub(super) fn descriptor_seek64(
        &mut self,
        drive: &ObjectState,
        fd: u32,
        offset: i64,
        origin: u32,
    ) -> Result<i64, u32> {
        if origin > 2 {
            return Err(EINVAL);
        }
        if let Some(Descriptor::Shared(file)) = self.descriptors.get(&fd) {
            let file = *file;
            self.seek(drive, file, offset, origin)?;
            let position = self.tell(file).map(|position| position as i64)?;
            self.sync_osfhandle_position(drive, fd, position as u64);
            return Ok(position);
        }
        if self.descriptor_kernel_handle(fd).is_some() {
            // Seeking a wrapped handle is outside this CRT path.
            return Err(EINVAL);
        }
        let path = self.descriptor_stream(fd)?.path.clone();
        let stream = self.descriptor_stream(fd)?;
        let base = match origin {
            0 => 0,
            1 => stream.position,
            2 => drive.drive_file_len(&path).ok_or(EBADF)?,
            _ => return Err(EINVAL),
        };
        let target = i128::from(base) + i128::from(offset);
        if !(0..=i128::from(i64::MAX)).contains(&target) {
            return Err(EINVAL);
        }
        drive.drive_file_len(&stream.path).ok_or(EBADF)?;
        stream.position = target as u64;
        self.sync_osfhandle_position(drive, fd, target as u64);
        Ok(target as i64)
    }

    /// `_setmode`: the text or binary translation of the descriptor's
    /// stream, answering the previous one. The modes are the `<fcntl.h>`
    /// values `_O_TEXT` 0x4000 and `_O_BINARY` 0x8000; anything else is
    /// `EINVAL`, the wide forms included — the hosted runtime's streams are
    /// byte-oriented, as `_open` already refuses them.
    pub(super) fn descriptor_set_mode(&mut self, fd: u32, mode: u32) -> Result<u32, u32> {
        if mode != 0x4000 && mode != 0x8000 {
            return Err(EINVAL);
        }
        let stream = self.descriptor_stream(fd)?;
        let previous = if stream.text { 0x4000 } else { 0x8000 };
        stream.text = mode == 0x4000;
        Ok(previous)
    }

    /// `_close`. Closing a shared descriptor closes the underlying file, so
    /// the stream it came from fails afterwards, as it does in the CRT.
    /// `_filbuf`: one byte read off the stream, as the legacy macro
    /// support reads it — the streams here are unbuffered, so the byte is
    /// the next one, or nothing at the end.
    pub(super) fn read_one(&mut self, drive: &ObjectState, file: u64) -> Result<Option<u8>, u32> {
        let bytes = self.read_bytes(drive, file, 1)?;
        Ok(bytes.first().copied())
    }

    /// `_flsbuf`: one byte written onto the stream. `EOF` for a stream that
    /// cannot take it, as the write failure answers.
    pub(super) fn write_one(
        &mut self,
        drive: &mut ObjectState,
        file: u64,
        byte: u8,
    ) -> Result<(), u32> {
        self.write(drive, file, &[byte])
    }

    /// `_open_osfhandle`: take ownership of a kernel pipe end or file.
    pub(super) fn descriptor_open_handle(
        &mut self,
        drive: &ObjectState,
        handle: u64,
    ) -> Result<u32, u32> {
        let descriptor = match drive.handles.get(&handle) {
            Some(GuestObject::Pipe { .. }) => Descriptor::Handle(handle),
            Some(GuestObject::File(_)) => Descriptor::FileHandle(Arc::new(handle)),
            _ => return Err(EBADF),
        };
        self.insert_descriptor(descriptor)
    }

    /// `_get_osfhandle`: the kernel handle a descriptor wraps. One made by
    /// `_open_osfhandle` answers the handle it took ownership of. One the
    /// CRT opened itself synthesizes the kernel file object the real CRT
    /// always has behind its descriptors - it opens on top of CreateFile -
    /// because win32 layers implement their `fstat` and `isatty` through
    /// the handle and the file-type queries (#1312). The synthesis is lazy
    /// and cached in the stream, so a guest that never asks pays nothing;
    /// the object's position cell is its own, exactly as the kernel handle
    /// of a real CRT stream moves independently of the buffered position.
    pub(super) fn descriptor_handle(
        &mut self,
        drive: &mut ObjectState,
        fd: u32,
    ) -> Result<u64, u32> {
        let fd = self.descriptor_terminal(fd)?;
        match self.descriptors.get(&fd) {
            Some(Descriptor::Handle(handle)) => return Ok(*handle),
            Some(Descriptor::FileHandle(handle)) => return Ok(**handle),
            Some(Descriptor::Owned(_) | Descriptor::Shared(_)) => {}
            _ => return Err(EBADF),
        }
        // The stream is the owned one's own state or the shared one's
        // file; what the synthesis needs of it is owned before the object
        // table and the cache both mutate.
        let (path, access, position, cached) = {
            let stream = match self.descriptors.get(&fd) {
                Some(Descriptor::Shared(file)) => self.open.get(file).ok_or(EBADF)?,
                Some(Descriptor::Owned(stream)) => stream,
                _ => return Err(EBADF),
            };
            let mut access = 0;
            if stream.readable {
                access |= FILE_READ;
            }
            if stream.writable {
                access |= FILE_WRITE;
            }
            (
                stream.path.clone(),
                access,
                stream.position,
                stream.osfhandle,
            )
        };
        if let Some(handle) = cached {
            return Ok(handle);
        }
        let object = super::files::OpenFile::for_interop(path, access, position);
        let Some(handle) = drive.next_handle() else {
            return Err(EBADF);
        };
        drive.insert_handle(handle, GuestObject::File(object));
        match self.descriptors.get_mut(&fd) {
            Some(Descriptor::Owned(stream)) => stream.osfhandle = Some(handle),
            Some(Descriptor::Shared(file)) => {
                let file = *file;
                if let Some(stream) = self.open.get_mut(&file) {
                    stream.osfhandle = Some(handle);
                }
            }
            _ => {}
        }
        Ok(handle)
    }

    pub(super) fn descriptor_close(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
        fd: u32,
    ) -> bool {
        match self.descriptors.remove(&fd) {
            Some(Descriptor::Owned(stream)) => {
                // A duplication of this descriptor becomes the owner, as the
                // file stays open while any descriptor of it does; the rest
                // of the chain rewires to it.
                if let Some((&heir, _)) = self
                    .descriptors
                    .iter()
                    .find(|(_, entry)| matches!(entry, Descriptor::Alias(of) if *of == fd))
                {
                    self.descriptors.insert(heir, Descriptor::Owned(stream));
                    let rewire: Vec<u32> = self
                        .descriptors
                        .iter()
                        .filter_map(|(&other, entry)| {
                            (matches!(entry, Descriptor::Alias(of) if *of == fd) && other != heir)
                                .then_some(other)
                        })
                        .collect();
                    for other in rewire {
                        self.descriptors.insert(other, Descriptor::Alias(heir));
                    }
                } else if stream.temporary {
                    drive.drive_remove(&stream.path);
                }
                true
            }
            Some(Descriptor::Handle(handle)) => {
                // The descriptor owns the kernel handle. Pipe descriptors
                // may share its numeric reference with another descriptor.
                if matches!(drive.handles.get(&handle), Some(GuestObject::Pipe { .. })) {
                    let _ = drive.close_pipe_handle(handle);
                } else {
                    drive.handles.remove(&handle);
                }
                true
            }
            Some(Descriptor::FileHandle(handle)) => {
                release_file_handle(drive, handle);
                true
            }
            Some(Descriptor::Alias(_)) => true,
            // The copy alone closes: the standard stream is not the
            // table's to destroy.
            Some(Descriptor::Standard(_)) => true,
            Some(Descriptor::Shared(file)) => {
                if let Some(stream) = self.open.remove(&file)
                    && let Some(backing) = &stream.pipe
                {
                    let _ = drive.close_pipe_handle(backing.handle);
                }
                memory.release_heap_allocation(PROCESS_HEAP, file);
                true
            }
            None => false,
        }
    }

    /// Drop a stream's shared descriptors when the stream itself is closed,
    /// so a later `_fileno` of a recycled stream address cannot pick them up.
    pub(super) fn drop_descriptors_of(&mut self, file: u64) {
        self.descriptors
            .retain(|_, entry| !matches!(entry, Descriptor::Shared(shared) if *shared == file));
    }

    /// The end-of-file indicator of a stream.
    pub(super) fn end_of_file(&self, file: u64) -> bool {
        self.open.get(&file).is_some_and(|stream| stream.eof)
    }

    /// Set the end-of-file indicator, as the read functions do when they
    /// meet the end: `fread` and `fgetc` share `read_bytes`, which is too
    /// low a level to know what the caller asked for.
    pub(super) fn note_end_of_file(&mut self, file: u64) {
        if let Some(stream) = self.open.get_mut(&file) {
            stream.eof = true;
        }
    }

    /// The error indicator of a stream, set when a read or write through it fails.
    pub(super) fn error_flag(&self, file: u64) -> bool {
        self.open.get(&file).is_some_and(|stream| stream.error)
    }

    /// `clearerr`: both indicators off. False when `file` is not open.
    pub(super) fn clear_errors(&mut self, file: u64) -> bool {
        let Some(stream) = self.open.get_mut(&file) else {
            return false;
        };
        stream.eof = false;
        stream.error = false;
        true
    }

    pub(super) fn read_line(
        &mut self,
        drive: &ObjectState,
        file: u64,
        limit: usize,
    ) -> Result<Option<Vec<u8>>, u32> {
        let stream = self.open.get_mut(&file).ok_or(EBADF)?;
        if !stream.readable {
            // Reading a stream opened without read access is an I/O error the
            // caller observes through the error indicator, not end of file.
            stream.error = true;
            return Err(EBADF);
        }
        if !orient(stream, false) {
            return Err(EBADF);
        }
        // Stream-aware (see `drive_read_into`): the line is translated
        // from a raw window over the host stream when the file is
        // streamed. Text mode consumes two raw bytes per output byte
        // (CR LF), so the window is doubled, as in `read_bytes`.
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
        let ended = start == len || (stream.text && raw.first() == Some(&CTRL_Z));
        if limit == 0 {
            // No room to read a character: an empty line unless the stream
            // has ended.
            return Ok((!ended).then(Vec::new));
        }
        let mut line = Vec::new();
        let mut at = 0usize;
        while line.len() < limit && at < raw.len() {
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
            line.push(byte);
            if byte == b'\n' {
                break;
            }
        }
        // The position advances by the bytes read, from where it was: a read
        // past the end reads nothing and leaves it there, as POSIX leaves it.
        stream.position = start + at as u64;
        if line.is_empty() {
            // End of file: the indicator is set, as ISO C says of the read
            // functions.
            stream.eof = true;
            return Ok(None);
        }
        Ok(Some(line))
    }
}
