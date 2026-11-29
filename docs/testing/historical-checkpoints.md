# Historical engineering checkpoints

This page consolidates evidence from superseded Phase 01, Phase II
infrastructure and Phase 02 research notes that were removed in issue #1541.
It preserves the original candidate identifiers, host facts, exact results and
unresolved limitations. It does not reopen, promote or re-certify any gate.
Detailed command logs remain in the ignored artifact directories named below.

All results are local Apple Silicon results unless a row says otherwise.
A `PASS` entry was true only for the named candidate and command set. No Xbox
hardware, commercial title, Microsoft binary comparison, independent
acceptance or game execution is claimed.

## Phase 01 engineering checkpoint

The checkpoint was recorded on 2026-11-22 against the integrated working tree
based on `9ab5bf9`. It was explicitly **NOT RELEASE-READY**: the release brief
required evidence against one final candidate commit, and every formal gate
remained either unmet or awaiting candidate confirmation.

| Gate | Candidate-local evidence at `9ab5bf9` | Remaining requirement at the checkpoint |
| --- | --- | --- |
| G1 | `scripts/audit/native.sh` passed; host was ARM64 with translation off; 11 executables or loadable dependencies were ARM64 with no Vulkan or MoltenVK linkage. | Repeat against the candidate and include all candidate artifacts. |
| G2 | Formatting, all-target/all-feature strict Clippy and locked workspace tests passed; 24 default tests, with the LLVM oracle run separately. | Candidate rerun. |
| G3 | `scripts/test-gpu.sh` passed 12 Metal tests with zero failures or skips on Apple M5, with both validation layers enabled. | Candidate rerun. |
| G4 | `scripts/demo.sh` passed all three original fixtures; exact readbacks are preserved below. | Confirm from the final candidate checkout. |
| G5 | R2 passed four independent CPU tests across widened integer answers, both status-register outcomes, malformed branch rejection and exact FP32 boundaries. | Full independent reference assurance and candidate certification. |
| G6 | LLVM 23.1.6 and both Xenora decoders matched 303 instructions across all 15 supported forms, plus three malformed and six out-of-subset probes. | Candidate commit and independent reviewer sign-off. |
| G7 | `cargo mutants --workspace --list --json` enumerated 373 source mutants; source, semantic and oracle campaigns and survivor triage were pending. | Mutation kill evidence. |
| G8 | `scripts/audit/claims.sh` passed for 15 entries (`A=4`, `B=2`, `D=6`, `E=2`, `U=1`). | Prose-wide hardware-claim audit. |
| G9 | Three CPU-only targets each completed 600 seconds: 161,115,729 instruction-stream runs, 98,204,690 fixture runs and 176,482,975 reference runs, totalling 435,803,394 executions, with no crash, timeout, OOM or leak report. | Candidate rerun and R2 sign-off. Logs were in ignored `artifacts/g9/`. |
| G10 | A `reps=7` release benchmark covered all three fixtures from 4 to 4096 words with a zero GPU zero-sample fraction, but ran on battery power and was therefore not release evidence. | Idle AC-power rerun. |
| G11 | Pinned runtime and fuzz inventories and applicable notices were present; the three pinned `objc2` explanations matched the repository copy byte for byte. | Redistribution rights, copyright sufficiency and Apple SDK terms. |
| G12 | Initial history and output inspection found no matching private key or token patterns; a standalone build folder had been ignored. | Full candidate and history audit. |
| G13 | README and machine-readable status described the three synthetic fixtures and native suite. | Final independent consistency review. |
| G14 | The CPU boundary ADR existed and `scripts/audit/dependencies.sh` passed across five graphics crates. | Candidate rerun. |
| G15 | Both reviewers completed two checkpoint passes. | Final candidate review and closure of all findings. |

The three original shader fixtures produced these exact readback words on
Apple M5. Metal readback, the independent CPU result and the hand-derived
answer agreed for every row:

| Fixture | Readback words |
| --- | --- |
| `add` | `[305419896, 305419897, 305419895, 0]` |
| `bitwise-branch` | `[305419896, 305419897, 315315847, 318723824]` |
| `float-exact` | `[1091305472, 1091305472, 1092616192, 1092616192]` |

### Assurance sprint at `aff46b0` and `5c47900`

