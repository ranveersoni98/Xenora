# Testing and acceptance

- [Vertical acceptance](acceptance.md) — Original guest workloads for milestones V1 to V8, how to run them and what is still blocked.
- [AMD RDNA2 desktop GPU (gfx1030) form acceptance](shader-form-acceptance.md) — Rule and evidence required to promote a form from local results to `fixture verified`.
- [Test inventory comparison](test-inventory.md) — Detect missing or newly ignored Cargo tests across commits.
- [Persistent resource and translated rendering acceptance](x9-acceptance.md) — Native ARM64 results and unsupported cases.
- [X1 prototype retirement](x1-retirement.md) — Coverage map and preserved fixtures from the retired standalone experiment workspace.
- [Baseline acceptance](phase-02-baseline.md) and [Phase 01 assurance](phase01-assurance.md) — Candidate-specific evidence.
- [Historical checkpoints](historical-checkpoints.md) — Superseded Phase 01, Phase III, infrastructure and Phase 02 research evidence, with its original limitations.
- [Independent reviews](review-log.md) — Review findings and acceptance records.
- [Mutation testing](mutation.md) and [benchmark protocol](benchmarks.md) — Sensitivity and timing requirements.
- [Infrastructure QA tooling](infrastructure/README.md) — Advisory orchestration, PR validation, benchmark analysis and release checks.

## Optional AMD64 arithmetic cross-check

On Apple Silicon, run the Tiny Code Generator (TCG) in a native
`qemu-system-x86_64` with Clang, `llvm-objcopy`, Python 3.9 or newer and the
ARM64 Rust toolchain on the host. If LLVM is outside `PATH`, set `LLVM_CLANG`
and `LLVM_OBJCOPY` to the executables. Set `QEMU_SYSTEM_X86_64` to select a
different QEMU executable and `XENORA_QEMU_DATA_DIR` when it needs an explicit
firmware data directory.

```sh
sh scripts/check-cpu-qemu-tcg.sh
```

The script starts QEMU with TCG, the `qemu64` CPU, the `pc-q35-8.2` machine
and networking disabled. It boots an original Multiboot image with five
32- and 64-bit register `ADC` cases. Xenora's interpreter and dynamic binary
translator (DBT) run the bytes extracted from that same linked image. Each
engine is compared independently with public manual expectations for the full
destination and source registers, the six defined arithmetic flags, the
stored result and its surrounding guard words. The report counts mismatches
against the manual and disagreements against QEMU independently. [AMD64
Application Programming, §3.1](https://docs.amd.com/v/u/en-US/24592_3.24) ·
[AMD64 General-Purpose Instructions,
ADC](https://docs.amd.com/v/u/en-US/24594_3.37) · [QEMU system
invocation](https://www.qemu.org/docs/master/system/invocation.html)

Each run records the revision, host, emulator version, command, linked
libraries, artifact hashes and comparisons in an ignored
`artifacts/qemu-tcg/run.*` directory. The local pilot on Apple M1 Max with
macOS 27.2.1 and QEMU 11.1.3 passed all five cases in all three engines. QEMU
supplies supplemental software evidence. The pilot leaves other instruction
forms and hardware behavior unverified. It runs only when requested.
