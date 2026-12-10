// SPDX-License-Identifier: GPL-3.0-or-later

//! C runtime file streams and the Win32 file services on one drive (issue
//! #402). On Windows the C runtime's streams sit on Win32 files, so a file
//! written through one is the file read through the other.
//!
//! In text mode a C stream writes each line feed as a carriage return and a
//! line feed and reads the pair back as a line feed (Microsoft Learn, "fopen,
//! _wfopen"). `ReadFile` and `WriteFile` transfer bytes as they are. Expected
//! bytes are what each test wrote, with that translation applied by hand.

mod support;

use support::*;
use xenora_loader::cpu::ExitReason;

const KERNEL32: &str = "kernel32.dll";
const UCRT: &str = "ucrtbase.dll";

const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "CreateFileW"),
    (KERNEL32, "ReadFile"),
    (KERNEL32, "WriteFile"),
    (KERNEL32, "CloseHandle"),
    (KERNEL32, "CreateDirectoryW"),
    (KERNEL32, "CreateDirectoryA"),
    (KERNEL32, "RemoveDirectoryA"),
    (KERNEL32, "DeleteFileW"),
    (KERNEL32, "MoveFileA"),
    (KERNEL32, "CopyFileW"),
    (KERNEL32, "CopyFileA"),
    (KERNEL32, "FindFirstFileA"),
    (KERNEL32, "FindNextFileA"),
    (KERNEL32, "FindClose"),
    (KERNEL32, "GetFullPathNameA"),
    (KERNEL32, "GetFileInformationByHandle"),
    (KERNEL32, "SetFileAttributesW"),
    (KERNEL32, "SetFilePointer"),
    (KERNEL32, "GetTempFileNameA"),
    (KERNEL32, "GetLastError"),
    (UCRT, "fopen"),
    (UCRT, "fclose"),
    (UCRT, "fgets"),
    (UCRT, "fputs"),
    (UCRT, "_errno"),
    (UCRT, "malloc"),
    (UCRT, "free"),
    (UCRT, "__p__fmode"),
];

const GENERIC_READ: u64 = 0x8000_0000;
const GENERIC_WRITE: u64 = 0x4000_0000;
const CREATE_ALWAYS: u64 = 2;
const OPEN_EXISTING: u64 = 3;
const INVALID_HANDLE: u64 = u64::MAX;
const ENOENT: u32 = 2;
const EBADF: u32 = 9;
const ENOMEM: u32 = 12;
const EACCES: u32 = 13;

// Scratch layout: a wide name, a narrow name, a mode, a transfer buffer and a
// count.
const WIDE: u64 = SCRATCH;
const NARROW: u64 = SCRATCH + 0x200;
const MODE: u64 = SCRATCH + 0x300;
const BUFFER: u64 = SCRATCH + 0x400;
const COUNT: u64 = SCRATCH + 0x800;

fn guest() -> Guest {
    Guest::new(IMPORTS, &[])
}

fn narrow(guest: &mut Guest, at: u64, text: &str) -> u64 {
    guest.memory.write_bytes(at, text.as_bytes()).unwrap();
    guest.memory.write_u8(at + text.len() as u64, 0).unwrap();
    at
}

fn wide(guest: &mut Guest, text: &str) -> u64 {
    let units: Vec<u8> = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    guest.memory.write_bytes(WIDE, &units).unwrap();
    WIDE
}

fn errno(guest: &mut Guest) -> u32 {
    let address = guest.call("_errno", &[]);
    guest.u32_at(address)
}

fn fopen(guest: &mut Guest, name: &str, mode: &str) -> u64 {
    let name = narrow(guest, NARROW, name);
    let mode = narrow(guest, MODE, mode);
    guest.call("fopen", &[name, mode])
}

/// `CreateFileW` with no sharing restriction on later opens.
fn create_file(guest: &mut Guest, name: &str, access: u64, disposition: u64) -> u64 {
    let name = wide(guest, name);
    guest.call("CreateFileW", &[name, access, 3, 0, disposition, 0, 0])
}

