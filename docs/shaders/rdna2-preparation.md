# RDNA 2 execution-semantics preparation pack

This page records research-only preparation for eight gfx1030 Wave32 batches.
It is not an implementation contract and does not promote any form. The shader
files are original syntax fixtures under `fixtures/rdna2-preparation/prep-*.s`; they prove
LLVM encoding acceptance only. They stay outside `fixtures/rdna2/`, which the
decoder inventory treats as the corpus of currently decodable semantic forms.
Unless a form is already listed in
[instruction coverage](instruction-coverage.md), Xenora's decoder, reference,
compiler and Metal lowering still refuse it.

The primary behavioral source is AMD document 70648, the public “RDNA 2”
Instruction Set Architecture Reference Guide (30 November 2020): chapter 2 for
EXEC and waves, section 3.9 for vector compares, section 6.4 for rounding and
denormal modes, sections 6.7 and 12.10 for packed math, section 6.9 and
13.3.9-13.3.10 for data-parallel primitives, chapters 10 and 12.13 for DS,
section 12.14 for MUBUF, and sections 8.2 and 12.16 for MIMG. Encoding identity
comes from the pinned AMD machine-readable ISA described in
[RDNA 2 source notes](../research/rdna2.md). This is class B evidence for the
documented AMD target, never Xbox-hardware evidence. LLVM 23.1.6 is only class
E encoding-tool evidence.

## VOP3P: `v_dot2_f32_f16`

Fixture: `fixtures/rdna2-preparation/prep-vop3p-dot.s`.

The guide's element numbering uses `f16[0]` for the low 16 bits and `f16[1]`
for the high 16 bits of each packed dword source. The pairing is positional:
low half with low half, high half with high half. The fixture uses
`S0=(2.0,3.0)` (`0x42004000`) and `S1=(5.0,0.0)` (`0x00004500`). A correct
pairing computes `2*5 + 3*0 + S2`; swapping only one source's halves would
compute `2*0 + 3*5 + S2`. With the fixture input `S2=0.25` (`0x3e800000`) the
exact result is `10.25`, bits `0x41240000`.

The products of two binary16 inputs are exact in binary32: at most 11 significand
bits times 11 bits needs at most 22 bits, within binary32's 24-bit significand.
Rounding therefore concerns only the two additions. AMD gives the expression
`p0 + p1 + S2` but does not state whether it is evaluated as two rounded
binary32 additions, in a different grouping, or with one rounding of the exact
sum. That remains **unknown**; no execution contract may invent it.

Independent rounding witness, with `p0 = low(S0)*low(S1)`,
`p1 = high(S0)*high(S1)`:

| field | value |
| --- | --- |
| low/high halves of S0 | `0x449f` = 1183/256; `0x17f9` = 2041/1048576 |
| low/high halves of S1 | `0x1ec4` = 433/65536; `0x3721` = 1825/4096 |
| packed S0 / S1 | `0x17f9449f` / `0x37211ec4` |
| exact p0 / p1 | `512239/16777216` / `3724825/4294967296` |
| S2 bits | `0xbd009c52` = `-4214313/134217728` |
| `round32(round32(p0+p1)+S2)` | `0x00000000` |
| `round32(p0+round32(p1+S2))` | `0xb1000000` = `-1/536870912` |
| `round32(p0+p1+S2)` exactly once | `0xb0e00000` = `-7/4294967296` |

The fixture uses exact small values so its output is independent of that
unresolved rounding choice. A separate trusted-MSL probe compares explicit
`fma` groupings on Apple Metal. On an Apple M1 Max with Metal API and shader
validation enabled it produced `0x00000000` for left grouping and
`0xb1000000` for right grouping, including the nested-`fma` spelling. That
probe is host-equivalence evidence only: it cannot settle RDNA behavior and
it does not implement the single-exact-rounding interpretation.

## VOPC: `v_cmpx_eq_u32`

Fixture: `fixtures/rdna2-preparation/prep-vopc-cmpx.s`.

