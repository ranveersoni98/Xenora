// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the VOP3 floor and
// nearest-integer conversions (ties toward positive infinity) in the graphics path:
// flr(0.75) = 0 and rpi(0.75) = 1, widened back to binary32 for export.
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_cvt_flr_i32_f32_e64 v9, v8
v_cvt_rpi_i32_f32_e64 v10, v8
v_cvt_f32_i32_e64 v12, v9
v_cvt_f32_i32_e64 v13, v10
exp mrt0, v13, v12, v13, v11 done vm
s_endpgm
