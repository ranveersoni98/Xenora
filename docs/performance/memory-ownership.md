# Overdrive ownership and memory accounting

The performance integration branch starts at [`0f618439`](https://github.com/ranveersoni98/Xenora/commit/0f6184398d75d1f0e9abfa6d9a9c111825f2cc2b) on `fix/wave101-109-recovery`. The local measurements precede integration of the V66 dynamic scalar memory load pull request. The [Overdrive issue](https://github.com/ranveersoni98/Xenora/issues/3012) records the claim and initial scope.

## Shared paths

| Path | Owner and dependency | Overdrive disposition |
| --- | --- | --- |
| `crates/loader/src/dbt.rs`, `dbt_flag_liveness_tests.rs`, `crates/loader/benches/dbt_bench.rs` | V68 CPU measurement and dynamic binary translation (DBT). Guest memory access uses the existing checked interface. | Optimize translation bookkeeping and add two payload gauges. |
| `crates/loader/src/memory.rs`, `module_memory.rs`, `services/apu_memory.rs` | Guest mapping and runtime ownership. [Virtual allocation coordination](https://github.com/ranveersoni98/Xenora/issues/203), [guest instruction fetch](https://github.com/ranveersoni98/Xenora/issues/104). | Audit the verification and ownership paths. Complete-backing accounting and an execute-only source-range fast path need coordination. |
| `crates/shader/src/graphics.rs`, Wave64 and native resources, loader Phoenix graphics and pipeline files | V66/V66.5 correctness. [Dynamic scalar memory load PR](https://github.com/ranveersoni98/Xenora/pull/3011) touches the graphics lifter and shader-to-loader resource ABI. | Wait for stable lowering, resource generation, lifetime and output checks before equivalent optimizations. |
| `crates/metal/`, `crates/frame/`, `crates/texture/` and presentation settings | Metal and V66/V66.5. [Resource hazards](https://github.com/ranveersoni98/Xenora/issues/2434), [residency pressure](https://github.com/ranveersoni98/Xenora/issues/2436), [frame pacing](https://github.com/ranveersoni98/Xenora/pull/2829). | Use existing authored workloads. Queue, descriptor, residency, shader and presentation changes require resource ordering and matching output evidence. |
| Input, XAudio2, audio, streaming, package VFS, media, XTRE, saves, profiles, runtime services and CLI launch | [V67 runtime draft](https://github.com/ranveersoni98/Xenora/pull/3017), opened after the measurement baseline was refreshed. | Run targeted existing witnesses. A V67 integration commit and interface handoff are needed before touching these shared paths. |
| `scripts/perf-lab.py`, `scripts/perf-memory-stress.sh`, `docs/performance/` | V68 lab and evidence. Uses existing native build targets. | Run measurements and document ownership, results and limits. |

The V66 pull request and Overdrive change different files. The V67 draft at `0ae43d50054b34e826ea6056e54e0c10013863cd` shares only `CHANGELOG.md` with Overdrive. A local `git merge-tree` check found no textual conflict. Runtime integration and post-integration measurements are still pending.

## Accounting boundaries

| Counter or backing | Owner and lifetime | Accounting rule |
| --- | --- | --- |
| Guest virtual reservations and logical commits | Guest memory mappings. Mapped views can share underlying storage. | Report address space reservations and logical commitments separately. Uniquely backed bytes require backing identity, including separate copy-on-write pages and detached physical tokens. |
| CPU heap and file-backed guest data | Dense allocations, sparse pages, mapped sections and synthetic file storage. | Keep heap capacity, initialized payload and clean file-backed bytes separate. Count shared backing once over both the owning section store and its views. Host VM state determines physical residency. |
| Guest instruction source copies | Stored once per DBT cache entry, including budget-limited variants. Dropped on replacement or epoch recycling. | `cached_source_bytes` totals stored payload. Aliases between guest mappings have separate lookup entries if translated independently. |
| Decoded instructions | Shared-semantics calls embed addresses into owned instruction arrays. A retired translation can retain its array until the native-code epoch ends. | `retained_instruction_bytes` counts those array payloads. Heap allocator overhead and collection capacity are outside this figure. |
| JIT native code | Executable mapping owned by the DBT. Recycling retires code and pointers and resets the allocation cursor. | `code_cache_capacity_bytes` is virtual mapping capacity. `code_cache_used_bytes` is the occupied range before the cursor, including padding. Recycling alone does not establish a physical footprint drop. |
| Metal backing | Shared buffers, private textures and staging resources. In-flight resources have to survive through GPU completion. | To attribute overlapping storage, track backing identity, generation, alias, ownership and dirty ranges. Report the Metal allocation counter and recommended working set independently of process footprint. Reclamation requires a valid rehydration source. |
| Process and system | macOS charges memory to the benchmark process and reports system-wide swap use. | The lab reports peak footprint and resident set independently. System swap before and after each run includes other processes. Internal payload, Metal allocation and process peaks overlap, so they cannot be added as a total. |

The hosted JIT already sets its default mapping to one 256th of physical RAM, bounded to 8–128 MiB. That gives modeled defaults of 32 MiB at 8 GiB, 64 MiB at 16 GiB, 96 MiB at 24 GiB and 128 MiB at 32 GiB or above. The existing `XENORA_JIT_CACHE_MIB` override accepts values from 1 to 256 MiB. Unknown RAM uses 16 MiB. Code-cache exhaustion can trigger one retry in a fresh epoch. Sparse guest backing enforces its own hard limit and refuses requests that cannot fit. User-visible resource dimensions, data and quality settings are unaffected by using smaller cache limits.

Run `sh scripts/perf-memory-stress.sh` for the synthetic cache and sparsity checks. It exercises bounded cache recycling, alias accounting, refusal before writes, decommit failure and re-use of decoded instruction payload. It uses modeled limits on the available Mac. System pressure notifications, a unified backing ledger covering Metal and I/O, and physical 8 GiB validation remain open.
