impl FileStreams {
    /// The descriptor a `Shared` entry points at its stream through, for
    /// the trigger resolving a descriptor to the pipe it drains.
    pub(super) fn shared_file_of(&self, fd: u32) -> Option<u64> {
        match self.descriptors.get(&fd) {
            Some(Descriptor::Shared(file)) => Some(*file),
            _ => None,
        }
    }

    /// Whether a descriptor number is open, for `_isatty`.
    pub(super) fn has_descriptor(&self, fd: u32) -> bool {
        self.descriptors.contains_key(&fd)
    }

    /// `ungetc`: one byte back onto the stream, the last pushed the first
    /// re-read. The end-of-file indicator clears, as the standard says it
    /// does. The CRT promises a single byte of pushback; this machine's
    /// streams keep stacking, which the standard allows an implementation
    /// to do.
    pub(super) fn ungetc_byte(&mut self, file: u64, byte: u8) -> Result<(), u32> {
        let stream = self.open.get_mut(&file).ok_or(EBADF)?;
        if !stream.readable || !orient(stream, false) {
            return Err(EBADF);
        }
        stream.pushback.push(byte);
        stream.eof = false;
        Ok(())
    }

    /// The descriptor of a stream, for `_fileno`: the one it already has,
    /// or a new one that shares the stream's state, as the CRT's streams
    /// and descriptors share a file.
    pub(super) fn descriptor_of(&mut self, file: u64) -> Result<u32, u32> {
        if !self.open.contains_key(&file) {
            return Err(EBADF);
        }
        if let Some((&fd, _)) = self
            .descriptors
            .iter()
            .find(|(_, entry)| matches!(entry, Descriptor::Shared(shared) if *shared == file))
        {
            return Ok(fd);
        }
        self.insert_descriptor(Descriptor::Shared(file))
    }

    /// The lowest free descriptor from 3, or `EMFILE` when the table is as
    /// full as the CRT's default allows.
    /// Whether one more descriptor fits, so a failing open can refuse
    /// before it creates or truncates anything.
    fn has_descriptor_room(&self) -> bool {
        let mut fd = 3;
        while self.descriptors.contains_key(&fd) {
            fd += 1;
            if fd >= MAX_DESCRIPTORS {
                return false;
            }
        }
        true
    }

    /// `CreateProcess` standard wiring: the exact descriptor becomes the
    /// kernel handle the startup structure named, as an inherited standard
    /// handle is on Windows. Pipe references count, since the child's table
    /// now names them too.
    pub(super) fn wire_handle_as_fd(&mut self, fd: u32, handle: u64) {
        // The reference the child holds was already counted when the process
        // was created - waiting until execution would let the parent's own
        // close-after-create kill the end in between.
        self.descriptors.insert(fd, Descriptor::Handle(handle));
    }

    fn insert_descriptor(&mut self, entry: Descriptor) -> Result<u32, u32> {
        // The CRT allocates the lowest free descriptor. A standard number is
        // free exactly when the guest closed it and no table entry rewires
        // it; an undisturbed one is the standard stream itself, which no
        // allocation may take.
        let mut fd = 0;
        loop {
            let free = !self.descriptors.contains_key(&fd) && (fd >= 3 || self.closed[fd as usize]);
            if free {
                break;
            }
            fd += 1;
            if fd >= MAX_DESCRIPTORS {
                return Err(EMFILE);
            }
        }
        self.descriptors.insert(fd, entry);
        if fd < 3 {
            // The slot is live again exactly as a reused lowio slot is on
            // Windows: the closed mark of the standard stream that number
            // once named does not follow the new descriptor.
            self.closed[fd as usize] = false;
        }
        Ok(fd)
    }

    /// The stream state a descriptor works on: its own for one `_open`
    /// made, or the stream's for one `_fileno` gave out.
    /// The descriptor a duplication chain ends at: itself for one that is
    /// no alias. The chain is short by construction — `_dup2` rewires — so
    /// the bound never acts in practice.
    /// The kernel handle a descriptor wraps, when it wraps one: a pure
    /// lookup for the deferred-child plumbing that must know which pipe a
    /// read is about to drain, unlike `descriptor_handle` which synthesizes
    /// kernel objects for plain file streams.
    pub(super) fn descriptor_kernel_handle(&self, fd: u32) -> Option<u64> {
        let mut at = fd;
        for _ in 0..MAX_DESCRIPTORS {
            match self.descriptors.get(&at)? {
                Descriptor::Alias(next) => at = *next,
                Descriptor::Handle(handle) => return Some(*handle),
                Descriptor::FileHandle(handle) => return Some(**handle),
                _ => return None,
            }
        }
        None
    }

