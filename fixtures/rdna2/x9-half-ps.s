// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the half-precision conversions
// and packed binary16 arithmetic: the interpolated PARAM0 components are
// rounded to binary16, multiplied by 2.0 in the packed form and widened back
// to binary32 for the MRT0 export.
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v9, v0, attr0.y
v_interp_p2_f32 v9, v1, attr0.y
v_interp_p1_f32 v10, v0, attr0.z
v_interp_p2_f32 v10, v1, attr0.z
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_cvt_f16_f32 v12, v8
v_cvt_f16_f32 v13, v9
v_cvt_f16_f32 v14, v10
v_cvt_f16_f32 v15, v11
v_mov_b32_e32 v16, 0x40004000 // Packed binary16 2.0 in both halves.
v_pk_mul_f16 v12, v12, v16
v_pk_mul_f16 v13, v13, v16
v_pk_mul_f16 v14, v14, v16
v_pk_mul_f16 v15, v15, v16
v_cvt_f32_f16 v12, v12
v_cvt_f32_f16 v13, v13
v_cvt_f32_f16 v14, v14
v_cvt_f32_f16 v15, v15
exp mrt0, v12, v13, v14, v15 done vm
s_endpgm
