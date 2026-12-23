# Concurrent guest executor: design

Status: implementation in progress toward the final model. The final model is
**one host OS thread per guest thread**: every guest thread owns a host thread
for its lifetime, a kernel wait blocks only that host thread on the guest object
it waits for, and the guest scheduler does not schedule guest threads at all.
The cooperative scheduler remains only as the `XENORA_THREADS=cooperative`
fallback. Several pieces are implemented today (token-free host bodies,
preemptive waits, an uncapped worker pool, per-body CPU ownership and
object-condition waits); the scoped direct executor with run-boundary join, the
direct-pending state, APC safe points and exclusive-window accounting remain.
A known wedge is open: the 1:1 stress test stalls at round ~220. See
`docs/progress.md`, "1:1 host threads: the intended model".

## Why

The cooperative scheduler runs one guest thread at a time on one host thread.
The title's front end assumes preemptive threads: a recording thread closes a
command list while a submitter thread submits it, and the futex manager
deliberately leaves semaphores unposted, relying on the woken thread
re-checking on another core. Measured on this PE: the splash job-graph node
never completes (`dc2/0/2 cb2`), the account-picker engagement getter is never
called, `engagement=false` and the picker ring flag is 0 in every heartbeat.
A reference port that gives the title real preemptive threads runs it.

Native-only constraint: no x86-64 translation layer, no Vulkan runtime and no
OpenGL fallback. Everything below is ARM64 macOS with Metal.

## Final intended model

- **One host OS thread per guest thread.** A guest thread is created onto its
  own host thread and keeps it until it exits. There is no ready queue, no
  quantum and no turn-based retry for guest threads: the host OS decides which
  thread runs, and guest threads run at the same time when the OS schedules
  them.
- **Kernel waits on objects.** A blocking guest wait parks only its own host
  thread on the object it named (event, semaphore, mutex, section, condition,
  address/futex word, or alertable wait). The object's signal path wakes the
  waiters; no other guest thread has to be dispatched to make progress.
- **No guest scheduler for guest threads.** The scheduler's remaining jobs are
  lifecycle only: create, start, suspend/resume, terminate, join and account
  for guest threads, and route service calls. It never selects the next guest
  thread to run.
- **Cooperative fallback.** `XENORA_THREADS=cooperative` keeps the original
  deterministic one-slice-at-a-time scheduler for A/B comparison, tests and
  environments where real concurrency is not wanted. It is a fallback, not the
  target.

## What is implemented today

- **Token-free host executor (default).** `HostExecutor` bodies run
  immediately on their own host threads without acquiring the execution token;
  token relinquish/reacquire become no-ops in that mode. The token remains
  available as the conservative A/B fallback with
  `XENORA_HOST_FREE_THREADS=0`, which serializes bodies again.
- **Preemptive waits (on by default in the concurrent executor).** A wave
  worker whose guest slice blocks hands back its completion and parks on the
  wait's real primitive instead of returning to the scheduler for turn-based
  retries. A kernel-object wait always parks on the object's own condition
  (`services::events::park_on_object_wait`), whatever the A/B switch says:
  the signal path notifies it under the object lock, and the 1 s backstop is
  only a safety net for a signal path that does not notify. A futex-manager
  waiter parks on its slot semaphore the same way, and also arms a Mach ULW
  watch on its futex word, so the guest's own release store triggers the
  recheck instead of a semaphore post the title deliberately omits.
  `XENORA_PREEMPTIVE_WAITS=0` restores the cooperative retry model for the
  remaining host-parkable shapes (`host_threads::WaitPark`) for A/B.
  Guest-lock parking (section/SRW/condition/init-once) is behind a second
  switch, `XENORA_PREEMPTIVE_GUEST_LOCKS=1`, default off: an earlier live run
  with section parking hung on an owner cycle, and the owner-chain rescue
  added since has not been verified live to resolve it.
- **Uncapped worker pool.** There is no host-core cap and no fixed wave-width
  cap. Each runnable guest thread is one slice in the turn's wave, bounded only
  by the documented 512 MiB worker-stack address-space budget (256 workers at
  2 MiB reserved each), the guest thread cap (128) and the turn's instruction
  budget. `XENORA_CONCURRENT_SLICES` is no longer read;
  `XENORA_CONCURRENT_PAIR=0` still collapses the wave to the cooperative
  one-slice dispatch. The pool spawns workers lazily and reuses them across
  turns.
- **Per-body CPU ownership.** A slice's `CpuState` (which carries the TEB in
  `gs_base`) is owned by the host body for the slice and returned with the
  completion, rather than borrowed through a pointer that outlives the body.
  The surrounding `TokenBound` wrapper documents the exclusivity invariant:
  exactly one job in flight, and the completion received before the scheduler
  touches the engine, memory or CPU again.
- **Object-condition waits.** A kernel-object wait now blocks directly on the
  waitable's own condition instead of the process-wide scheduler park. Each
  blocked wait registers on every object it names, and the signal paths (event
  set/pulse, semaphore and mutex release, mutex abandonment) notify those
  waiters while they hold the object lock. The 1 s backstop remains only as a
  safety net for a signal path that does not notify. Verified by
  `object_wait_blocks_on_the_object_condition_without_scheduler_turns` (thread
  A blocks on a mutex owned by thread B, B releases it, A proceeds with no
  scheduler, thread table or turn loop involved) plus the event and
  park-related loader suites.
- **Shared engine family.** `SharedCodeArena`, `SharedLinkArena`,
  `SharedBlockCache` and `DbtEngine::sibling` give each guest thread its own
  engine over shared structures, with one shared verification epoch and JIT
  reclamation disabled for the family.