The guide says ordinary `v_cmp` writes `VCC[n] = EXEC[n] & test[n]`, fully
writes VCC, and says compare forms can write their result to EXEC. Section
6.2.2 says `v_cmpx` writes EXEC. Two readings must be kept distinct:

| reading | Wave32 result after `v_cmpx` |
| --- | --- |
| masked compare | `EXEC'[n] = EXEC[n] & test[n]` |
| raw mask replacement | `EXEC'[n] = test[n]` |

The first reading is consistent with the guide's VCC equation and with inactive
lanes treating vector instructions as a NOP. The second is a literal reading of
the per-lane pseudocode. The guide does not explicitly resolve the interaction,
so this remains a semantic gate before implementation.

The witness first writes zero to v3 in every lane, loads lane data in v1,
sets `EXEC_LO=0x55555555`, compares v1 with 7, writes one to v3 under the new
mask, restores full EXEC with scalar state, and stores v3. A lane output of one
means it survived the comparison. The witness input rule is exact:
`input[lane] = 7` when `lane % 4` is 0 or 1, and `input[lane] = 0` otherwise.
Thus 7 appears on lanes 0, 1, 4, 5, 8, 9 and so on:

| lanes | initial EXEC | test true | masked-reading output | raw-replacement output |
| --- | --- | --- | --- | --- |
| 0, 4, 8, ... | 1 | 1 | 1 | 1 |
| 2, 6, 10, ... | 1 | 0 | 0 | 0 |
| 1, 5, 9, ... | 0 | 1 | 0 | 1 |
| 3, 7, 11, ... | 0 | 0 | 0 | 0 |

Thus lanes 1, 5, 9, ... are the decisive lanes. In Xenora's synthetic
20-lane final wave, lanes 20-31 are outside the dispatch and output domains, so
they cannot contribute an observable lane output. The public guide does not
clearly state whether physically present but initially invalid lanes can be
reactivated by rewriting EXEC; do not use that unresolved hardware question as
part of this witness. The decisive comparison therefore uses real dispatch
lanes 0-19 only.

## FMA: `v_fma_f32`

Fixture: `fixtures/rdna2-preparation/prep-fma.s`. Implementation ownership stays with
issue #190; no compiler files are part of this preparation.

The guide defines `v_fma_f32` as a fused binary32 multiply-add, with 0.5 ULP
accuracy and denormals supported, subject to the mode register. The key
rounding vector is:

| operand | bits | exact meaning |
| --- | --- | --- |
| a | `0x3f800001` | `1 + 2^-23` |
| b | `0x3f800001` | `1 + 2^-23` |
| c | `0xbf800002` | `-(1 + 2^-22)` |

Exact product: `1 + 2^-22 + 2^-46`. A separately rounded binary32 product is
`1 + 2^-22`, so unfused `round32(round32(a*b)+c)` is exactly zero. The fused
exact sum is `2^-46`, already representable, so fused output bits are
`0x28800000`. A trusted-MSL probe on an Apple M1 Max with Metal API and
shader validation enabled produced `0x28800000` for explicit `fma(a,b,c)` and
zero for a separately written `a*b` followed by addition.

The first finite vector set is:

| case | a bits | b bits | c bits | fused result bits |
| --- | --- | --- | --- | --- |
| exact simple | `0x3fc00000` (1.5) | `0x40100000` (2.25) | `0xbf400000` (-0.75) | `0x40280000` (2.625) |
| fusion witness | `0x3f800001` | `0x3f800001` | `0xbf800002` | `0x28800000` |
| negative exact | `0xc0200000` (-2.5) | `0x3f000000` (0.5) | `0x3fe00000` (1.75) | `0x3f000000` (0.5) |
| negative zero sum | `0x00000000` (+0) | `0xbf800000` (-1.0) | `0x80000000` (-0) | `0x80000000` (-0) |
| large exact cancellation | `0x5f800000` (2^64) | `0x2f800000` (2^-32) | `0xcf7ffffe` (-2^32+512) | `0x44000000` (512) |

