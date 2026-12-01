# Synthetic compute lowering

The compiler accepts explicitly tagged raw gfx1030 code up to 1,024 bytes and requires a whole number of 32-bit words. The verifier checks source initialization, exact resource slots and address operands, immutability of VGPR 0, memory ordering, one completed output store and program termination. Lane-local fixtures keep VGPR 0 reserved for resource indexing. The bounded multi-word and atomic forms may read its immutable lane-index value in address arithmetic, but still cannot overwrite it; the verifier exposes it explicitly as a lane-index IR value in that subset.

Verification maps each initialized register to its latest typed temporary. Reads after a load require a load wait. Because generated memory accesses are synchronous expressions within a thread and buffers are disjoint, waits can be discharged during verification. Metal completion is still required before host readback. Lane-local store and load aliases are excluded by the original [fixture ABI](../adr/0003-demo-memory-model.md); indexed multi-word stores and atomics instead use the shared-memory disjointness proof of [ADR 0005](../adr/0005-mubuf-shared-output-memory.md). The output buffer uses Metal index 1 and the read-only input uses index 0.

Sub-dword MUBUF forms use explicit width operations on the lane word: unsigned forms mask the low byte or halfword, signed forms OR the sign extension bits after testing the subword sign bit, and byte/halfword stores read the poison-initialized output word and replace only the covered low bits. These expressions depend on the lane-isolated address being exactly lane times four. They are not a general unaligned-memory lowering.


