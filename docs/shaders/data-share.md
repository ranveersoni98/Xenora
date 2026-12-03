# Local Data Share

`ds_write_b32`, `ds_write2_b32`, `ds_read_b32`, `ds_read2_b32`, `ds_add_u32`,
`ds_add_rtn_u32` and `s_barrier` implement a deliberately bounded Local Data
Share (LDS) subset for the synthetic gfx1030 compute ABI. Four narrow reads
are also supported. `ds_read_i8` and `ds_read_i16` sign-extend their result to
32 bits. `ds_read_u8` and `ds_read_u16` zero-extend it. The instruction
rules come from the public AMD "RDNA 2" Instruction Set Architecture Reference
Guide, sections 3.6.1, 4.3–4.4, 10.4.3, 12.5, 12.13 and 13.5.1. This is not evidence about the
layout or size of an Xbox or AMD hardware workgroup.

## Memory contract

Each RDNA Wave32 wave owns one synthetic 1024-byte LDS allocation, initially
zero. Addresses are byte addresses. Dword accesses start at a multiple of
four, halfword accesses start at an even address, and byte accesses can
start at any byte. An aligned read or write outside the allocation follows the guide in both CPU references: the write is
dropped and the read returns zero. The compiler is narrower than that oracle:
it accepts a DS access only when translation-time bit facts prove that every
effective byte address has the required alignment and that the entire access
fits within 1024 bytes. An unproven address is rejected.

A single-address form adds its unsigned 16-bit immediate offset in bytes. For
`ds_write2_b32` and `ds_read2_b32`, both offsets are scaled by four bytes.
`ds_write2st64_b32` and `ds_read2st64_b32` use a factor of 256 bytes. Equal
write offsets use DATA0 and issue one write. Equal read offsets issue one
read and return the same word in both destinations.

`ds_read2_b64` and `ds_write2_b64` address two 64-bit words with a scale of
8 bytes per offset unit. `ds_read2st64_b64` and `ds_write2st64_b64` use a
scale of 512 bytes. The two words may lie anywhere within the allocation
when both complete spans are proven aligned and in range. The first
address supplies the first pair of consecutive destination VGPRs. The
second address supplies the next pair. Equal offsets read one 64-bit word
and duplicate it to both destination pairs. Equal write offsets use the
first source pair and leave the second source pair unread.

`ds_read_b64`, `ds_read_b96`, `ds_read_b128` and the corresponding writes
transfer two, three or four consecutive dwords starting at one byte address.
Xenora proves dword alignment of the effective address and bounds of the
complete transfer. Both CPU references refuse a wide transfer that crosses
the end of the synthetic allocation. A fully out-of-range wide read returns
zero in every destination and a fully out-of-range write leaves LDS unchanged.
The compiler requires the complete transfer to fit before emitting Metal.

Memory accesses and `s_barrier` require full Wave32 EXEC. `ds_write_b8`
replaces one byte with the low eight bits of DATA0. `ds_write_b16` replaces
one halfword with the low sixteen bits. `ds_write_b8_d16_hi` writes bits
23–16 of DATA0 and `ds_write_b16_d16_hi` writes bits 31–16. Global Data Share
(GDS) mode remains outside the synthetic contract.

