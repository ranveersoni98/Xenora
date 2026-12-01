// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the VOP3 binary16 rounding
// encodings in the graphics path: ceil(0.25) = 1.0 and rndne(0.25) = 0.0.
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_cvt_f16_f32_e64 v12, v8
v_ceil_f16_e64 v13, v12
v_rndne_f16_e64 v14, v12
v_cvt_f32_f16_e64 v15, v13
v_cvt_f32_f16_e64 v16, v14
exp mrt0, v15, v16, v15, v11 done vm
s_endpgm
