# Indexed buffer memory and atomics

`buffer_load_dwordx2`, `buffer_load_dwordx4`, `buffer_store_dwordx2`,
`buffer_store_dwordx4`, `buffer_atomic_add` and `buffer_atomic_cmpswap` extend
the original lane-indexed fixture memory model. The exact bounds are in
[ADR 0005](../adr/0005-mubuf-shared-output-memory.md); this page records the
implementation contract for compiler and validation work.

## Addressing

The implemented encodings use VGPR data and index operands, a four-SGPR
resource, `idxen`, zero immediate offsets and all other flags clear except
GLC on returning atomics. SGPRs
0–3 select the read-only input and SGPRs 4–7 select the output. With the fixed
four-byte stride, the index operand is the word index. The output is a
dispatch-wide image. This narrowed subset requires the first data VGPR to
be aligned to the number of data registers (two or four for multi-word
operations, two for compare-and-swap). LLVM also assembles unaligned VGPR
ranges on gfx1030, which remain outside this synthetic subset.

A multi-word load evaluates each component independently. Missing components
read as zero. A multi-word store drops only the missing components. Atomics
are word granular: an out-of-range atomic has no effect, and a returning
out-of-range atomic yields zero.

## Typed formatted buffers

The first `MTBUF` subset covers non-D16 `tbuffer_load_format_x`, `_xy` and
`_xyzw` plus the matching stores. The encodings use VGPR data and record-index
operands, a four-SGPR resource, `idxen`, zero immediate/vector/scalar offsets
and all cache/control bits clear. SGPRs 0–3 select input and SGPRs 4–7 select
output. Only component-count-matched 32-bit formats are implemented in this
batch: `BUF_FMT_32_UINT`, `_SINT` and `_FLOAT` for x; the corresponding
`32_32` formats for xy; and the corresponding `32_32_32_32` formats for xyzw.
Those three numeric-format interpretations are bit-preserving at 32 bits, so
the current typed memory path moves exact dwords and still validates the
format field rather than ignoring it.

The synthetic typed-buffer resource is a tightly packed structured buffer at
the start of the selected memory image: base zero, stride equal to the format
payload, no swizzle and no ADD_TID. Consequently a record index addresses
`index * components` dwords. This is a deliberate subset of the public AMD
resource model, not a claim that arbitrary V# descriptors are implemented.
Formats whose payload is not 4, 8 or 16 bytes, XYZ, D16, nonzero offsets,
cache-control bits, general bases/strides, swizzling and ADD_TID remain
unsupported.

Following the public guide's formatted-access rule, typed-buffer loads and
stores are range-checked all-or-nothing. If the complete record payload is not
inside the bounded memory image, every load component reads as zero and the
whole store is dropped. This differs from Xenora's component-wise multi-word
MUBUF subset. Output stores use the same affine disjointness proof as indexed
MUBUF memory after scaling the record index by the component count.

## Determinism rule

Metal does not give a cross-thread ordering that matches the CPU interpreters.
The compiler therefore accepts only statically disjoint output writes. Address
expressions must be affine lane expressions within the bounded dispatch. A
normal store's or atomic's own lanes must not overlap, normal and atomic footprints must
not overlap, and two atomics must not overlap. This is deliberately stricter
than the architecture: overlapping atomics are meaningful hardware operations,
but their interleaving cannot be validated exactly with the present CPU and
Metal oracles.

The compiler checks the static rule before MSL generation. The CPU reference
independently proves address ranges from their endpoints, and the independent
semantic-review interpreter enumerates the address values for all 4,096
possible dispatch lanes. Both reserve the proposed word footprints, including
out-of-range components, before executing writes. They also check actual
written output words for overlap. A runtime input-dependent address can be
used for a load but cannot establish a disjoint output write.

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

Compute translation supplies `CompiledShader::compute_output`, with
`SharedIndexed` for indexed memory forms and `LaneLocal` for the original
lane-local ABI. The CLI and native known-answer tests select
`NativeCompute::run_words_zeroed` for the shared contract, matching both CPU
interpreters, and `run_words` for the lane-local poison-fill diagnostic.
Graphics translation has no compute output contract.

Encoding and operation descriptions come from the public AMD RDNA 2 ISA
manual (sections 4.4 and 8.1 and Table 35) and the pinned public AMD XML.
Metal atomics follow the Metal Shading Language specification, sections 2.6
and 6.16. These are spec-derived synthetic ABI checks on Apple Silicon.

Local Apple M1 Max verification passed eleven native Metal known-answer programs
with API and shader validation enabled, including a partial final component and
a two-word load at index `0xffffffff` into v254:v255 and byte stores that
distinguish the metadata-selected zero and poison output fills. The LLVM comparison
covered 52 instructions in the five assembled fixtures, including all six new
forms. Both CPU interpreters passed the independent boundary cases and
refused input-dependent or constant overlapping output addresses.

The checked-in multi-word and atomic fixtures now also run as one headless
acceptance case (`tests/acceptance/tests/v9_mubuf_fixtures.rs`): the expected
words are derived by hand from each fixture's assembly and this ABI, the
production reference interpreter reproduces them without a GPU, and the
compiled MSL reproduces them on a native Metal device with API and shader
validation enabled (`run_words_zeroed` supplies the zeroed shared image).
That evidence promoted `buffer_load_dwordx2`/`_x4`, `buffer_store_dwordx2`/`_x4`,
`buffer_atomic_add` and `buffer_atomic_cmpswap` to `fixture verified` (#2511).
Independent review of this acceptance evidence remains pending.
