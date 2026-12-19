# Concurrent guest executor: design

Status: in progress. The concurrent executor runs the title (concurrent mode
boots and presents without overlap), and overlapping waves of guest slices are
implemented but opt-in (`XENORA_CONCURRENT_PAIR=1`; the wave width is
`XENORA_CONCURRENT_SLICES`, default 2, capped by the host's cores). See
`docs/progress.md`, "The submitter lost post".

The one recorded paired abort was an unhandled breakpoint (`0x80000003` at
`rip=0x1555db933`) in a pool worker: the exclusive retry of a shared-semantics
instruction overwrote a committed memory-indirect dispatch target with the
instruction's fall-through. That is fixed in `dbt.rs` (commit "dbt: keep a
retried dispatch's control-flow target") and pinned by
`shared_slice_keeps_a_memory_indirect_dispatch_target`; the later paired run
`artifacts/phoenix-concurrent-v25-pairedsplash.log` contains no `[guest-int3]`.
The title has not been re-run to completion here, so the pair path stays
opt-in.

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

## What the concurrent executor now does

- `DbtEngine::run_slice` takes a `GuestAccess` handle: `Exclusive` is the
  unchanged single-executor path (no lock); `Shared` serves reads and dense
  writes through each region's own lock, refuses to cache inline dense spans,
  and retries non-dense writes or locked RMWs at the next block boundary
  through a pending-exclusive retry.
- Exclusive windows (service callouts, exception dispatch, diagnostics) in a
  shared slice pass a quiescence gate: other shared slices are held at block
  boundaries for the window, blocks wait while a window is queued or held, and
  a window that cannot quiesce within 250 ms gives up so the instruction is
  retried on a later slice instead of deadlocking.
- `XENORA_CONCURRENT_PAIR=1` overlaps a wave of guest slices per scheduler
  turn on a persistent worker pool, each slice on its per-thread engine over
  the shared arenas and block caches; the pool spawns workers lazily up to the
  wave width and reuses them every turn instead of spawning host threads per
  slice. `Scheduler::parallel_slices` counts the dispatches, and
  `parallel_workers`/`parallel_waves` expose the pool size and wave count.
  The wave width is `XENORA_CONCURRENT_SLICES` (default 2), capped by the
  host's available parallelism; the wave test in
  `crates/loader/tests/concurrent_threads.rs` witnesses ten guest threads
  executing at once on this ten-core host (`XENORA_TEST_WAVE_WIDTH=10`).
- `XENORA_PARK_LOCK_TRACE=1` logs `[park-holding-lock]` once per (thread,
  lock) when a thread parks while its registers or stack still reference a
  guest lock it owns (the title's recursive mapping lock at RVA 0x78f5e00,
  or a `CRITICAL_SECTION`). This is the diagnostic for the pool worker that
  idles on its pool event while holding the mapping lock.
- The shared code arena is sized for the whole engine family in concurrent
  mode (256 MiB floor on this host) because the family never reclaims it.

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
