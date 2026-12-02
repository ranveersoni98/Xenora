# Operation OVERDRIVE — Xenora Performance & Optimization Report

- **Assignee:** Swastickc
- **Base Revision:** `origin/main` at `63e5e26d` (`63e5e26da47cc1c798855ae95273163a6f97da8e`)
- **Host / Toolchain:** Apple M4 (`arm64`, 10 logical CPUs: 4P + 6E), macOS `27.2.1` (`26B131`), `rustc 1.100.0 (0ef1bc386 2026-11-09) (Homebrew)`, Python `3.15.2`
- **Ownership Compliance:** Zero edits to `crates/loader/`, `crates/cli/`, `crates/xtre/`, Wave 91–99 recovery paths, Catminou's files, `scripts/qa/`, `scripts/audit/`, `Cargo.toml`, or `Cargo.lock`.

---

## 1. Current Performance Baseline

All baseline suites were collected on native `aarch64-apple-darwin` in `release` (`lto = "fat"`, `codegen-units = 1`, `MTL_DEBUG_LAYER=0 MTL_SHADER_VALIDATION=0`).

### 1.1 Guest Execution Throughput & DBT (`overdrive.py`, AC Power)

- **End-to-end `xenora run` (`100,000,004`-instruction clean-room ALU+stack loop):**
  - Wall throughput: **473.917 MIPS** (`211.008 ms` median, `94.873%` CPU utilization, `12,800 KiB` peak RSS)
  - CPU-time throughput: **497.030 MIPS**
- **`dbt_bench` (10k–15k instruction micro-kernels, AC Power):**
  - `branch-loop` (`10,002` insns): Interpreter **60.633 MIPS** (`164.959 us`) | Cold DBT linked **836.427 MIPS** (`11.958 us`) | Warm DBT linked **1,256.691 MIPS** (`7.959 us`) | Warm DBT unlinked **96.096 MIPS** (`104.083 us`, **13.1x** slower than linked)
  - `add-chain` (`10,002` insns, `626` blocks): Interpreter **53.859 MIPS** (`185.708 us`) | Cold DBT linked **18.954 MIPS** (`527.708 us`: `decode = 159.784 us`, `codegen = 146.713 us`, `jit_publish = 162.841 us`) | Warm DBT linked **109.611 MIPS** (`91.250 us`)
  - `call-return-loop` (`15,003` insns): Interpreter **55.481 MIPS** (`270.417 us`) | Warm DBT linked **172.532 MIPS** (`86.958 us`) vs Warm DBT unlinked **62.071 MIPS** (`241.708 us`)
  - `checked-memory` (`8,003` insns): Interpreter **49.338 MIPS** (`162.208 us`) | Cold DBT linked **13.594 MIPS** (`588.708 us`: `jit_publish = 195.104 us`) | Warm DBT linked **89.627 MIPS** (`89.292 us`)

### 1.2 Service Call Dispatch (`service_dispatch`, Battery Power)

- Empty loop baseline: **1.6 ns/iter**
- Synthetic host trampoline: **103.4 ns/iter** (`GetCurrentThreadId`: **120.1 ns**, `GetLastError`: **120.3 ns**, `TlsGetValue`: **155.9 ns**, `QueryPerformanceCounter`: **160.1 ns**, `WaitForSingleObject`: **194.2 ns**)
- `EnterCriticalSection + LeaveCriticalSection` (uncontended): **285.5 ns/iter**
- `HeapAlloc + HeapFree` (64 B): **422.2 ns/iter**
- `qsort` (16 ints, guest comparator): **3,644.7 ns/iter**

### 1.3 CLI Startup & File-Size Scaling

- **Cold vs Warm (`xenora info`, AC Power):** Cold **4.911 ms** vs Warm **4.024 ms** (`7,392.0 KiB` peak RSS, `72.813%` CPU). By comparison, headless `xenora-bench` starts in **3.919 ms** at **6,096.0 KiB** RSS (`1,324.0 KiB` binary vs `7,750.4 KiB` for `xenora`).
- **Command baselines (`AC Power`, `xtre-startup.exe`):**
  - `xenora inspect` (text): **3.812 ms**, **7,664.0 KiB** RSS
  - `xenora inspect --format compat-json`: **6.313 ms**, **11,328.0 KiB** RSS
  - `xenora probe --pe`: **7.941 ms**, **11,616.0 KiB** RSS
  - `xenora run trusted-runner.exe`: **49.953 ms**, **19,728.0 KiB** RSS
