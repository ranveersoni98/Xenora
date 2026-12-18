# Concurrent guest executor: design

Status: proposed. This is the remaining architectural work between Xenora and
the account picker / Bink (see `docs/progress.md`, "The submitter lost post").
No part of this design is wired into the scheduler yet.

## Why

The cooperative scheduler runs one guest thread at a time on one host thread.
The title's front end assumes preemptive threads: a recording thread closes a
command list while a submitter thread submits it, and the futex manager
deliberately leaves semaphores unposted, relying on the woken thread
re-checking on another core. Measured on this PE: the splash job-graph node
never completes (`dc2/0/2 cb2`), the account-picker engagement getter is never
called, `engagement=false` and the picker ring flag is 0 in every heartbeat.
the Wine reference launcher runs the same title because Wine gives it real preemptive threads.

Native-only constraint: no Wine, Rosetta, CrossOver, MoltenVK/Vulkan or
OpenGL fallback. Everything below is ARM64 macOS with Metal.

## What is already committed

- `host_threads`: `ExecutionToken`, `HostExecutor`/`TokenGuard`, `HostParker`,
  Mach ULW word waits (`os_sync_wait_on_address`), value-keyed `WordWatch`,
  `park_on_word`.
- `SharedCodeArena` (one `JitMemory` behind a lock), `SharedLinkArena`,
  `SharedBlockCache` (one publication per key), `DbtEngine::new_shared`.
- `GuestWord`: a reserved guest word with a stable host address exposed as an
  atomic (tested with a cross-thread ULW wait/wake on real guest memory).
- `tso`: release stores, acquire loads, explicit StoreLoad fence.
- Persistent host slice worker running guest slices on a host thread.

## Memory model

- Hot guest regions get stable host addresses. `GuestMemory` already resolves
  dense regions to host pointers (`dense_write_span`); the executor reserves
  guest synchronization words with `guest_word` and treats them as atomics.
- x86-TSO is preserved by `tso::TsoWord` (release store, acquire load,
  StoreLoad fence) for guest-visible shared words; the DBT emitter already
  brackets locked RMWs with `dmb ish`.
- Guest memory that is not a reserved word stays owned by the executing
  thread under the existing per-slice discipline; the executor phase 2 adds
  per-thread access windows so two threads never hold conflicting `&mut` on
  the same region at once.

## Thread model

Phase 1 (now): keep one execution token, but let a blocked guest thread park
on the real host object (already partly done through `HostParker`). This
removes idle-sleep latency but cannot break the recorder/submitter cycle,
which needs both threads to run.

Phase 2: drop the token for guest code. Each guest thread runs on its own
host thread with its own `DbtEngine` built by `new_shared` over the shared
arenas and caches. The HLE services already use `Mutex`, so service state
stays safe; guest memory uses reserved words plus the per-thread windows.

Phase 3: waits become Mach ULW on guest words (`GuestWord`), with
`WordWatch` delivering the wake from the guest's own release store. HLE
handle waits keep their existing waitable queues.

## Verification plan

- Unit/differential: DBT suites in both modes (already 95/95 scheduler,
  237 DBT with shared structures).
- Concurrency litmus: TSO store-buffering tests, token-exclusivity tests,
  parked-waiter wake tests (committed with the primitives).
- Live acceptance: a Xenora run where two guest threads execute concurrently
  and a log shows `XUserAddAsync` from the title or `bink_real_open_hits>0`.
  Until that line exists, no reachability is claimed.

## Risks

- Guest memory aliasing (`&mut` windows) is the main unsafety; it must be
  proven with the debug oracle comparing against the exact region search.
- Shared code retirement needs quiescence (no thread executing a block while
  its arena slot is reused).
- HLE ordering changes can surface guest asserts; keep the cooperative
  scheduler as the default until the concurrent path is validated.
