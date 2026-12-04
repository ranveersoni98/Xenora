# Graphics and shader fork checkpoint, 1 December 2026

This record explains the accumulated work on `dev-erik/Xenora`, branch
`local/repeated-frame-regression`, frozen at
[`227edde`](https://github.com/dev-erik/Xenora/commit/227edde969c06a2646ea9f98a2721c8cbd47e050).
It describes that fork's bounded implementations and evidence. It does not
change upstream implementation status, certify current-main integration, or
claim commercial Xbox game execution.

## What this extraction contributes

The accompanying [horizontal image experiment package](../testing/horizontal-image-experiments.md)
contains original Python tooling, synthetic tests and documentation. It prepares
56 cases across five unresolved RDNA2 image forms and analyses externally supplied
readbacks. No AMD run has occurred and no shader form is promoted to supported.
The resource, shader compiler and Metal runtime changes below remain in the fork
for subsequent, independently validated integration work.

The earlier [checkpoint PR #789](https://github.com/ranveersoni98/Xenora/pull/789)
was closed after reviewers requested an updated base and smaller changes. This
extraction originally started at upstream `245973d3982f7a4723926f9b977127bc3c84847f`, fetched
on 1 December 2026. At that comparison the full fork had 109 commits absent by
ancestry and 1,003 changed paths. These counts do not establish that each change
is novel relative to current main; overlap and changed interfaces need review.

PR #2204 was refreshed against upstream `3dbe95d2837b59528bd36efd5c27809e8981cdf0`
on 2 December 2026. The comparison counts and fork evidence in this document
remain tied to their original revisions.

## Rendering: finite Stage 1 scope

The fork supports larger indexed draws with both index widths, distinct state
and programs per draw, depth, blending/color masks, and one through eight render
targets. It checks ordered passes, state reset, rejected inputs and recovery
through native Metal and original guest fixtures.

The [Stage 1 revalidation](https://github.com/dev-erik/Xenora/blob/227edde969c06a2646ea9f98a2721c8cbd47e050/docs/testing/local-graphics-checkpoint.md#stage-1-revalidation-before-shader-expansion)
records 154 passing checks, zero failures and zero ignored cases at the
`3368468` baseline on 27 November 2026. Instancing, indirect draws, stencil,
MSAA and independent per-target blending were outside that finite acceptance.

## Resources: seven finite Stage 2 workstreams

| Workstream | Implemented fork scope |
| --- | --- |
| S2.1 Geometry | GPU-produced float4 attributes, optional colors, R16/R32 indices and guarded gathering. |
| S2.2 Transfers | Guest-backed copy snapshots, explicit mip/slice transfers, typed arrays and preservation of untouched backing. |
| S2.3 Formats and roles | A ten-format transfer/sampling/attachment matrix, with runtime-gated block compression and role-specific restrictions. |
| S2.4 Views | Selected, nested and array views; writable attachment transactions; explicit composition; bounded shader storage. |
| S2.5 Descriptors | Immutable recorded revisions, four texture/sampler slots and checked runtime indices. |
| S2.6 Synchronization | Explicit guest mirror bindings, atomic import/export, mapping identities and retained ownership guards. |
| S2.7 Graphs | Four queues, bounded retained receipts/stages, dependency publication, lifetime rules and failure recovery. |

The [integrated Stage 2 record](https://github.com/dev-erik/Xenora/blob/227edde969c06a2646ea9f98a2721c8cbd47e050/docs/testing/stage2-integrated-acceptance.md)
accepts these finite contracts at `472cf98`, with two independent agent reviews.
Its 27 November run passed all nine validation gates. Workspace results were
1,013 passed / 0 failed / 146 ignored; GPU-script suites reported
461 passed / 0 failed / 1 ignored. Suites overlap and contain CPU checks, so
these are not unique GPU-test totals. Metal API/shader validation was enabled
on Apple M4 Max. The native audit checked 116 ARM64 executables/loadable artifacts.
These are historical baseline results, not fresh tests of an upstream merge.

## Shaders: Stage 3 implementation inventory

The [generated fork checklist](https://github.com/dev-erik/Xenora/blob/227edde969c06a2646ea9f98a2721c8cbd47e050/docs/shaders/shader-checklist.md) contains
all 1,465 forms in the pinned desktop gfx1030 inventory. Counts below describe
bounded decoder/implementation subsets, not all operand modes or Xbox compatibility.

| Workstream | Decoded forms | Still undecoded |
| --- | ---: | ---: |
| S3.1 Arithmetic | 480 / 480 | 0 |
| S3.2 Control flow | 8 / 24 | 16 |
| S3.3 Masks and comparisons | 419 / 419 | 0 |
| S3.4 Wave and lane operations | 11 / 11 | 0 |
| S3.5 Memory and stage interfaces | 487 / 509 | 22 |
| State operations awaiting assignment | 0 / 22 | 22 |
| **Total** | **1,405 / 1,465** | **60** |

S3.6 numerical correctness applies across these families and is not an additional
instruction bucket. All six S3 stages remain open for broader semantics,
composition and independent acceptance. The fork registry separately records
122 forms with accepted native fixture evidence, 1,278 with acceptance pending,
five with translation evidence unrecorded, and 60 without decoder support.

Arithmetic work includes scalar/vector integer operations, packed and retained-half
operations, conversions, wide pairs, fused operations and bounded transcendental
contracts. Comparison/mask work adds wide and half predicates, CLASS, CMPX,
SAVEEXEC, carry/borrow and explicit mask handling. Wave work adds lane reads,
writes, gathers/scatters and complete Wave64 execution without assuming Metal's
hardware SIMD width equals the guest wave width.

Memory work covers bounded GLOBAL/FLAT/SCRATCH, buffers, typed/scalar/local
memory, atomics, image transfers/sampling/gathers, parameter interpolation,
shared LDS, workgroup barriers, GWS scheduling, ordered counters, BVH box queries,
fragment LOD and realtime-clock continuations. Many use dedicated synthetic
resource or launch contracts; the count does not establish general integration
into guest graphics or unrestricted descriptor/addressing support.

The [22 unresolved memory forms](https://github.com/dev-erik/Xenora/blob/227edde969c06a2646ea9f98a2721c8cbd47e050/docs/shaders/memory-final-forms.md) are:
16 horizontal transfers, three horizontal gathers, `IMAGE_MSAA_LOAD`,
`DS_CONDXCHG32_RTN_B64` and `S_MEMTIME`. Existing public sources do not yet settle
their required mappings or clock contracts. The new offline package helps
investigate five horizontal forms without filling those gaps with assumptions.

## Validation and reproducibility

A fresh run of the frozen fork on 1 December 2026 completed
`cargo test --locked --workspace` for native ARM64: **2,370 passed, 0 failed,
291 ignored across 388 suites**. It did not rerun ignored GPU tests. That is fork
validation; the extraction's Python tests run separately on the current-main branch.

The latest [LOD/clock checkpoint](https://github.com/dev-erik/Xenora/blob/227edde969c06a2646ea9f98a2721c8cbd47e050/docs/testing/local-graphics-checkpoint.md#stage-35-fragment-lod-and-realtime-continuations)
records native Metal results at implementation commit `806e16a`: 27 LOD draws
checking 6,912 pixels / 27,648 raw words; 15 clock guest programs with 63 GPU
timestamps across 78 dispatches; 268 LLVM encoding comparisons; and five detected
source mutations. These are historical local Apple M4 Max results with validation
enabled. Raw Apple ticks do not establish AMD clock frequency, and neither
native host readback nor source-derived expectations establish Xbox equivalence.

To reproduce the larger fork checkpoint, check out its pinned commit, install
its documented native toolchain, and run these commands serially:

```sh
CARGO_BUILD_TARGET=aarch64-apple-darwin CARGO_BUILD_JOBS=2 cargo test --locked --workspace
CARGO_BUILD_JOBS=2 ./scripts/validate-graphics.sh full
CARGO_BUILD_JOBS=2 ./scripts/validate-memory.sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/probes -p 'test_horizontal_images.py' -v
```

The graphics and memory scripts include GPU work; run only one GPU workload
at a time. Preserve skips separately. Detailed contracts, numerical boundaries,
mutation records and per-batch commands are in the pinned checkpoint documents.
Raw local logs are ignored artifacts and are not uploaded by this contribution.
The [visual shader map](https://github.com/dev-erik/Xenora/blob/227edde969c06a2646ea9f98a2721c8cbd47e050/docs/assets/shader-conversion-map.svg) and
[Xbox feature map](https://github.com/dev-erik/Xenora/blob/227edde969c06a2646ea9f98a2721c8cbd47e050/docs/xbox-compatibility.md) distinguish inventory coverage
from full-system compatibility.

## Proposed follow-up integration order

1. Compare rendering/guest-validation foundations with current main and reuse
   already-merged equivalents. Port only remaining behavior and its tests.
2. Integrate ownership, transfers and format/role contracts, then views,
   descriptors, explicit guest synchronization and bounded resource graphs.
3. Extract shader families in small groups with decoder, lowering, independent
   reference, original fixtures and native validation kept together. Include
   wait/mask/resource prerequisites in each reviewed contract.
4. Review dedicated shared-state, BVH, LOD and clock paths separately; decide
   which interfaces should join the main runtime and which stay experimental.
5. Reconcile numerical/operand restrictions and acceptance records before changing
   upstream coverage. Resolve the 60 encoding gaps and wider semantic debt as
   distinct tasks.

Each integration PR needs its own current-main tests and ownership coordination.
The fork's acceptance records cannot certify a cherry-pick or substitute for
review of current upstream APIs. This document proposes an order and does not
claim unowned upstream issues or assign work to other contributors.
