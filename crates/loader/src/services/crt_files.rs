// SPDX-License-Identifier: GPL-3.0-or-later

//! The C runtime's file streams: what `fopen` opens.
//!
//! A stream reads and writes a file on the in-memory `C:` drive that the
//! handle services in `files.rs` also use, as the C runtime sits on Win32
//! files on Windows. The rules are from the Microsoft Learn pages "fopen,
//! _wfopen", "fclose, _fcloseall", "fgets, fgetws" and "perror, _wperror".
//!
//! Modes: `r`, `w` or `a`, then any of `+`, `b` and `t`. In text mode, which
//! is the default as `_fmode` starts as `_O_TEXT`, "LF characters are
//! translated to CR-LF combinations on output", "CR-LF combinations are
//! translated into single line feeds on input", and "CTRL+Z is interpreted as
//! an end-of-file character on input".
//!
//! Nothing is buffered: a write reaches the drive at once. A position is the
//! byte offset in the file on the drive, in text mode too, so a position
//! that `_ftelli64` or `fgetpos` returned can be given back to `_fseeki64` or
//! `fsetpos` ("fseek, _fseeki64", "ftell, _ftelli64", "fgetpos", "fsetpos").

use super::GuestObject;
use super::ObjectState;
use super::files::overlay_mount::is_package_key;
use super::files::{DriveEntry, is_nul_path};
use crate::memory::{GuestMemory, PROCESS_HEAP};
use std::collections::BTreeMap;
use std::sync::Arc;

/// errno.h values.
pub(super) const ENOENT: u32 = 2;
pub(super) const EBADF: u32 = 9;
/// The CRT's broken pipe error, the value the Windows CRT documents.
pub(super) const EPIPE: u32 = 32;
/// A wide character the C locale cannot write.
pub(super) const EILSEQ: u32 = 42;
pub(super) const ENOMEM: u32 = 12;
pub(super) const EACCES: u32 = 13;
pub(super) const EINVAL: u32 = 22;
pub(super) const EDEADLOCK: u32 = 36;
pub(super) const EMFILE: u32 = 24;
pub(super) const ERANGE: u32 = 34;
pub(super) const ENOSPC: u32 = 28;
/// The socket transfer errors the descriptor path can report. The values are
/// the Microsoft C runtime's, not the host's: `EAGAIN` 11, `EFAULT` 14 and
/// `EMSGSIZE` 115.
pub(super) const EAGAIN: u32 = 11;
pub(super) const EFAULT: u32 = 14;
pub(super) const EMSGSIZE: u32 = 115;

/// The most streams `fopen` keeps open at once.
pub(super) const MAX_OPEN_STREAMS: usize = 64;
/// `EEXIST`, for `_open` with `_O_CREAT | _O_EXCL`.
pub(super) const EEXIST: u32 = 17;
/// The most file descriptors, as the CRT's default table size is 8192.
pub(super) const MAX_DESCRIPTORS: u32 = 8192;
/// `CTRL+Z`, which ends the input of a text-mode stream.
const CTRL_Z: u8 = 0x1A;

/// The text `perror` prints for an `errno` value. The page gives the text for
/// a missing file in its example; the others are the usual C library wording
/// and are Xenora's choice.
pub(super) fn error_text(errno: u32) -> &'static str {
    match errno {
        0 => "No error",
        ENOENT => "No such file or directory",
        EBADF => "Bad file descriptor",
        ENOMEM => "Not enough space",
        EACCES => "Permission denied",
        EINVAL => "Invalid argument",
        EMFILE => "Too many open files",
        ENOSPC => "No space left on device",
        ERANGE => "Result too large",
        _ => "Unknown error",
    }
}

pub(super) struct Mode {
    readable: bool,
    writable: bool,
    /// Every write goes to the end of the file.
    append: bool,
    /// The file must already exist.
    existing: bool,
    /// The file's contents are destroyed on opening.
    truncate: bool,
    /// Visible inside the services tree for `_fdopen`, which wires the
    /// translation the mode selects onto the pipe-backed stream it builds.
    pub(super) text: bool,
}

