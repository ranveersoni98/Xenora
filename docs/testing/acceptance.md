# Vertical acceptance

Vertical acceptance runs original guest programs through Xenora's production
crates and checks what they computed. The milestones are numbered V1 to V8.
The code is in [`tests/acceptance`](../../tests/acceptance). Every result is
synthetic: no Xbox hardware, commercial title or comparison with x86 hardware
is involved, and no milestone has had independent review yet.

## Running

The workloads run as ordinary tests:

```sh
cargo test --locked -p xenora-acceptance
```

The same workloads write machine-readable evidence:

```sh
cargo run --release -p xenora-acceptance -- v1 --report artifacts/acceptance/v1.jsonl
cargo run --release -p xenora-acceptance -- v2 --report artifacts/acceptance/v2.jsonl
cargo run --release -p xenora-acceptance -- v3 --report artifacts/acceptance/v3.jsonl
cargo run --release -p xenora-acceptance -- v4 --report artifacts/acceptance/v4.jsonl
cargo run --release -p xenora-acceptance -- v5 --report artifacts/acceptance/v5.jsonl
cargo build --release -p xenora --bin xenora-pe-session
cargo run --release -p xenora-acceptance -- v6 --report artifacts/acceptance/v6.jsonl \
    --pe-session target/release/xenora-pe-session
cargo run --release -p xenora-acceptance -- v7 --iterations 200 --report artifacts/acceptance/v7.jsonl
cargo run --release -p xenora-acceptance -- v8 --report artifacts/acceptance/v8.jsonl
```

V5's Metal cases are ignored in the ordinary suite. `scripts/test-gpu.sh` runs
them, or run them directly on Apple Silicon:

```sh
cargo test --locked -p xenora-acceptance --test v5_graphics -- --include-ignored --test-threads=1
```

Each line is one JSON object with the milestone, fixture, case, engine, runtime
configuration, GPU backend, expected and actual results, cleanup, limitations,
status, failure class and detail, blocker URL, source commit, dirty-tree flag,
host architecture, macOS version, processor and build profile. The runner exits
with status 1 if any record failed.

## Statuses

| Status | Meaning |
| --- | --- |
| `pass` | Matched the independently derived expectation. |
| `fail` | Did not match. The gate fails. |
| `blocked` | Failed exactly as a tracked missing contract predicts. The case is not verified. |
| `resolved` | A blocked case now succeeds. The gate fails until the blocker marker is removed. |

A blocker names its issue, the failure class and text the failure must contain,
such as the bytes of the missing instruction. Any other failure of the same
case is reported as `fail`.

### Promoting a blocked case

The author of a fix may remove the blocker marker in the fix's own pull request
if expected values, oracles, guest fixtures, tolerances and gate logic stay
unchanged and the case keeps running and now passes. Update the matching
expected-blocked list in the test, the row in the milestone's blocked table and
the changelog, show the passing run (a native run for Metal cases) and tag the
acceptance owner, who re-checks it. A case that still fails, or fails
differently, keeps its marker.

For a V1 instruction form, replace its `Form::blocked(..)` entry in
`FORMS` ([`cpu_faults.rs`](../../tests/acceptance/src/cpu_faults.rs)) with
`Form::executes(id, name)`. Never delete the entry: it is the test. The V1
counts follow the table, and a promoted form runs on all four input sets
instead of one.

## V1: dual-engine CPU execution

[`fixtures/pe/acceptance-cpu`](../../fixtures/pe/acceptance-cpu) is an original
freestanding x86-64 program in C. The harness enters its dispatcher with the
Win64 calling convention and a halting return address.

| Workload | Coverage |
| --- | --- |
| `integer` | 8 to 64-bit arithmetic, 128-bit multiply and add, division, shifts, rotates, bit scans |
| `branches` | Jump table, loops, signed and unsigned comparisons |
| `calls` | Recursion, indirect calls, stack arguments, a 2 KiB frame |
| `addressing` | Scaled indexing, unaligned access, `REP STOSB`/`MOVSQ`, locked operations |
| `scalar-float` | Scalar SSE arithmetic and conversion, signed zero, subnormals, the x86 default NaN |
| `sse2` | Packed integer and single-precision operations |
| `avx2` | 256-bit integer and single-precision operations |
| `fma` | Fused results that differ from separately rounded ones |
| `state` | MXCSR rounding modes, carry and borrow chains, status flags, the direction flag |

Each workload runs on one edge-value input set and three seeded sets, on four
engines: the interpreter, a cold DBT, the same DBT warm, and a DBT with block
linking disabled. A case passes only if

