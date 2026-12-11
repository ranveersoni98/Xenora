# Half-precision conversions

The translator implements the six VOP1 conversions that turn values between
IEEE binary16 and binary32, from 16-bit integers to binary16, and from binary16
to 16-bit integers (AMD RDNA 2 ISA
Reference Guide, document 70648, §12.8, printed pages 138-139). They are the
scalar companions of the packed binary16 arithmetic documented in
[packed math](packed-math.md), and they share its pinned floating-point modes:
round to nearest, ties to even (`MODE.FP_ROUND = 0`) and denormals allowed
(`MODE.FP_DENORM = 3`), per §6.4 on printed page 47.

| Form | Opcode | Result |
| --- | --- | --- |
| `V_CVT_F32_F16` | 11 | `D.f = (float)S0.f16`, exact, binary16 denormals accepted |
| `V_CVT_F16_F32` | 10 | `D.f16 = flt32_to_flt16(S0.f)`, one round to nearest even, binary16 denormals created |
| `V_CVT_F16_U16` | 80 | `D.f16 = (half)S0.u16`, round to nearest even |
| `V_CVT_F16_I16` | 81 | `D.f16 = (half)S0.i16`, round to nearest even |
| `V_CVT_U16_F16` | 82 | `D.u16 = flt16_to_uint16(S0.f16)`, truncation and saturation |
| `V_CVT_I16_F16` | 83 | `D.i16 = flt16_to_int16(S0.f16)`, truncation and saturation |

## Encoding and operand domain

VOP1 e32 encodes the destination in VDST[24:17], the opcode in OP[16:9] and the
source in SRC0[8:0] (§13.3.2, printed page 249). The source domain is narrowed
the same way as the binary32 forms: a VGPR, a normal SGPR (0-105), `vcc_lo`
(106), `vcc_hi` (107), `m0` (124), NULL (125), one literal word (255) or, for
the float-source forms, one of the inline floats 240-248. A binary16 source
reads the binary16 pattern of the inline constant (0x3800 for `+0.5`,
0x3118 for `1/(2*pi)`, guide Table 20); a binary32 source reads the binary32
pattern. Integer inline constants are refused for the two binary16/binary32
conversions because the guide does not say how a float operation reads them.
TTMP0-15 are privileged trap-handler temporaries and are rejected; the
exec and special selectors stay unsupported. The integer-to-half forms accept
inline integers and literals and read the low 16 bits of the source.

The 16-bit destination forms write the binary16 result into the low 16 bits of
the destination VGPR. The guide does not state what happens to the upper 16
bits, so the translator zero-extends the result, which is the behavior every
reference and test in this repository implements and documents as a pinned
contract rather than a hardware claim. A shader that reads the upper half of a
half-precision destination is therefore outside the verified contract.

## Exact conversion kernels

All four conversions are integer-only, both in the compiler's MSL and in the
two CPU references, so Metal's fast-math modes cannot change them.

- **binary16 to binary32** decomposes the sign, the 5-bit exponent and the
  10-bit significand. Zeros, infinities and normals map by exponent rebasing;
  subnormals are normalized by shifting the significand until bit 10 is set and
  decrementing the exponent from -14. Every finite binary16 value is exactly
  representable in binary32, so this path rounds nothing.
- **binary32 to binary16** keeps the 24-bit significand and rounds it to 11
  bits. The significand is shifted right by the difference between the value's
  weight and the binary16 quantum, and a guard/sticky decision rounds to
  nearest even. Results below 2^-14 are rounded as subnormals against the
  quantum 2^-24, and a carry out of the largest finite binary16 significand
  turns into infinity. The overflow boundary is therefore the IEEE midpoint
  65520: values from 65520 upwards (including 65535 and the largest finite
  binary32) become infinity, while 65519 still rounds to 65504.
- **16-bit integers to binary16** use the same rounding kernel with an exact
  magnitude and exponent zero. All 65,536 unsigned and signed values are in the
  verified domain; `65535` rounds to infinity, `65504` is exact and `-32768` is
  exactly representable.
- **binary16 to 16-bit integers** decode the exact binary16 magnitude and
  shift it toward zero, discarding the fractional bits (truncation, as the
  guide states for opcodes 82 and 83), then saturate to 0..65535 or
  -32768..32767. Infinities saturate to the range limits, FP16 denormals are
  accepted and truncate to zero, and negative values convert to zero for the
  unsigned form. The signed result is the low 16 two's-complement bits and is
  zero-extended into the dword like the other half-destination forms.