The clean `aff46b0904a0182a6f0543125e4491ab67270f64` candidate was tested on
a native Apple M5 MacBook Air with macOS 27.3, Rust 1.100.0, Xcode 27.2 and
Homebrew LLVM 23.1.6. Commands, environment and exit statuses were recorded in
ignored `artifacts/assurance-aff46b0/`. G1, G2, G3, G4, G6 and G14 passed;
G7 failed at 359/361 (99.45%) after review, and G5, G8 to G13 and G15 remained
blocked. All 13 raw mutation misses were equivalent and two non-progress
outcomes stayed in the denominator; 12 native semantic mutants were killed and
seven of 44 oracle-only mutants survived at that point.

The affected fuzz campaign later finished with exit 0 after 601 seconds and
244,422,168 executions, with no crash, hang or sanitizer failure. Its
transcript SHA-256 was
`ea81caf9495b57fc617d6470d3cac0488e59d1d727f16bbe8eda470987333a28`. At
`5c47900`, the integrated checks in ignored `artifacts/assurance-5c47900/`
completed with exit 0: 54 workspace tests, the separate LLVM oracle, 12
validated GPU tests, three end-to-end demos, 12 semantic mutant kills, native
and dependency audits, and claims and generated status checks. The refreshed
oracle-only campaign killed 44 of 44 mutants with named Rust test failures.
The integrated campaign at `4b9a4ce` closed G5 and G7 for the Phase 01
candidate; see [mutation testing](mutation.md).

Current implementation status is tracked in [Phase 01 assurance](phase01-assurance.md)
and [baseline acceptance](phase-02-baseline.md), not in this historical record.

## Phase III compatibility intelligence

The checkpoint ledger for issue #277 recorded only two completed milestones on
`feat/infra-phase3-compat`: M1 CPU inventory at `b2a36e9` (`test_cpu_inventory`
5 OK) and M2 runtime intelligence at `da92995` (`test_runtime_inventory` 2 OK).
M3 compat gaps, M4 performance intelligence, M5 regression detection, M6 task
planning, M7 unified diagnostics and M8 verify profiles were pending. The
ledger's standing rule remains relevant: declared capability is not
implemented capability, and focused `tests/qa` checks are preferred between
milestones. The current advisory tooling is described in
[Infrastructure QA tooling](infrastructure/README.md).

## Infrastructure and QA campaign

The Phase II infrastructure campaign recorded 12 focused commits between the
environment diagnostic helpers and the changelog entry for the new CLIs. Its
hard exclusions were CPU/runtime crates, RDNA2 crates, `app/`, fixtures and GPU
tests; shared Cargo configuration, production workflows and `CHANGELOG.md`
required a per-change coordination note. The approved new paths were
`scripts/qa/`, `tests/qa/`, `scripts/release/`, `tests/release/` and
`docs/testing/infrastructure/`, with existing audit and benchmark scripts
consumed rather than duplicated.

Known limitations at that checkpoint were: exact `/verified` head-SHA smoke
and wall-clock lease expiry still needed a second eligible verifier or a long
wait; heavy `qa verify` profiles invoke existing expensive suites, while
`quick` is for local iteration; CPU coverage statuses were heuristic where no
authoritative opcode inventory existed; production agent PR checks remained
advisory; and the QA/release tools were not independently reviewed. The
agent-queue smoke evidence remains under its live issue #180 claim and is not
reproduced here.

## Phase 02 research screen

These were source-inspection studies only. No upstream code, build, fixture,
game input or GPU workload was executed for them. Repository license labels
were provisional, and file-level provenance was not established for any
reused surface. Xenora continued to use public specifications and original
fixtures, with other emulator projects treated only as test-selection leads.

### Collaboration and licensing lead

