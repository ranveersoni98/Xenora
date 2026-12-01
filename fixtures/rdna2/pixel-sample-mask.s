// SPDX-License-Identifier: GPL-3.0-or-later
// Sample red and blue into v2:v3, overwriting the incoming coordinates.
// The framebuffer export must preserve the two trailing values (zero, one).
.text
v_interp_p1_f32 v2, v0, attr0.x
v_interp_p2_f32 v2, v1, attr0.x
v_interp_p1_f32 v3, v0, attr0.y
v_interp_p2_f32 v3, v1, attr0.y
v_mov_b32_e32 v4, 0
v_mov_b32_e32 v5, 0x3f800000
image_sample_lz v[2:3], v[2:3], s[0:7], s[8:11] dmask:0x5 dim:SQ_RSRC_IMG_2D
exp mrt0, v2, v3, v4, v5 done vm
s_endpgm
