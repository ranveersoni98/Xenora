# Binary32 fract and frexp

The translator implements the binary32 fractional-part and free-exponent forms
of AMD RDNA 2 ISA guide §12.8 (printed page 148) on the pinned binary32 round
and denormal modes (§6.4):

| Form | Opcode | Result |
| --- | --- | --- |
| `V_FRACT_F32` | 32 | `D.f = S0 + -floor(S0)`, the DX fractional part |
| `V_FREXP_MANT_F32` | 64 | `D.f = Mantissa(S0)`, the binary significant |
| `V_FREXP_EXP_I32_F32` | 63 | `D.i` = free exponent, zero for zero/infinity/NaN |

## Semantics

The fractional part is the exact residual `x - floor(x)` in [0, 1). For
positive values the residual is exactly representable in binary32; for negative
values it is rounds once to nearest even, and magnitudes at or below 2^-25
therefore give 1.0 (the negative subnormal and tiny-normal range). Integral
inputs, zeros and negative zeros give +0. NaN and infinity produce a NaN result
and are refused.

`V_FREXP_MANT_F32` normalizes the value into [0.5, 1): normal inputs keep the
fraction with exponent field 126, subnormals shift their significand until the
leading bit is explicit, and zeros/infinities pass through (NaN refused).
`V_FREXP_EXP_I32_F32` returns the matching free exponent (floor(log2|x|) + 1)
as a two's-complement 32-bit value, zero for zero, infinity and NaN.

## Implementation and evidence

The compiler uses an integer-only binary32 round-to-nearest-even kernel on the
exact residual (guard/half/sticky, carry and subnormal handling) and
integer-only normalization helpers; no host floating-point conversion
participates. The production reference builds the same bits with a 64-bit
kernel, while the independent interpreter evaluates the residual from an exact
128-bit-scaled value and normalizes with integer-division loops.

`tests/validation/tests/vop1_f32_fract_frexp.rs` checks 72 CPU cases per
interpreter: sixteen 4,096-lane binary32 sweeps per form mixing
binary16-derived values, pseudorandom words and directed fractions around the
residual thresholds, plus directed zero, one, finite-extreme and subnormal
literals. The suite also checks 47 controlled rejections at the same byte
offset and the NaN/infinity rules. Local readback matched all 72 cases in 72
native Metal programs on an Apple M1 Max with Metal API and shader validation
enabled; independent acceptance is pending.

The fixture `vop1-f32-fract-frexp` joins the LLVM three-way comparison, which
now covers 1,920 instruction comparisons across 261 forms with LLVM 23.1.6.

## Graphics stages

The translated vertex and pixel stages accept the binary32 fractional-part and
free-exponent forms with the same integer-only helper block, and the binary16
rounding, saturation, fract and frexp forms with their compute-path helpers.
The native render test `translated_frexp_pixel_shader` interpolates a constant
attribute, exports `frexp_mant(0.3) = 0.6` for red, the free exponent of 0.5
(zero) for green, `fract(0.25) = 0.25` for blue and alpha 1.0, producing the
expected 153/0/64/255 pixels. Binary32 arithmetic remains vertex-only and the
pixel VGPR reservations are unchanged.

## Limits

Wave32 only. NaN payloads for the fractional part and mantissa are outside the
verified domain; SDWA/DPP, Wave64 and the remaining VOP1 forms stay outside.
No Xbox hardware, commercial game or independent-acceptance claim is made.
