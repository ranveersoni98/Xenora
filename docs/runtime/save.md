# Host save containers

`xenora-save` is an original, safe Rust implementation of a bounded local
save-data middleware model. It is informed only by public Microsoft XGameSave
documentation. It is not the guest `xgameruntime.dll` ABI, does not use Xbox
Live or any console identity, does not synchronize with cloud storage and does
not read or write an authentic console save format.

The crate forbids unsafe code and uses the existing Unix libc binding for nonblocking, no-follow file opens.

## Provider, containers and blobs

A `SaveProvider` uses a dedicated caller-selected host namespace. On Unix,
cooperating Xenora writers can share a namespace on a local filesystem using
the same quota configuration. They acquire an exclusive advisory lock on
`.xenora-save.lock`, created on the first write. Keep that file and the
namespace in place while any writer can use them. Closing a provider expires
its handles and prevents operations still waiting for the lock from starting
a commit.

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
implementation refuses deletion while a handle or update from that provider
still references the container. Handles opened through another provider do
not veto deletion.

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
renamed over the prior snapshot, and followed by directory synchronization
through the provider root. A failure before replacement leaves the prior
snapshot in place. A sync failure after replacement reports
`PublicationNotSynced` because the new snapshot may already be visible.
The namespace lock covers the current snapshot read, quota and count checks,
and publication. Create-only restores and container deletes take the same
lock. A concurrent reader sees a complete committed snapshot.

A replacement preserves the previous snapshot's original bytes before
publishing the new active file. Successful publication finalizes that
previous version. An interrupted update can leave a pending recovery copy.
When the active snapshot validates, Xenora can distinguish a pending copy
of the still-active version from the predecessor of a committed replacement.
If the active snapshot is corrupt and a pending copy makes the predecessor
ambiguous, previous export fails. Ordinary guest reads continue to validate
the active file.

One prior snapshot is retained in steady state. During replacement or after
an interruption, the container can hold up to two recovery copies, each
bounded to 64 MiB. The logical quota counts active blob payloads. Recovery
copies also use disk space. Deleting a container removes the active file
before cleaning up its retained history. Errors after the unlink report that
the active snapshot was removed. An interrupted cleanup can leave orphan
recovery files, which are cleared before that name is reused.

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
- committed containers per provider: 1024;
- session keys: 1 to 60 bytes of ASCII letters, digits, `_` and `-`.

The 64 MiB snapshot and object-count caps are Xenora host bounds. They are not
represented as console limits. Quota accounting measures blob payload bytes, not
filesystem block use or snapshot overhead.

Container information reports the logical `name`, a monotonically increasing
snapshot generation, payload size, blob count and host file modification time.
A version-2 snapshot can persist a custom `display_name`. Version-1 snapshots
and containers without a custom display name use the logical name. `needs_sync` is always false because
there is no cloud synchronization. Quota queries scan committed containers and
report used and remaining payload bytes.

## Sessions

`SaveProvider::open_session` scopes one provider to a validated session key
below a shared host root. Each session owns an isolated container namespace
(`<root>/sessions/<session>/containers`) and an independent quota. The
shared-root provider from `SaveProvider::open` and every other session keep
separate namespaces, so equal container names in different sessions never
interact. Session keys are validated before any host path is built and become
exactly one directory name, so they cannot traverse or collide with the
container encoding.

`SaveProvider::list_sessions` reports the existing session keys below one
shared root in deterministic order, failing closed on unexpected entries.
`SaveProvider::delete_session` removes one session's whole namespace; the
caller must ensure that all processes have closed their providers and stopped
any operations for that session. A missing session reports `SessionNotFound`. Symlinked session directories, and a
symlinked `sessions` directory itself, are refused.

## Offline guest service

Xenora registers a partial XUser and XGameSave service for synthetic guests.
Run an authored guest with an absolute host save root and the opt-in
synthetic Gaming Runtime.

```sh
XENORA_SAVE_ROOT="$HOME/Library/Application Support/Xenora/saves" \
  xenora run --experimental --pe application.exe --gdk-runtime synthetic
```

