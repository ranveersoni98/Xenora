# Concurrent guest executor: design

Status: in progress. Phase 1 (host threads under one execution token, Mach word
waits) is implemented and opt-in as `XENORA_THREADS=host`; the
`HostExecutor` itself is token-free by default
(`XENORA_HOST_FREE_THREADS=0` restores the token), and phase 2's per-thread
engines over shared arenas (`XENORA_THREADS=concurrent`) are implemented but
opt-in; real overlap still needs `XENORA_CONCURRENT_PAIR=1` (the wave has no
width cap: every runnable guest thread is dispatched, bounded by the worker
stack budget). Phase 3's
Mach ULW waits on addressable guest words are the default. With no options the
scheduler stays cooperative and runs one guest thread at a time. See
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
A reference Wine-based port runs the same title because Wine gives it real
preemptive threads.

Native-only constraint: no Wine, Rosetta, CrossOver, MoltenVK/Vulkan or
OpenGL fallback. Everything below is ARM64 macOS with Metal.

## What is already committed

- `host_threads`: `ExecutionToken`, `HostExecutor`/`TokenGuard`, `HostParker`,
  Mach ULW word waits (`os_sync_wait_on_address`), value-keyed `WordWatch`,
  `park_on_word`, and the lock-free MONITORX/MWAITX park registry.
- `HostExecutor`'s token-free mode (the default;
  `XENORA_HOST_FREE_THREADS=0` restores the token): bodies run at once on
  their own host threads and token relinquish/reacquire become no-ops.
- `SharedCodeArena` (one `JitMemory` behind a lock), `SharedLinkArena`,
  `SharedBlockCache` (one publication per key), and `DbtEngine::sibling`:
  per-guest-thread engines over those shared structures with one shared
  verification epoch and JIT reclamation disabled for the family.
- `GuestAccess`: the unchanged `Exclusive` single-executor path and the
  region-locked `Shared` path with the quiescence gate for exclusive windows.
- `GuestWord`: a reserved guest word with a stable host address exposed as an
  atomic (tested with a cross-thread ULW wait/wake on real guest memory).
- `tso`: release stores, acquire loads, explicit StoreLoad fence.
- Persistent host slice worker and wave pool running guest slices on host
  threads.

## Memory model

- Hot guest regions get stable host addresses. `GuestMemory` already resolves
  dense regions to host pointers (`dense_write_span`); the executor reserves
  guest synchronization words with `guest_word` and treats them as atomics.
- x86-TSO is preserved by `tso::TsoWord` (release store, acquire load,
  StoreLoad fence) for guest-visible shared words; the DBT emitter already
  brackets locked RMWs with `dmb ish`.
- Guest memory that is not a reserved word stays under the per-slice
  discipline: an exclusive slice owns it outright, and overlapping shared
  slices go through the region-locked `SharedMemory` handle with the
  quiescence gate around exclusive windows, so no two threads hold conflicting
  `&mut` on the same region at once.

## Thread model

Phase 1 (implemented, opt-in `XENORA_THREADS=host`): guest slices run on host
threads under one execution token, and a blocked guest thread parks on the
real host object instead of sleep-polling. The token keeps guest memory and
HLE state sequential, so this removes idle-sleep latency but cannot break the
recorder/submitter cycle, which needs both threads to run.

Phase 2 (partly implemented, opt-in): `XENORA_THREADS=concurrent` gives every
guest thread except main its own `DbtEngine::sibling` over the shared code
arena, link arena and block cache, while the scheduler still runs one guest
thread at a time. The host executor is token-free by default
(`XENORA_HOST_FREE_THREADS=0` restores the token), so bodies genuinely run at
once without the token; guest memory windows and HLE state are still not
per-thread, so the token remains the conservative A/B fallback. Real overlap
of slices additionally needs `XENORA_CONCURRENT_PAIR=1`, which runs a wave of
slices through the region-locked `GuestAccess::Shared` path.

Phase 3 (implemented, default): waits on addressable 1/2/4-byte dense guest
words go through Mach ULW (`GuestWord` plus `WordWatch`), with the guest's own
release store delivering the wake, and the MONITORX/MWAITX park is always on.
HLE handle waits keep their existing waitable queues.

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
  There is no wave width cap and no host-core cap: every runnable guest
  thread joins the wave, bounded only by the documented 512 MiB worker-stack
  budget and the turn's instruction budget. The wave test in
  `crates/loader/tests/concurrent_threads.rs` witnesses ten guest threads
  executing at once on this ten-core host.
- `XENORA_PARK_LOCK_TRACE=1` logs `[park-holding-lock]` once per (thread,
  lock) when a thread parks while its registers or stack still reference a
  guest lock it owns (the title's recursive mapping lock at RVA 0x78f5e00,
  or a `CRITICAL_SECTION`). This is the diagnostic for the pool worker that
  idles on its pool event while holding the mapping lock.
- The shared code arena is sized for the whole engine family in concurrent
  mode (256 MiB floor on this host) because the family never reclaims it.

### Defaults and the v94 wedge

None of the wave overlap modes is the default. The host executor is
token-free by default, but the scheduler still keeps the cooperative
one-slice dispatch unless `XENORA_THREADS` selects `host` or `concurrent`,
and even `concurrent` stays one-slice unless `XENORA_CONCURRENT_PAIR=1`
requests a wave. All-cores overlap was once tried as the default and rolled
back: in the
v94 paired run at width 10 the guest wedged at qpc ~0.49e9 with an empty ready
queue while threads marked Ready had CPUs that were no longer in the thread
table. That invariant - a Ready thread whose CPU is missing from the table, so
nothing can ever dispatch it - is not yet explained. The CIX bookkeeping
diagnostic (`bookkeeping_violations`, printed under `XENORA_CIX_SCHED_TRACE`)
now names such threads when it happens again, and
`crates/loader/tests/all_cores_ready_queue.rs` guards the ready-queue
invariants; it is not a reproduction of the wedge.

## Verification plan

- Unit/differential: the DBT suite in both modes, the scheduler suite, and the
  shared-memory access tests (including the debug replay oracle).
- Concurrency litmus: TSO store-buffering tests, token-exclusivity tests,
  parked-waiter wake tests (committed with the primitives).
- Synthetic 1:1 fixtures: `crates/loader/tests/real_threads_1to1.rs` (a
  four-thread semaphore ring and a two-thread event ping-pong under a guest
  spinlock, in paired mode across all host cores), `thread_stress.rs`,
  `pair_mode_handoff.rs`, `monitorx_wait.rs` and `all_cores_ready_queue.rs`.
- Live acceptance: a Xenora run where two guest threads execute concurrently
  and a log shows `XUserAddAsync` from the title or `bink_real_open_hits>0`.
  Until that line exists, no reachability is claimed.

## Remaining blockers for a 1:1 default

- The v94 Ready-not-queued invariant above is unexplained.
- Guest memory aliasing is the main unsafety: overlapping slices still rely on
  region locks plus the quiescence gate, and the token-free executor now runs
  by default even though memory windows and HLE state are not per-thread;
  `XENORA_HOST_FREE_THREADS=0` is the conservative fallback.
- A parked slice still holds its wave slot unless
  `XENORA_PREEMPTIVE_WAITS=1`; guest-lock parking
  (`XENORA_PREEMPTIVE_GUEST_LOCKS=1`) has hung on an owner cycle.
- The title's job-graph stall exists without overlap too; pairing shifts its
  milestones later rather than fixing them, so no account-page, movie or Bink
  reachability is claimed.
- Shared code retirement needs quiescence (no thread executing a block while
  its arena slot is reused).
