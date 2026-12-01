// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the VOP3 binary16 arithmetic in
// the graphics path: the interpolated red attribute rounds to binary16 0.25,
// fuses 0.25 * 0.5 + 0.5 with V_FMAC_F16 _e64 and widens the 0.625 result.
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_cvt_f16_f32 v12, v8
v_mov_b32_e32 v13, 0x38003800
v_mov_b32_e32 v14, 0x38003800
v_fmac_f16_e64 v14, v12, v13
v_cvt_f32_f16 v15, v14
exp mrt0, v15, v15, v15, v11 done vm
s_endpgm
