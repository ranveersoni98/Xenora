# Core-Runtime Optimization Candidates (Operation OVERDRIVE)

This document records **proposed core-runtime optimization candidates** identified via native Apple M4 (`aarch64-apple-darwin`) profiling, `/usr/bin/sample` call-stack analysis, `dbt_bench`, `service_dispatch`, `xenora-acceptance v8`, `xenora-bench`, and dependency audits on `origin/main` (`63e5e26d`).

Per campaign ownership boundaries, **none of the core-runtime files listed below were modified**; they are documented separately for review and coordination with area owners.

---

## 1. `GuestMemory::write_bytes` / `read_bytes` Scalar Fast Path & Allocation-Free `resolve`

- **Files:** `crates/loader/src/memory.rs`, `crates/loader/src/dbt.rs`
- **Evidence:**
  - `/usr/bin/sample` on `xenora run` running a 1.2B-instruction synthetic ALU+stack loop (`loop_1200m.exe`, 150M–300M iterations):
    - `GuestMemory::write_bytes`: 318 samples
    - `dbt::write_u64_helper`: 125 samples
    - `_platform_memmove` + `DYLD-STUB$$memcpy`: 76 samples
  - Together, memory helper dispatch + `memcpy` accounted for over half of non-idle main-thread samples in a memory-writing guest loop.
  - `GuestMemory::resolve()` allocates a fresh `Vec<(usize, usize, usize)>` on the heap for every single call (`can_write`, `can_read`, `validate_access`, `check_write`, `read_checked`, `write_checked`), and `read_bytes`/`write_bytes` invoke `copy_from_slice` (`memcpy`) for 4-byte and 8-byte scalar accesses.
- **Proposed Optimization:**
  - Add fixed-width scalar fast paths (`read_u32`/`read_u64`/`write_u32`/`write_u64`) using direct little-endian pointer loads/stores when `contiguous_region` matches with required permissions, avoiding `memcpy` PLT/DYLD stubs.
  - Replace heap-allocated `Vec` in `resolve` with a fixed stack buffer (max 2 pieces for split accesses) or a validation-only path for `can_read`/`can_write`/`check_write`.

## 2. DBT Block Selection Hashing & Service-Call Global Epoch Invalidation