/// `r`, `w` or `a` first, then `+`, `b` and `t` in any order, each at most
/// once and not both `b` and `t`. Anything else is not a mode this runtime
/// opens, including the other characters the page lists.
pub(super) fn parse_mode(mode: &[u8], default_binary: bool) -> Option<Mode> {
    let (&kind, rest) = mode.split_first()?;
    let (mut update, mut binary, mut text) = (false, false, false);
    for &byte in rest {
        let seen = match byte {
            b'+' => &mut update,
            b'b' => &mut binary,
            b't' => &mut text,
            _ => return None,
        };
        if std::mem::replace(seen, true) {
            return None;
        }
    }
    if binary && text {
        return None;
    }
    let (readable, writable, append, existing, truncate) = match kind {
        b'r' => (true, update, false, true, false),
        b'w' => (update, true, false, false, true),
        b'a' => (update, true, true, false, false),
        _ => return None,
    };
    // An explicit b or t fixes the translation; without one the stream
    // takes the `_fmode` default, exactly as the CRT documents fopen.
    Some(Mode {
        readable,
        writable,
        append,
        existing,
        truncate,
        text: if binary {
            false
        } else if text {
            true
        } else {
            !default_binary
        },
    })
}

/// The first io operation on a stream fixes its orientation, as the CRT
/// fixes it: byte or wide. The other kind then fails. Returns false for a
/// conflict.
fn orient(stream: &mut FileStream, wide: bool) -> bool {
    let wanted = if wide { 2 } else { 1 };
    if stream.orientation == 0 {
        stream.orientation = wanted;
    }
    stream.orientation == wanted
}

/// The pipe end a `_fdopen` stream wraps when the descriptor it took was a
/// kernel pipe handle: the shared pipe state, the handle the stream owns and
/// closes with itself, and which end it is. A pipe-backed stream has no drive
/// file: reads drain the pipe, writes feed it, and there is no position to
/// seek, exactly as a pipe on Windows has none.
#[derive(Clone)]
struct PipeBacking {
    state: std::sync::Arc<std::sync::Mutex<crate::services::files::PipeState>>,
    handle: u64,
    write: bool,
}

#[derive(Clone)]
struct FileStream {
    path: String,
    /// Where the next read, or the next write of a stream that does not
    /// append, takes place.
    position: u64,
    readable: bool,
    writable: bool,
    append: bool,
    text: bool,
    /// `tmpfile` opened it or `_O_TEMPORARY` was passed: the file is
    /// deleted when the stream or its descriptor closes.
    temporary: bool,
    /// The end-of-file indicator, set when a read meets the end (or the
    /// CTRL+Z of a text stream) and cleared by `clearerr` or a seek.
    eof: bool,
    /// The error indicator, set when a write through the stream fails and
    /// cleared by `clearerr` — the write reports its `errno` at once too.
    error: bool,
    /// The C orientation: 0 unoriented, 1 byte, 2 wide. The first io
    /// operation sets it; the other kind of operation then fails.
    orientation: u8,
    /// Bytes `ungetc` pushed back, in push order: the last byte pushed is
    /// the first one a read hands out again, as the CRT stacks them.
    pushback: Vec<u8>,
    /// The kernel file object `_get_osfhandle` synthesized for this stream,
    /// lazily, the first time a guest asks. Every CRT file descriptor has a
    /// kernel handle behind it on Windows - the CRT itself opens files on
    /// top of CreateFile - and win32 layers that implement their `fstat`
    /// through `_get_osfhandle` and the file-type queries depend on it. The
    /// object carries its own position cell, exactly as the kernel handle
    /// of a real CRT stream does next to the stream's buffered position.
    osfhandle: Option<u64>,
    /// Byte ranges `_locking` holds, as (start, end) pairs with the end
    /// exclusive. They live in the stream itself: a duplication shares them
    /// exactly as it shares the position, and closing the last descriptor
    /// of the stream releases them without any table to sweep.
    locks: Vec<(u64, u64)>,
    /// The pipe end the stream wraps, when `_fdopen` took a pipe descriptor.
    pipe: Option<PipeBacking>,
}