/// Everything `ReadFile` returns for a file, up to 256 bytes.
fn read_through_win32(guest: &mut Guest, name: &str) -> Vec<u8> {
    let handle = create_file(guest, name, GENERIC_READ, OPEN_EXISTING);
    assert_ne!(handle, INVALID_HANDLE, "{name}");
    assert_eq!(guest.call("ReadFile", &[handle, BUFFER, 256, COUNT, 0]), 1);
    let count = guest.u32_at(COUNT) as usize;
    let mut bytes = vec![0; count];
    guest.memory.read_bytes(BUFFER, &mut bytes).unwrap();
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
    bytes
}

fn write_through_win32(guest: &mut Guest, name: &str, bytes: &[u8]) {
    let handle = create_file(guest, name, GENERIC_WRITE, CREATE_ALWAYS);
    assert_ne!(handle, INVALID_HANDLE, "{name}");
    guest.memory.write_bytes(BUFFER, bytes).unwrap();
    let count = bytes.len() as u64;
    assert_eq!(
        guest.call("WriteFile", &[handle, BUFFER, count, COUNT, 0]),
        1
    );
    assert_eq!(u64::from(guest.u32_at(COUNT)), count);
    assert_eq!(guest.call("CloseHandle", &[handle]), 1);
}

fn put(guest: &mut Guest, stream: u64, text: &str) -> u32 {
    let text = narrow(guest, BUFFER, text);
    guest.call("fputs", &[text, stream]) as u32
}

/// One `fgets` of up to 127 characters.
fn get(guest: &mut Guest, stream: u64) -> Option<Vec<u8>> {
    if guest.call("fgets", &[BUFFER, 128, stream]) == 0 {
        return None;
    }
    let mut bytes = vec![0; 128];
    guest.memory.read_bytes(BUFFER, &mut bytes).unwrap();
    let end = bytes.iter().position(|byte| *byte == 0).unwrap();
    bytes.truncate(end);
    Some(bytes)
}

#[test]
fn a_file_written_through_a_c_stream_is_read_through_win32() {
    let mut guest = guest();
    // Text mode stores a carriage return before each line feed.
    let stream = fopen(&mut guest, "from-c.txt", "w");
    assert_ne!(stream, 0);
    assert_eq!(put(&mut guest, stream, "line one\nline two\n"), 0);
    assert_eq!(guest.call("fclose", &[stream]) as u32, 0);
    assert_eq!(
        read_through_win32(&mut guest, "C:\\from-c.txt"),
        b"line one\r\nline two\r\n"
    );
    // Binary mode stores what was written.
    let stream = fopen(&mut guest, "from-c.bin", "wb");
    assert_eq!(put(&mut guest, stream, "raw\nbytes"), 0);
    assert_eq!(guest.call("fclose", &[stream]) as u32, 0);
    assert_eq!(read_through_win32(&mut guest, "from-c.bin"), b"raw\nbytes");
    // Nothing is held back: the bytes are on the drive before fclose.
    let stream = fopen(&mut guest, "unflushed.bin", "wb");
    assert_eq!(put(&mut guest, stream, "now"), 0);
    assert_eq!(read_through_win32(&mut guest, "unflushed.bin"), b"now");
    assert_eq!(guest.call("fclose", &[stream]) as u32, 0);
}

#[test]
fn a_file_written_through_win32_is_read_through_a_c_stream() {
    let mut guest = guest();
    write_through_win32(&mut guest, "C:\\from-win32.txt", b"win32\r\ndata\nlast");
    // Text mode reads the pair as one line feed and leaves a lone one alone.
    let stream = fopen(&mut guest, "from-win32.txt", "r");
    assert_ne!(stream, 0);
    assert_eq!(get(&mut guest, stream).as_deref(), Some(&b"win32\n"[..]));
    assert_eq!(get(&mut guest, stream).as_deref(), Some(&b"data\n"[..]));
    assert_eq!(get(&mut guest, stream).as_deref(), Some(&b"last"[..]));
    assert_eq!(get(&mut guest, stream), None);
    assert_eq!(guest.call("fclose", &[stream]) as u32, 0);
    // Binary mode reads the bytes as they are.
    let stream = fopen(&mut guest, "from-win32.txt", "rb");
    assert_eq!(get(&mut guest, stream).as_deref(), Some(&b"win32\r\n"[..]));
    assert_eq!(guest.call("fclose", &[stream]) as u32, 0);
    // A file Win32 created is there for "r", and "w" destroys its contents
    // for Win32 too.
    let stream = fopen(&mut guest, "from-win32.txt", "w");
    assert_ne!(stream, 0);
    assert_eq!(guest.call("fclose", &[stream]) as u32, 0);
    assert!(read_through_win32(&mut guest, "from-win32.txt").is_empty());
}