NaN operands and NaN results are outside the verified domain: both CPU
references stop execution at the converting instruction, and the compiler still
translates it. The MSL kernels canonicalize a NaN source to the quiet NaN
`0x7e00` for the float results and to zero for the integer results, matching the
guide's silence on payload propagation without claiming it. Infinities, signed
zeros and binary16 subnormals are in the domain.

## VOP2 binary16 arithmetic

The VOP2 forms `V_ADD_F16` (50), `V_SUB_F16` (51), `V_SUBREV_F16` (52),
`V_MUL_F16` (53), `V_MIN_F16` (58) and `V_MAX_F16` (57) operate on the low
binary16 halves of SRC0 and VSRC1 and zero-extend the result into VDST. VSRC1
is a VGPR; SRC0 may be a VGPR, a normal SGPR, `vcc_lo` or one literal, while
integer inline constants are refused because the guide does not define how a
float form reads them. Add/subtract/multiply use the exact binary16 kernels with
one round-to-nearest-even step and denormals allowed; `V_FMAC_F16` reads the old
destination as the addend and rounds once; minimum and maximum use the guide's
signed-zero rules. NaN sources and NaN results are outside the
verified domain and are refused by both CPU references. The hardware round and
denormal modes are the pinned §6.4 values.

The validation suite extends `tests/validation/tests/vop3p_f16.rs` with 56
VOP2 cases per interpreter (six forms against eight directed binary16 constants
over 4,096-lane sweeps; NaN patterns are replaced by infinity) so the same exact
oracle covers the packed and per-lane forms. The fixture `vop2-f16` joins the
LLVM three-way comparison, which now covers 1,937 instruction comparisons
across 267 forms with LLVM 23.1.6. Local Metal readback matched all 104
f16-suite cases in 104 programs on an Apple M1 Max. The acceptance suite
`tests/acceptance/tests/v9_vop2_fixtures.rs` replays `vop2-f16` and
`vop2-pkrtz` with hand-derived low-half words, and passes on the CPU reference
and on native Metal with API and shader validation.

The translated graphics stages accept the VOP2 binary16 arithmetic forms and the
VOP3 `_e64` add/subtract/reversed-subtract/multiply/minimum/maximum/
fused-accumulate, power-of-two scaling encodings and the three-source
`V_FMA_F16`, for both vertex and pixel stages. The
native render tests `translated_f16_alu_pixel_shader` and
`translated_vop3_f16_pixel_shader` and `translated_vop3_fma_pixel_shader` round
an interpolated 0.25 to binary16, compute `0.25 * 0.5 + 0.5 = 0.625` with the
VOP2/VOP3 `V_FMAC_F16` and the three-source `V_FMA_F16`, widen the result and
check the expected 159/159/159/255 pixels. `translated_vop3_ldexp_pixel_shader`
scales an interpolated 0.25 by `2^1` and checks 128/128/128/255.
`translated_vop3_max_pixel_shader` checks max2 = 0.5 and max3 = 1.0
(128 and 255).

## Packed round-toward-zero conversion

`V_CVT_PKRTZ_F16_F32` (47) converts two binary32 sources to packed binary16 and
always rounds toward zero, ignoring the hardware round mode (guide 12.7,
printed page 135). SRC0 accepts a VGPR, normal SGPR, `vcc_lo` or one literal;
VSRC1 is a VGPR. The low half of the destination is SRC0's converted value and
the high half VSRC1's. Binary32 subnormals convert to signed zero, finite
values truncate their significand (or shift for binary16 subnormals), values
from 65536 upward become infinity and the 65520 midpoint truncates to 65504.
NaN inputs are outside the verified domain and are refused.

The compiler uses one integer-only RTZ kernel and packs both results; the
production and independent references keep separate implementations. The suite
`tests/validation/tests/vop2_pkrtz.rs` runs 21 CPU cases per interpreter
(directed boundaries, binary16-derived and pseudorandom sweeps against eight
constants, and literal sources), 20 controlled rejections and the NaN
refusals; native Metal matched all 21 cases in 21 programs on an Apple M1 Max.
The fixture `vop2-pkrtz` joins the LLVM three-way comparison, now 1,950
comparisons across 269 forms.

## VOP3 binary16 arithmetic