The service derives a persistent namespace from the selected profile's key
and the title's service configuration ID. A worker launched with the same
host settings reopens that namespace. The built-in profile uses the legacy
namespace. See [named local profiles](profiles.md#named-local-profiles-for-cli-runs)
to create and select a profile. An unset `XENORA_SAVE_ROOT` selects a temporary
namespace. An
empty or relative value fails provider initialization. Hosts can override the
environment with `ServicesState::set_save_root` before any save object exists.
Guest environment values supplied through `--env` cannot select a host root.

The loader uses the existing offline completion helper for supported async
calls. Provider open, container deletion, and update submission first check
the complete writable `XAsyncBlock`, any explicit queue handle, and any
completion callback entry point. A rejected preflight leaves a staged
update available and avoids save mutation. A native completion failure
releases an unpublished provider handle. If writing the provider result
faults, the typed result stays available for a retry.

Shared operation-table and callback-queue admission still happens after the
save operation. A rejection at that stage can follow a committed change.
The pending XAsync ownership work tracks moving that admission ahead of
the save operation. Guest updates use the same namespace lock as the
save-management CLI. [XAsync coordination](https://github.com/ranveersoni98/Xenora/issues/2706#issuecomment-7535519930)

## Save management command

Use `xenora saves list` to discover session keys, then add `--session KEY` to
select one. Without that option, the command uses the separate top-level
namespace. All commands accept `--root PATH` or read `XENORA_SAVE_ROOT` from the
host environment. Listing, inspection, and backup do not create the
namespace lock file.

```sh
export XENORA_SAVE_ROOT="$HOME/Library/Application Support/Xenora/saves"
xenora saves list
xenora saves list --session "$SESSION"
xenora saves inspect --session "$SESSION" --container chapter/progress
xenora saves backup --session "$SESSION" --container chapter/progress --file progress.xnsv
xenora saves backup --session "$SESSION" --container chapter/progress --file earlier.xnsv --previous
xenora saves restore --session recovered --container chapter/recovered --file earlier.xnsv
```

A backup contains one original Xenora snapshot. The command copies its exact
bytes to a new private file on a filesystem that supports hard links. Restore
checks the snapshot format, checksum, payload limits, logical destination name,
and provider quota. The CLI has no overwrite mode. A rejected restore can
leave an empty storage directory, with no committed container.

Backup and restore sync the file before atomic publication. Restore also syncs
directories within the provider. A post-publication sync failure is reported
separately because the new file may already be visible. Interrupted staging can
leave a private temporary file, which the provider ignores. Use
`backup --previous` to export the retained snapshot. When a finalized
predecessor is available for a corrupt active file, restore that archive
into a clean namespace. A first commit has no predecessor.

## Unsupported contracts

The following remain explicit non-goals of this middleware slice:

- Connected Storage registration; the partial offline `xgameruntime.dll!XGameSave*` surface is separate and remains partial;
- Xbox Live authentication, user identity, privilege elevation or entitlement;
- cloud synchronization, conflict resolution, machine-provider distinctions or
  service-configured quota extensions;
- authentic Xbox save files, proprietary metadata or commercial-title save
  compatibility;
- package virtualization or a Windows-path VFS.

## Verification

Run:

```sh
cargo test --locked -p xenora-save
cargo clippy --locked -j 4 -p xenora-save --all-targets -- -D warnings
```

A separate loader witness (`cargo test --locked -p xenora-loader --test guest_xgamesave`) proves local XUser/XGameSave persistence across two fresh guest instances through both the ARM64 DBT path and the x86-64 interpreter entry path. Version-2 snapshots persist the public display name atomically with an update; version-1 snapshots remain readable and use the stable container name as the display string.

The integration tests cover documented valid and invalid container names,
deferred container publication, exact persistence across provider reopening,
multi-blob updates, duplicate actions, missing deletes, size and quota rollback,
corruption fail-closed behavior, nested logical names, deletion with open
handles, provider and container expiry, concurrent readers and serialized
writers, distinct empty path segments, symlinked storage refusal, exhaustive
single-bit corruption of every byte in a small snapshot, every truncated prefix
of that snapshot, and 10,000 container-handle churn cycles. Unix subprocess
tests verify lock exclusion and release, concurrent updates that retain both
changes, and quota enforcement across simultaneous restores.

The session suite covers namespace and quota isolation between two sessions and
the shared root, persistence across session reopening, deterministic session
listing, invalid session-key refusal before any host path is built, namespace
removal by session with a missing-session error, and symlinked session storage
refusal. Evidence is local Apple Silicon host evidence only.
