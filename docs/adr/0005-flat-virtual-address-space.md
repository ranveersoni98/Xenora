# 0005. Bounded flat virtual address space for FLAT/GLOBAL memory

Status: proposed

## Context

ADR 0003 defined the first fixture memory contract: lane-indexed 32-bit MUBUF accesses against two disjoint word buffers, where each invocation may write only its own output word. Real RDNA 2 compute kernels do not use buffer resources for most memory traffic: they use FLAT and GLOBAL instructions with per-lane 64-bit virtual addresses. Supporting `global_load_dword`, `global_load_dwordx4`, `global_store_dword`, `global_store_dwordx4`, `flat_load_dword` and `flat_store_dword` requires a virtual address space model.

Hardware flat accesses to unmapped memory fault; they do not wrap, alias or silently drop. Metal shader code cannot raise or observe per-lane memory faults, so the hardware truth can only be preserved by construction: the compiler must statically prove every access in range, and out-of-range or otherwise invalid addresses are explicit rejections rather than defined behavior.

## Decision

### Address structure

A FLAT/GLOBAL address is the per-lane 64-bit VGPR pair value `(high << 32) | low`:

- `high` is the aperture selector. `0` names the read-only input aperture, `1` the writable output aperture. Every other value is invalid.
- `low` is the byte offset within the aperture. It must be naturally aligned to the access width (4 bytes for dword, 16 for dwordx4).

### Apertures

Let `grid` be the dispatch size in words (the input word count). Both apertures span `4 * grid` words:

- Input aperture: words `[0, grid)` hold the input words; words `[grid, 4*grid)` read as zero. Stores to this aperture are invalid.
- Output aperture: `4*grid` zero-initialized writable words. The host allocates and reads back `4 * grid` words for programs in this contract.

The `4×` scale is what makes full-coverage multi-word stores possible: a dwordx4 store with a 16-byte lane stride has a total footprint of exactly `16 * grid` bytes. Because the aperture scales with `grid` and the lane index is always below `grid`, affine footprints of the form `lane * coefficient` with `width * 4 <= coefficient <= 16` bytes and no additive constant are provably in range for every dispatch size. This proportional reasoning is the core static proof.

### Explicit rejection

The following are compile-time verification rejections when statically visible and hard errors in both CPU reference interpreters otherwise:

- an aperture selector other than `0` or `1`;
- a store whose selector is not provably `1`;
- a selector or offset that is not a provably constant/affine lane expression in the supported forms;
- a byte offset not naturally aligned to the access width;
- any byte of an access outside the aperture;
- overlapping store footprints across lanes (Metal write ordering between lanes is undefined, so overlapping stores cannot be given one deterministic meaning);
- mixing FLAT/GLOBAL memory with MUBUF vector memory in one program, since their output contracts differ.

Accepted programs never fault, so CPU and GPU execution agree by construction. Generated MSL still emits defensive bounds checks with a never-taken defined fallback: Metal out-of-range indexing is undefined behavior, and a proof bug must produce a detectable CPU-versus-GPU divergence rather than undefined GPU behavior.

### Static proof obligations

For every access the compiler must prove:

1. the high word is a uniform constant in `{0, 1}` (stores: exactly `1`);
2. the low word is a lane-affine expression `lane * coefficient + constant` with no 32-bit wrap for any lane, or a uniform constant;
3. the footprint `[low, low + width*4)` lies inside `16 * grid` bytes for every `grid >= 1`, using `lane < grid`;
4. alignment: `low` is a multiple of `width * 4` bytes;
5. store footprints are pairwise disjoint across lanes, which holds when the stride coefficient is at least the access width in bytes.

`v0` exposes the immutable dispatch lane index in programs that use FLAT/GLOBAL memory, and remains unwritable. Programs that do not use these forms keep the ADR 0003 lane-indexed contract unchanged.

### Encoding restrictions

Only the irreducible encoding domain is accepted: ENC_FLAT with SEG=0 and ENC_FLAT_GLBL with SEG=2, zero immediate offset (`off` for GLOBAL), null SADDR (`0x7d`), and GLC/SLC/DLC/LDS clear. Cache-control bits, scalar address additions, nonzero signed or unsigned immediate offsets, scratch forms, flat atomics and aperture-mediated LDS access remain unsupported encodings with explicit rejection.

### Wait model

FLAT/GLOBAL loads are VMEM reads completed by `s_waitcnt vmcnt(0)`; stores are VMEM writes completed by `s_waitcnt vscnt(0)`. The explicit-wait-before-termination policy of ADR 0003 applies unchanged.

## Consequences

- The output buffer for programs in this contract is four times the input word count; the validation harness needs an allocating entry point distinct from the legacy lane-indexed path.
- Input reads beyond the input word count are defined zeros, which keeps multi-word loads useful without per-component partial coverage rules.
- FLAT and GLOBAL forms share one semantics in this space because the synthetic space has no scratch or LDS segments; the two encodings remain distinct at decode time.
- This contract is independent of the MUBUF multi-word atomic work and intentionally forbids mixing the two memory families until an ordering contract for mixing exists.