    fn descriptor_terminal(&self, fd: u32) -> Result<u32, u32> {
        let mut at = fd;
        for _ in 0..MAX_DESCRIPTORS {
            match self.descriptors.get(&at).ok_or(EBADF)? {
                Descriptor::Alias(next) => at = *next,
                _ => return Ok(at),
            }
        }
        Err(EBADF)
    }

    fn descriptor_stream(&mut self, fd: u32) -> Result<&mut FileStream, u32> {
        let fd = self.descriptor_terminal(fd)?;
        match self.descriptors.get(&fd).ok_or(EBADF)? {
            Descriptor::Shared(file) => {
                let file = *file;
                self.open.get_mut(&file).ok_or(EBADF)
            }
            Descriptor::Owned(_) => match self.descriptors.get_mut(&fd) {
                Some(Descriptor::Owned(stream)) => Ok(stream),
                _ => Err(EBADF),
            },
            _ => Err(EBADF),
        }
    }

    /// The length and mode a `_fstat64` reports, of the file a descriptor
    /// has open. A removed file reports the length it would have had, as the
    /// descriptor still has it open: zero, the drive carries no content for
    /// it anymore. A pipe end reports the FIFO mode and no size, exactly as
    /// the CRT stats an anonymous pipe; a handle that is no file at all -
    /// a thread, an event - is not a valid file descriptor to stat.
    pub(super) fn descriptor_stat(&self, drive: &ObjectState, fd: u32) -> Result<(u64, u16), u32> {
        const REGULAR: u16 = 0x8000; // _S_IFREG
        const FIFO: u16 = 0x1000; // _S_IFIFO
        let fd = self.descriptor_terminal(fd)?;
        let handle = match self.descriptors.get(&fd).ok_or(EBADF)? {
            Descriptor::Shared(file) => {
                let stream = self.open.get(file).ok_or(EBADF)?;
                let _ = stream;
                return Ok((drive.drive_file_len(&stream.path).unwrap_or(0), REGULAR));
            }
            Descriptor::Owned(stream) => {
                return Ok((drive.drive_file_len(&stream.path).unwrap_or(0), REGULAR));
            }
            Descriptor::Handle(handle) => *handle,
            Descriptor::FileHandle(handle) => **handle,
            _ => return Err(EBADF),
        };
        match drive.handles.get(&handle) {
            Some(GuestObject::Pipe { .. }) => Ok((0, FIFO)),
            Some(GuestObject::File(file)) => {
                Ok((drive.drive_file_len(file.path()).unwrap_or(0), REGULAR))
            }
            _ => Err(EBADF),
        }
    }

    /// The terminal descriptor's stream, mutably: the owned state of an
    /// `_open` descriptor or the shared stream `_fileno` named, as the two
    /// arrangements the CRT keeps a file's state in.
    fn stream_of_descriptor_mut(&mut self, fd: u32) -> Result<&mut FileStream, u32> {
        let fd = self.descriptor_terminal(fd)?;
        match self.descriptors.get(&fd) {
            Some(Descriptor::Owned(_)) => {
                let Some(Descriptor::Owned(stream)) = self.descriptors.get_mut(&fd) else {
                    return Err(EBADF);
                };
                Ok(stream)
            }
            Some(Descriptor::Shared(file)) => {
                let file = *file;
                self.open.get_mut(&file).ok_or(EBADF)
            }
            _ => Err(EBADF),
        }
    }