- **Files:** `crates/loader/src/dbt.rs`, `crates/loader/src/imports.rs`
- **Evidence:**
  - `/usr/bin/sample` on `service_dispatch` (`Release`, `aarch64-apple-darwin`):
    - `DbtEngine::select_block`: 83 samples (#1 hotspot)
    - `RandomState::hash_one` + `Sip13Rounds::write`: 40 samples (SipHash-1-3 inside `HashMap<u64, _>` lookups)
  - `dbt_bench` (`branch-loop`, 10,002 instructions):
    - Linked Warm DBT: **1,256.69 MIPS** (`7.959 us`) vs Unlinked Warm DBT: **98.79 MIPS** (`101.25 us`) — a **12.7x** throughput penalty whenever direct block links miss.
  - `crates/loader/src/dbt.rs`: `ImportRegistry::dispatch` unconditionally calls `self.advance_epoch()` after every Win32 service call, incrementing `self.epoch` and invalidating all installed native JIT branch links across the code cache.
- **Proposed Optimization:**
  - Replace `SipHash-1-3` `HashMap<u64, _>` in `DbtEngine` block lookup and `ImportRegistry::trampoline_to_service` with an inline fast-hash open-addressed table or 2-way direct-mapped `(rip -> block_ptr)` cache.
  - Classify non-memory-mutating / non-code-mutating Win32 services (`GetLastError`, `TlsGetValue`, `GetCurrentThreadId`, `QueryPerformanceCounter`) so they do not force `advance_epoch()` on every call.

## 3. Service Dispatch `Nonvolatile::of(cpu)` 232-Byte Snapshot Overhead

- **Files:** `crates/loader/src/imports.rs`
- **Evidence:**
  - `service_dispatch` baseline (`Release`, Apple M4):
    - `empty loop`: **1.6–1.8 ns/iter**
    - `synthetic host trampoline`: **103.4–115.2 ns/iter**
    - `GetCurrentThreadId`: **118.0–120.1 ns/iter**
    - `GetLastError`: **120.3–129.4 ns/iter**
  - V8 baseline: `service/added-per-service-call` = **120.08 ns/call**.
  - `/usr/bin/sample` on `service_dispatch`: `ImportRegistry::dispatch` (29 samples) + `_platform_memcmp` (13 samples).
  - `dispatch_service` copies and compares 9 GPRs + 10 128-bit XMM registers (`Nonvolatile::of(cpu)`, 232 bytes) before and after every standard service call, even though Rust handlers using `(&Win64Args, &GuestMemory)` cannot mutate `CpuState`.
- **Proposed Optimization:**
  - Separate read-only-CPU service handlers (taking `&CpuState` or no `CpuState` reference) from `&mut CpuState` handlers at registration time, skipping the 232-byte `Nonvolatile` copy/compare when `CpuState` is immutable.

## 4. Cooperative Scheduler Quantum (`DEFAULT_QUANTUM = 64`) in `xenora run`

- **Files:** `crates/cli/src/runner.rs`, `crates/loader/src/scheduler.rs`
- **Evidence:**
  - `/usr/bin/sample` of `xenora run` (`loop_1200m.exe`): `Scheduler::run_with_engine`, `Scheduler::run_thread`, `pthread_mutex_lock`/`unlock`, `Modules::notifying`, and `ServicesState::audio_schedule` appear in main-thread samples every 64 guest instructions (`DEFAULT_QUANTUM`).
  - End-to-end `xenora run` achieves **474–513 MIPS** on the ALU+stack loop, compared to **816–1,257 MIPS** on `dbt_bench` (`branch-loop` linked).
- **Proposed Optimization:**
  - When only a single guest thread is runnable and no audio/timer callback is pending, use an adaptive larger quantum or allow continuous JIT execution until yield/service/budget exhaustion.

## 5. Cold DBT Publication & Persistent Cache Overhead

- **Files:** `crates/loader/src/dbt.rs`, `crates/loader/src/dbt_cache.rs`, `crates/loader/src/jit.rs`
- **Evidence:**
  - `dbt_bench` (`add-chain`, 626 blocks): Cold DBT **529.29 us** (`18.90 MIPS`) vs Interpreter **185.71 us** (`53.86 MIPS`) vs Warm DBT **91.67 us** (`109.11 MIPS`). Cold profile split: `decode = 179.0 us`, `codegen = 162.6 us`, `jit_publish = 172.8 us`.
  - V8 `persistent-cache`: `cache/calls/first-engine` = **199.36 us** vs `cpu/calls/dbt-cold` = **99.71 us** (**2.0x slowdown**) with `writes=0, hits=0, reads=41`, because link-stub blocks are non-portable (`#1779`) and `dbt_cache::lookup` executes `FileLock` + double `path.exists()` `stat` calls before finding misses. `dbt_cache::insert` also performs two `sync_all()` calls per block.
- **Proposed Optimization:**
  - Coalesce `lookup` `stat` + `open` into a single `File::open` (`ErrorKind::NotFound` -> miss), batch `sync_all()` or make durability configurable per session, and investigate relocatable block encoding so looping blocks can persist cleanly across runs.

## 6. Transactional PE Mapping Full `GuestMemory::clone()`

- **Files:** `crates/loader/src/pe.rs` (lines 671–687)
- **Evidence:**
  - `ParsedPe::map_transactional` executes `let before = memory.clone();` before mapping a PE image, deep-cloning all existing `MappedRegion` byte buffers (`Vec<u8>`) and maps on every DLL load.
- **Proposed Optimization:**
  - Validate overlap, reservations, and budgets up front via `mapping_plan` and remove only newly appended/inserted region ranges on partial failure instead of cloning the full address space.

## 7. Static PE Probe (`probe.rs` / `compat-json`) Memory & Registry Construction

- **Files:** `crates/loader/src/probe.rs`, `crates/cli/src/main.rs`
- **Evidence:**
  - Measured on Apple M4:
    - `xenora inspect synth_32768k.exe` (text): **5.49 ms**, **7,664 KiB peak RSS**.
    - `xenora inspect synth_32768k.exe --format compat-json`: **70.34 ms**, **44,752 KiB peak RSS**.
    - `xenora probe --pe synth_32768k.exe`: **72.51 ms**, **45,056 KiB peak RSS**.
  - `compat_json_file` and `probe` allocate a full-file `Vec<u8>` buffer (up to 256 MiB), instantiate a full `ImportRegistry` + `ServicesState` on each invocation, allocate `String` mnemonics per instruction in `decode_one`, and materialize full CSV/JSON strings in memory before writing.
- **Proposed Optimization:**
  - Query a static read-only service descriptor slice (`SERVICES` / metadata table) for static probing instead of building closure-backed `ImportRegistry` state; stream `BufWriter` CSV/JSON output; bound read buffers to PE headers + targeted directory/code slices.

## 8. Unconditional GUI & Audio Framework Linkage in Headless CLI Tools

- **Files:** `crates/cli/Cargo.toml`, `crates/loader/Cargo.toml`, `crates/xtre/Cargo.toml`
- **Evidence:**
  - `overdrive.py deps` audit on Apple M4:
    - `xenora` binary: **7,750.4 KiB**, **9 linked libraries** (including `AppKit`, `QuartzCore`, `Metal`, `AudioToolbox`, `Foundation`, `CoreFoundation`, `libiconv`), **`xenora info` peak RSS = 7,392 KiB**.
    - `xenora-bench` binary (no `AppKit`/`AudioToolbox`): **1,324.0 KiB**, **6 linked libraries**, **peak RSS = 6,096 KiB** (`-1,296 KiB` RSS, `5.85x` smaller binary).
- **Proposed Optimization:**
  - Move GUI (`AppKit`) and native audio (`AudioToolbox`) bindings behind optional Cargo features and extract shared `xenora-xtre` session utilities out of `crates/cli` so headless tools and acceptance runners do not pay GUI dynamic-linker overhead.
