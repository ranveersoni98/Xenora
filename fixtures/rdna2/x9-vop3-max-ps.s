// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the two-source and three-source
// binary16 maximum in the graphics path: max(0.25, 0.5) = 0.5 and
// max(0.25, 0.5, 1.0) = 1.0.
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_cvt_f16_f32 v12, v8
v_mov_b32_e32 v13, 0x3c003c00
v_mov_b32_e32 v14, 0x38003800
v_max_f16_e64 v15, v12, v14
v_max3_f16_e64 v16, v12, v14, v13
v_cvt_f32_f16 v17, v15
v_cvt_f32_f16 v18, v16
exp mrt0, v17, v18, v17, v11 done vm
s_endpgm
