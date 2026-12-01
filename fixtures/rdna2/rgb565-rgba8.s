// SPDX-License-Identifier: GPL-3.0-or-later
// One RGB565 pixel per word, high half ignored. Expand by repeating the
// high channel bits; pack R, G, B, 0xff in increasing byte order.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v6, 11
v_lshrrev_b32_e32 v2, v6, v1
v_mov_b32_e32 v7, 31
v_and_b32_e32 v2, v7, v2
v_mov_b32_e32 v8, 5
v_lshrrev_b32_e32 v3, v8, v1
v_mov_b32_e32 v9, 63
v_and_b32_e32 v3, v9, v3
v_and_b32_e32 v4, v7, v1
// R5 -> R8
v_mov_b32_e32 v10, 2
v_lshrrev_b32_e32 v5, v10, v2
v_mov_b32_e32 v11, 3
v_lshlrev_b32_e32 v2, v11, v2
v_or_b32_e32 v2, v5, v2
// G6 -> G8
v_mov_b32_e32 v12, 4
v_lshrrev_b32_e32 v5, v12, v3
v_lshlrev_b32_e32 v3, v10, v3
v_or_b32_e32 v3, v5, v3
v_mov_b32_e32 v13, 8
v_lshlrev_b32_e32 v3, v13, v3
// B5 -> B8
v_lshrrev_b32_e32 v5, v10, v4
v_lshlrev_b32_e32 v4, v11, v4
v_or_b32_e32 v4, v5, v4
v_mov_b32_e32 v14, 16
v_lshlrev_b32_e32 v4, v14, v4
v_or_b32_e32 v2, v3, v2
v_or_b32_e32 v2, v4, v2
v_mov_b32_e32 v15, 0xff000000
v_or_b32_e32 v2, v15, v2
buffer_store_dword v2, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
