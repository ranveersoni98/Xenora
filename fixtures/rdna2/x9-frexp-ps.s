// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the binary32 fract and frexp
// forms accepted by the graphics compiler: the red attribute is normalized to
// its binary significant (0.3 -> 0.6), the green attribute's free exponent is
// exported as the integer zero, and the blue attribute passes through its
// fractional part (0.25).
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v9, v0, attr0.y
v_interp_p2_f32 v9, v1, attr0.y
v_interp_p1_f32 v10, v0, attr0.z
v_interp_p2_f32 v10, v1, attr0.z
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_frexp_mant_f32 v12, v8
v_frexp_exp_i32_f32 v13, v9
v_fract_f32 v14, v10
exp mrt0, v12, v13, v14, v11 done vm
s_endpgm