#[test]
fn directories_are_not_files_and_hold_files() {
    let mut guest = guest();
    let name = wide(&mut guest, "C:\\folder");
    assert_eq!(guest.call("CreateDirectoryW", &[name, 0]), 1);
    // A directory cannot be opened as a stream, for reading or writing.
    for mode in ["r", "w", "a", "r+"] {
        assert_eq!(fopen(&mut guest, "folder", mode), 0, "{mode}");
        assert_eq!(errno(&mut guest), EACCES, "{mode}");
    }
    // A file inside it can, by either slash.
    let stream = fopen(&mut guest, "folder/inside.txt", "wb");
    assert_ne!(stream, 0);
    assert_eq!(put(&mut guest, stream, "in"), 0);
    assert_eq!(guest.call("fclose", &[stream]) as u32, 0);
    assert_eq!(
        read_through_win32(&mut guest, "c:\\FOLDER\\inside.txt"),
        b"in"
    );
    // A directory that does not exist has no files.
    assert_eq!(fopen(&mut guest, "nowhere\\inside.txt", "w"), 0);
    assert_eq!(errno(&mut guest), ENOENT);
}

/// A leading separator anchors a path at the drive root: `\dir`, `/dir` and
/// `c:\dir` are the same object, because the single drive already treats the
/// empty string as its root. The UNC prefix `\\` is not a root anchor and
/// stays invalid, as do empty interior components.
#[test]
fn root_anchored_paths_resolve_at_the_drive_root() {
    let mut guest = guest();
    // The anchored wide form creates the directory the drive-prefixed form sees.
    let name = wide(&mut guest, "\\anchored");
    assert_eq!(guest.call("CreateDirectoryW", &[name, 0]), 1);
    // Files inside resolve through every spelling: anchored wide or narrow,
    // forward slashes, backslashes and drive-prefixed.
    let stream = fopen(&mut guest, "/anchored/inside.txt", "wb");
    assert_ne!(stream, 0);
    assert_eq!(put(&mut guest, stream, "in"), 0);
    assert_eq!(guest.call("fclose", &[stream]) as u32, 0);
    assert_eq!(
        read_through_win32(&mut guest, "c:\\anchored\\inside.txt"),
        b"in"
    );
    assert_eq!(
        read_through_win32(&mut guest, "\\anchored\\inside.txt"),
        b"in"
    );
    // The narrow anchored form makes the same object too.
    let subdir = narrow(&mut guest, NARROW, "/anchored/narrow");
    assert_eq!(guest.call("CreateDirectoryA", &[subdir, 0]), 1);
    // Creating the same directory through another spelling already exists.
    let name = wide(&mut guest, "c:\\anchored");
    assert_eq!(guest.call("CreateDirectoryW", &[name, 0]), 0);
    // A UNC prefix is not an anchor: the share is not a valid component.
    let unc = wide(&mut guest, "\\\\server\\share");
    assert_eq!(guest.call("CreateDirectoryW", &[unc, 0]), 0);
    let unc_a = narrow(&mut guest, NARROW, "\\\\server\\share");
    assert_eq!(guest.call("CreateDirectoryA", &[unc_a, 0]), 0);
    // Empty interior components stay rejected, anchor or not.
    let bad = narrow(&mut guest, NARROW, "/anchored\\\\double");
    assert_eq!(guest.call("CreateDirectoryA", &[bad, 0]), 0);
}

