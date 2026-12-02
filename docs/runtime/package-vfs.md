# Read-only package VFS

`xenora-package-vfs` is an original host-side read-only package virtualization
layer. It maps Windows-style drive paths such as `D:\assets\config.bin` and
`T:\tables\data.bin` onto explicitly mounted host package directories. It is
not a guest Win32 file ABI, package compression/encryption format, or authentic
Xbox package layout.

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
and any resolution outside the mount root. Opening a directory is `NotFile`.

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

## Unsupported contracts

- no writable VFS or delete/rename operations;
- no guest Win32 file-service or loader registration;
- no authentic Xbox package, compression, encryption or signature format;
- no network, cloud or drive-policy behavior;
- no cross-process protection against external mutation of mounted directories.

## Verification

```sh
cargo test --locked -p xenora-package-vfs
cargo clippy --locked -j 4 -p xenora-package-vfs --all-targets -- -D warnings
```

Tests cover multi-mount reads, lowercase drives, slash normalization,
case-insensitive component lookup, traversal and host-absolute path refusal,
missing paths, directories, duplicate mounts, oversized sparse files, symlinked
roots/components, handle limits and expiry, VFS close, concurrent opens and
reads, 10,000 open/close churn cycles, path-length and component-count bounds,
repeated-separator normalization, and a deterministic 2,048-case adversarial
path corpus that combines malformed prefixes, traversal tokens, controls and
separator ambiguity without escaping the package root. Evidence is local Apple
Silicon host evidence only.
