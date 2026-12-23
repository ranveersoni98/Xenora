# Exclusive-window wait policy under 1:1 execution

Status: policy derived from the current source. Evidence class S (source and
committed tests read; no new run). It makes no game-execution, hardware or
performance claim.

"1:1" is the concurrent executor configuration in which each guest thread has
its own host thread and guest threads may run at the same time
(`docs/executor-design.md:3-13`, `docs/executor-design.md:162-167`). In that
configuration overlapping slices share guest memory through per-region locks,
and a few operations still need a short exclusive view of the whole
`GuestMemory`. This document defines the wait policy for that exclusive view
and records which parts of it the code enforces today.

## Terms

- **Shared slice** - a guest-thread slice running with a read-only view of
  `GuestMemory` plus per-region locks (`GuestAccess::Shared`,
  `crates/loader/src/dbt_parts/access.rs:13-21`).
- **Exclusive window** - a period in which one thread holds the only mutable
  view of `GuestMemory` while every other shared slice is held out of
  translated code (`crates/loader/src/dbt_parts/access.rs:23-34`,
  `crates/loader/src/dbt_parts/access.rs:270-272`).
- **Quiescence gate** - the process-global `ExecutorGate` that arbitrates
  between shared slices, block entries and exclusive windows
  (`crates/loader/src/dbt_parts/access.rs:35-39`,
  `crates/loader/src/dbt_parts/access.rs:161`).

## The policy

1. **Only acquisition of an exclusive window is bounded.** The bound is
   `EXCLUSIVE_WINDOW_TIMEOUT` = 250 ms
   (`crates/loader/src/dbt_parts/access.rs:165`). It is a per-attempt bound on
   entering the window, not a bound on how long a window may be held, not a
   bound on shared slices waiting for the window to clear, and not a global
   deadline.
2. **Expiry is a retry of the same instruction, not a named error.** A window
   request that cannot quiesce gives up, leaves the guest RIP unchanged, and
   the instruction is re-dispatched on a later slice. No guest-visible error is
   invented for it.
3. **A window holder must not run guest code and must not wait on another
   guest thread.** The window covers a service callout, exception dispatch or
   diagnostic that completes without entering a guest callback and without
   blocking on a guest object, guest lock or host condition that another guest
   thread must signal.
4. **Only service callouts, exception dispatch, diagnostics and the pending
   exclusive retry may hold a window.** Translated code never takes one
   mid-block (`crates/loader/src/dbt_parts/access.rs:454-459`).

The rest of this document separates what the code enforces from what is still
convention.

## Which waits are bounded

| Wait | Bounded? | Bound | Evidence |
| --- | --- | --- | --- |
| New non-reentrant exclusive-window request | Yes | 250 ms | `crates/loader/src/dbt_parts/access.rs:165`, `crates/loader/src/dbt_parts/access.rs:309` |
| Reentrant window on the thread that already holds one | No | none | `crates/loader/src/dbt_parts/access.rs:296-300` |
| Time a granted window may be held | No | none | `crates/loader/src/dbt_parts/access.rs:366-378` (release only; no timer) |
| Shared slice waiting to enter while a window is queued or held | No | none | `crates/loader/src/dbt_parts/access.rs:193-198` |
| Block entry waiting while a window is queued or held | No | none | `crates/loader/src/dbt_parts/access.rs:210-226` |
| Guest object wait parked by the scheduler | No | 1 s backstop only | `crates/loader/src/scheduler.rs:9115`, `crates/loader/src/scheduler.rs:9323`, `crates/loader/src/services/events.rs:1171-1172` |

The 1 s `HOST_PARK_BACKSTOP` is explicitly a safety net for a signal path that
does not notify the object, not a completion bound
(`crates/loader/src/services/events.rs:1171-1172`).

## The bound in detail