/// A C stream is not a Win32 handle: it does not stop the file being deleted.
/// Once the file is gone the stream's operations fail with `EBADF`, and
/// closing it still succeeds. This is Xenora's behaviour, not Windows's,
/// where the open stream would keep the file from being deleted.
#[test]
fn a_stream_whose_file_was_deleted_fails_cleanly() {
    let mut guest = guest();
    let stream = fopen(&mut guest, "gone.txt", "w+b");
    assert_ne!(stream, 0);
    assert_eq!(put(&mut guest, stream, "data\n"), 0);
    let name = wide(&mut guest, "C:\\gone.txt");
    assert_eq!(guest.call("DeleteFileW", &[name]), 1);
    assert_eq!(put(&mut guest, stream, "more"), u32::MAX);
    assert_eq!(errno(&mut guest), EBADF);
    assert_eq!(get(&mut guest, stream), None);
    assert_eq!(errno(&mut guest), EBADF);
    assert_eq!(guest.call("fclose", &[stream]) as u32, 0);
    // The closed stream is no stream any more.
    let exit = guest.fails("fclose", &[stream]);
    assert_eq!(exit, RUNTIME_LIMIT);
    assert!(matches!(exit, ExitReason::IllegalInstruction(0xFE)));
    // And the name is free again.
    assert_eq!(fopen(&mut guest, "gone.txt", "r"), 0);
    assert_eq!(errno(&mut guest), ENOENT);
}

/// A `FILE` object comes from the process heap. When the heap has no room for
/// one, `fopen` fails with `ENOMEM` and has neither created the file nor
/// destroyed the contents of an existing one. The heap's region-count bound
/// is 262,144 (see `PHOENIX_V70_CAPACITY` in `memory.rs`); the binding limit
/// for one-byte blocks is the 64 MiB per-kind byte budget.
#[test]
fn an_fopen_that_cannot_allocate_leaves_the_drive_alone() {
    let mut guest = guest();
    // The synthetic CRT owns `_fmode` as a lazily allocated guest cell. Real
    // CRT data exists before the program fills the heap, so materialise it
    // here; otherwise `fopen` faults while consulting the cell before it can
    // report the exhausted-heap `ENOMEM` that this test is about.
    guest.call("__p__fmode", &[]);
    write_through_win32(&mut guest, "kept.txt", b"keep me");
    // Fill the heap one byte at a time until it refuses.
    let mut blocks = Vec::new();
    loop {
        let block = guest.call("malloc", &[1]);
        if block == 0 {
            break;
        }
        blocks.push(block);
        assert!(blocks.len() <= 262_144, "the heap never filled");
    }
    for (name, mode) in [
        ("new.txt", "w"),
        ("new.txt", "a"),
        ("kept.txt", "w"),
        ("kept.txt", "r"),
    ] {
        assert_eq!(fopen(&mut guest, name, mode), 0, "{name} {mode}");
        assert_eq!(errno(&mut guest), ENOMEM, "{name} {mode}");
    }
    // With room for one block again: the new file was never created, and the
    // existing one still has its contents.
    guest.call("free", &[blocks.pop().unwrap()]);
    assert_eq!(fopen(&mut guest, "new.txt", "r"), 0);
    assert_eq!(errno(&mut guest), ENOENT);
    assert_eq!(read_through_win32(&mut guest, "kept.txt"), b"keep me");
}