/// A file descriptor, as `_open` and `_fileno` hand out. 0, 1 and 2 are
/// the standard streams and never enter this table.
enum Descriptor {
    /// `_open` opened it: the state is its own.
    Owned(FileStream),
    /// `_fileno` gave it out for a stream: the state is the stream's, as
    /// the CRT shares one file between a stream and its descriptor.
    Shared(u64),
    /// `_dup` or `_dup2` made it: the state is another descriptor's, as the
    /// CRT shares the file position across the duplication.
    Alias(u32),
    /// A pipe end or a standard descriptor wired to a kernel handle.
    /// The shared drive counts pipe references.
    Handle(u64),
    /// A wrapped regular file. Duplicates and spawned children own a
    /// reference to the same handle and share its position in the drive.
    FileHandle(Arc<u64>),
    /// A Winsock socket wrapped by `_open_osfhandle`. The socket table lives
    /// on the service state, so this entry records the endpoint only; the
    /// service layer routes reads, writes and the final close to it. Each
    /// duplication is another entry for the same socket, and the socket is
    /// destroyed when the last entry goes, so a `_dup` survives the close of
    /// the descriptor it came from.
    Socket(u64),
    /// `_dup` or `_dup2` made it from one of the three standard descriptors:
    /// the state is the standard stream's, which the runtime keeps outside
    /// the table - so the entry only records which one it is a copy of.
    /// Closing it removes the copy alone; the stream answers for it exactly
    /// as it answers for the original.
    Standard(u32),
}

