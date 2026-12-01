// SPDX-License-Identifier: GPL-3.0-or-later
// Research preparation only: Wave32 v_fma_f32 with a and b fixed at
// 1+2^-23; the lane input is the addend bits. One input vector is the rounding
// witness c=-round32((1+2^-23)^2).
.text
buffer_load_dword v3, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v1, 0x3f800001
v_mov_b32_e32 v2, 0x3f800001
v_fma_f32 v4, v1, v2, v3
buffer_store_dword v4, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
