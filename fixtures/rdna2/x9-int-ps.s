// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the integer and bitwise
// operations accepted by the graphics compiler: the red attribute has its sign
// bit flipped with XOR (exported value -0.5 clamps to zero) and a constant
// integer 1 is converted to binary32 for the green channel. The blue and alpha
// attributes pass through unchanged.
.text
v_interp_p1_f32 v8, v0, attr0.x
v_interp_p2_f32 v8, v1, attr0.x
v_interp_p1_f32 v9, v0, attr0.y
v_interp_p2_f32 v9, v1, attr0.y
v_interp_p1_f32 v10, v0, attr0.z
v_interp_p2_f32 v10, v1, attr0.z
v_interp_p1_f32 v11, v0, attr0.w
v_interp_p2_f32 v11, v1, attr0.w
v_mov_b32_e32 v13, 0x80000000 // Sign bit of -0.0f.
v_xor_b32_e32 v12, v8, v13
v_mov_b32_e32 v14, 1          // Inline integer constant 1.
v_cvt_f32_i32 v15, v14
exp mrt0, v12, v15, v10, v11 done vm
s_endpgm
