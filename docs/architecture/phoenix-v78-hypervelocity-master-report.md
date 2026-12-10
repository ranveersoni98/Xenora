# Phoenix V78 Hypervelocity: research and baseline decision record

## Executive summary

The synchronized baseline is `8d2d24147ca627fe46639c65f61e6019239b0bc6` on `fix/wave101-109-recovery` (2026-12-10). Xenora runs on native ARM64 and uses a Metal backend. Original fixtures demonstrate bounded guest and GPU paths, but commercial game execution is unsupported and no Xbox hardware comparison exists. This campaign prioritizes three reproduced baseline correctness failures before performance changes: compressed texture detile, independent shader semantics, and an ambiguous graphics virtual-memory descriptor contract. No proprietary executable or asset was run or inspected.

The [GitHub audit](../research/phoenix-v78-github-audit.md) and [issue ledger](../research/phoenix-v78-github-issues.csv) cover all eleven requested URLs; large issue trackers were sampled, so their older issues and linked pull request discussions remain unreviewed. [Apple research](../research/phoenix-v78-apple-performance.md) records direct runtime capabilities and official optimization guidance. It found 16 GiB installed RAM, not the prompt's 24 GB. Research findings are hypotheses for Xenora until original fixtures and native readback confirm them.

## Architecture and evidence boundary

The loader owns guest x86-64 execution, dynamic binary translation (DBT), services, graphics descriptors and memory. The decoder and shader crates translate RDNA-like input to an intermediate representation and Metal Shading Language. The Metal crate owns native compute, resources, command submission and presentation. Independent semantic review and original PE fixtures form separate validation boundaries. Current limitations are detailed in [engineering progress](../progress.md) and [interfaces](../interfaces.md).

Evidence classes here: **H** direct host or SDK query, **T** test executed on this baseline, **D** public documentation, **E** third-party issue or README, **P** proposal. E cannot certify a Xenora defect or speedup. Neither T nor D is Xbox hardware verification.

## Repository and issue dispositions

| ID | Disposition and coverage |
| --- | --- |
| R01 larpcity/larp | Accessible; partial open/closed issue sample; F3/F4 are test ideas only. |
| R02 gamingwithhomie/larp | Redirect to R01; deduplicated. |
| R03 utkarshxdev/xcl-mac | Accessible; small tracker exhausted; incompatible Rosetta/Wine/CrossOver host path rejected. |
| R04 paveledits/ScarlettMac | Accessible; small tracker exhausted; F1/F2 are measurement ideas, figures do not transfer. |
| R05 VGLALALA/ReVictory-RDNA3 | Accessible; tracker exhausted; F2/F6 are regression and cache hypotheses. |
| R06 lobomfz/VIctory-xmem | Accessible; partial open/closed sample; F5/F6 inform sustained validation. |
| R07 ReTerryDavis/ReVIctory | Accessible; issue tracking disabled, so no issue-derived conclusion. |
| R08 Lesloo/longroad | Accessible; small tracker exhausted; F4 is an ownership-audit prompt. |
| R09 Androtim/MiniVI | Redirects to MiniXS; partial open/closed sample; diagnostic grouping informs F2. |
| R10 ByBogdy/victory-bogdy | Accessible; tracker exhausted; memory-pressure cause unproven. |
| R11 iceboerg00/larp-amd | Accessible R01 fork; partial open sample, closed sample exhausted; F5 deduplicated. |

Exact URLs, pinned revisions, license metadata, default branches, release availability, examples and coverage limits are in the research report and CSV. Repository-level license metadata is insufficient for adapting a file. This campaign copies no external emulator code.

## Host capability matrix and Apple recommendations

Direct host queries: ARM64 Apple M5 MacBook Air, macOS 27.3, Xcode 27.2, 16 GiB RAM, 16 KiB VM pages, unified-memory Metal device, recommended Metal working set 12,713,115,648 bytes. Runtime `supportsFamily` reports Apple families 1–10, not 11; SDK enum review identifies argument-buffer tier 2 and read/write texture tier 2. Ray tracing is detected but unexercised. Per-format limits, sparse resources, counter sets and actual Metal 4 feature use remain unknown. The [Apple report](../research/phoenix-v78-apple-performance.md) has source links and exact query methods.

Use the installed Time Profiler, Metal System Trace, Allocations and System Trace on original fixtures. Measure before changing JIT dispatch, pipeline archives, command batching, render-pass stores, binding strategy or worker QoS. Keep CPU/GPU hazards, guest wave semantics and typed view data correct. Query runtime capability per host, including M1–M4, rather than assuming this M5's result. Optional Metal features require a supported fallback and independent output checks.