- **Guest synchronization words.** `GuestWord` reserves a guest word with a
  stable host address exposed as an atomic; addressable 1/2/4-byte dense guest
  words are waited on through Mach ULW (`os_sync_wait_on_address`) with a
  value-keyed `WordWatch`, and the guest's own release store delivers the wake.
  The MONITORX/MWAITX park registry is always on. `tso` provides release
  stores, acquire loads and an explicit StoreLoad fence for guest-visible
  shared words, and the DBT emitter brackets locked RMWs with `dmb ish`.
- **Region-locked shared memory.** `GuestAccess::Exclusive` is the unchanged
  single-executor path; `GuestAccess::Shared` serves reads and dense writes
  through each region's own lock and retries non-dense writes or locked RMWs at
  the next block boundary. Exclusive windows (service callouts, exception
  dispatch, diagnostics) pass a quiescence gate: other shared slices are held
  at block boundaries, blocks wait while a window is queued or held, and a
  window that cannot quiesce within 250 ms gives up so the instruction is
  retried on a later slice instead of deadlocking.

## What remains

These are design targets, not implemented behavior.

- **Scoped direct executor with run-boundary join.** Today the scheduler still
  owns dispatch: guest threads run as slices through the persistent wave pool
  and the scheduler joins the wave every turn. The target runs a guest thread's
  run directly on its host thread inside a scope, and the scheduler joins only
  at run boundaries (when a run ends or must be re-entered), never per slice or
  per turn.
- **Direct-pending state.** Today a directly running thread's CPU is not in the
  thread table, and the executor tracks such threads with the `host_parked`
  set plus ad hoc checks (the wake pass must skip them, or `take_thread`
  reports Ended). The target gives a thread executing directly an explicit
  pending state so the scheduler and wake pass account for it without
  heuristics or bookkeeping exceptions.
- **APC safe points.** Queued APCs and alertable waits need defined points in
  direct execution where the owning thread can deliver them. Today alertable
  object waits run delivered APCs in the service path, and there is no
  per-thread safe-point schedule for a directly running guest thread.
- **Exclusive-window accounting.** Today overlapping slices rely on region
  locks plus the global quiescence gate for exclusive windows, with its 250 ms
  give-up. The target tracks exclusive windows per thread so ownership is
  explicit and another thread never has to quiesce globally to enter one.

## Known wedge

The all-cores 1:1 path has a recorded, unexplained wedge. It is not fixed and
not explained by any of the above:

- **Empty ready queue with Ready threads.** In the v94 paired run at width 10
  the guest wedged at qpc ~0.49e9 with an empty ready queue while threads
  marked `RunState::Ready` had CPUs no longer in the thread table, so nothing
  could ever dispatch them. The CIX bookkeeping diagnostic
  (`bookkeeping_violations`, printed under `XENORA_CIX_SCHED_TRACE`) now names
  Ready-but-not-queued threads and threads with no CPU that are not
  host-parked.
- **Stress test round ~220.** The 1:1 stress test (`one_to_one_stress`)
  wedges at round ~220 on this host, exactly as it does on an unmodified `HEAD`
  checkout. It is therefore not evidence for or against any executor change
  recorded here.
- `crates/loader/tests/all_cores_ready_queue.rs` guards the ready-queue
  invariants but is a regression guard, not a reproduction of the wedge.

## Defaults

The 1:1 configuration is the default in source: `XENORA_THREADS` unset selects
the concurrent per-thread engines, and `XENORA_CONCURRENT_PAIR` unset runs the
parallel wave. `XENORA_THREADS=cooperative` (or `XENORA_CONCURRENT_PAIR=0`)
restores the cooperative one-slice dispatch, which boots and presents. The
all-cores default was explicitly requested and is kept despite the wedge above;
the origin is still open.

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
  `&mut` on the same region at once. This is the conservative mechanism the
  exclusive-window accounting target replaces.

## Verification plan

- Unit/differential: the DBT suite in both modes, the scheduler suite, and the
  shared-memory access tests (including the debug replay oracle).
- Concurrency litmus: TSO store-buffering tests, token-exclusivity tests and
  parked-waiter wake tests.
- Synthetic 1:1 fixtures: `crates/loader/tests/real_threads_1to1.rs` (a
  four-thread semaphore ring and a two-thread event ping-pong under a guest
  spinlock, in paired mode across all host cores), `thread_stress.rs`,
  `pair_mode_handoff.rs`, `monitorx_wait.rs`,
  `all_cores_ready_queue.rs` and `one_to_one_stress.rs` (the last is the known
  wedge).
- Live acceptance: a Xenora run where two guest threads execute concurrently
  and a log shows `XUserAddAsync` from the title or `bink_real_open_hits>0`.
  Until that line exists, no reachability is claimed.

## Remaining blockers for a 1:1 default

- The v94 Ready-not-queued invariant and the stress-test round ~220 wedge are
  unexplained.
- Guest memory aliasing: overlapping slices still rely on region locks plus the
  quiescence gate, and memory windows and HLE state are not per-thread;
  `XENORA_HOST_FREE_THREADS=0` is the conservative fallback.
- A parked slice still holds its wave slot unless `XENORA_PREEMPTIVE_WAITS=1`
  (on by default); guest-lock parking has hung on an owner cycle.
- The title's job-graph stall exists without overlap too; pairing shifts its
  milestones later rather than fixing them, so no account-page, movie or Bink
  reachability is claimed.
- Shared code retirement needs quiescence (no thread executing a block while
  its arena slot is reused).