    /// `_locking(fd, mode, nbytes)`: byte-range locks over the stream's
    /// current position, as Microsoft Learn documents the CRT contract.
    /// Every lock is exclusive and even the stream's own ranges conflict
    /// with a new overlapping one, as LockFile refuses the overlap. The
    /// blocking modes retry ten times over ten seconds on Windows; here a
    /// conflicting range can only belong to another thread of the one
    /// guest process, and a service call cannot wait on it without
    /// deadlocking the table, so the retry window collapses onto the
    /// non-blocking answer - `EDEADLOCK` at once.
    pub(super) fn lock_range(&mut self, fd: u32, mode: u32, nbytes: u32) -> Result<(), u32> {
        if mode > 4 {
            return Err(EINVAL);
        }
        // Resolve first, conflict-scan second, mutate last: the scan reads
        // every live stream of the same path while the mutation needs the
        // one stream alone.
        let (path, position) = {
            let stream = self.stream_of_descriptor_mut(fd)?;
            (stream.path.clone(), stream.position)
        };
        let start = position;
        let end = start.saturating_add(u64::from(nbytes));
        let overlaps = |locked: &(u64, u64)| start < locked.1 && locked.0 < end;
        if mode == 0 {
            // _LK_UNLCK: the exact range the stream locked, as the CRT
            // requires the unlock to match the lock. Anything else is the
            // caller's error, EINVAL as the CRT answers bad arguments.
            let stream = self.stream_of_descriptor_mut(fd)?;
            let Some(index) = stream
                .locks
                .iter()
                .position(|locked| *locked == (start, end))
            else {
                return Err(EINVAL);
            };
            stream.locks.swap_remove(index);
            return Ok(());
        }
        let conflict = self
            .open
            .values()
            .chain(self.descriptors.values().filter_map(|entry| match entry {
                Descriptor::Owned(stream) => Some(stream),
                _ => None,
            }))
            .filter(|stream| stream.path == path)
            .any(|stream| stream.locks.iter().any(overlaps));
        if conflict {
            return Err(EDEADLOCK);
        }
        let stream = self.stream_of_descriptor_mut(fd)?;
        stream.locks.push((start, end));
        Ok(())
    }

    /// `_commit(fd)`: the CRT flushes the file's buffers to storage. The
    /// hosted drive is the storage - writes land in it with no cache below
    /// to flush - so a valid file descriptor has nothing to do and answers
    /// success, while anything that is not a file-backed descriptor is the
    /// caller's error, as the CRT answers `EBADF` for one.
    pub(super) fn commit_descriptor(&mut self, fd: u32) -> Result<(), u32> {
        self.stream_of_descriptor_mut(fd).map(|_| ())
    }

    /// `_fdopen` wraps a descriptor in a stream: the descriptor's state moves
    /// to the open-stream table and the descriptor becomes the stream's own,
    /// exactly the arrangement `_fileno` starts from. Closing the stream then
    /// takes the descriptor with it, as the CRT's `fclose` does. A descriptor
    /// of a standard stream cannot move: `EINVAL`, Xenora's choice.
    pub(super) fn fdopen_stream(
        &mut self,
        memory: &mut GuestMemory,
        drive: &ObjectState,
        fd: u32,
        text: bool,
    ) -> Result<u64, u32> {
        let fd = self.descriptor_terminal(fd)?;
        let pipe = match self.descriptors.get(&fd) {
            Some(Descriptor::Owned(_)) => None,
            // A kernel pipe handle the descriptor took with `_open_osfhandle`
            // becomes a pipe-backed stream: the CRT wraps any open descriptor
            // the same way, as the lowio layer is handle-based on Windows.
            Some(Descriptor::Handle(handle)) => match drive.handles.get(handle) {
                Some(GuestObject::Pipe { state, write }) => Some(PipeBacking {
                    state: std::sync::Arc::clone(state),
                    handle: *handle,
                    write: *write,
                }),
                _ => return Err(EINVAL),
            },
            _ => return Err(EINVAL),
        };
        if self.open.len() >= MAX_OPEN_STREAMS {
            return Err(EMFILE);
        }
        // PHOENIX CI: all opened FILEs expose the same unbuffered legacy fields.
        let file = memory
            .map_heap_allocation(PROCESS_HEAP, 48)
            .map_err(|_| ENOMEM)?;
        match self.descriptors.remove(&fd) {
            Some(Descriptor::Owned(stream)) => {
                self.open.insert(file, stream);
            }
            Some(Descriptor::Handle(_)) if pipe.is_some() => {
                let backing = pipe.expect("pipe backing checked above");
                // The stream owns the kernel handle now: it leaves the
                // descriptor table exactly as the owned state does, and the
                // close of either the stream or the descriptor retires it.
                self.open.insert(
                    file,
                    FileStream {
                        path: String::new(),
                        position: 0,
                        readable: !backing.write,
                        writable: backing.write,
                        append: false,
                        text,
                        temporary: false,
                        eof: false,
                        error: false,
                        orientation: 0,
                        pushback: Vec::new(),
                        osfhandle: None,
                        locks: Vec::new(),
                        pipe: Some(backing),
                    },
                );
            }
            _ => {
                memory.release_heap_allocation(PROCESS_HEAP, file);
                return Err(EINVAL);
            }
        }
        self.descriptors.insert(fd, Descriptor::Shared(file));
        Ok(file)
    }