- the output words equal those of
  [`cpu_oracle.rs`](../../tests/acceptance/src/cpu_oracle.rs), which computes
  them on the host without Xenora's decoder or semantics;
- the Win64 nonvolatile registers, RSP, the MXCSR control bits and the
  direction flag come back unchanged; and
- every engine ends with the same exit reason, retired instruction count, CPU
  state and guest memory as the interpreter.

Six controlled faults check the classification, that RIP names the faulting
instruction, and that earlier stores are committed while later ones are not:
an unmapped read, a write to read-only data, execution of a data page, a divide
by zero, a misaligned `MOVAPS` and `UD2`.

The fixture is rebuilt and compared byte for byte with
`fixtures/pe/acceptance-cpu/build.sh --check`, which needs a native ARM64 clang
and lld-link.

### Blocked V1 cases

None. Every form in the V1 form table now executes correctly on all four input
sets.

`pushfq` was promoted in place when `PUSHFQ` and `POPFQ` began executing
([#1603](https://github.com/ranveersoni98/Xenora/issues/1603)); its entry stays in
the form table and now runs on all four input sets. The VEX.256 integer cases
formerly listed under
[#1602](https://github.com/ranveersoni98/Xenora/issues/1602) were promoted in
place as well. Their oracle and compiled fixture remain unchanged.

### Not covered by V1

Exceptions, threads, imports, x87 and MMX, self-modifying code and comparison
with physical x86 hardware.

## V2: multi-module runtime

[`fixtures/pe/acceptance-modules`](../../fixtures/pe/acceptance-modules) is an
original C++ executable with three independently compiled DLLs. `core.dll` owns
the shared allocations and a journal file; `shapes.dll` and `plugin.dll` have
static constructors, `atexit` destructors, their own static TLS directory with a
callback, and pass C++ objects across modules through virtual calls. No CRT is
linked, so each DLL runs its own initializer list.

The expected journal follows from the dependency graph: providers attach before
consumers, TLS callbacks before static constructors, and detach runs in reverse.
It is checked against both the guest's journal and the loader's initialization
and shutdown records. The guest also checks TLS templates and distinct TLS
indices, cross-module construction and release, and that `core.dll` ends with no
live allocation.

| Refused package | Expected |
| --- | --- |
| `shapes.dll` missing | Six imports unresolved before any guest code |
| `shapes.dll` without `XsMake` | Two imports unresolved, named by the loader's diagnostics |
| Import directory outside the image | Refused at module-graph inspection |
| `plugin.dll` returns `FALSE` | No entry; the journal stops at the refusal |
| A DLL as the root | Refused by configuration validation |

The circular import fixture loads two mutually importing DLLs, calls their
cross-imports during process attach and verifies root exit 41.

After every refusal the working package runs again in the same process and must
produce the identical journal with no open handle.

### Not covered by V2

`LoadLibrary` (see #923), delay imports, forwarded exports, worker-thread
attach notifications and unloading. A refused attach runs no detach for modules
already attached; this record does not say whether Windows behaves the same.
XTRE reports unresolved imports as counts; names come from the loader.

## V3: concurrent application

[`fixtures/pe/acceptance-concurrency`](../../fixtures/pe/acceptance-concurrency)
is an original threaded guest run through XTRE. It covers a bounded queue with a
critical section and condition variables, a mutex-protected counter with an
unprotected control that loses updates, an abandoned mutex, a two-slot
semaphore, manual and auto-reset events, TLS slots and FLS callbacks,
`WaitOnAddress`, handles closed by another thread and after close, and GDK task
queues with dispatched, canceled, termination and thread-pool callbacks.

Every reported value is fixed by the synchronization contract whatever the
interleaving, so the same values are required at scheduler quanta 1, 7, 64 and
4096, with no open handle. Two runs at one quantum must also retire the same
number of instructions. A variant that takes two locks in opposite order must
end as a deadlock, after which a fresh run still passes.

Guest threads run cooperatively on one host thread, so V3 does not exercise
parallel execution or memory ordering. Static TLS on worker threads, APCs,
alertable waits and XAsync cancellation are not covered.

## V4: application lifecycle

[`fixtures/pe/acceptance-lifecycle`](../../fixtures/pe/acceptance-lifecycle) is
an original application with an engine DLL, run through XTRE with a storage
scope, reference graphics and the synthetic Gaming Runtime. It reads a
configuration from standard input, checks that it was relocated and that its
static TLS was initialized, runs worker threads and task-queue callbacks, draws
the requested frames, releases everything and exits.

The check covers each boundary the run exposes:

- the shared static compatibility report (`compat_report_json`) for each image,
  whose unknown imports must be exactly the package export and the opt-in
  Gaming Runtime calls, plus the deliberately unsupported one in that variant;
- XTRE's milestones in order, the guest's journal of startup and teardown, the
  values computed from two different configurations, presentations, open
  handles, and an identical report on replay;
- eight bad configurations, each rejected with its own status before any work;
- a missing module, an unsupported import, a misaligned stack, an invalid
  storage scope and an unexpected exit status, each refused in the stated phase;
- the compiled input-through-`ReadFile` variant as a required successful case,
  with the same lifecycle journal, configuration outputs, graphics checks and
  resource checks as the ordinary input variant.


This is a synthetic Windows-shaped contract, not Xbox startup. Configuration
arrives on standard input because the host has no call to seed a guest file.

## V5: native graphics frame

[`fixtures/pe/acceptance-scene`](../../fixtures/pe/acceptance-scene) is an
original guest that creates buffers, a texture, descriptor tables, a fence and
a 64 by 64 render target, then renders six frames and exports their pixels:
a flat draw, a 16-bit indexed draw, a textured draw, a 32-bit indexed textured
draw, two draws in one list, and the first frame again after fourteen calls the
runtime must refuse.

The guest never inspects a pixel.
[`raster.rs`](../../tests/acceptance/src/raster.rs) computes each expected
frame from integer edge functions in quarter-pixel units and rejects a fixture
in which a pixel centre lies on an edge, so no tie rule is assumed. Frames must
match exactly.

| Runtime | What it shows |
| --- | --- |
| XTRE, software reference | Guest command path and the oracle, in ordinary CI |
| XTRE, hosted Metal adapter | The adapter the CLI and XTRE ship; translated flat stages |
| XTRE, plus an acceptance textured adapter | The guest path with the translated `image_sample_lz` stage; not a shipped path |

Each configuration runs twice and must repeat every pixel. Fence completion,
frame information, refused calls, open handles and destroy results are checked.

Three further cases call the Metal backend directly, because no guest export
reaches these features: a three-triangle depth-tested scene with its stored
depth values, an opaque, additive and source-alpha blended scene (within 1 per
channel), and the translated gfx1030 `add` compute shader producing a texture
that the translated pixel stage then samples. They are backend evidence, not
application evidence.

`frame/two-draws` was blocked until draws began to accumulate ([#1612](https://github.com/ranveersoni98/Xenora/issues/1612), fixed by #1686). It
has no pixel centre on an edge, so it does not exercise edges shared between
triangles. Native Metal used to leave a seam there
([#1777](https://github.com/ranveersoni98/Xenora/issues/1777)) because the
mask that composes each draw covered both sides of a shared edge. The mask now
follows the top-left rule; `crates/cli/tests/shared_edge_coverage.rs` draws
seven tilings with centres on their shared edges in every order on both
backends.

Two further cases split a 16 by 16 square along a diagonal through sixteen
pixel centres and draw both halves in one list, in each order, on the software
reference and on the hosted Metal backend. Every pixel must be covered whatever
the fill rule. The same-color oracle verifies coverage of the union. Both
orders now pass on the hosted Metal backend. They are driven through the host
graphics context, not a guest.

### Blocked V5 cases

| Cases | Issue |
| --- | --- |
| `frame/textured`, `frame/textured-indexed32`, hosted Metal | [#1613](https://github.com/ranveersoni98/Xenora/issues/1613): the hosted adapter has no textured renderer |
| `session`, every runtime | [#1614](https://github.com/ranveersoni98/Xenora/issues/1614): a device with a descriptor heap or root signature cannot be destroyed |

### Not covered by V5

The guest command path has no constant buffers, depth, blending, compute
dispatch, linear filtering or targets larger than 64 by 64, and draws one
triangle at a time, so no guest scene exercises them. The host cannot count
live graphics objects; leak evidence comes from the guest's destroy results.
Windows presentation and the native app window are not involved.

## V6: persistent interactive application

[`fixtures/pe/acceptance-interactive`](../../fixtures/pe/acceptance-interactive)
is an original interactive scene using the shared persistent-session ABI. Each
input moves an integer camera, turns or recolours the scene, wakes a background
thread that advances the object, perspective-projects a triangle, draws it and
appends the application state to a journal.

A host model predicts the journal and the projected triangle after each of 64
inputs, and every frame is compared with that triangle's coverage. A pixel
centre lying exactly on an edge may be either colour; the record states how
many there were. The suite also checks identical replay, that two input
sequences differ in most frames, two concurrent sessions, an empty session,
five refused sessions (too many inputs, input after stop, no stop, a frame
without a draw, a handle open at finish) and a clean session afterwards, on the
software reference and on native Metal.

With `--pe-session`, the runner also feeds the same inputs to
`xenora-pe-session`, the protocol's other host, and requires the same 64 frame
digests. That cross-check runs only from the runner, not from `cargo test`.

The software reference covers every edge-centred pixel while Metal follows the
top-left rule ([#1631](https://github.com/ranveersoni98/Xenora/issues/1631)).

### Not covered by V6

Physical keyboards and controllers, the native macOS app window and its
presentation, more than one triangle per frame, and textured frames on the
hosted Metal adapter. The host cannot count live graphics objects; the guest
requires every destroy, including the device, to succeed.

## V7: reliability

V7 repeats the milestone workloads in one process: CPU (V1), modules (V2),
concurrency (V3), lifecycle (V4), the reference scene (V5) and reference
interactive sessions (V6), then the Metal scene, Metal sessions and Metal
backend cases. Each iteration includes those milestones' own failure cases:
faults, unsupported instructions, refused packages and startups, missing
imports, refused graphics calls and interrupted sessions.

A soak passes only if

- every iteration passes (blocked cases stay blocked) and reproduces the first
  iteration's results exactly;
- the process's physical footprint, and the Metal device's allocated size, do
  not keep climbing after warm-up: a leak is growth above 16 MiB that is still
  above 256 KiB per iteration in the later half; and
- host threads and file descriptors end no higher than after warm-up, except
  that a Metal workload may end with up to two more threads.

A one-off rise that stays level is treated as allocator or driver caching.

The thread allowance comes from an observed nondeterminism: in some
200-iteration runs on an Apple M4 the process went from 5 to 6 host threads
once, at a different point each time, and stayed at 6 through the remaining
Metal workloads; in other runs it stayed at 5. Footprint, descriptors, Metal
allocation and every result were unaffected.
Controls with a deliberate memory, descriptor and thread leak, and a workload
whose output changes once, must each be reported.

`cargo test` runs 8 iterations; `scripts/test-gpu.sh` adds the Metal soak. The
runner's `--iterations` sets longer soaks. The figures are whole-process, so a
leak smaller than the limits passes, and guest allocations and live graphics
objects are not counted by the host.

## V8: performance

V8 measures correct runs. Every sample is checked before it is kept: CPU
outputs against the V1 oracle, launches by exit status, Metal pixels and
compute words against independent expectations, and session frames against a
run that passed the V6 frame model. A wrong result fails the metric and no
number is reported for it.

| Group | Metrics |
| --- | --- |
| `cpu` | Each V1 workload on the interpreter, cold DBT, warm DBT and warm DBT without block linking; the DBT profile's translation and dispatch time for a cold run |
| `persistent-cache` | The branch, call and addressing workloads on a new engine with the persistent translation cache attached, over an empty and then a used directory, with the cache counters recorded |
| `startup` | Single image, V2 multi-module package, V4 application, V3 concurrent guest |
| `service` | A 100,000-iteration loop with a service call, with a local call and with no call; the paired cost each call adds over the empty loop |
| `session-reference`, `session-metal` | A 64-frame V6 session and its per-frame mean |
| `metal` | A 64 by 64 translated draw with readback (host and GPU time), a 4096-word translated compute dispatch (host and GPU), a texture readback |

`v8` runs each group in its own process with Metal validation off, so each
group's peak footprint is its own, and refuses a debug build. Each JSON line
carries the median, p95, p99, minimum, maximum, quartiles, median absolute
deviation, sample and warm-up counts, workload size, commit, hardware, macOS
version, build profile, and the power, thermal and load state when the group
started. `--quick` takes three samples per metric to check the harness; its
numbers are not evidence. `scripts/test-gpu.sh` runs the Metal groups that way.

The V1 workloads are only a few hundred to a few thousand guest instructions,
so their times are microseconds and include engine overheads that a long
program would amortise. In the `cpu` group "cold" means an empty in-memory cache with no persistent
cache attached. Run on an idle machine on AC power before comparing commits.

There is no warm persistent-cache figure. The cache (#1567) stores only blocks
with no host helper call and no link exit, and no V1 workload produces one
([#1779](https://github.com/ranveersoni98/Xenora/issues/1779)). A one-instruction control shows a write and a hit.

The first measurements found that a reused DBT engine runs the call-heavy
`calls` workload slower than a new one
([#1666](https://github.com/ranveersoni98/Xenora/issues/1666)).
