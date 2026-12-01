// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising V_LDEXP_F16 in the graphics
// path: the interpolated red attribute rounds to binary16 0.25, scales by the
// integer exponent 1 (0.5) and widens the result for export.
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_cvt_f16_f32 v12, v8
v_mov_b32_e32 v13, 0x00010001
v_ldexp_f16_e64 v14, v12, v13
v_cvt_f32_f16 v15, v14
exp mrt0, v15, v15, v15, v11 done vm
s_endpgm
