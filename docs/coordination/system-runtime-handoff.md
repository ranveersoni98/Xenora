# System runtime integration of PR #535

The bounded reconciliation merges original head
`6a6b62cc37771918209b346687d9abfa5731e05e` with main snapshot
`8557fbc7e09f1f2ec39c6cc25c409384d69fc473`. Original commits, authors and
DCO sign-offs remain in the merge ancestry. The local backup branch is
`backup/convergence-535-original`.

## Retained behavior

Main supplies the scheduler, memory model, module identity, typed handles,
CRT streams, environment, ctype, locale, integer/float services, system
information, XInput, asynchronous queues and existing runtime registrations.
The older parallel modules and handwritten registrations are superseded by
those implementations; equivalent symbol coverage does not prove equivalent
behavior in every edge case.

The bounded additions are the UCRT `_aligned_malloc`/`_aligned_free` pair and
heap API-set aliases, short-source `strncat` without `strncpy` padding, and
TCP half-close/`SO_TYPE` corrections in main's existing Winsock model.
Aligned allocations use main's existing allocator; no memory, scheduler or
DBT implementation changes are included. Invalid allocation parameters return
null with `errno=EINVAL`; invoking the guest invalid-parameter callback for
these two new typed adapters remains unsupported. Allocation failure sets
`ENOMEM`; null aligned release preserves errno. Other aligned-allocation
functions, `_msize` and `_recalloc` from the original branch are deferred.

## Deferred unique behavior and blockers

**Host-backed drives are not retained as active functionality.** Main's
synthetic file services are retained, but they do not provide the old
`host_files.rs` mount API. Explicit host directory mounts, writable mount
quotas, host-backed temporary files, host file timestamp updates, and host
file/directory moves from the original branch remain available only in its
preserved history. Integrating them requires a design using current main's
file objects and typed handles, focused regression evidence, and the
outstanding independent human host-filesystem security review. This repair
neither supplies that review nor closes the changes-requested review.

The original coverage CLI, import metadata changes, C++ type-info helper
module and additional heap functions are not reintroduced by this bounded
repair. Their unique edge behavior has not been exhaustively compared with
main and remains follow-up research, not a compatibility claim. The original
host-file and other superseded tests are preserved in history; they are not
reported as passing against this tree. Main's current tests remain intact.

Inherited AI/coauthor trailers are left unchanged in original commits.
Whether to rewrite those historical trailers remains a maintainer decision.
No new AI/coauthor trailer is added.

## Source and verification

The adapted allocation/append/socket behavior comes from Xenora's own GPL-3.0-or-later
files at the original head above: `crates/loader/src/services/crt_heap.rs`,
`crt.rs` and `winsock.rs`. Each file has that SPDX identifier and no additional
copyright notice. Original author Adeeb Rahman's signed-off commits include
`2e8d7faa32e3ccc4d75b9a24586170f088b992b2` (heap) and
`16e0ff446a32d95ea11de03f305e2aa73bedea5a` (TCP). The adaptation uses typed
catalog adapters, current allocator alignment, zero-size parameter rejection,
and current Winsock socket fields/event signaling. No other emulator source
is used.

Public contracts: Microsoft's [_aligned_malloc](https://learn.microsoft.com/en-us/cpp/c-runtime-library/reference/aligned-malloc),
[_aligned_free](https://learn.microsoft.com/en-us/cpp/c-runtime-library/reference/aligned-free),
[strncat](https://learn.microsoft.com/en-us/cpp/c-runtime-library/reference/strncat-strncat-l-wcsncat-wcsncat-l-mbsncat-mbsncat-l),
[shutdown](https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-shutdown)
and [getsockopt](https://learn.microsoft.com/en-us/windows/win32/api/winsock/nf-winsock-getsockopt).

Focused synthetic regression tests are in `runtime_convergence.rs`. Actual
commands and results are recorded in the PR repair comment, with local logs
under ignored `artifacts/convergence535/`. No GPU, full-workspace, Windows,
Xbox, game-execution or independent-acceptance result is claimed.
