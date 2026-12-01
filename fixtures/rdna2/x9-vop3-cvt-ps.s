// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the VOP3 binary16/binary32
// conversion encodings in the graphics path: 0.25 narrows to binary16 and
// widens back before export.
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_cvt_f16_f32_e64 v12, v8
v_cvt_f32_f16_e64 v13, v12
exp mrt0, v13, v13, v13, v11 done vm
s_endpgm