The VOP3 encodings of `V_ADD_F16` (306), `V_SUB_F16` (307), `V_SUBREV_F16`
(308), `V_MUL_F16` (309), `V_FMAC_F16` (310), `V_MAX_F16` (313), `V_MIN_F16`
(314) and the three-source `V_FMA_F16` (843) accept the narrowed VOP3 source domain (VGPR,
normal SGPR, `vcc_lo` or one literal) and the default modifier fields: ABS/NEG
clear, no OP_SEL, no CLAMP, no OMOD and SRC2 inline zero. They lower through
the same exact binary16 kernels as the VOP2 forms and zero-extend the 16-bit
result; the decoder swaps the reversed form's sources once so the lifting keeps
a single operand order while the assembly keeps the encoded order. The VOP3
fused accumulate form reads the old destination as the addend, and the
three-source form takes SRC2 as its addend; all round once.

The suite extends to 176 CPU cases per interpreter (64 VOP3 cases across
add/subtract/reversed-subtract/multiply, minimum, maximum, the fused accumulate
and the three-source fused multiply-add against directed constants) and 176
native Metal cases in 120 programs on an Apple M1 Max. The fixture `vop3-f16`
joins the LLVM three-way comparison, now 1,974 comparisons across 277 forms.

## Bitwise binary16 pack

`V_PACK_B32_F16` (785) is a VOP3 bitwise pack, not a conversion: the low 16 bits
of SRC0 become bits 15:0 of the 32-bit destination and the low 16 bits of SRC1
become bits 31:16, with the default modifier fields only. Both interpreters
reproduce the bit pattern exactly and the compiler emits a mask/shift
expression without any binary16 kernel. The translated graphics stages accept
the form too; the render test `translated_vop3_pack_pixel_shader` packs
f16(0.25) and f16(0.5) and exports both halves (64 and 128). The suite extends to 184 CPU cases per
interpreter (72 VOP3 cases) and 184 native Metal cases in 128 programs; the
fixture and three-way comparison reach 1,976 comparisons across 278 forms.

## Binary16 power-of-two scaling

`V_LDEXP_F16` (315) scales a binary16 value by `2^S1`, where the low half of
SRC1 is read as a signed 16-bit integer exponent. The VOP3 encoding uses two
narrowed sources, a 16-bit VGPR destination and the default modifier fields.
Zero and infinity pass through with their sign; finite results normalise by
shifting the significand, overflow above the finite range becomes infinity, and
a subnormal result rounds to nearest-even only when the shift drops bits. NaN
sources are outside the verified domain and are refused.

The suite extends to 196 CPU cases per interpreter (84 VOP3 cases) and 196
native Metal cases in 140 programs on an Apple M1 Max; the fixture and
three-way comparison reach 1,979 comparisons across 279 forms.

## Three-source minimum and maximum

`V_MIN3_F16` (849) and `V_MAX3_F16` (852) reduce three narrowed binary16 values
with the same comparison and signed-zero rules as the pairwise minimum and
maximum; the compiler chains the exact kernels
`min(min(S0, S1), S2)`/`max(max(S0, S1), S2)` and zero-extends the result.
The translated graphics stages accept both forms through the same nested
expressions; the native render test `translated_vop3_min3_pixel_shader`
computes min(0.25, 1.0, 0.5) = 0.25 and checks 64/64/64/255 pixels.

The suite extends to 212 CPU cases per interpreter (100 VOP3 cases) and 212
native Metal cases in 156 programs; the fixture and three-way comparison reach
1,983 comparisons across 281 forms.

## Three-source median

`V_MED3_F16` (855) returns the middle of three narrowed binary16 values: the
maximum of the two values that are not the overall maximum. The compiler uses
a dedicated helper built on the exact minimum/maximum kernels, so signed zeros
and infinities follow the same rules as the pairwise forms; NaN stays outside
the verified domain. The translated graphics stages accept the form through the
same helper, and the render test `translated_vop3_med3_pixel_shader` computes
med3(0.25, 1.0, 0.5) = 0.5 (128 pixels).

The suite extends to 220 CPU cases per interpreter (108 VOP3 cases) and 220
native Metal cases in 164 programs; the fixture and three-way comparison reach
1,985 comparisons across 282 forms.

