# Host save containers

`xenora-save` is an original, safe Rust implementation of a bounded local
save-data middleware model. It is informed only by public Microsoft XGameSave
documentation. It is not the guest `xgameruntime.dll` ABI, does not use Xbox
Live or any console identity, does not synchronize with cloud storage and does
not read or write an authentic console save format.

The crate has `#![forbid(unsafe_code)]` and no external dependencies.

## Provider, containers and blobs

A `SaveProvider` owns one dedicated caller-selected host directory. The
directory must not be modified externally while the provider uses it, and one
storage root is supported by one process at a time. Closing the provider expires
all operations reached through its container handles.

A provider opens containers by name. Publicly documented container-name rules
are enforced:

- at most 256 bytes;
- ASCII path components made from letters, digits, `_` and `/`;
- a final file portion made from letters, digits, `_`, `.` and `-`;
- the final portion is non-empty, does not end in `.` and has no consecutive
  periods.

Logical names are encoded before becoming host paths. Encoded path components
are lowercase hexadecimal and bounded in length, so valid leading or repeated
slashes remain distinct and cannot traverse outside the provider root. Symlinked
container path components are rejected.

Creating a container handle does not make the container visible. As in the
public model, enumeration reports it only after an update has been submitted.
`SaveProvider::delete_container` removes a committed container, but this host
implementation deliberately refuses deletion while any handle or update still
references that container.

Blob names are non-empty printable ASCII strings of at most 256 bytes. Public
documentation reviewed for this slice specifies a byte bound but not a complete
blob character set, so the printable-ASCII restriction is an explicit Xenora
host bound rather than a claimed console rule. Blob names are data inside the
snapshot file and are never used directly as host paths.

## Atomic updates

`SaveContainer::create_update` creates one consumable update for one container.
The update can write and delete multiple blobs, rejects two actions for one
blob, and is consumed by `submit` whether submission succeeds or fails. A write
is at most 16 MiB, and the total bytes written by one update are at most 16 MiB.
Deleting a blob that does not exist is a strict host-side error.

Before commit, the update is applied to an in-memory snapshot. Blob-count,
container-size and quota checks all run before replacement. The serialized
snapshot is written completely to a sibling temporary file, synchronized,
renamed over the prior snapshot and followed by a best-effort directory
synchronization. A failure before or during replacement leaves the previously
committed snapshot in place. Submissions for one provider are serialized;
concurrent readers either see the old complete snapshot or the new complete
snapshot.

The original `XNSAVE01` snapshot format contains a version, generation, entry
lengths and a CRC-32 over the version, generation, blob count, entry-byte length
and entries. The checksum deliberately covers the generation and structural
header fields as well as blob data. It detects accidental corruption of this
original host format; it is not authentication, not a security signature and
not a console checksum. Corrupt snapshots fail closed and are not silently
overwritten by a later update.

## Bounds and host approximations

- default quota: 256 MiB of blob payload bytes per provider;
- individual blob: 16 MiB;
- total bytes written in one update: 16 MiB;
- serialized container snapshot: 64 MiB;
- blobs per container: 1024;
- committed containers per provider: 1024.

The 64 MiB snapshot and object-count caps are Xenora host bounds. They are not
represented as console limits. Quota accounting measures blob payload bytes, not
filesystem block use or snapshot overhead.

Container information reports the logical name as both `name` and
`display_name`, a monotonically increasing snapshot generation, payload size,
blob count and host file modification time. `needs_sync` is always false because
there is no cloud synchronization. Quota queries scan committed containers and
report used and remaining payload bytes.

## Unsupported contracts

The following remain explicit non-goals of this middleware slice:

- guest `XGameSave`, Connected Storage or `xgameruntime` registration;
- Xbox Live authentication, user identity, privilege elevation or entitlement;
- cloud synchronization, conflict resolution, machine-provider distinctions or
  service-configured quota extensions;
- authentic Xbox save files, proprietary metadata or commercial-title save
  compatibility;
- cross-process locking of one storage root;
- package virtualization or a Windows-path VFS.

## Verification

Run:

```sh
cargo test --locked -p xenora-save
cargo clippy --locked -j 4 -p xenora-save --all-targets -- -D warnings
```

The integration tests cover documented valid and invalid container names,
deferred container publication, exact persistence across provider reopening,
multi-blob updates, duplicate actions, missing deletes, size and quota rollback,
corruption fail-closed behavior, nested logical names, deletion with open
handles, provider and container expiry, concurrent readers and serialized
writers, distinct empty path segments, symlinked storage refusal, exhaustive
single-bit corruption of every byte in a small snapshot, every truncated prefix
of that snapshot, and 10,000 container-handle churn cycles. Evidence is local
Apple Silicon host evidence only.