KyTx at `10f50d3eff0c0df36ee5d7007848a7b0b15072eb` documented Wave64 pairing,
a per-half MSL emitter path and two-word ballot support, but stage and
diagnostic controls prevented a claim of uniform stage or opcode coverage.
The reported FC 27 menu and 30–37 FPS match on M5 Max was a class D developer
report from the same project, with rendering and stability issues; it is not
independent reproduction and does not establish Xbox behavior. The proposed
first contribution was a fixture-only, 64-lane synthetic Wave64 ABI with
independently derived expected values and explicit rejection outside the
supported subset. KyTx declares GPL-2.0; a conditional GPL-2.0-or-later offer
covers only material its author owns and cannot by itself settle derived-file
provenance or GPL-3.0-or-later compatibility. No KyTx code or submodule was
adopted. [Offer and maintainer reply](https://github.com/ranveersoni98/Xenora/issues/1)
and [inspected KyTx license notices](https://github.com/TxCsOffc/KyTx/tree/10f50d3eff0c0df36ee5d7007848a7b0b15072eb/LICENSES)
remain the primary records.

### Ecosystem screen

Eight A3 leads were pinned on 2026-11-23. The screen established availability
and named design leads; it did not validate console applicability or license
rights.

| Project and pinned snapshot | Decision recorded at the screen |
| --- | --- |
| [OpenScarlett `51e6a02`](https://github.com/californiaAlmonds/OpenScarlett/tree/51e6a02c1cde93fe1a0f07f2d98016bac2ba3422) | Separate plane footprint, tile geometry and within-tile addressing were a research lead for an original linear texture test. Console format ordinals and source provenance needed confirmation. |
| [Xbox2Windows `00860ec`](https://github.com/R0Y00/Xbox2Windows/tree/00860ec6c9e02cb2685471d8beb1e9c2f1799ac5) | Replace the host-allocation-base premise with Xenora-managed guest ranges and opaque handles; title-specific inputs remained unresolved. |
| [omonkeyz/xbox-emulator `44597ab`](https://github.com/omonkeyz/xbox-emulator/tree/44597abb16aced385dd28a7f7dff3e277bd86b5c) | Treat local data share as a public AMD ISA experiment; defer all fixture and code reuse pending file-by-file provenance. |
| [TomBox `4f66ea9`](https://github.com/drycheetah84/TomBox/tree/4f66ea98423e02e1cbb1d6d068e55e3a98d408fd) | Rejected as a source of code or fixtures: authorization, origin, license and runtime evidence were unresolved. |
| [ScarlettX `01c642c`](https://github.com/Freminet/ScarlettX/tree/01c642cf62a6d9978f535e2c438c488ebcb4cd39) | Use only the mip and slice bounds shape as a lead; swizzle tables and Xbox applicability were unverified. |
| [scarlett-layer `f4f0d7e`](https://github.com/jadeowaowa/scarlett-layer/tree/f4f0d7e124921b2d2253f23ecc9ea10cc879be36) | The two-path oracle structure was a useful test-design lead; corpus rights, expected-value independence and execution were outside the review. |
| [GDKScarlett `e703bc3`](https://github.com/Ender-0001/GDKScarlett/tree/e703bc3a11ad2780c9167f98c25b9867c7b08797) | Take descriptor handle ownership into a synthetic Metal contract; defer the shim and shader code. |
| [DirectXbox-Recomp `34460a6`](https://github.com/phobos665/DirectXbox-Recomp/tree/34460a643b4e75a5b6172158a25cd84189066529) | Original-Xbox NV2A behavior cannot establish Series RDNA behavior; guest-range invariants were adapted only as software checks on Darwin ARM64. |

The ranked proposals favored small, original fixtures using existing Xenora
entry points. None established a standalone native ARM64 Metal component with
verified file terms and independent acceptance.

### CPU feasibility and the original flat fixture

The historical feasibility study chose an original ARM64 Rust interpreter as
the first guest execution path. FEX was classified as a research reference
because its documented application workflow depends on a Linux guest
environment and native Darwin support was unverified. LLVM ORC/LLJIT was
deferred until an interpreter established the behavior to preserve; its
object layer, signing configuration and native end-to-end path lacked
evidence. No engine, loader, JIT or GPU workload was built or run for the
study itself. The standing rules were explicit rejection of unsupported forms,
checked software guest ranges with separate read/write/execute permissions,
runtime host page-size detection, and no assumption of host TSO for guest
atomics.

The original flat fixture was authored from this specification:

```asm
    mov eax, 0xffffffff
    add eax, 1
    cmp eax, 0
    jne store
    mov eax, 42
store:
    mov [rdi], rax
```

A second variant changed the first immediate to `0xfffffffe`. The expected
terminal results, derived before execution from the public AMD64 ISA, were
RAX `42` with output `2a 00 00 00 00 00 00 00` over six retired instructions,
and RAX `0x00000000ffffffff` with output `ff ff ff ff 00 00 00 00` over five.
The study required checks of RIP, RDI, the other general-purpose registers,
defined arithmetic flags and bytes outside the store, plus negative cases for
an unsupported opcode, truncated operand, branch into an operand, reduced
step budget, out-of-range output and a boundary-crossing store. Later
implementation and acceptance evidence belongs to the production workspace,
not to this document-only comparison.