    /// The inherited pipe references count, as a spawned child's copies are
    /// references of its own: the ends they name stay alive until the child
    /// closes or exits, exactly as a Windows handle inheritance adds to the
    /// kernel object's count. An explicit standard descriptor already has
    /// a reference reserved by CreateProcess.
    pub(super) fn count_inherited_pipe_references(
        &self,
        drive: &mut ObjectState,
        reserved_standard_handles: &[u64],
    ) {
        for (&fd, descriptor) in &self.descriptors {
            if reserved_standard_handles
                .get(fd as usize)
                .is_none_or(|&handle| handle == 0)
                && let Descriptor::Handle(handle) = descriptor
                && matches!(drive.handles.get(handle), Some(GuestObject::Pipe { .. }))
            {
                drive.pipe_ref_add(*handle);
            }
        }
    }

    /// Retire the child's descriptors. Pipe writers notify readers when their
    /// last reference closes. A wrapped file remains open while any process
    /// holds a descriptor for it.
    pub(super) fn close_pipe_ends_for_exit(&mut self, drive: &mut ObjectState) {
        let descriptors = std::mem::take(&mut self.descriptors);
        for (_, descriptor) in descriptors {
            match descriptor {
                Descriptor::Handle(handle)
                    if matches!(drive.handles.get(&handle), Some(GuestObject::Pipe { .. })) =>
                {
                    let _ = drive.close_pipe_handle(handle);
                }
                Descriptor::FileHandle(handle) => release_file_handle(drive, handle),
                _ => {}
            }
        }
    }

    /// `_pipe`: the read end and the write end, sharing the one queue as
    /// the CRT's anonymous pipe shares it. The size and mode arguments do
    /// not act: the queue grows as the writes ask.
    /// `_pipe` is `CreatePipe` plus two `_open_osfhandle` wrappings, as the
    /// CRT builds its pipe on the kernel's: the ends are kernel pipe objects
    /// in the machine-wide object table, so a spawned child inherits them as
    /// the same handles and `_get_osfhandle` answers them for `poll`.
    pub(super) fn pipe_create(&mut self, drive: &mut ObjectState) -> Result<(u32, u32), u32> {
        let mut room = 0;
        for fd in 3..MAX_DESCRIPTORS {
            if !self.descriptors.contains_key(&fd) {
                room += 1;
                if room == 2 {
                    break;
                }
            }
        }
        if room < 2 {
            return Err(EMFILE);
        }
        let shared =
            std::sync::Arc::new(std::sync::Mutex::new(crate::services::files::PipeState {
                write_open: true,
                read_open: true,
                ..crate::services::files::PipeState::default()
            }));
        let Some(read_handle) = drive.next_handle() else {
            return Err(EMFILE);
        };
        drive.insert_handle(
            read_handle,
            GuestObject::Pipe {
                state: std::sync::Arc::clone(&shared),
                write: false,
            },
        );
        let Some(write_handle) = drive.next_handle() else {
            drive.handles.remove(&read_handle);
            return Err(EMFILE);
        };
        drive.insert_handle(
            write_handle,
            GuestObject::Pipe {
                state: shared,
                write: true,
            },
        );
        drive.pipe_ref_add(read_handle);
        drive.pipe_ref_add(write_handle);
        let read = match self.insert_descriptor(Descriptor::Handle(read_handle)) {
            Ok(fd) => fd,
            Err(errno) => {
                drive.pipe_ref_release(read_handle);
                drive.pipe_ref_release(write_handle);
                drive.handles.remove(&read_handle);
                drive.handles.remove(&write_handle);
                return Err(errno);
            }
        };
        let write = match self.insert_descriptor(Descriptor::Handle(write_handle)) {
            Ok(fd) => fd,
            Err(errno) => {
                self.descriptors.remove(&read);
                drive.pipe_ref_release(read_handle);
                drive.pipe_ref_release(write_handle);
                drive.handles.remove(&read_handle);
                drive.handles.remove(&write_handle);
                return Err(errno);
            }
        };
        Ok((read, write))
    }