- **PE File-Size Scaling (`4 KiB -> 32 MiB`, Battery Power):**
  - `xenora inspect` (text): **5.053 ms -> 5.490 ms**, RSS constant **7,664.0 KiB** (header-only `O(1)`)
  - `xenora inspect --format compat-json`: **7.869 ms / 11,424.0 KiB -> 70.343 ms / 44,752.0 KiB**
  - `xenora probe --pe`: **10.352 ms / 11,760.0 KiB -> 72.512 ms / 45,056.0 KiB**

### 1.4 Metal, Startup, & Acceptance V8 (`63e5e26d`)

- `gfx1030_identify` (57,344 instructions / 376,832 B): first pass **27.759 ms** (`484.07 ns/insn`), repeated median **10.855 ms** (`189.30 ns/insn`, `33.11 MiB/s`).
- `xenora-bench startup` (Battery Power, 20 fresh / 50 repeated): fresh process wall **36.479 ms** (`device = 29.800 ms` [81.7%], `spawn_to_main = 2.885 ms`, `submit = 1.464 ms`, `library = 0.384 ms`, `pipeline = 0.378 ms`); repeated median (`library = 0.000 ms`, `pipeline = 0.000 ms`, `submit = 0.198 ms`).
- `mixed_workload` (Battery Power, 101 samples): total **181.33 us** (64w, `wait = 175.33 us`), **205.75 us** (1024w), **232.67 us** (4096w).
- `xenora-acceptance v8` (AC Power, before optimization): **6.96 s** real (**4.66 s** user, **0.60 s** sys), `78 metrics, 0 failed`, `26,558,464 B` max RSS, `43,559` page reclaims.
- **Cross-Revision Check (`ca8879ac`, `a2ec98e8`, `2b196f82`, `3dbe95d2`, `63e5e26d`):** `branch-loop` Cold DBT improved **515.12 -> 572.89 MIPS** and Warm **808.24 -> 816.49 MIPS** after a transient dip at `a2ec98e8`/`2b196f82` (`731.84` / `729.65 MIPS`); `call-return-loop` Warm improved **168.81 -> 174.03 MIPS**.

---

## 2. Top Identified Bottlenecks

1. **Guest scalar memory writes (`GuestMemory::write_bytes` / `resolve` heap `Vec`):** `/usr/bin/sample` on `loop_1200m.exe` attributed **318** samples to `GuestMemory::write_bytes`, **125** to `dbt::write_u64_helper`, and **76** to `_platform_memmove`/`DYLD-STUB$$memcpy`.
2. **DBT block-selection hashing & global epoch invalidation:** `/usr/bin/sample` on `service_dispatch` showed **83** samples in `DbtEngine::select_block` and **40** in `RandomState`/`Sip13Rounds`; every Win32 service call copies/compares `Nonvolatile::of(cpu)` (232 B) and calls `advance_epoch()`.
3. **Fixed scheduler quantum (`DEFAULT_QUANTUM = 64`):** `xenora run` enters `Scheduler` mutex/audio checks every 64 instructions, keeping long single-thread guest execution at **474–497 MIPS** vs **816–1,257 MIPS** in linked `dbt_bench`.
4. **Redundant V8 acceptance harness executions (fixed in Branch 3):** `cpu_group`, `service_group`, and `bench_metal.rs` re-executed cold DBT `MAP_JIT` runs, 100k-call service loops, and Metal GPU draws/dispatches multiple times to extract separate fields of the same run.
5. **Unconditional Apple GUI & Audio linkage (`crates/cli`, `crates/loader`, `crates/xtre`):** `xenora` links 7 heavy frameworks (`AppKit`, `QuartzCore`, `Metal`, `AudioToolbox`, `Foundation`, `CoreFoundation`, `libiconv`), inflating binary size (`7.75 MiB`) and headless startup RSS (`+1,296 KiB` over `xenora-bench`).
6. **Cold DBT publish + persistent-cache miss cost:** `jit_publish` takes ~31–34% of cold translation time (`163–195 us`); V8 `cache/calls/first-engine` (**202.1 us**) is **2.01x** slower than `cpu/calls/dbt-cold` (**100.5 us**) with `writes=0, hits=0` (`#1779`).
7. **Linear scaling in `compat-json` / `probe` & transactional mapping (`ParsedPe::map_transactional`):** Full-file buffering + `ImportRegistry` setup drives `probe` RSS from **11.5 MiB -> 44.0 MiB** at 32 MiB input size; `map_transactional` deep-clones `GuestMemory` on every DLL load.

---

## 3. Implemented Independent Optimizations

