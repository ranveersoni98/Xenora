// SPDX-License-Identifier: GPL-3.0-or-later
// Original gfx1030 VOP3 fixture for v_mul_lo_u32, v_mul_hi_u32 and v_mul_hi_i32.
// v1 holds the lane input and v2 holds a full-width multiplier.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v2, 0x81000001
v_mul_lo_u32 v3, v1, v2
v_mul_hi_u32 v4, v1, v2
v_mul_hi_i32 v5, v1, v2
v_xor_b32_e32 v6, v3, v4
v_xor_b32_e32 v6, v5, v6
buffer_store_dword v6, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
