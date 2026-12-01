// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the VOP3 binary16 bitwise pack in
// the graphics path: f16(0.25) and f16(0.5) are packed and both halves are
// exported (low 64, high 128).
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_cvt_f16_f32 v12, v8
v_mov_b32_e32 v14, 0x38003800
v_pack_b32_f16 v15, v12, v14
v_pack_b32_f16 v17, v14, v12
v_cvt_f32_f16 v16, v15
v_cvt_f32_f16 v18, v17
exp mrt0, v16, v18, v16, v11 done vm
s_endpgm