The signed-zero case is a bit-vector case rather than a rational-number case:
the product is -0 and the exact sum of -0 with -0 is -0 under the default
rounding mode. NaN, infinity, subnormal flushing, non-default rounding modes,
output modifiers and operand modifiers are outside this first exact finite
domain.

## MIMG: `image_load`

Fixtures: `fixtures/rdna2-preparation/prep-mimg-image-load.s` and
`fixtures/rdna2-preparation/prep-mimg-image-load-mip.s`.

The syntax witnesses use the non-NSA two-dword encoding, `dim:SQ_RSRC_IMG_2D`,
`dmask:0xf`, `unorm` set for integer texel addressing, an eight-SGPR T# in
s[8:15] and no sampler. Plain `IMAGE_LOAD`
has the two-component integer address `(x,y)` in v[2:3]. `IMAGE_LOAD_MIP` adds
the integer mip as v4. Lane `n` reads its coordinate word from input word
`8+n` (byte offset `0x20+4n`), so coordinates do not overlap the eight T#
words. That word packs x as a signed 16-bit value in bits 15:0 and y as a
signed 16-bit value in bits 31:16; the shader sign-extends both halves to 32
bits. Thus the test labeled x=-1 uses bit pattern `0xffffffff` in its half,
not the positive value 65535. Whether the texture unit interprets the final
32-bit coordinate as signed or unsigned does not change that case's
out-of-range nature, and the guide does not settle the rest of the coordinate
domain. Coordinates outside signed 16 bits need a two-word input encoding and
are outside this first witness. The explicit-mip fixture uses mip 1.

The opcode description says `IMAGE_LOAD` reads the “largest miplevel” in the
resource view. Table 45 resolves the size wording: `base level` is the largest
mip level in the view and `last level` is the smallest. In mip terminology the
largest level is the largest image, hence the lowest mip index. Plain
`IMAGE_LOAD` therefore uses the view's base level. The plain fixture still
starts with a one-level view (`base level = last level = 0`) to keep the first
witness independent of mip selection; a multi-level plain-load row with base 0
and last 1 must expect mip 0. The mip fixture separately proves the explicit
user-selected mip path.

### Synthetic texture and descriptor

The proposed texture is linear RGBA8 (`8_8_8_8_UNORM`, memory format 56), 4x4
at mip 0 and, for the explicit-mip witness, 2x2 at mip 1. Texel byte

```
(level << 6) | (y << 4) | (x << 2) | channel
```

makes every channel of every texel distinct. Within a level bytes are row
major in y then x, with channels in R,G,B,A order inside each texel; levels are
tightly packed in mip order. The texture base at byte `0x100` is input word 64,
leaving input words 8-39 for the Wave32 coordinate words and words 40-63 as
padding. The prepared descriptor words follow the existing sampling
contract, with the texture bytes at byte offset `0x100` of the synthetic input:

| T# word | value | meaning |
| --- | --- | --- |
| 0 | `0x00000001` | base-address field 1, hence byte base `1 << 8 = 0x100` |
| 1 | `0xc3800000` | minimum LOD zero, memory format 56, width-1 high bits |
| 2 | `0x8000c000` | width-1 = 3, height-1 = 3, resource level one |
| 3 | `0x90010fac` | identity RGBA destination selects, base level 0, last level 1, type 9 (2D) |
| 4-7 | zero | required zero extension words |

For the one-level plain-load descriptor, word 3 becomes `0x90000fac` because
the last level is zero. All reserved or unsupported bits remain zero and are
validated rather than ignored. The eight-word form follows Xenora's existing
sampling scope (`R128=0` with zero extension words). Before a hardware
execution claim is made, the implementer must validate that scope against the
resource-size rules; LLVM accepts both this form and `r128`, so assembly
acceptance alone does not choose between them.

`IMAGE_LOAD` applies the conversion selected by the resource constant. For
UNORM bytes the first expectation is the exactly rounded binary32 value of
`byte/255`; packed forms are separate instructions and outside this witness.
Examples:

| coordinate and mip | texel bytes R,G,B,A | formatted bits R,G,B,A |
| --- | --- | --- |
| `(0,0)`, mip 0 | 0,1,2,3 | `0x00000000`, `0x3b808081`, `0x3c008081`, `0x3c40c0c1` |
| `(3,3)`, mip 0 | 60,61,62,63 | `0x3e70f0f1`, `0x3e74f4f5`, `0x3e78f8f9`, `0x3e7cfcfd` |
| `(1,1)`, mip 1 | 84,85,86,87 | `0x3ea8a8a9`, `0x3eaaaaab`, `0x3eacacad`, `0x3eaeaeaf` |

DMASK bit 0 selects R, bit 1 G, bit 2 B and bit 3 A; selected components are
written consecutively in R,G,B,A order. The matrix uses `0x1`, `0x2`, `0x4`,
`0x8`, `0x5` and `0xf`. DMASK zero is not treated as a valid load in the first
contract; it needs an explicit rejection or a separate public-semantics proof.
Missing components in narrower formats follow T# destination-select rules, but
this RGBA8 witness has no missing components.

The coordinate matrix uses `(0,0)`, `(3,3)`, `(1,1)` at mip 1, x=-1, x=4,
y=-1, y=4, mip 0, mip 1 and mip 2. Out-of-range coordinate and mip behavior is
not part of Xenora's existing image memory model. Do not assume clamping: the
first implementation either proves and implements the public behavior or turns
those lanes into a deterministic whole-dispatch refusal, as the current
sampling contract does for invalid runtime domains.

## DS: `ds_write_b32` / `ds_read_b32`

Fixture: `fixtures/rdna2-preparation/prep-ds-exchange.s`.

First subset proposal: LDS only (`GDS=0`), one wave in one workgroup, Wave32,
dword width, byte addresses formed as `VGPR[ADDR] + concatenated instruction
offset`, both offsets zero, no atomics, no return data for a write, one dword
returned for a read, and explicit `s_waitcnt lgkmcnt(0)` before consuming a DS
write. Addresses must be four-byte aligned and inside the allocated LDS size.
The exchange uses only the first 128 bytes, so every Wave32 lane owns bytes
`lane*4` through `lane*4+3` within that exchange window. Misaligned,
wrapping and out-of-allocation addresses are controlled refusals until the
guide's exact hardware behavior is separately established.

The guide is not internally consistent about allocation granularity: section
3.6.6 describes contiguous blocks of 256 dwords (1024 bytes), while the
LDS_ALLOC register table describes units of 64 dwords (256 bytes). The witness
therefore assumes a 1024-byte allocation, which is representable under either
reading. A 128-byte allocation must not be used as a hardware boundary witness.

The guide defines indexed DS addresses as byte addresses:
`LDS_BASE + VGPR[ADDR] + {OFFSET1,OFFSET0}` for the single-address forms. It
also gives concrete out-of-range behavior for LDS: writes outside the range are
discarded and reads return zero, while the case in which the allocation size is
not a multiple of the write width is undefined. The first Xenora subset should
therefore reject rather than execute misaligned or unprovably in-range cases,
but the boundary matrix must still record those public outcomes.

Boundary cases for the 1024-byte allocation are: byte 0 valid, byte 124 valid
for lane 31's exchange dword, byte 1020 valid as the final aligned dword,
bytes 1021-1023 controlled misalignment/partial-end refusals in the first
subset, byte 1024 outside the allocation, and an allocation whose size is not a
multiple of four explicitly outside the defined domain. On the documented
hardware model an out-of-range read returns zero and an out-of-range write is
dropped; Xenora may instead keep those cases outside the supported input
domain, but the distinction must be visible in the contract.