    /// `_dup`: the lowest free descriptor sharing the file position, as the
    /// CRT's duplication shares it.
    pub(super) fn descriptor_duplicate(&mut self, fd: u32) -> Result<u32, u32> {
        let standard = match self.descriptor_terminal(fd) {
            Ok(_) => None,
            Err(errno) if fd < 3 && errno == EBADF => Some(fd),
            Err(errno) => return Err(errno),
        };
        if !self.has_descriptor_room() {
            return Err(EMFILE);
        }
        match standard {
            // One of the three the table does not carry: the copy is the
            // standard stream's entry of its own, as the CRT's table holds
            // the standard handles in the same entries everything copies.
            Some(n) => self.insert_descriptor(Descriptor::Standard(n)),
            None => {
                // A duplication of a standard copy is another copy of the
                // stream, not an alias of the first copy: the CRT's entries
                // are independent, and closing one leaves the others open.
                if let Some(n) = self.standard_terminal(fd) {
                    return self.insert_descriptor(Descriptor::Standard(n));
                }
                if let Some(Descriptor::FileHandle(handle)) = self.descriptors.get(&fd) {
                    return self.insert_descriptor(Descriptor::FileHandle(Arc::clone(handle)));
                }
                self.insert_descriptor(Descriptor::Alias(fd))
            }
        }
    }

    /// The standard descriptor a duplication chain ends at, for the service
    /// layer to route back to the standard stream: the streams live outside
    /// this table, so only the layer owning them can answer for them.
    pub(super) fn standard_terminal(&self, fd: u32) -> Option<u32> {
        let terminal = self.descriptor_terminal(fd).ok()?;
        match self.descriptors.get(&terminal) {
            Some(Descriptor::Standard(n)) => Some(*n),
            _ => None,
        }
    }

    /// `_dup2`: `target` becomes the duplication, closed first as the CRT
    /// closes it, unless it already is `fd`.
    pub(super) fn descriptor_duplicate2(
        &mut self,
        memory: &mut GuestMemory,
        drive: &mut ObjectState,
        fd: u32,
        target: u32,
    ) -> Result<u32, u32> {
        if self.descriptor_terminal(fd).is_err() && fd >= 3 {
            return Err(EBADF);
        }
        if target >= MAX_DESCRIPTORS {
            return Err(EBADF);
        }
        if target == fd {
            return Ok(target);
        }
        if self.descriptors.contains_key(&target) {
            self.descriptor_close(memory, drive, target);
        }
        if let Some(n) = self.standard_terminal(fd) {
            // A copy of a copy is the stream's own entry, independent of
            // the one it was made from.
            self.descriptors.insert(target, Descriptor::Standard(n));
        } else if let Some(Descriptor::Handle(handle)) = self.descriptors.get(&fd) {
            // A wrapped kernel handle carries no position: the copy is the
            // same object, as the CRT's duplication shares it directly.
            // Copying the variant rather than aliasing keeps the object
            // alive when the shell closes the original descriptor, which
            // its pipe redirection always does.
            let handle = *handle;
            if matches!(drive.handles.get(&handle), Some(GuestObject::Pipe { .. })) {
                drive.pipe_ref_add(handle);
            }
            self.descriptors.insert(target, Descriptor::Handle(handle));
        } else if let Some(Descriptor::FileHandle(handle)) = self.descriptors.get(&fd) {
            self.descriptors
                .insert(target, Descriptor::FileHandle(Arc::clone(handle)));
        } else if self.descriptors.contains_key(&fd) {
            self.descriptors.insert(target, Descriptor::Alias(fd));
        } else {
            // The terminal check above passed only for the standard
            // descriptors the table does not carry.
            self.descriptors.insert(target, Descriptor::Standard(fd));
        }
        if target < 3 {
            // The number answers through the table now, exactly as a lowio
            // slot a duplication reused does: the closed mark of the
            // standard stream does not follow it.
            self.closed[target as usize] = false;
        }
        Ok(target)
    }
}
