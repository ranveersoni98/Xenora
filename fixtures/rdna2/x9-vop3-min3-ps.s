// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the three-source binary16
// minimum in the graphics path: min(0.25, 1.0, 0.5) = 0.25.
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_cvt_f16_f32 v12, v8
v_mov_b32_e32 v13, 0x3c003c00
v_mov_b32_e32 v14, 0x38003800
v_min3_f16_e64 v15, v12, v13, v14
v_cvt_f32_f16 v16, v15
exp mrt0, v16, v16, v16, v11 done vm
s_endpgm
