# Core Instrumentation Requirements Observed During Operation SENTINEL

Per Operation SENTINEL ownership boundaries, core execution, CPU/JIT, GPU/Metal, and runtime subsystems (`crates/loader`, `crates/cli`, `crates/xtre`) were **not modified**. Instead, the following diagnostic gaps observed while testing live `xenora` executions are documented for review by runtime/CLI area owners:

## 1. Unconditional Terminal `rip` on `trace stage=exit`

- **Observed behavior (`crates/cli/src/runner.rs`, `crates/loader/src/dbt.rs`):**
  - `trace stage=mapped` prints `entry_va`, and `XENORA_FAULT_TRACE=1` (`[guest-fault]`) or `XENORA_EXCEPTION_TRACE=1` (`[seh-frame]`, `[seh-default]`) print guest RIP when a fault or unwind occurs.
  - However, when `xenora run --trace` terminates via normal `Halt`, `StepLimitExceeded`, `ProcessExit`, or a host-service `MemoryFault` (such as `ucrtbase.dll!memchr` returning `Err(MemoryFault(...))` on `fixtures/pe/msvc-memory-fault.exe`), `trace stage=exit entry_steps=<n> exit=<ExitReason>` does **not** emit `rip={:#x}`.
- **Requested enhancement:**
  - Include `rip={:#x}` on `trace stage=exit` lines (and expose `terminal_rip` in `xenora-session-compat` `outcome` / `xenora-startup`) so non-fault divergences, step-budget exhaustions, and service-originated faults pinpoint exact diverging guest code addresses even without `XENORA_FAULT_TRACE=1`.

## 2. Package Unresolved Import Symbol Attribution

- **Observed behavior (`crates/loader/src/package.rs`, `crates/cli/src/runner.rs`):**
  - Single-PE failures emit exact symbol attribution: `run failed: unresolved import dependency: xgameruntime.dll!XGameRuntimeInitialize`.
  - Multi-module `--package` failures emit only an aggregate count (`run failed: 2 required imports are unresolved (missing-export=2)`) on `app.exe --package engine.dll`, requiring an extra offline `xenora probe` run to identify which DLL/symbol failed to bind.
- **Requested enhancement:**
  - Include a bounded list of unresolved `module!symbol` pairs (up to N entries) inside the package bind failure detail / `xenora-session-compat` outcome so crash clustering classifies package regressions in one pass.

## 3. Source Revision Provenance in `xenora-startup` / `xenora-session-compat`

- **Observed behavior (`crates/cli/src/runner_diagnostics.rs`, `crates/loader/src/session_report.rs`):**
  - Unlike `xenora-acceptance v8` JSONL records, `xenora run --startup-report` outputs omit the Xenora build commit hash (`git rev-parse HEAD` / package version), requiring external wrapper metadata (`compare_cli.py snapshot --commit`) for historical comparisons.
- **Requested enhancement:**
  - Optionally embed compile-time `build_revision` / `pkg_version` in `xenora-startup` and `xenora-session-compat` JSON headers.