`ExclusiveWindow::enter` records `deadline = now + 250 ms` before waiting
(`crates/loader/src/dbt_parts/access.rs:309`). It waits while a window is held,
while a translated block is running, or while another thread's live permit is
not provably blocked in the gate
(`crates/loader/src/dbt_parts/access.rs:310-318`). The wait is a
`Condvar::wait_timeout` on the remaining duration
(`crates/loader/src/dbt_parts/access.rs:343-347`).

Two qualifications matter:

- The bound is checked between wakeups, so wall-clock latency can exceed
  250 ms slightly under host scheduling.
- On expiry, if another thread's window was granted in the meantime, the
  requestor stays blocked until that window is released before returning
  failure (`crates/loader/src/dbt_parts/access.rs:325-335`). So 250 ms is a
  bound on the *request attempt*, not a guaranteed upper bound on the call's
  latency.

The value is a compile-time constant with no environment override
(`crates/loader/src/dbt_parts/access.rs:165`).

## What happens on expiry

The request is withdrawn from both accounts (`waiting` count and FIFO queue,
`crates/loader/src/dbt_parts/access.rs:322-324`), and `enter` returns `None`
(`crates/loader/src/dbt_parts/access.rs:341`).

Every caller must treat `None` as "the instruction did not run, retry it
later":

| Call site | On `None` | Evidence |
| --- | --- | --- |
| Import trampoline | returns `ExitReason::GuestYield`, RIP unchanged | `crates/loader/src/dbt.rs:2579-2588` |
| Registered host service | returns `ExitReason::GuestYield`, RIP unchanged | `crates/loader/src/dbt.rs:2609-2616` |
| Pending exclusive retry (shared-semantics fallback / locked RMW) | returns `ExitReason::GuestYield`, RIP unchanged | `crates/loader/src/dbt.rs:2984-3014` |
| Decode-fault dispatch | returns the original fault reason | `crates/loader/src/dbt.rs:2824-2835` |
| Execute-fault dispatch | returns the original exit reason | `crates/loader/src/dbt.rs:3022-3031` |

The scheduler maps `GuestYield` to `Stop::Preempted`
(`crates/loader/src/scheduler.rs:8103-8105`,
`crates/loader/src/scheduler.rs:8381-8383`) and normally re-queues the thread at
the front (`crates/loader/src/scheduler.rs:3642-3651`), subject to the
front-streak rotation cap and the switch flag
(`crates/loader/src/scheduler.rs:3614-3639`). The fault-dispatch rows above are
an exception: they return the original reason instead of a yield, so expiry
there is not a re-queue.

**No named error exists for window expiry.** There is no `WindowTimeout`
variant, log line or counter; the only occurrences of the timeout name are the
constant and its uses in `crates/loader/src/dbt_parts/access.rs`.

## Who may hold a window

Translated code never takes a window mid-block; a helper that needs one records
a pending exclusive retry that the dispatcher runs at the next block boundary
(`crates/loader/src/dbt_parts/access.rs:454-459`). In practice a window is held
by:

- an import trampoline, except the shared-handler fast path
  (`crates/loader/src/imports_parts/dispatch.rs:332-348`);
- a registered host service (`crates/loader/src/dbt.rs:2604-2628`);
- exception/fault dispatch (`crates/loader/src/dbt.rs:2824`,
  `crates/loader/src/dbt.rs:3022`);
- the pending exclusive retry of one instruction
  (`crates/loader/src/dbt.rs:2977-2996`);
- the `XENORA_FORCE_FREE_LOCK` diagnostic
  (`crates/loader/src/dbt.rs:2672-2674`).

The only services that avoid a window are those with a `shared_handler`, no
callback task, no method entry and no context-service behavior
(`crates/loader/src/imports_parts/dispatch.rs:338-345`). Every other service,
including every callback-task and context service, goes through
`with_exclusive` (`crates/loader/src/imports_parts/dispatch.rs:347`). There is
no per-service allowlist or capability flag that says a service is allowed to
hold one.

## No guest callback or object wait inside a window

