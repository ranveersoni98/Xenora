<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Hyperion tier-2: extended native lowering and fast memory for the ARM64 DBT

This page documents the Hyperion tier-2 campaign on the experimental x86-64 to
ARM64 dynamic binary translator (DBT). Everything here is local verification on
synthetic inputs; no claim extends to retail software, and the DBT remains an
experimental engine beside the interpreter, which is the semantic reference.

## Scope implemented

- **Integer coverage**: native 8/16/32/64-bit arithmetic with exact
  CF/OF/SF/ZF/PF/AF, correct upper-bit preservation for byte and word register
  forms (`AL`/`AX` writes do not zero the upper bits of `RAX`), the full
  shift/rotate family with exact count masking and count-zero delegation,
  `MUL`/`IMUL` 64×64→128 through `UMULH`/`SMULH`, guarded 64-bit `DIV`/`IDIV`,
  and FEAT_LSE lowering of the locked atomic family across 8–64 bits
  (`LDADDAL`, `CASAL`, `SWPAL`, `LDSETAL`, `LDCLRAL`, `LDEORAL`) restricted to
  aligned dense pages with the parallel page-lock protocol intact.
- **AVX/AVX2 256-bit coverage**: 3,868 of 3,996 decoded AVX forms lower
  natively, including complete FMA3 (all 132/213/231 orderings, alternating
  forms, memory operands), F16C conversion through `FCVTL`/`FCVTN`, the
  complete `VCVT` conversion family, dot products, horizontal/alternating
  floating-point, variable vector shifts, `VPSHUFB`/`VPMADDWD`/pack/blend/
  permute/move-mask forms, gathers and masked moves with the x86
  fault-suppression contract for masked-off lanes. Floating-point fast paths
  stay guarded: NaN, subnormal, non-default MXCSR and tininess-boundary inputs
  execute in shared semantics before any guest state changes. The remaining
  128 `VPCMPxSTRx` string forms stay on exact shared semantics as a documented
  scope decision; they are deprecated in practice and account for 3.2% of
  forms. SHA-NI is absent from the decoder and reference machine entirely, so
  it is out of scope rather than a regression.
- **Inline fast-memory TLB**: translated scalar loads and stores of one, two,
  four and eight bytes — and full-width 128/256-bit vector loads and stores —
  probe a per-address-space direct-mapped translation
  table (1,024 read and 1,024 write entries) before the checked memory
  helpers. An entry exists only when the whole guest page lies inside one
  dense allocation with the access's permission, so a hit cannot fault, cross
  a region boundary or skip permissions. Demand-backed Wave49 pages are
  deliberately excluded because ordinary zeroing writes can reclaim their
  host boxes outside a structural mutation boundary. Write entries
  exclude executable regions, so self-modifying code keeps flowing through the
  mutation-epoch invalidation of the checked path. Cross-block
  self-modification re-verifies a translation's source bytes at every
  dispatch; the intra-block case is exact as well, because block decoding
  ends any block before it reaches code bytes in writable memory — x86
  requires a same-thread store to be observed by subsequent fetches with no
  synchronization, and the truncation makes the dispatcher re-verify the
  mutated source instead of executing stale translations. The rule is
  target-side, so every writing form is covered without classifying
  instructions, and read-execute code — every ordinary program image — is
  unaffected because writes to it fault rather than mutate. A fill claims an
  empty slot with a pending-tag compare-exchange, publishes the delta and then
  releases the valid tag; valid entries are immutable until a structural clear
  rather than being replaced in the data path, because concurrent replacement
  could pair one page's tag with another page's backing. Colliding fills miss
  conservatively. Structural mutations — including same-base heap backing
  resizes and heap/thread backing release — clear the table under the existing
  quiescent structural boundary, and the parallel announcement protocol is
  re-entrant so backing storage cannot be freed while inline accesses are in
  flight. Hits additionally require the natural
  alignment the host load-acquire/store-release pieces need — scalars to
  their width, vector accesses to their 8-byte pieces — because x86 imposes
  no alignment requirement but a cache-line-crossing misaligned piece faults
  on the host; under-aligned accesses miss into the checked helpers.
  Unsupported widths, crosses, under-aligned and unusual memory still take
  the checked helpers, which remain the sole authority for faults.
- **Persistent disk JIT cache**: `xenora run --jit-cache <directory>` attaches
  a bounded on-disk translation cache. Entries are keyed by SHA-256 over the
  guest image bytes, the translator revision and the host capability
  fingerprint (CRC32, LSE, FP16, AES, PMULL — each changes emitted code).
  Every lookup re-verifies the stored source bytes against live guest memory
  and re-derives the ARM64 words from a fresh translation before the entry may
  execute, so digest forgery cannot substitute altered code. Only blocks the
  emitter proves free of host pointers are storable; blocks with helper calls
  or direct links stay out of the cache. Parallel workers each open their own
  verified handle on the same directory, coordinated by file locks and atomic
  renames, so a translation one worker publishes is a validated hit for the
  others instead of a duplicate compilation.

## Validation evidence

Differential validation compares every architectural register, all RFLAGS
bits, MXCSR and memory against the interpreter on identical inputs:

- `cpu_known_answers` 51/51, `x86_integer` 22/22, `x86_atomic` 8/8 (including
  a deterministic 10,000-vector locked-atomic campaign), `x86_avx_forms` 20/20,
  `x86_avx2` 7/7, `x86_fma` 5/5, `x86_f16c` 7/7, `x86_gather` 3/3,
  `x86_fastmem` 11/11 (zero helper calls on hot repeated scalar, vector and
  narrow-lane accesses, exact interpreter agreement across hit rounds,
  live-backing observation, executable-write exclusion, page-end boundary
  edges, under-aligned scalar and vector fallback without faulting),
  `x86_smc` 5/5 (the fuzz-discovered intra-block rewrite shape in cold and
  split execution, a register-indirect backward overwrite, read-execute
  fault behavior, a loop backedge flipped into an exit by its own store, and
  a hot loop under constant rewrite pressure), `dbt_cache` 10/10.
- The `cpu_engines` differential fuzzer — the same bytes on both engines,
  compared on exit reason, retirement count, final architectural state and
  memory — found the two correctness faults this campaign fixed post
  completion: the cache-line-crossing misaligned probe-hit SIGBUS (a host
  memory-safety fault) and the intra-block self-modifying-code divergence,
  each minimized and covered by permanent regression tests. A 900-second
  campaign against the alignment-fixed build completed crash-free. The
  extended instrumented campaign exceeded this machine's memory, so the
  final-build evidence is a release-mode replay of the fuzz harness exact
  comparison: all 6,172 coverage-guided corpus inputs and 3,000,000
  deterministic random inputs agree exactly across exit reason, retirement
  count, final architectural state and memory.
- Parallel witnesses: `guest_litmus_message`, `guest_lockfree_ring` 2/2,
  `guest_mpmc_ring` 2/2, `guest_spsc_ring`, `parallel_shared_memory` 8/8,
  `parallel_dispatch` 11/11, `parallel_translation_cache` 7/7.
- Persistent-cache integrity: a deterministic 16,384-corruption campaign over
  bit flips, byte substitutions, zeroed spans and truncations never panics,
  never counts a corrupted entry as a hit and never validates one; entries
  with consistently rewritten digests are rejected by the mandatory
  re-derivation validation, covered by the engine-level tests.
- PE32+ witnesses built from original C with Clang/rust-lld (both verified as
  native ARM64 tools): `hyperion-avx2-matrix-gather` (FMA3 matrix product,
  F16C round trip, gather with masked-off lanes pointing exactly at NULL —
  no fault may raise — masked loads/stores, 256-bit `VPSHUFB`, 64-bit
  multiply/divide edges, `AL`/`AX` upper-bit preservation) and
  `hyperion-lse-parallel-cache` (four threads of `LOCK XADD`/`LOCK CMPXCHG`
  stress). Both exit 0 through the interpreter, the DBT at scheduler quanta 1
  and 64, and 2/4 parallel workers; the LSE witness also reproduces its exact
  output on a warm `--jit-cache` re-execution.

## Measured performance

Measurements used `cargo bench -p xenora-loader --bench dbt_bench` in release
mode on an otherwise idle Apple silicon host; sample sizes are in parentheses
and every figure is the median guest throughput of the warm DBT reusing one
engine's translation cache. These are directional single-workload synthetic
measurements, not a general speedup claim.

- `checked-memory` (8,003 memory-heavy instructions per sample, 101 samples):
  28.00 MIPS with the inline fast-memory path against 19.80 MIPS with it
  disabled (`XENORA_FM_DISABLE=1`), a 29% reduction in median sample time; the
  interpreter measures 21.32 MIPS on the same workload, so the fast path moves
  the warm DBT from slower to faster than the interpreter here.
- `avx2-fma-gather` (4,007 instructions per sample, 11 samples): 118.43 MIPS
  warm DBT against 12.20 MIPS interpreted, reflecting the native FMA/gather
  lowering.
- `vector-memory` (12,004 instructions per sample, dense 128/256-bit vector
  load/store mix, 31 samples): 304.54 MIPS with the vector fast-memory path
  against 29.50 MIPS with it disabled, a 10.3x median throughput ratio; the
  interpreter measures 13.84 MIPS.
- `fastmem-throughput` (14,004 instructions per sample, dense single-page
  load/store mix, 51 samples): 570.61 MIPS with the inline fast-memory path
  against 35.56 MIPS with it disabled, a 16x median throughput ratio on this
  deliberately fastmem-friendly workload; the interpreter measures 22.90 MIPS.
  Every access in the loop hits the same dense page, so this isolates the
  probe's best case — the mixed `checked-memory` result above is the more
  representative figure.

The four figures above predate the probe alignment hardening. Re-measured
after it on the idle machine, the probe-isolating workloads reproduce within
noise — 576.51 MIPS warm on `fastmem-throughput` and 301.04 MIPS warm on
`vector-memory` — so the natural-alignment hit requirement costs nothing
measurable on aligned accesses. The mixed `checked-memory` figure varies
substantially across sessions on this host independent of the fix.

## Known limits

- The persistent cache stores only portable blocks (no helper calls, no direct
  links, no embedded host pointers). Real programs' memory-heavy blocks are
  mostly outside that set today; widening coverage requires a relocation or
  indirection design and is future work.
- Inline fast memory covers dense-backed scalar widths up to eight bytes plus
  full-width 128/256-bit vector loads and stores, which move data in 64-bit
  acquire/release halves. Narrower vector-memory operands of scalar width
  (broadcast, insert and extract lane forms) share the probed scalar helpers
  and therefore hit inline as well; the per-lane masked/gather accesses keep
  their checked lowering because x86 fault suppression for masked-off lanes
  forbids whole-access probing.
- The 128 `VPCMPxSTRx` string-comparison forms execute in shared semantics by
  scope decision.
- Multi-worker sharing coordinates through the filesystem; workers in one
  process do not share in-memory translations directly.
