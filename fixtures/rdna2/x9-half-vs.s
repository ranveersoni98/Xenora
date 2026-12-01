// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated vertex stage exercising the half-precision conversions
// and packed binary16 arithmetic accepted by the graphics compiler: each color
// component is rounded to binary16, multiplied by 0.5 in the packed form and
// widened back to binary32 for the PARAM0 export.
.text
v_cvt_f16_f32 v8, v4
v_cvt_f16_f32 v9, v5
v_cvt_f16_f32 v10, v6
v_cvt_f16_f32 v11, v7
v_mov_b32_e32 v12, 0x38003800 // Packed binary16 0.5 in both halves.
v_pk_mul_f16 v8, v8, v12
v_pk_mul_f16 v9, v9, v12
v_pk_mul_f16 v10, v10, v12
v_pk_mul_f16 v11, v11, v12
v_cvt_f32_f16 v8, v8
v_cvt_f32_f16 v9, v9
v_cvt_f32_f16 v10, v10
v_cvt_f32_f16 v11, v11
exp pos0, v0, v1, v2, v3 done
exp param0, v8, v9, v10, v11
s_endpgm
