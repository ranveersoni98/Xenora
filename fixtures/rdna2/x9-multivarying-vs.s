// SPDX-License-Identifier: GPL-3.0-or-later
// Vertex stage exporting two independent float4 varyings. PARAM0 is the
// original color input; PARAM1 is the same input scaled by one half, so the
// pixel stage can distinguish the two interpolation slots bit-for-bit.
.text
v_mov_b32_e32 v8, lit(0x3f000000)
v_mul_f32_e32 v9, v8, v4
v_mul_f32_e32 v10, v8, v5
v_mul_f32_e32 v11, v8, v6
v_mul_f32_e32 v12, v8, v7
exp pos0, v0, v1, v2, v3 done
exp param0, v4, v5, v6, v7
exp param1, v9, v10, v11, v12
s_endpgm