The intended rule is: while a thread holds a window, it must not execute guest
code (a callback body or a nested guest slice) and must not wait on a guest
object or another guest thread.

The structure supports the rule for the normal import path:

- Entering a callback only builds the frame, sets registers, `RSP` and `RIP`,
  and returns to the dispatcher
  (`crates/loader/src/imports_parts/dispatch.rs:222-281`,
  `crates/loader/src/imports_parts/dispatch.rs:758-770`). The callback body runs
  as guest code after `dispatch` returns and the window has been dropped
  (`crates/loader/src/dbt_parts/access.rs:485-487`).
- A service that has to wait returns `ExitReason::GuestBlocked`; that result
  unwinds out of the `with_exclusive` closure and the window is dropped before
  the scheduler parks the thread
  (`crates/loader/src/dbt.rs:2609-2616`,
  `crates/loader/src/services/threads.rs:2394-2410`).

## What is not enforced yet

These are honest gaps, not claims of safety:

- **No hold-time bound.** `EXCLUSIVE_WINDOW_TIMEOUT` covers acquisition only.
  Once granted, a handler can hold the window indefinitely; `ExclusiveWindow`
  has no timer and is released only by `Drop`
  (`crates/loader/src/dbt_parts/access.rs:366-378`).
- **No guard against blocking inside a window.** A service handler can wait on a
  host condition while holding it: Winsock `select` waits on
  `winsock_changed` (`crates/loader/src/services/winsock_parts/select_poll.rs:115-118`)
  and the D3D12 frame clock sleeps inside its handler
  (`crates/loader/src/services/d3d12_device/register_objects.rs:2314-2326`).
  While it does, every other shared slice is held out of translated code.
- **No guard against guest re-entry inside a window.** Reentrancy is explicitly
  supported: a nested shared slice on the window's own thread bypasses the gate
  (`crates/loader/src/dbt_parts/access.rs:167-171`,
  `crates/loader/src/dbt_parts/access.rs:189-199`,
  `crates/loader/src/dbt_parts/access.rs:296-300`). Nothing asserts that the
  nested code is not a guest callback.
- **No named expiry error or diagnostic.** Expiry is silent: callers map it to
  `GuestYield` or to the original fault reason, and no counter or trace records
  how often a window timed out (see the call-site table above).
- **No service allowlist.** Any service not on the shared fast path can hold a
  window; there is no declared capability or review gate for that
  (`crates/loader/src/imports_parts/dispatch.rs:338-347`).
- **Only one side is bounded.** Shared slices and block entries wait without a
  timeout while a window is queued or held
  (`crates/loader/src/dbt_parts/access.rs:193-198`,
  `crates/loader/src/dbt_parts/access.rs:210-226`).
- **Reentrant windows are unbounded and uncounted**
  (`crates/loader/src/dbt_parts/access.rs:296-300`).
- **The gate is global, not per-thread.** Per-thread exclusive-window accounting
  is a design target, not implemented behavior
  (`docs/executor-design.md:136-139`); today every window request considers all
  other threads' permits (`crates/loader/src/dbt_parts/access.rs:310-318`).
- **The 250 ms value has no independent justification or tuning path.** The
  comment describes it as turning a possible deadlock into a retry
  (`crates/loader/src/dbt_parts/access.rs:274-280`); it is a source constant
  with no environment override and no measurement recorded here.
- **1:1 itself is not a proven configuration.** A known wedge remains: the 1:1
  stress test stalls at round ~220, and a paired run wedged with an empty ready
  queue while Ready threads had no CPU in the thread table
  (`docs/executor-design.md:143-158`). This policy does not explain or fix it.

## Related documentation

- `docs/executor-design.md` - the 1:1 executor model, implemented pieces and
  remaining blockers.
- `docs/interfaces.md` - the guest-service and scheduler contracts.
- `docs/runtime/threads.md` - guest thread services and the scheduler.