Apple documents `uint`, device address space and the scalar compute grid-position attribute used here. These MSL language features are class B (CLAIM-MSL-COMPUTE-TYPES). [Metal Shading Language Specification](https://developer.apple.com/metal/Metal-Shading-Language-Specification.pdf)

The integer emitter uses unsigned addition, bitwise logic, and shifts. Scalar moves and compares are evaluated at translation time using known SGPR initializers. Forward branches must target instruction boundaries. Conditional branches require known scalar condition code (SCC), execution mask (EXEC), or vector condition code (VCC) state. Wave32 zero checks read the low halves of EXEC and VCC. Known partial EXEC masks merge each vector result with the initialized destination according to the logical lane number, computed from the grid index modulo 32. Empty EXEC suppresses vector arithmetic and moves. Reachable vector memory operations require a full mask. The IR records the statically selected path. Scalar values can originate only from constants and initialized SGPRs, and SGPR 0–7 remain reserved for synthetic descriptors. The generated kernel contains only the selected scalar branch path. The partial-mask merge uses a per-invocation selection from two vector values.

Twelve VOP2 integer forms from the semantic registry lower through one typed template per declared operation (`VectorBinary`), not per opcode: wrapping `uint` add, subtract and XNOR; `min`/`max` on `uint`, or on `as_type<int>` for the signed forms; and the 24-bit multiplies, which first sign-extend bit 23 with `as_type<int>(x << 8u) >> 8` (or mask to 24 bits for the unsigned forms), then take the low word as a wrapping `uint` product or the high word with MSL `mulhi`. `v_subrev_nc_u32` declares reversed sources, so the translator swaps them. A wave-uniform SRC0 (an SGPR, inline integer or literal) becomes a constant operand, while the lane's VGPRs stay runtime values; `vcc_lo` as SRC0 uses the lane-derived compare mask when a VOPC produced it. These forms are refused inside code skipped by a runtime `s_cbranch_vccz`, as both interpreters refuse them.

Fourteen VOP3P forms lower through a packed-16-bit template (`VectorPacked`): unsigned 16-bit addition, subtraction and min/max, signed 16-bit addition, subtraction, min/max, signed and unsigned multiply-add, the low-half unsigned multiply, and the three reversed shifts. Each result half is computed from the source half selected by OP_SEL/OP_SEL_HI with explicit `ushort` or `uint` operations and packed back with `uint(lo) | (uint(hi) << 16)`; the shifts read their per-half counts from S0[3:0] and S0[19:16] and shift S1. The CLAMP field saturates the add, subtract and multiply-add results through `xenora_sat_i16`/`xenora_sat_u16`; other integer forms refuse it. The signed min/max compare `as_type<short>` lanes and select the original 16-bit bits, and the arithmetic shift reinterprets the lane as `short`, shifts and truncates. Wrapping at 16 bits is the language's unsigned conversion, so no Metal math mode affects the result ([packed math](packed-math.md)).

Five VOP3P packed binary16 forms (`v_pk_fma_f16`, `v_pk_add_f16`, `v_pk_mul_f16`, `v_pk_min_f16`, `v_pk_max_f16`) lower through integer-only MSL kernels (`F16_HELPERS`): each half's sign, significand and exponent are unpacked, the exact result is formed in 64-bit integers, and one round-to-nearest-even step writes the binary16 bits, including subnormal results and overflow to infinity. The pinned guide modes are round-to-nearest-even and allow-denormals; the OP_SEL/OP_SEL_HI selection picks each operand half, the per-half NEG/NEG_HI modifiers are applied by flipping the sign bit before the operation, and CLAMP lowers to `xenora_f16_clamp01` through the guide MIN/MAX rules. No Metal floating-point operation or conversion is emitted, so the result cannot depend on fast-math or flush-to-zero settings ([packed math](packed-math.md)).

Five VOP3P packed binary16 forms (`v_pk_fma_f16`, `v_pk_add_f16`, `v_pk_mul_f16`, `v_pk_min_f16`, `v_pk_max_f16`) lower through integer-only MSL kernels: each half's sign, significand and exponent are unpacked, the exact result is formed in 64-bit integers, and one round-to-nearest-even step writes the binary16 bits, including subnormal results and overflow to infinity. The pinned guide modes are round-to-nearest-even and allow-denormals; the OP_SEL/OP_SEL_HI selection picks each operand half, the per-half NEG/NEG_HI modifiers are applied by flipping the sign bit before the operation, and CLAMP lowers to `xenora_f16_clamp01` through the guide MIN/MAX rules. No Metal floating-point operation or conversion is emitted, so the result cannot depend on fast-math or flush-to-zero settings ([packed math](packed-math.md)).

The binary32 rounding forms (`v_trunc_f32`, `v_ceil_f32`, `v_rndne_f32`, `v_floor_f32`) run on any lane value, but their MSL uses only unsigned integer operations on the register bits, so Metal math modes cannot flush subnormals or rewrite NaNs ([vector unary](vector-unary.md)). The integer to binary32 conversions (`v_cvt_f32_i32`, `v_cvt_f32_u32`, `v_cvt_f32_ubyte0`-`3`) likewise build the binary32 bits with integer operations and `clz`, rounding to nearest even in integer arithmetic, so no Metal float conversion or rounding mode is involved. The float addition and multiplication subset accepts addition and multiplication only when every possible operand is a positive normal binary32 value and the exact result is itself representable as a normal binary32 value. A known-bit analysis propagates the effect of masks and XOR. It enumerates up to two candidate bit patterns per operand, proves the result for each pair, and retains at most two unique results for an ensuing operation. No rounding mode, signed-zero behavior, subnormal mode, NaN handling or infinity policy is required for this restricted domain. Unknown or inexact cases fail verification.

The generated MSL uses unsigned words for register bits and `as_type` for reinterpretation at individual float operations. It disables contraction and reassociation for these kernels. The compiler tests compare all three fixture outputs against tracked IR and MSL goldens. The [native demonstration](../../scripts/demo.sh) checks executed results.

The binary16 kernels are emitted as dependency blocks and only the blocks an operation needs are appended: classification and the round-to-nearest-even kernel, the exact arithmetic forms, the packed templates, the binary16/binary32 and binary16/integer conversions, and the 16-bit integer to binary16 conversions. The classification block is shared and emitted once. On the tracked fixtures this shrinks the generated MSL from 14,572 to 6,611 bytes for a conversion-only shader and from 14,353 to 10,875 bytes for a packed binary16 shader; compiler tests pin the absence of unneeded helpers and bound the fixture sizes. Local Metal command-line compile medians were unchanged within run noise, so no compile-time speedup is claimed ([half-precision conversions](half-precision.md)).

The six VOP1 half-precision conversions (`v_cvt_f32_f16`, `v_cvt_f16_f32`, `v_cvt_f16_u16`, `v_cvt_f16_i16`, `v_cvt_u16_f16`, `v_cvt_i16_f16`), the binary32/integer conversions (`v_cvt_u32_f32`, `v_cvt_i32_f32`, `v_cvt_off_f32_i4`) and the remaining integer conversions lower to integer-only kernels that read and write the raw bit patterns: exact exponent/significand rebasing, one guard/sticky round-to-nearest-even step, truncation and saturation with the guide's NaN-to-zero rule, and the exact 4-bit offset table. No host float conversion participates, and NaN inputs are refused where the guide leaves them outside the verified domain ([half-precision conversions](half-precision.md), [binary32 and integer conversions](float-integer-conversions.md)).

The translated vertex and pixel stages share the same unary, binary and packed expression builders and the same helper blocks as the compute kernel: they accept the VOP1 unary operations, the VOP2 integer/bitwise operations, the half-precision conversions and the packed binary16, packed integer and dot forms with default fields, keeping every value in a dword temporary reinterpreted with `as_type`. Binary32 arithmetic remains vertex-only, pixel VGPRs 0 and 1 stay reserved, and non-default selection, clamp or negate fields fail at the instruction offset rather than being ignored ([interfaces](../interfaces.md#translated-offscreen-stages)).

The four binary16 rounding-to-integral forms (`v_trunc_f16`, `v_floor_f16`,
`v_ceil_f16`, `v_rndne_f16`) lower to one integer-only helper that decodes the
sign, exponent and fraction, computes the integral magnitude for the selected
mode with a guard/half/sticky tie decision, and re-encodes the result bits with
sign-preserving zero. The packed saturation `v_sat_pk_u8_i16` is an inline
signed clamp of each packed lane to [-128, 127] with byte packing. Neither form
emits a host floating-point conversion ([binary16 rounding and packed saturation](half-rounding-and-packing.md)).

The binary16 fractional-part and free-exponent forms use one integer-only
helper block: `v_fract_f16` forms the exact residual from the binary fields and
rounds it once through the shared binary16 kernel, `v_frexp_mant_f16` shifts the
significand into [0.5, 1) (passing zeros and infinities through), and
`v_frexp_exp_i16_f16` returns the normalized exponent as the low 16
two's-complement bits (zero for zero, infinity and NaN). No host
floating-point operation participates ([binary16 rounding and packed saturation](half-rounding-and-packing.md)).

The binary32 fractional-part and free-exponent forms use one integer-only
helper block: `v_fract_f32` forms the exact residual and rounds it once through
a binary32 round-to-nearest-even kernel (carry and subnormal handling included),
`v_frexp_mant_f32` shifts the significand into [0.5, 1) (passing zeros and
infinities through), and `v_frexp_exp_i32_f32` returns the normalized exponent
as a two's-complement 32-bit value with zero for zero, infinity and NaN. No host
floating-point operation participates ([binary32 fract and frexp](f32-fract-frexp.md)).

The VOP2 binary16 arithmetic forms (`v_add_f16`, `v_sub_f16`, `v_subrev_f16`,
`v_mul_f16`, `v_min_f16`, `v_max_f16`) mask each source to its low 16 bits and
call the shared exact binary16 add/multiply/minimum/maximum kernels; subtraction
negates the second half before the add. The result stays in a dword temporary
with the upper half zero, so the destination is zero-extended without a host
floating-point conversion ([half-precision conversions](half-precision.md)).

The translated graphics stages also accept the VOP2 binary16 arithmetic and
fused accumulate forms: they mask the sources to the low 16 bits, use the same
exact binary16 add/multiply/minimum/maximum kernels, read the old destination
for `v_fmac_f16`, and keep the 16-bit result zero-extended in a dword temporary
([half-precision conversions](half-precision.md)).

`V_CVT_PKRTZ_F16_F32` lowers to an integer-only round-toward-zero kernel that
decodes the binary32 sign, exponent and significand, truncates to the binary16
significand (shifting for subnormal results), maps f32 subnormals to signed
zero and values at or above 65536 to infinity, then packs both results into
the destination dword ([half-precision conversions](half-precision.md)).

The VOP3 `_e64` encodings of `v_add_f16`, `v_sub_f16`, `v_subrev_f16`,
`v_mul_f16`, `v_min_f16`, `v_max_f16`, `v_fmac_f16` and `v_fma_f16` use the
same exact binary16 kernel expressions as the VOP2 forms; their default
modifier fields make the lowering identical, and the destination stays a
zero-extended dword ([half-precision conversions](half-precision.md)).

`V_PACK_B32_F16` lowers to a mask/shift expression on the two dword sources:
`(S0 & 0xffff) | ((S1 & 0xffff) << 16)`, with no conversion or helper
([half-precision conversions](half-precision.md)).

`V_LDEXP_F16` uses an integer-only kernel: it decodes the binary16 sign,
exponent and significand, normalises the significand against the signed
exponent operand, returns signed zero or infinity at the range edges and rounds
to nearest-even only when a subnormal result loses bits
([half-precision conversions](half-precision.md)).

The three-source `v_min3_f16`/`v_max3_f16` forms lower to nested calls of the
exact binary16 minimum/maximum helpers; the graphics stages do not accept them
yet ([half-precision conversions](half-precision.md)).

The three-source `v_med3_f16` form uses a dedicated helper built on the exact
binary16 minimum/maximum helpers; the graphics stages emit the same helper
([half-precision conversions](half-precision.md)).