The exchange witness writes each lane's input word to `lane*4`, waits, then
reads `(lane XOR 1)*4`. With input words `x[0]=0x20`, `x[1]=0x21`,
`x[2]=0x22` and `x[3]=0x23`, lanes 0-3 respectively read `0x21,0x20,0x23,0x22`;
in general lane `n` reads `x[n XOR 1]`. Omitting or reordering the completion
wait makes the test invalid as an ordering proof; it is precisely the
memory-order observation point. `s_waitcnt lgkmcnt(0)` waits for outstanding
LDS/scalar-memory operations. Cross-workgroup visibility and multiple waves
require a barrier and are outside this first subset.

## MUBUF: dwordx2 and dwordx4

Fixture: `fixtures/rdna2-preparation/prep-mubuf-multiword.s`; implementation preparation is
tracked in issue #1898. The sub-dword batch in PR #2091 is separate.

The existing lane-isolated ABI gives each lane one input word and one output
word. `dwordx2` and `dwordx4` necessarily span 8 or 16 bytes and therefore do
not fit that ABI without amendment. Proposed contract:

1. A lane's linear buffer address is `base + index * const_stride + offset`,
   where `offset` is the sum of the SGPR offset, VGPR offset when enabled and
   instruction offset. The first subset uses `idxen` on, `offen` off, a uniform
   zero SGPR offset, instruction offset zero, cache-policy bits clear, no LDS
   return, no TFE and the fixed four-SGPR descriptor model.
2. `const_stride` is explicit per fixture: 8 bytes for x2-only fixtures and 16
   bytes for x4 fixtures. Mixed-width fixtures need the wider stride and
   documented padding. The guide makes the units of `num_records` depend on
   stride and swizzle state; do not flatten that distinction. The concrete raw
   example below uses stride zero and no swizzle, where the byte-unit reading
   is unambiguous. Swizzled addressing is outside the first subset.
3. A load of N dwords writes N consecutive VGPRs in increasing register order.
   A store reads them in the same order. The register range must fit without
   wrapping past v255.
4. Model the public range rule rather than inventing a lane rule. The guide
   says reads outside the checked range return zero (except a destination
   select of constant one), writes outside the range are dropped, and
   `dwordx2`/`dwordx3`/`dwordx4` range-check per component. For raw mode
   (`OOB_SELECT=3`) the prepared interpretation is that component `k` is in
   range when `offset + 4*k + 4 <= num_records`; the index-times-stride term
   still moves the memory address but is not part of that raw-mode check. This
   interpretation must be independently re-derived because the guide's
   “payload” wording is compressed, but it is the only reading consistent with
   the explicit per-component note.
5. A concrete raw-mode example uses `OOB_SELECT=3`, stride zero, no swizzle,
   `add_tid_enable=0`, index zero, SGPR/VGPR/instruction offsets folded into
   the stated byte base, `num_records=12` bytes and memory words
   `[11,22,33,44,55]`. An x4 read at byte base 4 yields `[22,33,0,0]`; at
   byte base 0 it yields `[11,22,33,0]`; at byte base 12 it yields
   `[0,0,0,0]`. An x2 read at byte base 8 yields `[33,0]`. These are the
   independent byte-granular expectations to re-derive, not outputs copied
   from an implementation.
6. End-of-buffer tests use extents of exactly 0, 1, 2, 3, 4 and 5 dwords at
   the final legal base, the first byte beyond the extent, an unaligned byte
   offset and a lane index that crosses the end only in the final lane. The
   resource `OOB_SELECT` mode, stride and `num_records` units are part of the
   test vector because they decide which byte range is checked.
7. Independent byte-granular expectations, not word-lane reuse, are required
   because x2/x4 lanes no longer map one-to-one onto the existing output words.
   If Xenora initially chooses a narrower runtime domain, partial-out-of-range
   cases may be controlled refusals, but the recorded hardware-derived target
   remains per-component zero-fill/drop rather than whole-access truncation.

## SOPP: bounded backward branches

Fixtures: `prep-sopp-loop-zero.s`, `prep-sopp-loop-one.s`,
`prep-sopp-loop-multi.s` and `prep-sopp-loop-unproven.s`.

