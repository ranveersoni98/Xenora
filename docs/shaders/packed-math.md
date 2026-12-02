# VOP3P packed 16-bit integer arithmetic

The first VOP3P batch translates fourteen gfx1030 forms that operate on the two
16-bit halves of a dword as independent lanes: the packed signed and unsigned
add, subtract, minimum, maximum and multiply-add forms, the low-half unsigned
multiply, and the three reversed packed shifts. The AMD RDNA 2 ISA Reference
Guide defines the instructions in section 12.10 (printed pages 162–166), the
encoding in section 13.3.6 (printed pages 263–265), the integer clamp meaning
in section 6.5 (printed page 48) and packed arithmetic in section 6.7 (printed
page 48).

| Form | Result in each active lane | Guide |
| --- | --- | --- |
| `v_pk_mad_i16` | `D.i[31:16] = S0.i[31:16] * S1.i[31:16] + S2.i[31:16]` and the same for `[15:0]`, wrapping at 16 bits | p162 |
| `v_pk_mad_u16` | The unsigned form of the same per-half multiply-add | p163 |
| `v_pk_mul_lo_u16` | Per half, the low 16 bits of `S0.u * S1.u` | p163 |
| `v_pk_add_i16` / `v_pk_add_u16` | Per half, `S0 + S1` wrapping at 16 bits | p163 |
| `v_pk_sub_i16` / `v_pk_sub_u16` | Per half, `S0 - S1` wrapping at 16 bits | p163, p164 |
| `v_pk_min_i16` / `v_pk_min_u16` | Per half, `(S0 < S1) ? S0 : S1` on signed or unsigned lanes | p163, p164 |
| `v_pk_max_i16` / `v_pk_max_u16` | Per half, `(S0 >= S1) ? S0 : S1` on signed or unsigned lanes | p163, p164 |
| `v_pk_lshlrev_b16` | Low half `S1.u[15:0] << S0.u[3:0]`, high half `S1.u[31:16] << S0.u[19:16]`, truncated to each lane | p163 |
| `v_pk_lshrrev_b16` | The same per-half counts with a logical right shift | p163 |
| `v_pk_ashrrev_i16` | The same per-half counts with an arithmetic right shift of the signed lane | p163 |

The shifts read their counts from S0 and their values from S1, exactly as the
guide's pseudocode prints (`D = S1 op S0`). The count is the low four bits of
the matching S0 half, so a count written as 16 or more by the programmer is
read as its low four bits.

## Integer dot products

The second batch adds the six integer dot-product forms of the same family.
They read packed lanes from S0 and S1, multiply the matching lanes pairwise, sum
every product and add the plain 32-bit accumulator in S2:

| `v_dot2_i32_i16` | `S0.i16[0]*S1.i16[0] + S0.i16[1]*S1.i16[1] + S2.i32` | p164 |
| `v_dot2_u32_u16` | The unsigned 16-bit-lane form | p164 |
| `v_dot4_i32_i8` | Four signed-byte products plus `S2.i32` | p165 |
| `v_dot4_u32_u8` | Four unsigned-byte products plus `S2.u32` | p165 |
| `v_dot8_i32_i4` | Eight signed-nibble products plus `S2.i32` | p165 |
| `v_dot8_u32_u4` | Eight unsigned-nibble products plus `S2.u32` | p165 |

Every accepted input gives an exact 32-bit result reduced modulo 2^32, so the
CPU references and Metal cannot disagree on rounding: the forms are integer.
`S2` is a plain 32-bit value, not a packed pair; the default `OP_SEL_HI2` field
is still required because it is part of the default encoding, but it does not
change the result. The same modifier and source restrictions as the first batch
apply, with three VGPR sources instead of two or three lane sources.

The MSL uses integer helper kernels: each lane is masked out of the dword and
sign-extended by an unsigned multiply with an all-ones mask, the products and
the accumulator are added with wrapping `uint` arithmetic, and no
floating-point operation or conversion is emitted, so Metal math modes cannot
affect the result. The production reference accumulates with wrapping `u32`
operations; the independent interpreter accumulates the exact sum in `i64` and
reduces modulo 2^32, a structurally different evaluation.

## Packed FP16 arithmetic

The third batch adds the five packed binary16 forms. Each half is an IEEE
binary16 value and the operation is the guide's packed result:

| Form | Result in each active lane half | Guide |
| `v_pk_fma_f16` | `S0.f16 * S1.f16 + S2.f16` with a single rounding | p164 |
| `v_pk_add_f16` | `S0.f16 + S1.f16` | p164 |
| `v_pk_mul_f16` | `S0.f16 * S1.f16` | p164 |
| `v_pk_min_f16` | The guide MIN rule on the two halves | p164 |
| `v_pk_max_f16` | The guide MAX rule on the two halves | p164 |

The guide's half-precision mode fields are pinned to round-to-nearest-even
(`MODE[3:2] = 0`) and to allow input and output denormals (`MODE[7:6] = 3`),
per guide 6.4 (printed page 47). `NEG[63:61]` negates the low-half sources and
`NEG_HI[10:8]` the high-half sources; the decoder transports both masks per
source and the lowering applies them before the operation. Infinities, signed
zeros and subnormals are part of the domain. NaN operands and NaN results
(`inf - inf`, `0 * inf`, `inf * 0`) are outside the verified domain: both CPU
references refuse them at the instruction and the Metal kernel is not part of
the verified evidence for those inputs. CLAMP, OP_SEL half swaps, scalar,
inline or literal sources and the FP16 dot and MIX forms remain outside this
batch.

The MSL lowering is integer-only: each half is unpacked into a sign,
significand and exponent, the exact result is formed in 64-bit integers, and a
single round-to-nearest-even step produces the binary16 bits (including
subnormal results and overflow to infinity). No Metal floating-point
operation, conversion or math mode participates, so the result cannot depend on
the Metal fast-math or flush-to-zero settings. The production reference
implements the same operation with its own significand/exponent structure; the
independent interpreter folds exact integer units (2^-48 for values, 2^-96 for
products) in 128-bit arithmetic with a separate rounding routine, and the test
computes expectations from a third exact model.

## Encoding

VOP3P is a 64-bit format. The first word carries the destination in bits 7:0,
the default modifier fields in bits 15:8, the seven-bit opcode in bits 22:16
and the `ENC_VOP3P` identity `110011` in bits 31:26. The second word carries the
three 9-bit source selectors, the two high-half selectors in bits 28:27 and the
three negate bits in bits 31:29. The batch accepts the default element-wise
pairing only:

- `OP_SEL` (bits 13:11) selects the low or high 16-bit operand bits of SRC0,
  SRC1 and SRC2 for the low result half;
- `OP_SEL_HI` (bits 59:60) and `OP_SEL_HI2` (bit 14) select the high result
  half's operand bits for SRC0, SRC1 and SRC2 respectively;
- `CLAMP` (bit 15) saturates the integer add, subtract and multiply-add results
  to their signed or unsigned 16-bit range, and clamps the binary16 results to
  [0.0, 1.0] (guide 6.5, printed page 48);
- `NEG` (bits 63:61) and `NEG_HI` (bits 10:8) negate the selected low and high
  source lanes of the binary16 forms.

The unused SRC2 selection bits of a two-source form are ignored and
canonicalized, so any producer encoding is accepted without changing the
result. The integer forms still refuse the negate bits; CLAMP is refused on the
integer forms whose result has no documented saturating meaning (multiply-low,
minimum, maximum and the shifts).

## Operand limits

Every source and the destination are VGPRs. Two-source forms require the unused
SRC2 field to select inline integer zero, which is what LLVM emits for these
forms; a nonzero SRC2 is refused. The multiply-add forms read a third VGPR.
Scalar registers, inline integers and float constants, literals, `NULL`, trap
and special registers, and the VCC and EXEC halves are all refused. There is no
literal word: the form never takes one, and a selector for a literal is
refused. Inactive lanes keep their old destination values and the forms write
no SCC, VCC or EXEC.

## Modelled results

The result is exact and bit-defined for every accepted operand:

- 16-bit integer addition, subtraction and multiply-add wrap modulo 2^16, and
  the signed and unsigned forms produce identical bits for these operations
  (two's-complement wraparound is the same operation);
- `v_pk_mul_lo_u16` keeps the low 16 bits of each unsigned product;
- the signed minima and maxima use the guide's strict and non-strict orders on
  two's-complement 16-bit lanes; the unsigned forms use unsigned order;
- the shifts use only the low four bits of the matching count half, and the
  arithmetic shift keeps the sign bit.

No floating-point, subnormal, NaN or rounding question arises: these are
integer forms, so the CPU reference and Metal cannot disagree on a rounding
mode.

## Lowering

The MSL emitter selects each operand half with the OP_SEL bits and builds both
result halves with explicit `ushort` arithmetic, packing them back with
`uint(lo) | (uint(hi) << 16)`. Every intermediate is either a `ushort`
(wrapping at 16 bits by the language's unsigned conversion) or an explicit
`uint` operation, so Metal's math modes cannot change the result. With CLAMP,
the integer add, subtract and multiply-add compute the exact result in a wider
integer and saturate it through `xenora_sat_i16`/`xenora_sat_u16`. The signed
minimum and maximum compare `as_type<short>` values and select the original
16-bit operand bits; the arithmetic shift reinterprets the lane as `short`,
shifts, and truncates back to 16 bits. The IR records one `packed.*` operation
per instruction with its decoded operand order and any non-default selection or
clamp fields.

The production reference (`crates/ref`) and the independent interpreter
(`tests/validation/independent_ref.rs`) evaluate each half from the printed
pseudocode with their own structure: the reference uses wrapping `u16`
operations, and the independent interpreter uses explicit per-half word
arithmetic, sign-bit comparisons and a floor division for the arithmetic
shift.

## Evidence and limits

The integer batch is covered by `tests/validation/tests/vop3p_integer.rs`:
96 CPU cases per interpreter across the fourteen forms (lane input in each
source position, packed constants, both shift-count halves, the multiply-add
addend, OP_SEL/OP_SEL_HI selection combinations and CLAMP saturation
boundaries), 48 controlled rejections checked at the same byte offset by the
compiler, the reference and the independent interpreter, and a native Metal
known-answer run. Local readback matched all 96 cases in 78 programs on an
Apple M1 Max with Metal API and shader validation enabled. The dot batch is
covered by `tests/validation/tests/vop3p_dot.rs`: 30 CPU cases per interpreter
(lane data in each of the three sources, packed constants and self-products),
39 controlled rejections, and 30 native Metal readbacks in 30 programs on the
same host. The FP16 batch is covered by `tests/validation/tests/vop3p_f16.rs`:
56 CPU cases per interpreter (lane data in each source position, per-half
NEG/NEG_HI combinations, selection combinations, CLAMP to [0.0, 1.0] with
negative, -0, 2.0 and infinity values, directed infinities, signed zeros,
subnormals and finite extremes, and value sweeps), 30 controlled rejections,
six run-time domain refusals and 56 native Metal readbacks in 56 programs on
the same host. A fourth fixture exercises the selection and clamp fields for
the LLVM three-way comparison, now 1,836 instruction comparisons across 241
forms.

Still outside these batches: the half-float dot product `V_DOT2_F32_F16`,
`V_FMA_MIX*`, scalar, inline or literal sources, Wave64 and SDWA/DPP forms,
and CLAMP on the packed integer forms without a documented saturating
meaning. No Xbox hardware, commercial game
or independent-acceptance claim is made; the local Apple M1 Max readback is
author-run evidence and acceptance remains pending.

## Graphics stages

The translated vertex and pixel stages accept the default-field packed integer
forms (`V_PK_ADD`, `V_PK_SUB`, `V_PK_MIN`, `V_PK_MAX`, `V_PK_MUL_LO_U16`, the
three shifts and the two multiply-adds) and the six integer dot products. The
graphics compiler reuses the compute path's packed expression builders and dot
helper kernels, so the semantics have one implementation, and keeps every value
in a dword SSA slot reinterpreted with `as_type`. The graphics lift now passes non-default `OP_SEL`, `OP_SEL_HI`, `CLAMP` and the
per-half NEG/NEG_HI fields through to the compute expression builders and
helper arguments for the packed integer and binary16 forms; dot products keep
the default-field rule. Malformed field combinations still fail at the
instruction offset.

The native render test `translated_packed_selection_pixel_shader` selects the
high halves of two binary16 constant pairs with `OP_SEL` and checks that the
low result half is 1.0 * 0.5 = 0.5 (128 in the 4x4 RGBA8 target).

The native render test `translated_packed_integer_shader` exercises the path: a
binary16 0.5 pair plus an integer 1024 pair gives 0x3c00 (1.0) in each half
through `V_PK_ADD_I16`, and a `V_DOT2_I32_I16` of packed ones accumulates 2.0;
the export clamps both to white.

`tests/acceptance/tests/v9_vop3p_integer_fixtures.rs` runs both integer fixtures as one headless acceptance case: it replays the per-half and per-element semantics above over the packed constants `0x3c01b2a1` and `0x80017fff`, executes the fixtures on the production reference without a GPU, and reproduces the same images on native Metal with API and shader validation enabled (Apple M1 Max). That evidence promoted the twenty implemented VOP3P integer forms to `fixture verified`; independent review remains pending (#2574).
