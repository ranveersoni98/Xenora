// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the three-source VOP3 binary16
// fused multiply-add in the graphics path: 0.25 * 0.5 + 0.5 = 0.625.
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_cvt_f16_f32 v12, v8
v_mov_b32_e32 v13, 0x38003800
v_mov_b32_e32 v14, 0x38003800
v_fma_f16_e64 v15, v12, v13, v14
v_cvt_f32_f16 v16, v15
exp mrt0, v16, v16, v16, v11 done vm
s_endpgm