#[test]
fn the_narrow_file_services_share_the_drive_with_the_wide_ones() {
    let mut guest = guest();
    let dir = wide(&mut guest, "c:\\dir");
    assert_eq!(guest.call("CreateDirectoryW", &[dir, 0]), 1);
    let handle = create_file(&mut guest, "c:\\dir\\a.txt", GENERIC_WRITE, CREATE_ALWAYS);
    assert_ne!(handle, INVALID_HANDLE);
    guest.memory.write_bytes(BUFFER, b"drive-bytes").unwrap();
    assert_eq!(guest.call("WriteFile", &[handle, BUFFER, 11, COUNT, 0]), 1);

    // GetFileInformationByHandle answers the size in the fixed layout.
    assert_eq!(
        guest.call("GetFileInformationByHandle", &[handle, BUFFER]),
        1
    );
    assert_eq!(guest.u32_at(BUFFER), 0x80);
    assert_eq!(guest.u32_at(BUFFER + 36), 11);

    // SetFilePointer moves and reports the low word; failure is u32::MAX.
    assert_eq!(guest.call("SetFilePointer", &[handle, 5, 0, 0]), 5);

    // CopyFileA copies inside the drive; fail_if_exists is honored.
    let source = narrow(&mut guest, NARROW, "c:\\dir\\a.txt");
    // The target keeps its own slot: MODE is reused below.
    let target = narrow(&mut guest, NARROW + 0x40, "c:\\dir\\b.txt");
    let copied = guest.call("CopyFileA", &[source, target, 1]);
    let copy_err = guest.call("GetLastError", &[]);
    assert_eq!(copied, 1, "CopyFileA error {copy_err}");
    assert_eq!(
        read_through_win32(&mut guest, "c:\\dir\\b.txt"),
        b"drive-bytes"
    );
    assert_eq!(guest.call("CopyFileA", &[source, target, 1]), 0);
    assert_eq!(guest.call("GetLastError", &[]), 80);
    // A copy onto itself is a sharing violation, either width.
    assert_eq!(guest.call("CopyFileA", &[source, source, 0]), 0);
    assert_eq!(guest.call("GetLastError", &[]), 32);

    // MoveFileA moves the copy into a subdirectory made with the narrow form.
    let subdir = narrow(&mut guest, MODE, "c:\\dir\\narrow");
    assert_eq!(guest.call("CreateDirectoryA", &[subdir, 0]), 1);
    let moved = narrow(&mut guest, MODE + 0x40, "c:\\dir\\narrow\\moved.txt");
    assert_eq!(guest.call("MoveFileA", &[target, moved]), 1);
    assert_eq!(
        read_through_win32(&mut guest, "c:\\dir\\narrow\\moved.txt"),
        b"drive-bytes"
    );

    // FindFirstFileA lists a.txt in dir; moved.txt is gone from it.
    let pattern = narrow(&mut guest, NARROW, "c:\\dir\\*.txt");
    let search = guest.call("FindFirstFileA", &[pattern, BUFFER]);
    assert_ne!(search, INVALID_HANDLE);
    assert_eq!(guest.u32_at(BUFFER), 0x80);
    let mut name = Vec::new();
    for at in 0..8u64 {
        match guest.memory.read_u8(BUFFER + 44 + at).unwrap() {
            0 => break,
            byte => name.push(byte),
        }
    }
    assert_eq!(name, b"a.txt");
    assert_eq!(guest.call("FindNextFileA", &[search, BUFFER]), 0);
    assert_eq!(guest.call("GetLastError", &[]), 18);
    assert_eq!(guest.call("FindClose", &[search]), 1);

    // GetFullPathNameA resolves a relative name against the root.
    let relative = narrow(&mut guest, NARROW, "dir\\a.txt");
    let wrote = guest.call("GetFullPathNameA", &[relative, 32, BUFFER, 0]);
    assert_eq!(wrote, 12);
    let mut full = Vec::new();
    for at in 0..12u64 {
        full.push(guest.memory.read_u8(BUFFER + at).unwrap());
    }
    assert_eq!(full, b"c:\\dir\\a.txt");
    assert_eq!(
        guest.call("GetFullPathNameA", &[relative, 4, BUFFER, 0]),
        13
    );

    // GetTempFileNameA answers a unique name each time.
    let dir = narrow(&mut guest, NARROW, "c:\\dir");
    let prefix = narrow(&mut guest, MODE, "ab");
    let one = guest.call("GetTempFileNameA", &[dir, prefix, 0, BUFFER]);
    assert!(one > 0, "temp number {one}");
    let two = guest.call("GetTempFileNameA", &[dir, prefix, 0, BUFFER + 0x40]);
    assert_ne!(one, two);

    // SetFileAttributesW accepts normal on a file and fails a missing one.
    let existing = wide(&mut guest, "c:\\dir\\a.txt");
    assert_eq!(guest.call("SetFileAttributesW", &[existing, 0x80]), 1);
    let missing = wide(&mut guest, "c:\\dir\\missing.txt");
    assert_eq!(guest.call("SetFileAttributesW", &[missing, 0x80]), 0);
}
