# Binary16 rounding and packed saturation

The translator implements the four VOP1 binary16 rounding-to-integral forms and
the packed 16-to-8-bit saturation of AMD RDNA 2 ISA guide §12.8 (printed pages
147-149), on the pinned binary16 round and denormal modes (§6.4).

| Form | Opcode | Result |
| --- | --- | --- |
| `V_TRUNC_F16` | 93 | `D.f16 = trunc(S0.f16)`, toward zero |
| `V_FLOOR_F16` | 91 | `D.f16 = floor(S0.f16)`, toward -infinity |
| `V_CEIL_F16` | 92 | `D.f16 = ceil(S0.f16)`, toward +infinity |
| `V_RNDNE_F16` | 94 | `D.f16` = round to nearest, ties to even |
| `V_SAT_PK_U8_I16` | 98 | `D.u32 = {16'b0, sat8(S0[31:16]), sat8(S0[15:0])}` |
| `V_FRACT_F16` | 95 | `D.f16 = S0 + -floor(S0)`, the DX fractional part |
| `V_FREXP_MANT_F16` | 89 | `D.f16 = Mantissa(S0)`, the binary significant |
| `V_FREXP_EXP_I16_F16` | 90 | `D.i16` = free exponent, zero for zero/infinity/NaN |

## Semantics

Every binary16 value at or above 1024 is already integral, so it passes
through unchanged. Smaller values are decomposed into an integral part and a
fraction; the four modes then pick the integral part, round the magnitude down
or up according to the sign, or round the magnitude with a guard/half/sticky
tie-to-even decision. The result is encoded exactly (integral results are at
most 2048 in magnitude and are representable in binary16), and a zero result
keeps the input sign for truncation, ceiling and round-to-nearest-even while
flooring a negative fraction gives -1 and flooring a positive one gives +0.
Zeros and subnormals are handled directly: truncation or nearest-even of a
subnormal is a signed zero, its ceiling is 1.0, and its floor is 0 or -1 by
sign. Infinities pass through; NaN inputs are outside the verified domain and
are refused by both CPU references.

`V_SAT_PK_U8_I16` reads the source as two packed signed 16-bit lanes, clamps
each to [-128, 127] and stores the clamped byte in the low 16 bits of the
destination, with the upper half zero-extended. Every 32-bit input is in the
verified domain.

`V_FRACT_F16` is the DX fractional rule: the exact residual `x - floor(x)` in
[0, 1), rounded once to binary16. Negative inputs therefore give a positive
fraction, negative subnormals round to 1.0, and zero gives +0. NaN and
infinity produce a NaN result and are refused.

`V_FREXP_MANT_F16` normalizes the value into [0.5, 1): normal inputs keep the
fraction with exponent field 14, subnormals shift their significand until the
leading bit is explicit, and zeros/infinities pass through (NaN refused).
`V_FREXP_EXP_I16_F16` returns the matching free exponent (floor(log2|x|) + 1)
as the low 16 two's-complement bits, zero for zero, infinity and NaN.

## Implementation and evidence

The compiler evaluates both forms with integer-only helpers: the rounding modes
decode the binary16 sign, exponent and fraction and rebuild the result bits from
an integral magnitude and sign, and the packed saturation is an inline signed
clamp. The production reference uses the same mathematical contract and the
independent interpreter derives the result from an exact rational value over a
power-of-two denominator with integer floor/ceil division, so the two CPU
references do not share an implementation.

`tests/validation/tests/vop1_half_rounding.rs` checks 173 CPU cases per
interpreter: an exhaustive 65,536-pattern sweep for each rounding form split
into bounded programs (NaN patterns replaced by infinity and refused
separately), directed zero, infinity and boundary literals, pseudorandom and
directed packed-saturation words, and 67 controlled rejections at the same byte
offset. Local readback matched all 173 cases in 173 native Metal programs on an
Apple M1 Max with Metal API and shader validation enabled; independent
acceptance is pending.

The fixture `vop1-half-rounding` joins the LLVM three-way comparison, which now
covers 1,910 instruction comparisons across 258 forms with LLVM 23.1.6.

## Limits

Wave32 only. NaN inputs, SDWA/DPP, Wave64 and the other VOP1 forms are outside.
The fract/frexp forms are not part of this batch; their scaling and rounding
contract is documented separately when implemented. No Xbox hardware,
commercial game or independent-acceptance claim is made.
