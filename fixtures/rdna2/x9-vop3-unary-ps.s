// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the VOP3 unary encodings in the
// graphics path: ceil(0.25) = 1.0 and rndne(0.25) = 0.0.
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_ceil_f32_e64 v12, v8
v_rndne_f32_e64 v13, v8
exp mrt0, v12, v13, v12, v11 done vm
s_endpgm