| Branch | Scope | Optimization Summary |
| --- | --- | --- |
| `perf/overdrive-toolkit` | `tools/performance/` | Built isolated performance suite (`overdrive.py` + `xenora_perf/{metrics,regress,dep_audit,report}.py`) measuring guest MIPS, cold/warm latency, `os.wait4` RSS & CPU%, regression thresholds, Cargo/Mach-O dependency impact, JSON & Markdown summaries, and `CORE_OPTIMIZATIONS.md`. |
| `perf/overdrive-trace-streaming` | `tools/performance/{trace_stream,fixture_gen}.py` | Replaced full-file trace/CSV/JSONL materialization and per-chunk virtual Python I/O callbacks with 64 KiB single-pass binary/UTF-8 chunked streaming + SHA-256 hashing; replaced multi-copy PE header packing and uncached CSV string assembly with static PE base header templating and cyclic suffix lookup tables. |
| `perf/overdrive-v8-harness` | `tests/acceptance/src/{bench,bench_metal}.rs` | Added `collect_pair` / `record_sample` to pair `cold-translation-time` + `cold-dispatch-time` (removing 1,980 duplicate `DbtEngine` `MAP_JIT` runs), pair `service`/`local`/`empty` loops (`231 -> 99` PE runs), and pair `render`/`dispatch` host & GPU timestamps (`840 -> 420` GPU submissions), preserving all 78 metrics, sample counts, and correctness checks. |

---

## 4. Measured Performance Improvements (Before -> After)

| Target & Workload | Before | After | Speedup / Change | Notes |
| --- | ---: | ---: | ---: | --- |
| `xenora-acceptance v8` total wall (AC Power) | 6.96 s | **4.78 s** | **1.46x** (-31.3%) | All 78 metrics verified `status=measured` |
| `xenora-acceptance v8` CPU time (`user + sys`) | 5.26 s | **3.40 s** | **1.55x** (-35.4%) | Parent `page reclaims`: `43,559 -> 40,408` |
| `v8` `service` group (100k calls x3 + paired) | 2.879 s | **1.376 s** | **2.09x** (-52.2%) | `service-call` MAD `1.357 -> 1.034 ns`; `local` MAD `1.379 -> 0.816 ns` |
| `v8` `cpu` group (54 metrics, 9 workloads) | 0.762 s | **0.624 s** | **1.22x** (-18.1%) | Eliminated 1,980 cold `MAP_JIT` runs |
| `v8` `metal` group (64x64 draw + 4096w compute) | 0.339 s | **0.229 s** | **1.48x** (-32.4%) | Eliminated 420 GPU draws/dispatches; `render` host MAD `19.979 -> 9.146 us` |
| `trace_stream.py` `cpu_coverage.csv` (250k rows, 16.15 MB) | 340.76 ms | **129.44 ms** | **2.63x** | Subprocess wall `403.8 ms -> 161.1 ms` (**2.51x**), SHA-256 identical |
| `trace_stream.py` execution trace (250k lines, 14.54 MB) | 78.81 ms | **75.27 ms** | **1.05x** | Single-pass binary chunk scanner, SHA-256 identical |
| `fixture_gen.py` PE32+ build (1,000 x 17,408 B) | 2.46 ms | **1.49 ms** | **1.65x** | Byte-for-byte identical; kernels verified on `xenora run` |
| `fixture_gen.py` `cpu_coverage.csv` gen (200k rows, 12.92 MB) | 71.74 ms | **52.02 ms** | **1.38x** | SHA-256 identical to naive materialization |

---

## 5. Memory Consumption Improvements

| Workload | Baseline Peak Memory | Streaming / Optimized Peak | Reduction | Measurement Method |
| --- | ---: | ---: | ---: | --- |
| `cpu_coverage.csv` analysis (250k rows, 16.15 MB) | 253,123,101 B | **287,631 B** | **880.03x** | `tracemalloc` peak Python heap |
| `cpu_coverage.csv` subprocess (250k rows, 16.15 MB) | 288,505,856 B (275.14 MiB) | **22,577,152 B** (21.53 MiB) | **12.78x** | `os.wait4` kernel `ru_maxrss` |
| Execution trace analysis (250k lines, 14.54 MB) | 55,681,500 B | **357,864 B** | **155.59x** | `tracemalloc` peak Python heap |
| Execution trace subprocess (250k lines, 14.54 MB) | 80,478,208 B (76.75 MiB) | **22,544,384 B** (21.50 MiB) | **3.57x** | `os.wait4` kernel `ru_maxrss` |
| `cpu_coverage.csv` fixture gen (200k rows, 12.92 MB) | 48,713,987 B | **579,132 B** | **84.12x** | `tracemalloc` peak Python heap |

---

## 6. Recommended Future Core Optimizations

Full rationale and exact file citations are recorded in [`CORE_OPTIMIZATIONS.md`](CORE_OPTIMIZATIONS.md):

