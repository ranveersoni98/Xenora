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

include!("crt_files_parts/stream_core.rs");

include!("crt_files_parts/descriptors_pipe.rs");

include!("crt_files_parts/descriptor_io.rs");

include!("crt_files_parts/handles.rs");

include!("crt_files_parts/tests.rs");
