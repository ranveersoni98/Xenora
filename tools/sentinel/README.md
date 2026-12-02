# Operation SENTINEL — Execution Diagnostics & Regression Intelligence (`tools/sentinel/`)

Isolated stdlib-only diagnostic, regression comparison, commit bisection, failure clustering, HTML compatibility reporting, and clean-room validation infrastructure for Xenora.

## Components

| Component | Module | Purpose |
| --- | --- | --- |
| Unified Dispatcher | `tools/sentinel/sentinel.py` | Front door (`compare`, `bisect`, `crash`, `dashboard`, `validate`, `selftest`). |
| Phase 1 — Execution Comparison | `compare_cli.py`, `xenora_sentinel/` | Compares two logs, snapshots, or live binaries across startup stages, imports, ordered service calls, faults/RIPs, instruction counts, and termination; flags earliest divergence. |
| Phase 2 — Regression Bisector | `bisector.py` | Automated Git commit bisection using isolated temporary worktrees, tree-OID build caching, configurable execution criteria, and guaranteed cleanup. |
| Phase 3 — Crash Intelligence | `crash_intel.py` | Clusters Xenora crash/startup/probe/acceptance failures by normalized signature and highlights newly introduced regressions across builds. |
| Phase 4 — Compatibility Dashboard | `dashboard.py` | Generates a standalone single-file HTML dashboard (zero external URLs/CDNs) tracking instruction counts, stage progress, missing imports/ops, bisect findings, and regression/recovery history. |
| Phase 5 — Validation Corpus | `validation.py` | Authors independent PE32+ validation binaries (`halt-loop`, `divide-error`, `illegal-ud2`, `null-read`, `unresolved-import`), malformed diagnostic fixtures, and live runner checks. |

## Quick Usage

```sh
# Run available Sentinel tests
python3 tools/sentinel/sentinel.py selftest

# Compare two live Xenora binaries with Wave 91 service/fault trace flags enabled
python3 tools/sentinel/compare_cli.py run-compare \
  --pe fixtures/pe/msvc-memory.exe \
  --baseline-bin /path/to/good/xenora \
  --candidate-bin /path/to/bad/xenora \
  --md-out compare.md --json-out compare.json

# Bisect a regression across commits without touching the primary working tree
python3 tools/sentinel/bisector.py bisect \
  --repo . --good <good-sha> --bad <bad-sha> \
  --pe fixtures/pe/msvc-memory.exe \
  --expect-guest-status 0 --require-stage entry_returned \
  --json-out bisect.json --md-out bisect.md

# Cluster failures & detect newly introduced regressions across builds
python3 tools/sentinel/crash_intel.py diff \
  --baseline ./logs/good --candidate ./logs/bad \
  --md-out crash_diff.md --fail-on-new

# Build a self-contained offline HTML compatibility dashboard
python3 tools/sentinel/dashboard.py build \
  --series rev1=./logs/rev1 --series rev2=./logs/rev2 --series bisect=bisect.json \
  --html-out compatibility_dashboard.html --json-out dashboard_summary.json

# Run authored clean-room PE32+ fixtures & authorized PEs against a compiled Xenora binary
python3 tools/sentinel/validation.py validate-live \
  --xenora-bin target/release/xenora \
  --work-dir /tmp/sentinel-val \
  --authorized-pe fixtures/pe/msvc-memory.exe \
  --authorized-pe fixtures/pe/msvc-memory-fault.exe \
  --authorized-pe fixtures/pe/xtre-startup.exe
```

## Limitations & Ownership Boundaries

- **Strict isolation:** No files outside `tools/sentinel/` were added or edited. Core runtime subsystems (`crates/loader`, `crates/cli`, `crates/xtre`, Metal, XMem, and service tables) remain untouched.
- **Telemetry coverage:** Runtime service-call sequences and faulting RIPs depend on Xenora's opt-in trace environment flags (`XENORA_SERVICE_TRACE=1`, `XENORA_FAULT_TRACE=1`, `XENORA_EXCEPTION_TRACE=1`). See [`INSTRUMENTATION_REQUIREMENTS.md`](INSTRUMENTATION_REQUIREMENTS.md) for documented core enhancements requested without touching owner code.
- **Malformed/incomplete inputs:** Empty, truncated, non-UTF-8, and corrupt JSON inputs never raise unhandled parser exceptions; they produce explicit `malformed` / warning records rather than synthetic passes.
