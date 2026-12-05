# Read-only package VFS and user overlay

`xenora-package-vfs` is an original host-side package virtualization layer. It
maps Windows-style drive paths such as `D:\assets\config.bin` and
`T:\tables\data.bin` onto explicitly mounted host package directories, and can
add one isolated writable user overlay above those immutable mounts. The loader
can serve one such mount to guest programs on an opt-in
[guest package drive](#guest-package-drive). It is not a package
compression/encryption format or an authentic Xbox package layout.

The crate has `#![forbid(unsafe_code)]` and no external dependencies.

## Mount table and paths

A `PackageVfs` is immutable after construction. It contains 1 to 16 mounts.
Each mount has one ASCII drive letter, case-insensitive at lookup, and a
canonical existing host directory. Duplicate drive letters are rejected. The
host directories are caller-selected package sandboxes; external mutation while
the VFS is active is outside the supported model.

Virtual paths must begin with `<drive>:\` or `<drive>:/`. Both slash forms are
then accepted as separators, repeated separators collapse, and components are
matched case-insensitively using Unicode lowercase comparison. That comparison
is a deterministic host approximation, not a claim of exact Windows NTFS
case-mapping behavior. Paths are limited to 1024 bytes and 64 components.

The resolver rejects drive-relative paths, host absolute paths, control
characters, `.` and `..` components, symlinks at the mount root or beneath it,
ambiguous case-folded duplicate entries, non-directory intermediate components
and any resolution outside the mount root. A trailing separator or `.` on a
mount root does not hide a symlink there. Opening a directory is `NotFile`.

`metadata` reports a path's stored letter case, kind, length and layer, and
`read_directory` lists one directory in case-folded order. A listing leaves out
symlinks, special files, names that are not UTF-8 and the overlay's reserved
names, and holds at most 4096 entries.

## Files, handles and budgets

Only regular files can be opened. One file is at most 64 MiB. Every open file
gets an independent closeable handle; one VFS supports at most 256 live file
handles. Closing the VFS expires all derived handles. Reads through a handle
are serialized and always start at byte zero.

Concurrent whole-file reads reserve their captured file size against a
128 MiB per-VFS pending-read memory budget. Reservation failure returns
`ReadBudgetExceeded` before allocating the output buffer. Package content is
treated as immutable; external truncation or replacement during a read is not a
supported consistency case.

## User overlay

A `UserOverlayVfs` is built from the same validated mount table plus one
dedicated overlay host directory. The overlay is a complete shadow tree: a
virtual path resolves in the overlay first, and only a path with no overlay
entry falls back to the package mounts. Resolution is per complete path, so an
overlay directory never hides package files that live beside it.

Writes and deletes never touch a package mount:

- `write_file` places one regular file of at most 64 MiB in the overlay through
  a synchronized temporary file and an atomic rename. Writing an existing
  virtual path replaces the earlier overlay copy, including one recorded under
  different letter case, so one virtual path always has at most one overlay
  entry. A write also lifts any recorded whiteout.
- `delete_file` removes the overlay copy, when present. When a package holds a
  file there, it also records a whiteout marker (`.xnwhiteout-<lowercased-name>`)
  that shadows it; a file only the overlay held leaves no marker. The delete is
  idempotent for a shadowed package file and reports `NotFound` when no layer
  holds the file.
- `create_directory` creates one overlay directory under a visible parent.

The overlay root must be disjoint from every package root: a root that is,
lies inside or contains a package directory, also through an alias or a
different letter case, is refused before anything is created.

Overlay bounds: at most 4096 content files and 256 MiB of content bytes per
overlay tree, both validated again when an overlay is reopened, and at most
1024 directories for `create_directory`. Component names starting with the
overlay's own marker or temporary prefix (`.xnwhiteout-`, `.xnwrite-`), in any
letter case, are rejected as virtual path components.
The overlay root and every entry in it are checked against symlinks at
construction and on every use, and overlay directories are created one level
at a time after each existing level is verified, so a write cannot be redirected
through an externally planted symlink. Writes for one overlay are serialized by
an internal lock; readers may always observe either the complete old or the
complete new state of one file.

## Guest package drive

The loader can put one package directory on a guest drive `P:`. Nothing is
mounted unless a host asks: `xenora run` takes `--package-mount <DIR>` and,
for writes, `--overlay-dir <DIR>`, and embedders call
`ServicesState::mount_package_drive` before the guest starts.

```sh
cargo run --locked -p xenora -- run --experimental --pe program.exe \
    --package-mount ./package --overlay-dir ./changes
```

The package directory is never written. Without an overlay the drive is
read-only and every change fails with `ERROR_ACCESS_DENIED`. The overlay
directory is created if it is missing and keeps changes between runs. The
synthetic `C:` drive is unchanged, and relative guest paths stay on it. Without
a mount, guest behaviour is unchanged, including the existing treatment of
other drive letters as the synthetic drive.

### Served operations

`CreateFileA`/`W`, `ReadFile`, `WriteFile`, `SetFilePointer(Ex)`,
`SetEndOfFile`, `FlushFileBuffers`, the size, type and information queries,
`GetFileAttributes(Ex)A`/`W`, `SetFileAttributesA`/`W` (normal or archive),
`FindFirstFile(Ex)`/`FindNextFile`, `CreateDirectoryA`/`W`, `DeleteFileA`/`W`,
`MoveFileA`/`W` and `MoveFileExA`/`W` follow names on `P:`, in either slash
form and in the `\\?\P:\` form. The C runtime's streams and descriptors,
`_wstat64`, `_waccess`, `_findfirst64i32`, `remove`, `rename`, `_wunlink`,
`_mkdir` and `_chmod` follow the same drive. `GetFullPathName` and `_fullpath`
keep a `P:` name on `P:`.

Names are matched without regard to case; a file keeps the letter case it was
stored or created with. A `..` that would climb above the drive root, a name
starting with an overlay-reserved prefix, and drive-relative forms such as
`P:file` fail with `ERROR_INVALID_NAME`. Symlinks inside the package are not
followed (`ERROR_ACCESS_DENIED`), and an overlay containing a symlink is
refused at mount time. Sharing modes apply between handles on one file.

### When the overlay is written

Open files are cached in memory. Creation, truncation, deletion and moves are
recorded in the overlay at once. Other changes are written on
`FlushFileBuffers`, `_commit`, closing the handle, descriptor or stream,
process exit, and the host call `ServicesState::sync_package_drive`, which
reports anything that could not be written. A host that stops a guest before it
exits has to make that call; `xenora run` does so after every run and, on a
best-effort basis, at its wall deadline. A change made through a mapped view
is written at the next of those points. A file a writer opened but did not
change is not copied into the overlay. A move writes the target before it
deletes the source, so it is not atomic against a host crash.

### Bounds

A file holds at most 64 MiB and the overlay at most 256 MiB and 4096 files,
counting changes not yet written; growth beyond a bound fails with
`ERROR_DISK_FULL`. The synthetic drive's own limits are separate.

The cache holds at most 512 files and 256 MiB. Files that only readers use are
dropped to make room and read again at their next use. When files open for
writing and mapped views leave no room, opening or reading another file fails
with `ERROR_NOT_ENOUGH_MEMORY`; the C runtime reports `EACCES` for the open and
`EBADF` for the read, and `CreateFileMappingW` fails with
`ERROR_INVALID_HANDLE`. Size queries and seeks need no content and keep
answering.

### Not served on `P:`

Copying (`CopyFile`), hard and symbolic links, `RemoveDirectory` and
`SetFileTime` (`ERROR_NOT_SUPPORTED` for the last two), moving a directory,
moves between drives, a current directory on `P:` (`_chdir`), loading modules,
temporary file names, compressed sizes, and volume, drive and disk space
queries. Services without a package drive route refuse a `P:` name rather than
act on `C:`. Files report the Unix epoch as their times. `_wopen` and `_stat64`
are not exports Xenora provides on either drive.

## Unsupported contracts

- the immutable `PackageVfs` table itself has no write, delete or rename
  operations; writes exist only in the dedicated user overlay described above;
- no authentic Xbox package, compression, encryption or signature format;
- no network, cloud or drive-policy behavior;
- no cross-process protection against external mutation of mounted directories.

The guest drive is a host-filesystem surface for guest code. The independent
human host-filesystem security review noted as outstanding for the save
containers also applies to it; the automated tests do not replace that review.

## Verification

```sh
cargo test --locked -p xenora-package-vfs
cargo clippy --locked -j 4 -p xenora-package-vfs --all-targets -- -D warnings
cargo test --locked -p xenora-loader --test guest_package_overlay_vfs
```

Tests cover multi-mount reads, lowercase drives, slash normalization,
case-insensitive component lookup, traversal and host-absolute path refusal,
missing paths, directories, duplicate mounts, oversized sparse files, symlinked
roots/components, handle limits and expiry, VFS close, concurrent opens and
reads, 10,000 open/close churn cycles, path-length and component-count bounds,
repeated-separator normalization, and a deterministic 2,048-case adversarial
path corpus that combines malformed prefixes, traversal tokens, controls and
separator ambiguity without escaping the package root.

The overlay suite covers overlay writes shadowing package files without
modifying them, union reads falling back to the package layer, case-insensitive
replacement keeping one overlay entry, whiteout deletes shadowing both layers
and being lifted by a rewrite, absent-file deletes, traversal and reserved
namespace-name refusal, symlink refusal at construction and after external
injection, externally placed markers and stale temporary cleanup, directory
targets, oversized writes and close expiry. Further tests cover overlapping
roots, aliased and symlinked roots, letter case of reserved names, markers left
by deletes, merged metadata and listings, and directory creation.

The loader test builds an original freestanding x86-64 PE program from
`fixtures/pe/guest-package-overlay-vfs` and runs it on both the interpreter and
the ARM64 translator: reads and listings from a read-only mount, refused
changes, copy-on-write across sessions, whiteout deletes and moves, traversal,
reserved names, links, sharing conflicts, bounds, a full cache, the C runtime,
services without a route, process exit, an interrupted guest, and the unmounted
case.
Host-side checks require the package directory to stay byte for byte the same.
Evidence is local Apple Silicon host evidence only; no Windows or Xbox
comparison was made.
