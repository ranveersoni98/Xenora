// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the packed OP_SEL fields in the
// graphics path: the low result half multiplies the high halves of the two
// constants (binary16 1.0 * 0.5 = 0.5) and the result is widened for export.
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_mov_b32_e32 v10, 0x3c003400
v_mov_b32_e32 v12, 0x38003c00
v_pk_mul_f16 v13, v10, v12 op_sel:[1,1] op_sel_hi:[1,1]
v_cvt_f32_f16 v14, v13
exp mrt0, v14, v14, v14, v11 done vm
s_endpgm