1. Direct little-endian scalar fast paths + stack-allocated `resolve` in `GuestMemory` (`crates/loader/src/{memory,dbt}.rs`).
2. Direct-mapped / inline-hash DBT block table + selective `advance_epoch()` filtering for read-only Win32 services (`crates/loader/src/{dbt,imports}.rs`).
3. Split immutable-CPU service handlers to skip 232-byte `Nonvolatile::of(cpu)` snapshot/memcmp (`crates/loader/src/imports.rs`).
4. Adaptive single-thread `Scheduler` quantum above `DEFAULT_QUANTUM = 64` when no audio/timer work is pending (`crates/loader/src/scheduler.rs`, `crates/cli/src/runner.rs`).
5. Coalesced `File::open` cache misses, batched `sync_all`, and relocatable loop block support in `dbt_cache.rs` (`#1779`).
6. Reservation-first PE mapping in `ParsedPe::map_transactional` without full `GuestMemory::clone()` (`crates/loader/src/pe.rs`).
7. Static metadata descriptor lookup and streamed `BufWriter` output in `probe.rs` (`crates/loader/src/probe.rs`, `crates/cli/src/main.rs`).
8. Feature-gating `AppKit`/`AudioToolbox` out of headless CLI and `xenora-xtre` consumers (`crates/{cli,loader,xtre}/Cargo.toml`).

---

## 7. Remaining Performance Limitations

- **`xcrun xctrace` unavailable:** Only Xcode Command Line Tools are installed; profiling used macOS `/usr/bin/sample`, `os.wait4`, `otool`, and `xenora` internal counters rather than GUI Instruments `.trace` bundles.
- **Persistent cache non-persistence for loop blocks (`#1779`):** None of the looping V1 workloads persist translated blocks across engine instances today, leaving cold translation + `MAP_JIT` publish uncached (`cache/*/first-engine` stays ~1.4–2.0x slower than bare cold DBT).
- **Host power-source sensitivity:** Exploratory `dbt_bench`/`service_dispatch`/`xenora-bench` snapshots ran on Battery Power, whereas full `overdrive.py` and V8 before/after suites ran on AC Power; all `compare` runs enforce matching host/power assumptions before claiming speedups.
- **Toolchain Clippy delta on untouched crates:** `rustc/clippy 1.100.0` flags 6 pre-existing lints in unmodified upstream `xenora-loader`; `cargo clippy --no-deps --all-targets -- -D warnings` on `xenora-acceptance` passes cleanly.

---

## 8. Prepared Branches & Verification Summary

All 3 isolated `perf/overdrive-*` branches are branched cleanly from `origin/main` (`63e5e26d`) and verified locally (uncommitted per repository `AGENTS.md` confirmation rule):

1. **`perf/overdrive-toolkit`**
   - Files: `tools/performance/{README,CORE_OPTIMIZATIONS,REPORT}.md`, `tools/performance/overdrive.py`, `tools/performance/xenora_perf/*`, `tools/performance/tests/test_toolkit.py`.
   - Verification: `python3 -m unittest discover -s tools/performance/tests -v` (`11` tests OK); `overdrive.py deps`, `overdrive.py collect --suite all` (275 metrics), and `overdrive.py compare` exit `0`; `scripts/audit/claims.sh` (`29` claims) & `scripts/audit/dependencies.sh` (`6` graphics crates) exit `0`.
2. **`perf/overdrive-trace-streaming`**
   - Files: `tools/performance/{trace_stream,fixture_gen}.py`, `tools/performance/tests/test_{trace_stream,fixture_gen}.py`.
   - Verification: `python3 -m unittest discover -s tools/performance/tests -v` (`7` tests OK); `trace_stream.py benchmark --rows 250000`, `fixture_gen.py benchmark --pe-reps 1000 --trace-rows 200000`, `os.wait4` 250k RSS tests, and `xenora run --pe ... --experimental --trace` execution on generated `alu-loop`, `mem-stride`, and `branch-loop` PEs exit `0` with exact instruction step counts (`300003`, `400004`, `450003`).
3. **`perf/overdrive-v8-harness`**
   - Files: `tests/acceptance/src/{bench,bench_metal}.rs`.
   - Verification: `cargo fmt --manifest-path tests/acceptance/Cargo.toml -- --check` OK; `cargo clippy --locked --manifest-path tests/acceptance/Cargo.toml --no-deps --all-targets -- -D warnings` OK; `cargo test --locked --manifest-path tests/acceptance/Cargo.toml --test v8_performance` (`4 passed; 0 failed; 1 ignored` in `4.46s`); `-- --ignored --test-threads=1` (`1 passed; 0 failed` in `0.66s`); release `xenora-acceptance v8` (`78 metrics, 0 failed`, `6.96 s -> 4.78 s`).
