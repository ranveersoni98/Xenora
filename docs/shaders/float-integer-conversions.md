# Binary32 and integer conversions

The translator implements three VOP1 conversion forms that move values between
binary32 and integer representations (AMD RDNA 2 ISA Reference Guide, document
70648, §12.8, printed pages 138-139):

| Form | Opcode | Result |
| --- | --- | --- |
| `V_CVT_U32_F32` | 7 | `D.u = (unsigned)S0.f`, truncation, saturation, NaN to zero |
| `V_CVT_I32_F32` | 8 | `D.i = (int)S0.f`, truncation, saturation, NaN to zero |
| `V_CVT_OFF_F32_I4` | 14 | `D.f` = the printed exact 4-bit offset table |

## Semantics

The guide states for opcodes 7 and 8 that out-of-range floating-point values,
including infinity, saturate and that NaN is converted to zero. The conversion
truncates toward zero, so positive values below one and negative values above
-1 produce zero, and binary32 subnormals truncate to zero. The saturated limits
are 0..4294967295 for the unsigned form and -2147483648..2147483647 for the
signed form; the result is the full 32-bit VGPR.

`V_CVT_OFF_F32_I4` reads the signed low nibble of SRC0 (`S0[3:0]`) and returns
the printed table below in steps of 0.0625. Every value is exactly
representable in binary32, so the conversion is a constant lookup with no
rounding.

| Nibble | Value | Nibble | Value |
| --- | --- | --- | --- |
| 0 | +0.0000 | 8 | -0.5000 |
| 1 | +0.0625 | 9 | -0.4375 |
| 2 | +0.1250 | 10 | -0.3750 |
| 3 | +0.1875 | 11 | -0.3125 |
| 4 | +0.2500 | 12 | -0.2500 |
| 5 | +0.3125 | 13 | -0.1875 |
| 6 | +0.3750 | 14 | -0.1250 |
| 7 | +0.4375 | 15 | -0.0625 |

## Encoding and operand domain

VOP1 e32 places the destination in VDST[24:17], the opcode in OP[16:9] and the
source in SRC0[8:0] (§13.3.2, printed page 249). The two binary32-source forms
use the narrowed float source domain: a VGPR, a normal SGPR, `vcc_lo` or one
literal, with integer inline constants refused because the guide does not say
how a float operation reads them. The 4-bit form treats its source as an
integer, so inline integers and literals are accepted; the upper 28 bits are
ignored.

## Implementation and evidence

The compiler lowers the two integer conversions to integer-only MSL helpers
that decode the binary32 sign, exponent and significand, truncate toward zero
and saturate, with an explicit guard for values whose weight is at or beyond the
signed or unsigned limit so no shift can leave the 64-bit intermediate. The
4-bit form lowers to an exact integer-built binary32 constant (sign, exponent
and fraction assembled from the magnitude) rather than a float table. The
production reference uses host casts, whose documented Rust behavior is exactly
truncate-saturate with NaN to zero, and the independent interpreter derives the
same values from integer shifts and clamps without host float arithmetic.

`tests/validation/tests/vop1_float_int_conversions.rs` checks 61 CPU cases per
interpreter: sixteen 4,096-lane binary32 pattern sweeps per integer form that
mix all exponent ranges, both signs, subnormals, infinities and NaNs with
values around the saturation boundaries; directed literal boundary cases;
and the exhaustive 4-bit table with varied upper bits. An exact binary64 model
of the binary32 input produces the expectations. The suite also checks 43
controlled rejections at the same byte offset. Local readback matched all 61
cases in 61 native Metal programs on an Apple M1 Max with Metal API and shader
validation enabled; independent acceptance is pending.

The fixture `vop1-int-conversions` joins the LLVM three-way comparison, which now
covers 1,886 instruction comparisons across 250 forms with LLVM 23.1.6.

## Graphics stages

The translated vertex and pixel stages accept the VOP1 unary operations the
compute path implements: `V_NOT_B32`, `V_BFREV_B32`, `V_FFBH_U32`,
`V_FFBL_B32`, `V_FFBH_I32`, the binary32 rounding forms (`V_TRUNC_F32`,
`V_CEIL_F32`, `V_RNDNE_F32`, `V_FLOOR_F32`), all integer/binary32 and half
conversions, and the VOP2 integer/bitwise operations (add/subtract without
carry, the bitwise forms, shifts and the 24-bit multiplies). The graphics
compiler shares the compute path's unary and binary expression builders, so the
semantics have one implementation, and keeps every value in a dword SSA slot
reinterpreted with `as_type`. Binary32 arithmetic remains vertex-only.

The native render test `translated_integer_pixel_shader` exercises the path: the
pixel stage flips the sign bit of an interpolated 0.5 attribute with `V_XOR_B32`
(exporting -0.5, which clamps to zero), converts the integer constant 1 to
binary32 with `V_CVT_F32_I32` for the green channel, and passes the blue 0.25
and alpha 1.0 through, producing the expected 0/255/64/255 pixels.

## Limits

The declared VOP1 and default-field VOP3 encodings of `V_CVT_RPI_I32_F32`
(round to nearest with ties toward positive infinity) and `V_CVT_FLR_I32_F32`
(round toward negative infinity) share the bounded signed 32-bit saturation
and NaN-to-zero conversion policy described above.

Wave32 only. SDWA, DPP, Wave64, the 64-bit and normalized conversions and the
exception-flag behavior of the CLAMP bit remain outside the bounded model.
The translator does not model floating-point exception flags. No Xbox hardware,
commercial game or independent-acceptance claim is made.

`tests/acceptance/tests/v9_convert_fixtures.rs` runs both conversion fixtures as one headless acceptance case: it replays truncation with saturation and the NaN-to-zero rule, the signed 4-bit offset table, integer-to-float round-to-nearest-even and the byte-3 partial-EXEC replacement, executes the fixtures on the production reference without a GPU, and reproduces the same images on native Metal with API and shader validation enabled (Apple M1 Max). That evidence promoted nine VOP1 conversion forms to `fixture verified`; independent review remains pending (#2578).