The D16 forms of `ds_read_u8`, `ds_read_i8` and `ds_read_u16` write the low
half of the destination vector general-purpose register (VGPR). The D16_HI
forms write the high half. Unsigned bytes zero-extend to 16 bits and signed
bytes sign-extend to 16 bits. The other half comes from the initialized
register at issue time, including when that register also supplies the LDS
address. The combined word becomes available at `s_waitcnt lgkmcnt(0)`.
The upper-half behavior of `ds_read_u16_d16_hi` follows the RDNA2 guide's
masked-read heading and LLVM's gfx1030 lowering of a load into the upper half
of an initialized VGPR. The RDNA4 guide explicitly assigns the loaded value
to bits 31–16 for the corresponding opcode.
[AMD RDNA2 ISA, section 12.13](https://docs.amd.com/api/khub/documents/Et~wpu9g~Ffl7d9q0QZ~Og/content#page=212),
[AMD RDNA4 ISA, DS_LOAD_U16_D16_HI](https://docs.amd.com/api/khub/documents/uQpkEvk3pv~kfAb2x~j4uw/content#page=616).

The six dword bitwise atomics apply AND, OR or XOR to a wave's LDS word.
The returning forms preserve the previous word as a single register result.
All six use the bounded dword address proof and require full EXEC.

Eight other dword atomic forms select a signed or unsigned minimum or
maximum. The returning forms stage the old word through the same wait path.

Unsigned subtraction and reverse subtraction wrap modulo 2³². Bounded
increment resets to zero when the old word reaches or exceeds the source
bound. Bounded decrement resets to the source bound when the old word is
zero or above that bound. The returning forms report the previous word.

Masked OR clears the old bits named by DATA0 and ORs in all of DATA1.
Compare and store compares the old word against DATA0 and writes DATA1 on
an exact match. Exchange writes DATA0 and returns the previous word.
The two-source instructions also have forms that return the previous word.

The two floating-point compare-and-store forms `ds_cmpst_f32` and
`ds_cmpst_rtn_f32` compare the current LDS word against DATA0 under the
synthetic shader's allow-input-subnormals mode. Both signs of zero compare
equal. A NaN in either comparison operand leaves memory unchanged. On a
match, the update writes the original bits of DATA1. The returning form
publishes the unmodified old word at the LGKM wait. The compiler uses a
bitwise implementation of ordered binary32 equality so Metal's treatment
of subnormals cannot affect the comparison. The input-subnormal rule and
exceptional values follow the corresponding AMD floating-point atomic
rules, applied to this bounded gfx1030 model.
[AMD RDNA2 ISA, section 12.13](https://www.amd.com/content/dam/amd/en/documents/radeon-tech-docs/instruction-set-architectures/rdna2-shader-instruction-set-architecture.pdf#page=198),
[AMD RDNA3.5 ISA, chapter 13](https://www.amd.com/content/dam/amd/en/documents/radeon-tech-docs/instruction-set-architectures/rdna35_instruction_set_architecture.pdf#page=143).

`ds_wrxchg2_rtn_b32` scales both offsets by four bytes, and
`ds_wrxchg2st64_rtn_b32` scales them by 256 bytes. Both require distinct
addresses and return their old words in consecutive registers after the same
wait. Reads of both replacement registers precede updates to either return
register, including when a replacement and a destination share a register.

## Floating-point addition

`ds_add_f32` and `ds_add_rtn_f32` atomically add DATA0 to the binary32 word
at the effective LDS address. The returning form publishes the exact old bits
at `s_waitcnt lgkmcnt(0)`. It reads DATA0 before that register is retired when
the destination and source alias. Both forms use the bounded dword address
proof and require full Wave32 EXEC.

The synthetic mode preserves input and output subnormals and rounds to
nearest, with ties to even. The documented later-architecture NaN rules
supply the model for cases left implicit in the RDNA2 guide. A signaling NaN
is quieted with its sign and payload preserved. When both operands are NaNs,
the model takes the old LDS operand first. Opposite infinities produce
`0xffc00000`. These rules are derived from public documentation.
[AMD RDNA2 ISA, section 12.13](https://docs.amd.com/v/u/en-US/rdna2-shader-instruction-set-architecture),
[AMD RDNA4 ISA, chapter 13](https://docs.amd.com/api/khub/documents/uQpkEvk3pv~kfAb2x~j4uw/content#page=166).

The lowering operates on integer bit patterns inside a relaxed atomic
compare-and-exchange loop in Metal. It recomputes the sum when another lane
updates the observed word before the exchange. A native probe on Apple M1
Max found that Metal floating-point addition can flush subnormals even with
safe and precise math settings. The integer implementation preserves them.

## Lane-relative dword addressing

`ds_read_addtid_b32` and `ds_write_addtid_b32` form a byte address from
`M0[15:0] + immediate + 4 * lane`. The lane is the index within the Wave32
wave. The immediate is unsigned and the instruction has no explicit address
register. The synthetic ABI starts with M0 uninitialized. A supported
`s_mov_b32` must set it to a statically known dword-aligned value. All 32 dwords
must fit within the wave's 1024-byte allocation, including when a dispatch
ends with a partial wave. The highest valid common byte base is 896.

Ordinary-address DS operations exchange words with both ADDTID instructions
in the synthetic fixtures. Native validation on Apple M1 Max compared 459,200
words across 1,064 dispatches at group widths of 32, 64 and 96. Cases include
high M0 bits, a subsequent M0 overwrite, a known SGPR as its source and
the last dword at offset 1020. Independent acceptance remains pending.

## Lane permutations

`ds_permute_b32` scatters dwords to lanes selected by each source.
`ds_bpermute_b32` gathers dwords from lanes selected by each destination.
The selector uses bits 6:2 after byte-offset addition, so it wraps within
32 lanes. Both operations honor the static Wave32 EXEC mask. An inactive
destination retains its old word. An active destination reads zero when
its source is absent or disabled, or when no active sender selects it.
Xenora uses the highest active sender in a scatter collision. The public AMD
guide describes the result as a value from a writer in the collision.

Both operations publish their destinations after `s_waitcnt lgkmcnt(0)`.
The compiler stages values in separate Metal threadgroup scratch and uses
one atomic winner slot per destination for scatter. An intervening barrier
lets all readers complete before another permutation reuses that scratch.
The lane-local output buffer contract remains in effect for the fixtures.

`ds_swizzle_b32` uses the same gather path with a 16-bit immediate control
word. Bitmask mode combines the lane index with three five-bit masks. Quad
mode chooses a source in each group of four. FFT mode reverses five lane
bits before applying the control mask. Rotation uses either direction when
the preservation mask is zero. The decoder rejects a nonzero rotation
preservation mask because the source-lane mapping in the AMD guide differs
between its worked example and pseudocode. The static EXEC mask applies
independently to all four modes. The display preserves the raw control bits
for reassembly. See [AMD RDNA 2 ISA guide, section 12.13.1](https://docs.amd.com/api/khub/documents/Et~wpu9g~Ffl7d9q0QZ~Og/content#page=215).

## Waits and returns

Every supported DS read and returning atomic publishes its result through LGKM_CNT.
The bounded contract permits at most one outstanding returning DS operation.
`s_waitcnt lgkmcnt(0)` publishes its destination values. A wide read
publishes every destination at the same wait, including all four registers
from a paired 64-bit read. Reading or writing a
pending destination before that wait, overlapping another returning DS
operation, or terminating with a return outstanding is rejected. Non-returning
writes and atomics are ordered in the synthetic wave model; cross-lane use in
generated code is separated by `s_barrier`.

## Metal mapping

The generated kernel reserves 4096 threadgroup words. Each 32-lane RDNA wave
uses a disjoint 256-word partition selected from
`thread_index_in_threadgroup / 32`; the allocation is initialized to zero by
the wave's first lane and separated by a threadgroup barrier before use.
The generated kernel declares `[[max_total_threads_per_threadgroup(512)]]`
to limit the Metal pipeline to the 16 backed partitions. The native backend
checks a requested width against the pipeline and device limits before
encoding a dispatch. The caller must also choose a nonzero multiple of 32 so
a synthetic RDNA wave cannot span two Metal threadgroups. The fixtures use
the default width of 64. The native boundary test on Apple M1 Max measured
an effective pipeline limit of 512, exercised all 16 partitions at that
width, and verified that a request for 513 threads fails before dispatch.
See [Metal Shading Language Specification, section 5.1.3](https://developer.apple.com/metal/Metal-Shading-Language-Specification.pdf#page=127)
and [Metal pipeline threadgroup limit](https://developer.apple.com/documentation/metal/mtlcomputepipelinestate/maxtotalthreadsperthreadgroup).

All LDS kernels use `threadgroup atomic_uint` for the allocation, including
ordinary word reads and writes, which use relaxed atomic load/store
operations. A contiguous wide transfer emits one relaxed atomic word access
per component. A narrow read extracts its byte or halfword from a single atomic
load of the containing word. Input-dependent lane addresses are not proven disjoint by the
compiler, so plain non-atomic Metal memory operations could race. The atomic
representation avoids that Metal data race. `ds_add_u32` and `ds_add_rtn_u32`
use relaxed `atomic_fetch_add_explicit`. The bitwise forms use the
corresponding relaxed `atomic_fetch_and_explicit`, `atomic_fetch_or_explicit`
or `atomic_fetch_xor_explicit`. Unsigned minimum and maximum use the relaxed
Metal fetch intrinsics. Signed minimum and maximum compare the original word
bits as signed integers and retry a relaxed compare-and-exchange only when the
operand improves the observed value. All forms share the same `atomic_uint`
storage. Subtraction uses relaxed `atomic_fetch_sub_explicit`. Reverse
subtraction, increment and decrement recompute the desired word on each
retry of a relaxed compare-and-exchange. Masked OR recomputes its update after
an unsuccessful compare-and-exchange. Compare and store retries only while the
observed word still matches DATA0. Write exchange uses relaxed
`atomic_exchange_explicit`. A returning exchange pair uses one relaxed atomic
exchange at each of its two addresses. The verified fixtures keep both
addresses disjoint across lanes. `s_barrier` emits a threadgroup
memory barrier and is refused inside runtime-divergent control flow. Vector compares and
carry-producing operations after DS are also refused because the lane-mask
emitter re-evaluates operands and cannot reproduce the earlier LDS snapshot. See
[Metal Shading Language Specification, sections 2.6, 6.10 and 6.16](https://developer.apple.com/metal/Metal-Shading-Language-Specification.pdf).

Deterministic fixture inputs must keep ordinary write ranges disjoint across
lanes in each instruction and synchronize cross-lane dependencies with
`s_barrier`. Subword writes may target separate bytes within the same word.
The two CPU references refuse any overlapping bytes in one subword store.
Metal uses a relaxed atomic compare-and-exchange loop that recomputes the
masked word after each unsuccessful attempt. The compiler proves alignment and
bounds. The caller remains responsible for the input-dependent disjointness and synchronization contract
when dispatching translated Metal. The public AMD guide describes integer LDS
atomics as unordered, so the old values assigned to contending lanes need not
match a fixed lane order. The CPU references evaluate one serial ordering;
only disjoint returning atomics and order-independent reductions are used for
exact per-lane comparisons. See [AMD RDNA 2 ISA guide, sections 2.3.1, 10.4.3 and 12.13](https://www.amd.com/content/dam/amd/en/documents/radeon-tech-docs/instruction-set-architectures/rdna2-shader-instruction-set-architecture.pdf).

The 4096-word backing is a conservative synthetic bound observed to remain
inside the 32 KiB threadgroup-memory limit validated on the Apple GPU used for
the local tests. It is not a claim that an RDNA workgroup has 4096 LDS words.

## Evidence

`tests/validation/tests/data_share.rs` independently derives per-lane expected
values for pairing writes and reads, scaled write2/read2 offsets, byte offsets,
32-way contended atomic addition, ordered atomic returns and the equal-offset
write2/read2 rules. A separate oracle test checks the guide's out-of-range
write-drop/read-zero behaviour, which the compiler intentionally rejects as
unproven. The same cases run
on the production CPU reference, the independent interpreter and, in the
ignored native test, Apple Metal with API and shader validation. The fixtures
`data-share`, `data-share-pair` and `data-share-atomic` are assembled by LLVM for gfx1030 and also
have tracked IR and MSL goldens. The updated atomic-storage implementation passed the six independent DS
cases and three assembled fixture programs on an Apple M1 Max, with Metal API
and shader validation enabled (class A local readback). CPU references and
compiler fixtures also passed locally. Independent acceptance is pending;
nothing was compared with Xbox or AMD hardware.

Six original narrow-read programs compare both CPU references with Metal
readback on Apple M1 Max. Each path covers 72 launches and 40,158 result words,
including the final byte and halfword of the LDS allocation and an odd base
address plus an odd offset that produces an even effective address. The
compiler separately refuses a halfword address whose parity is unknown even
when its range fits. The unsigned byte cases cover an immediate offset of zero.
Local verification uses Metal API and shader validation.
Independent acceptance is pending.

The original byte and halfword store programs check 52 launches and 22,712
result words per path on both CPU references and the Apple M1 Max Metal
backend. They cover shared-word updates to disjoint byte ranges and verify
that untouched bytes stay zero. The CPU tests refuse overlap and
verify that an out-of-range address cannot wrap into the LDS allocation.
Independent acceptance is pending.

Six original bitwise atomic programs compare contended reductions and
returning operations with disjoint addresses. A local validation exercised
288 launches and 139,104 result words per path on both CPU references and
Apple M1 Max Metal with API and shader validation enabled (class A local
readback). Independent acceptance is pending.

Eight min/max programs cover signed and unsigned inputs across the sign-bit
boundary, wave-local contended reductions, and disjoint returning operations.
The two CPU references and Apple M1 Max Metal each matched 384 launches and
185,472 result words. Metal API and shader validation were enabled (class A
local readback). Independent acceptance is pending.

Eight arithmetic programs exercise wraparound, unsigned thresholds and
returning operations on disjoint LDS words. Contended reverse subtraction,
increment and decrement use a common operand within each wave so the final
word is deterministic. The two CPU references and Apple M1 Max Metal each
matched 400 launches and 229,040 result words with Metal API and shader
validation enabled (class A local readback). Independent acceptance is pending.

Five exchange and conditional-update programs cover masked bits, equality and
inequality, disjoint return destinations and a compare-store return that
aliases its replacement source. The two CPU references and Apple M1 Max
Metal each matched 241 launches and 115,985 result words with Metal API and
shader validation enabled (class A local readback). Independent acceptance is
pending.

Nine D16 fixtures cover the eight encodings and a load whose address register
also receives the result. Both CPU references matched known answers that
exercise preserved register halves, signed byte boundaries and disjoint
high-half stores that share each containing LDS word. Native Metal on Apple M1 Max matched 199,836 result words in 423
launches at widths 32, 64, 96 and 512, with Metal API and shader validation
enabled (class A local readback). Independent acceptance is pending.

Two floating-point compare-and-store fixtures cover old-word return,
replacement aliasing, signed zeros, equal and differing subnormals,
infinities and both NaN classes. Both CPU references matched known answers.
Native Metal compared 522,000 result words in 810 launches on Apple M1 Max,
with Metal API and shader validation enabled (class A local readback).
Independent acceptance is pending.

Three floating-point addition fixtures cover ties to even, cancellation,
signed zeros, finite overflow, infinities, NaN propagation, source aliasing
and contended updates of one wave-local word. In the contention tests, all
lanes contribute equal values with an order-independent result. Known
answers matched both CPU references and 626,400 result words across 972
Metal launches on Apple M1 Max. Metal API and shader validation were enabled
(class A local readback). Independent acceptance is pending.