#[derive(Default)]
pub(super) struct FileStreams {
    /// Open streams by the guest address of their `FILE` object.
    open: BTreeMap<u64, FileStream>,
    /// The counter `tmpnam` and `tmpfile` names come from.
    temporary_counter: u32,
    /// Open file descriptors by their number.
    descriptors: BTreeMap<u32, Descriptor>,
    /// The standard descriptors the guest closed. The CRT does not reserve
    /// 0, 1 and 2: a closed one is free for the next allocation, exactly as
    /// any other number, and the close-then-open redirection idiom depends
    /// on landing on it.
    pub(super) closed: [bool; 3],
}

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
                    // A socket descriptor does not carry into a spawned
                    // child. The Winsock table is process state and the
                    // child starts with an empty one, so copying the entry
                    // would leave a descriptor naming an endpoint the child
                    // cannot see. Windows inherits a duplicated handle; this
                    // machine cannot duplicate the endpoint itself.
                    Descriptor::Socket(_) => return None,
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
        let path = drive.stream_path(name).ok_or(EINVAL)?;
        if self.open.len() >= MAX_OPEN_STREAMS {
            return Err(EMFILE);
        }
        // Opening follows symlinks exactly as Windows does: the stream
        // references the resolved file, and even a creation through a
        // dangling link creates the target the link names.
        let path = drive.drive_follow(&path, true).unwrap_or(path);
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
        if is_package_key(&path) {
            admit_package_open(drive, &path, mode.writable, create, mode.truncate)?;
        }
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
        if mode.truncate && !drive.drive_truncate(&path) && is_package_key(&path) {
            memory.release_heap_allocation(PROCESS_HEAP, file);
            return Err(EACCES);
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
        // A refusal was already reported by `commit_stream`; the content
        // stays cached for the host's synchronization to report again.
        let _ = drive.file_closed(&stream.path);
        if let Some(backing) = &stream.pipe {
            // The stream owned the kernel handle exactly as the descriptor
            // did: closing it is the close of one pipe reference.
            let _ = drive.close_pipe_handle(backing.handle);
        }
        self.drop_descriptors_of(file);
        memory.release_heap_allocation(PROCESS_HEAP, file);
        true
    }

    /// Writes the package file a stream names to the overlay before it
    /// closes, so `fclose` can report a refusal.
    pub(super) fn commit_stream(&self, drive: &ObjectState, file: u64) -> Result<(), u32> {
        self.open
            .get(&file)
            .map_or(Ok(()), |stream| drive.commit_file(&stream.path))
    }

    /// The same for the file a descriptor names.
    pub(super) fn commit_descriptor_file(&self, drive: &ObjectState, fd: u32) -> Result<(), u32> {
        let Ok(fd) = self.descriptor_terminal(fd) else {
            return Ok(());
        };
        match self.descriptors.get(&fd) {
            Some(Descriptor::Owned(stream)) => drive.commit_file(&stream.path),
            Some(Descriptor::Shared(file)) => self.commit_stream(drive, *file),
            Some(Descriptor::Handle(handle)) => commit_handle(drive, *handle),
            Some(Descriptor::FileHandle(handle)) => commit_handle(drive, **handle),
            _ => Ok(()),
        }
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
        let file = memory
            .map_heap_allocation(PROCESS_HEAP, 8)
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
        let file_arc = drive.drive_file_arc(&stream.path).ok_or(EBADF)?;
        let file_data = file_arc.lock().expect("synthetic file");
        let len = file_data.len();
        let mut at = stream.position.min(len);
        if limit == 0 {
            let ended = at == len || (stream.text && file_data.read_byte(at) == Some(CTRL_Z));
            return Ok((!ended).then(Vec::new));
        }
        let mut line = Vec::new();
        while line.len() < limit {
            let Some(mut byte) = file_data.read_byte(at) else {
                stream.eof = true;
                break;
            };
            if stream.text {
                if byte == CTRL_Z {
                    stream.eof = true;
                    break;
                }
                if byte == b'\r' && file_data.read_byte(at + 1) == Some(b'\n') {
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
        stream.position = at;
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
        let data = drive.drive_file_bytes(&stream.path).ok_or(EBADF)?;
        let at = usize::try_from(stream.position).map_or(data.len(), |at| at.min(data.len()));
        Ok((data, at, stream.text))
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
            let file_arc = drive.drive_file_arc(&stream.path).ok_or(EBADF)?;
            let file_data = file_arc.lock().expect("synthetic file");
            let len = file_data.len();
            let mut at = stream.position.min(len);
            let start = at;
            while bytes.len() < limit && at < len {
                let mut byte = file_data.read_byte(at).unwrap_or(0);
                if stream.text {
                    if byte == CTRL_Z {
                        break;
                    }
                    if byte == b'\r' && file_data.read_byte(at + 1) == Some(b'\n') {
                        at += 1;
                        byte = b'\n';
                    }
                }
                at += 1;
                bytes.push(byte);
            }
            stream.position += at - start;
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
    /// caller's error, as the CRT answers `EBADF` for one. A package file's
    /// overlay write is the caller's, through `commit_descriptor_file`.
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
        let file = memory
            .map_heap_allocation(PROCESS_HEAP, 8)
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
                if let Some(socket) = self.descriptor_socket(fd) {
                    return self.insert_descriptor(Descriptor::Socket(socket));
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
        } else if let Some(socket) = self.descriptor_socket(fd) {
            // A duplication of a socket wraps the same endpoint; the last
            // descriptor to close is the one that destroys it.
            self.descriptors.insert(target, Descriptor::Socket(socket));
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
        let path = drive.stream_path(name).ok_or(EINVAL)?;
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
        if is_package_key(&path) {
            admit_package_open(drive, &path, writable, create, truncate)?;
        }
        if create && !device && !drive.drive_create(&path) {
            return Err(ENOSPC);
        }
        if truncate && !device && !drive.drive_truncate(&path) && is_package_key(&path) {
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
            let file_arc = drive.drive_file_arc(&position_path).ok_or(EBADF)?;
            let file_data = file_arc.lock().expect("synthetic file");
            let len = file_data.len();
            let mut at = stream.position.min(len);
            let start = at;
            while bytes.len() < limit && at < len {
                let mut byte = file_data.read_byte(at).unwrap_or(0);
                if stream.text {
                    if byte == CTRL_Z {
                        break;
                    }
                    if byte == b'\r' && file_data.read_byte(at + 1) == Some(b'\n') {
                        at += 1;
                        byte = b'\n';
                    }
                }
                at += 1;
                bytes.push(byte);
            }
            stream.position += at - start;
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

    /// `_open_osfhandle` for a Winsock socket. The caller has already matched
    /// the handle against the socket table, which this table cannot see; the
    /// entry it records takes the CRT's ownership of the endpoint exactly as
    /// a pipe entry does.
    pub(super) fn open_socket_descriptor(&mut self, socket: u64) -> Result<u32, u32> {
        self.insert_descriptor(Descriptor::Socket(socket))
    }

    /// The socket a descriptor wraps, following duplications. `None` for every
    /// descriptor that is not a socket, which keeps the Win32 handle and file
    /// streams on their existing paths.
    pub(super) fn descriptor_socket(&self, fd: u32) -> Option<u64> {
        let mut at = fd;
        for _ in 0..MAX_DESCRIPTORS {
            match self.descriptors.get(&at)? {
                Descriptor::Alias(next) => at = *next,
                Descriptor::Socket(socket) => return Some(*socket),
                _ => return None,
            }
        }
        None
    }

    /// Whether any descriptor still wraps `socket`. The CRT close path asks
    /// this after removing one entry: only the last reference destroys the
    /// socket, so a duplication keeps it alive.
    pub(super) fn socket_is_referenced(&self, socket: u64) -> bool {
        self.descriptors
            .keys()
            .any(|fd| self.descriptor_socket(*fd) == Some(socket))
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
            // A socket descriptor answers the SOCKET it wraps, exactly the
            // inverse of `_open_osfhandle`: the Winsock verbs accept it again.
            Some(Descriptor::Socket(socket)) => return Ok(*socket),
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
                } else {
                    if stream.temporary {
                        drive.drive_remove(&stream.path);
                    }
                    let _ = drive.file_closed(&stream.path);
                }
                true
            }
            Some(Descriptor::Handle(handle)) => {
                // The descriptor owns the kernel handle. Pipe descriptors
                // may share its numeric reference with another descriptor.
                if matches!(drive.handles.get(&handle), Some(GuestObject::Pipe { .. })) {
                    let _ = drive.close_pipe_handle(handle);
                } else {
                    let _ = drive.close_file_handle(handle);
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
            // The service layer closes the socket once the last descriptor
            // of it is gone; removing this entry is all this table owns.
            Some(Descriptor::Socket(_)) => true,
            Some(Descriptor::Shared(file)) => {
                if let Some(stream) = self.open.remove(&file) {
                    if let Some(backing) = &stream.pipe {
                        let _ = drive.close_pipe_handle(backing.handle);
                    }
                    let _ = drive.file_closed(&stream.path);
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
        let file_arc = drive.drive_file_arc(&stream.path).ok_or(EBADF)?;
        let file_data = file_arc.lock().expect("synthetic file");
        let len = file_data.len();
        let mut at = stream.position.min(len);
        let ended = at == len || (stream.text && file_data.read_byte(at) == Some(CTRL_Z));
        if limit == 0 {
            // No room to read a character: an empty line unless the stream
            // has ended.
            return Ok((!ended).then(Vec::new));
        }
        let mut line = Vec::new();
        while line.len() < limit && at < len {
            let mut byte = file_data.read_byte(at).unwrap_or(0);
            if stream.text {
                if byte == CTRL_Z {
                    break;
                }
                if byte == b'\r' && file_data.read_byte(at + 1) == Some(b'\n') {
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
        stream.position = at;
        if line.is_empty() {
            // End of file: the indicator is set, as ISO C says of the read
            // functions.
            stream.eof = true;
            return Ok(None);
        }
        Ok(Some(line))
    }
}

/// The pipe cap of the kernel pipes, so a CRT write plays by the same
/// rules as a `WriteFile` one.
const PIPE_CAP: usize = 16 * 1024 * 1024;

/// The access bits of a kernel file object, as CreateFile takes them.
const FILE_READ: u32 = 0x8000_0000;
const FILE_WRITE: u32 = 0x4000_0000;

fn release_file_handle(drive: &mut ObjectState, handle: Arc<u64>) {
    if let Some(handle) = Arc::into_inner(handle) {
        let _ = drive.close_file_handle(handle);
    }
}

fn commit_handle(drive: &ObjectState, handle: u64) -> Result<(), u32> {
    match drive.handles.get(&handle) {
        Some(GuestObject::File(file)) => drive.commit_file(file.path()),
        _ => Ok(()),
    }
}

/// What a C runtime open of a package file is refused for before anything is
/// allocated: a change on a read-only drive, and content that cannot be
/// cached.
fn admit_package_open(
    drive: &ObjectState,
    path: &str,
    writable: bool,
    create: bool,
    truncate: bool,
) -> Result<(), u32> {
    if (writable || create || truncate) && !drive.package_writable() {
        return Err(EACCES);
    }
    if !create && !truncate && drive.package_storage(path).is_err() {
        return Err(EACCES);
    }
    Ok(())
}

/// `_read` of a handle descriptor: the pipe drains, the oldest byte first.
/// An empty pipe with its write end still open cannot block — the guest is
/// the only thread that could fill it — so the read answers what is there,
/// and the end-of-file emptiness is honest only once the write end closes.
fn handle_read(drive: &super::ObjectState, handle: u64, limit: usize) -> Result<Vec<u8>, u32> {
    let found = drive.handles.get(&handle);
    match found {
        Some(GuestObject::Pipe { state, write }) => {
            if *write {
                return Err(EACCES);
            }
            let mut pipe = state.lock().expect("pipe state");
            let mut bytes = Vec::new();
            while bytes.len() < limit {
                let Some(byte) = pipe.buffer.pop_front() else {
                    break;
                };
                bytes.push(byte);
            }
            Ok(bytes)
        }
        Some(GuestObject::File(file)) => {
            use std::sync::atomic::Ordering;
            if file.access & FILE_READ == 0 {
                return Err(EACCES);
            }
            let file_arc = drive.drive_file_arc(file.path()).ok_or(EBADF)?;
            let file_data = file_arc.lock().expect("synthetic file");
            let position = file.position().load(Ordering::Relaxed);
            let available = file_data.len().saturating_sub(position);
            let taken = usize::try_from(available).unwrap_or(usize::MAX).min(limit);
            let mut bytes = vec![0; taken];
            file_data.read_at(position, &mut bytes);
            file.position()
                .store(position + taken as u64, Ordering::Relaxed);
            Ok(bytes)
        }
        _ => Err(EBADF),
    }
}

/// `_write` of one: the pipe fills, within the same cap the kernel applies.
fn handle_write(drive: &mut super::ObjectState, handle: u64, bytes: &[u8]) -> Result<(), u32> {
    match drive.handles.get(&handle) {
        Some(GuestObject::Pipe { state, write }) => {
            if !*write {
                return Err(EACCES);
            }
            let mut pipe = state.lock().expect("pipe state");
            if !pipe.read_open {
                return Err(EPIPE);
            }
            if pipe.buffer.len() + bytes.len() > PIPE_CAP {
                return Err(ENOSPC);
            }
            pipe.buffer.extend(bytes);
            Ok(())
        }
        Some(GuestObject::File(_)) => {
            use std::sync::atomic::Ordering;
            // The object lookup ends before the drive write, which borrows
            // the state again: the path and the position cell are the file's.
            let Some(GuestObject::File(file)) = drive.handles.get(&handle) else {
                return Err(EBADF);
            };
            if file.access & FILE_WRITE == 0 {
                return Err(EACCES);
            }
            let path = file.path().to_owned();
            let cell = std::sync::Arc::clone(file.position());
            let position = cell.load(Ordering::Relaxed);
            if !bytes.is_empty() {
                let written = drive.drive_write(&path, position, bytes).ok_or(EBADF)?;
                if !written {
                    return Err(ENOSPC);
                }
            }
            cell.store(position + bytes.len() as u64, Ordering::Relaxed);
            Ok(())
        }
        _ => Err(EBADF),
    }
}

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
