// SPDX-License-Identifier: GPL-3.0-or-later
.text

buffer_load_dword v5, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)

v_mov_b32_e32 v1, 14
v_lshrrev_b32_e32 v2, v1, v5
v_mov_b32_e32 v3, 0x1f0
v_and_b32_e32 v2, v2, v3

v_mov_b32_e32 v6, v5
v_mov_b32_e32 v4, 0x321089fe
v_xor_b32_e32 v7, v5, v4
v_mov_b32_e32 v4, 0x85ebca6b
v_xor_b32_e32 v8, v5, v4

ds_write_b96 v2, v[6:8]
s_barrier
ds_read_b96 v[10:12], v2
s_waitcnt lgkmcnt(0)

v_mov_b32_e32 v1, 5
v_lshlrev_b32_e32 v10, v1, v10
v_mov_b32_e32 v1, 11
v_lshlrev_b32_e32 v11, v1, v11
v_xor_b32_e32 v10, v10, v11
v_xor_b32_e32 v10, v10, v12

buffer_store_dword v10, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0x0
s_endpgm