The three positive shaders implement the same uniform counter shape with a
translation-time immediate bound 0, 1 or 3. The body adds one vector word per
iteration, increments the scalar counter and branches backward. Expected added
counts are 0, 1 and 3. The negative shader loads its bound from memory; the
translator cannot prove either the count or termination, so an implementation
must refuse it deterministically unless a separate runtime proof establishes a
bound. These shaders assume the uniform-branch join contract in
[runtime branches](runtime-branches.md): no divergent EXEC, no outstanding
load at a branch, initialized destinations at joins and scalar state uniform
across the wave. They are preparation input for issue #188, not an expansion of
that contract.

## DPP8/DPP16 execution expectations

Fixture: `fixtures/rdna2-preparation/prep-dpp-lanes.s`. Decode-only work is in PR #2044
and issue #1983; this section does not implement execution.

For a lane `n` in Wave32, input `x[n]` and the control examples in the fixture:

| control | in-range source lane |
| --- | --- |
| DPP16 `quad_perm:[1,0,3,2]` | `(n & ~3) + [1,0,3,2][n & 3]` |
| DPP16 `row_shl:1` | `n+1` when `(n & 15) < 15`; otherwise boundary-controlled |
| DPP8 `[1,0,3,2,5,4,7,6]` | `(n & ~7) + [1,0,3,2,5,4,7,6][n & 7]` |

For the quad and DPP8 examples with a full active mask and input
`x[n]=0x1000+n`, lanes 0-15 produce respectively `0x1001,0x1000,0x1003,0x1002,
0x1005,0x1004,0x1007,0x1006,0x1009,0x1008,0x100b,0x100a,0x100d,0x100c,
0x100f,0x100e` for the permutations shown. `row_shl:1` produces `x[n+1]` for
lanes 0-14 and 16-30; lanes 15 and 31 are row-boundary cases. With bounds
control clear, the destination write is suppressed when the source lane is out
of range. With bounds control set, the guide says to write but does not fully
specify the substituted value in the extracted table; that value remains
unknown. Rotate-right wraps inside the 16-lane row, mirror reverses a 16-lane
row and half-mirror reverses each 8-lane half-row.

The DPP16 fetch-inactive bit controls an inactive source lane: zero reads zero,
while one reads the inactive lane's VGPR. Destination lanes still require their
EXEC bit, and row/bank masks can independently suppress destination writes.
For `quad_perm:[1,0,3,2]`, `x[n]=0x1000+n` and EXEC `0x00000005` (lanes 0 and
2 active), lane 0 fetches inactive lane 1. Its result is zero with
fetch-inactive clear and `0x1001` with it set. With EXEC `0x00000003`, lane 1
fetches active lane 0 and produces `0x1000`. With EXEC `0x00000001`, lane 1 is
an inactive destination and keeps its prior value. For `row_shl:1`, lanes 15
and 31 keep their prior destination values when bounds control is clear; the
bounds-control-set value remains unknown as noted above. In a 20-lane final
wave, lanes 20-31 are outside the valid dispatch. With fetch-inactive clear
they are not valid nonzero sources; with it set the guide speaks of reading
even invalid lanes, but their contents are not defined by the Xenora input
contract, so they cannot produce deterministic expected data. The PR
scope already refuses reserved `DPP_CTRL` values `0x100`, `0x110`, `0x120`,
`0x130-0x13f`, `0x142-0x14f` and values above `0x16f`, plus DPP16
source-modifier bits that a VOP1/VOP2 encoding cannot carry. DPP8 has eight
three-bit selectors, so no out-of-range selector encoding exists; invalid use
is instead a family/encoding misuse.

## Required independence boundary

The arithmetic tables above were derived with exact rational arithmetic from
public bit-format rules. They must not be regenerated from Xenora's decoder,
reference or shader compiler. Metal probes are trusted-MSL host experiments and
are labeled as such. A future implementation still needs R1/R2 independent
review, fixture acceptance, native readback and explicit evidence-scope wording.
