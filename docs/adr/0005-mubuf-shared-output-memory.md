# 0005. Bounded shared output memory for multi-word MUBUF operations

The original fixture contract in [0003](0003-demo-memory-model.md) allowed one
lane-local output word per invocation. Multi-word `MUBUF` forms and buffer
atomics need a bounded shared output image instead.

The synthetic bindings remain fixed: SGPRs 0–3 describe the read-only input
and SGPRs 4–7 the output. Both have the same number of 32-bit words. With
`idxen` and the fixed four-byte stride, the VGPR index numerically selects a
word; the corresponding byte address is four times that index. Only zero
immediate offsets are in the implemented subset. Input loads may read any in-range
word. Output memory starts as zero for implementations of this contract.

For `buffer_load_dwordx2` and `buffer_load_dwordx4`, each component is
independently in range or out of range: an out-of-range component reads as
zero. The same component rule applies to `buffer_store_dwordx2` and
`buffer_store_dwordx4`, except that an out-of-range component write is
dropped. A load or store need not be partly aligned beyond the natural word
granularity because the fixed stride is already four bytes.

`buffer_atomic_add` performs a wrapping unsigned addition.
`buffer_atomic_cmpswap` writes the source only when the old word equals the
compare word. Both forms are atomic and all-or-nothing per word. A returning
(GLC) form captures the old word at issue and makes it available only after
`s_waitcnt vmcnt(0)`; a non-returning form is tracked by the vector-store
counter and requires `s_waitcnt_vscnt null, 0` before termination. An
out-of-range atomic has no memory effect and a returning out-of-range atomic
returns zero.

Deterministic cross-lane ordering is not part of this contract. The compiler
therefore accepts a memory program only when every output write footprint is
statically disjoint across the maximum 4,096-lane dispatch: normal stores
must not overlap one another or an atomic, and atomics must not overlap one
another. The accepted address expressions are affine in the lane index with a
positive stride at least as wide as their own access. Input loads may overlap.
Normal stores remain limited to one store instruction in the current compiler
subset; several disjoint atomics may appear when their exact footprints are
separate.

All vector memory operations require full Wave32 EXEC in the present subset.
This is a synthetic fixture memory model, not evidence of console or AMD
hardware behavior beyond the public instruction manual.
