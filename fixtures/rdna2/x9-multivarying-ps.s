// SPDX-License-Identifier: GPL-3.0-or-later
// Pixel stage consuming PARAM0 x/y and PARAM1 z/w through adjacent
// v_interp_p1/v_interp_p2 pairs, then exporting them as one color.
.text
v_interp_p1_f32 v2, v0, attr0.x
v_interp_p2_f32 v2, v1, attr0.x
v_interp_p1_f32 v3, v0, attr0.y
v_interp_p2_f32 v3, v1, attr0.y
v_interp_p1_f32 v4, v0, attr1.z
v_interp_p2_f32 v4, v1, attr1.z
v_interp_p1_f32 v5, v0, attr1.w
v_interp_p2_f32 v5, v1, attr1.w
exp mrt0, v2, v3, v4, v5 done vm
s_endpgm
