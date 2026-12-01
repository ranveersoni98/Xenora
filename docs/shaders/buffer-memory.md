# Indexed buffer memory and atomics

`buffer_load_dwordx2`, `buffer_load_dwordx4`, `buffer_store_dwordx2`,
`buffer_store_dwordx4`, `buffer_atomic_add` and `buffer_atomic_cmpswap` extend
the original lane-indexed fixture memory model. The exact bounds are in
[ADR 0005](../adr/0005-mubuf-shared-output-memory.md); this page records the
implementation contract for compiler and validation work.

## Addressing

The implemented encodings use VGPR data and index operands, a four-SGPR
resource, `idxen`, zero immediate offsets and all other flags clear. SGPRs
0–3 select the read-only input and SGPRs 4–7 select the output. With the fixed
four-byte stride, the index operand is the word index. The output is a
dispatch-wide image, not one private word per lane.

A multi-word load evaluates each component independently. Missing components
read as zero. A multi-word store drops only the missing components. Atomics
are word granular: an out-of-range atomic has no effect, and a returning
out-of-range atomic yields zero.

## Determinism rule

Metal does not give a cross-thread ordering that matches the CPU interpreters.
The compiler therefore accepts only statically disjoint output writes. Address
expressions must be affine lane expressions within the bounded dispatch. A
normal store's own lanes must not overlap, normal and atomic footprints must
not overlap, and two atomics must not overlap. This is deliberately stricter
than the architecture: overlapping atomics are meaningful hardware operations,
but their interleaving cannot be validated exactly with the present CPU and
Metal oracles.

The static rule is checked before MSL generation. The CPU reference and the
independent semantic-review interpreter also track written output words
dynamically and reject overlap, so a compiler escape cannot become a silent
memory ordering assumption.

## Waits and Metal lowering

A returning atomic is a vector-memory read: its old value is unavailable until
`s_waitcnt vmcnt(0)`. A non-returning atomic is a vector-memory write and uses
the existing `s_waitcnt_vscnt null, 0` completion rule. Multi-word loads use
`vmcnt`; multi-word stores use `vscnt`.

When a kernel contains buffer atomics, the output parameter is
`device atomic_uint*`. `buffer_atomic_add` lowers to relaxed
`atomic_fetch_add_explicit`. Compare-and-swap lowers to a relaxed
`atomic_compare_exchange_weak_explicit` retry loop that preserves the exact
RDNA compare-and-swap result: no write occurs when the memory word differs
from the compare operand. Normal stores in such a kernel use relaxed
`atomic_store_explicit` because the output pointer type is atomic; their
statically disjoint footprints make this ordering sufficient. Kernels without
atomics keep the plain `device uint*` output parameter.

The native validation path uses `NativeCompute::run_words_zeroed` for these
fixtures so the output memory starts at zero, matching both CPU interpreters.
The older `run_words` poison fill remains unchanged for lane-local fixtures
that use it as a write-coverage diagnostic.