## Baseline measurements and regression audit

Raw records are under ignored `artifacts/v78/` on this machine. The release benchmark harness (`CARGO_BUILD_JOBS=2`, seven measured repetitions, two warmups, Metal validation off) passed its five original compute correctness gates and wrote `baseline-battery-run-1796910009/`. It ran on battery, contrary to the project's AC-power timing protocol. Its numbers are exploratory; no before/after speedup is inferred. It covers compile and dispatch micro-workloads, not CPU translation, guest-service overhead, graphics frame pacing, streaming or sustained memory. Those metrics are **not measured**.

The V77 Cabinet witness tests reproduced: six passed and one independent libarchive case was ignored. The known `wave98_unknown_native_vm_descriptor_is_unchanged` test failed (success versus expected `E_NOTIMPL`); the current native predicate admits its exact descriptor. The independent semantic review failed two tests (83 passed, 13 ignored). The native GPU suite failed two compressed texture detile tests (165 passed, four ignored); a focused validation-enabled rerun reproduced exact byte differences in `artifacts/v78/texture-detile-baseline.log`. `cargo fmt --all -- --check` also failed on widespread baseline formatting. These results are baseline observations, not post-change gates.

The V77 handoff's final loader suite was not rerun and its earlier workspace run was interrupted. Its typed-buffer descriptor admission does not prove draw-time reads/writes. Depth-view format and sampler expansions need operation-level valid/invalid matrices. The historical shader rejection census is limited to that campaign and cannot be generalized. No maintainer executable or environment was accessed.

## Prioritized work and ownership

The [machine-readable work ledger](phoenix-v78-work-items.csv) gives source IDs, current behavior, proposed design, owner, dependency, validation, metric and disposition. The four implementation scopes use nonoverlapping production ownership:

1. **I1 CPU and DBT:** `crates/loader/src/dbt*.rs`, CPU-memory interfaces only after coordination; V78-04.
2. **I2 shader and ISA:** `crates/decoder/`, `crates/isa/`, `crates/shader/` and independent validation coordination; V78-02 and V78-08.
3. **I3 Metal graphics:** `crates/metal/` and graphics-service boundary only after lead coordination; V78-01, V78-03, V78-05, V78-07.
4. **I4 memory, streaming and tooling:** `crates/streaming/`, `crates/compress/`, original benchmark tooling; V78-06 and V78-09. Shared loader memory and graphics files need lead ownership assignment before edits.

Correctness blockers P0 precede measured P1 optimizations. V78-03 is blocked on a public distinguishing descriptor contract; a fabricated allowlist or weakened test is unacceptable. No work item is marked implemented merely because a document proposes it.

I1 completed a focused DBT audit without a code change. The existing JIT writer already queries page size, protects writable code transitions and flushes data and instruction caches; cached guest bytes are checked before reuse. Three focused original tests passed in I1's isolated checkout, but no benchmark or broad alias-lifetime audit was done. The ledger therefore records V78-04 as audited and deferred, not verified complete.

After the research barrier, I2 corrected two decoder admission defects. The focused independent compare/branch test now passes, but the full semantic mutation review still fails on an integer-add opcode/reference disagreement; no oracle was weakened. I3 corrected native standard-tile block-compressed address bits; the two formerly failing byte-readback tests and the broader native compute target pass on Apple M5, while the full GPU script still fails later on the inherited indexed-draw error test. I4 removed the separate LZ4 compressed-block decode buffer and copy; all streaming package tests and strict package Clippy pass locally, with no measured throughput or peak-memory claim. The [handoff](../phoenix-v78-hypervelocity-handoff.md) records exact commits and remaining gates. P1 performance candidates are deferred until protocol-compliant measurements exist.

## Rejected ideas, dependencies and risks

Rosetta, x86-64 host binaries, Wine/CrossOver, Vulkan runtime and OpenGL fallbacks violate the native ARM64 policy. Third-party FPS or cache claims cannot become Xenora benchmarks. Unbounded pipeline retention, skipping barriers, discarding guest-visible attachments, equating guest Wave64 with a Metal SIMD group and admission-only typed descriptors are rejected as completion strategies. Full issue-history coverage is deferred; large trackers are sampled and R07's tracker is disabled.

The main dependencies are independent expected values before shader or texture changes, legal per-file review before any external adaptation, an AC-power and idle-host baseline before speed claims, and a documented native graphics descriptor layout before changing V78-03. Native M5 success cannot establish M1–M4 support. The implementation phase must report exact tests, numerical comparisons, negative results and limitations; unrun gates remain unrun.