The compute fixture `vop3-f16` combines all 13 operation results with wrapping
32-bit addition. The operand setup keeps the add and subtract destinations
live through the final store. The fixture readback tests in
`tests/validation/tests/vop3p_f16.rs` compare both CPU references and native
Metal against independently computed expected values for all 36,866 binary16
encodings with magnitude at most 8. Omitting any one of the 13 terms changes
the expected output for at least one of 12 directed inputs.

## VOP3 conversion encodings

`V_CVT_F32_F16` (395), `V_CVT_F16_F32` (394) and the four binary16/integer
conversions (464–467) also decode in the VOP3 `_e64` encodings with one VGPR
source and default modifier fields. They reuse the exact VOP1 conversion
kernels. Seven binary16 rounding, fract and frexp forms (473–479) use the same
bounded unary rule. SGPR and literal sources remain unsupported in these VOP3
encodings. The conversion and rounding suites exercise both encodings against
independent expectations on CPU and native Metal. Local verification passed
204 conversion cases in each CPU reference and 204 native Metal cases across
108 programs, plus 285 rounding/fract/frexp cases in each reference and 285
native Metal cases across 173 programs. Native readback on an Apple M1 Max
with API and shader validation enabled is class A. The translated graphics
fixtures also passed their binary16 rounding and narrow/widen readback checks
on that host. The focused three-way LLVM comparison covers all 17 new unary
forms. Independent acceptance remains pending.

## Graphics stages

The translated vertex and pixel stages accept the three half-precision
conversions (`V_CVT_F32_F16`, `V_CVT_F16_F32`, `V_CVT_OFF_F32_I4`) and the
default-field packed forms `V_PK_ADD_F16`, `V_PK_MUL_F16`, `V_PK_MIN_F16`,
`V_PK_MAX_F16` and `V_PK_FMA_F16`. The graphics compiler reuses the same
integer-only helper block as the compute path and keeps every value in a
float-typed SSA slot, reinterpreting packed dwords with `as_type` so no host
floating-point operation participates. Only the default `OP_SEL`/`OP_SEL_HI`
pairing (low halves selected, SRC2 high default), no clamp and no per-half
negate are accepted; other field encodings fail at the instruction offset rather
than being ignored. The synthetic ABI still supports one position buffer, one
color buffer, one PARAM0 attribute and one RGBA8 target.

The native render test `translated_half_precision_shader` draws a triangle
through the converted pipeline: the vertex stage rounds each color component to
binary16, multiplies by 0.5 in the packed form and widens the result, the pixel
stage rounds the interpolated parameter to binary16, multiplies by 2.0 and
widens it for the color export. The expected 77/77/77/255 pixel follows from the
exact binary16 model and the RGBA8 rounding, not from the translated shader
itself.

## Evidence and limits

`tests/validation/tests/vop1_f16_conversions.rs` checks 108 CPU cases per
interpreter: exhaustive 16-bit input sweeps split into bounded 4,096-lane
programs (all binary16 patterns for `V_CVT_F32_F16` and the two integer
conversions, all binary32 sweep words for `V_CVT_F16_F32`, and all 65,536
unsigned and signed integers), directed overflow, subnormal, saturation and
infinity boundaries, and literal sources. An independent
exact integer model produces the expectations, and the production reference and
the independent interpreter both keep their own conversion code. The suite also
checks 74 controlled rejections at the same byte offset and the NaN run-time
refusals. Local readback matched all 108 cases in 108 native Metal programs on
an Apple M1 Max with Metal API and shader validation enabled; independent
acceptance is pending.

The fixture `vop1-f16-conversions` joins the LLVM three-way comparison, which now
covers 1,863 instruction comparisons across 247 forms with LLVM 23.1.6. The
acceptance suite `tests/acceptance/tests/v9_vop1_fixtures.rs` replays that
fixture and `vop1-half-rounding-cover.s` with hand-derived binary16 words, and
passes on the CPU reference and on native Metal with API and shader validation
(Apple M1 Max). It covers the four rounding forms, both packed saturations, the
fractional part and the frexp mantissa and exponent.

Still outside the graphics stages: the integer conversions, the packed integer
and dot forms, non-default packed fields and sampling beside the half math.
Still outside this batch overall: the normalized conversions
`V_CVT_NORM_{I16,U16}_F16` (their scaling and rounding contract is not pinned by
the guide), `V_CVT_F16_F64`, SDWA and DPP, Wave64, and the upper 16 bits of a
half-precision destination. No Xbox hardware, commercial game or
independent-acceptance claim is made.
