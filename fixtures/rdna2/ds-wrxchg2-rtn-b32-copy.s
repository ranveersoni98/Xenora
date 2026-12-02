// SPDX-License-Identifier: GPL-3.0-or-later
.text
buffer_load_dword v5, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v16, 16
v_lshrrev_b32_e32 v2, v16, v5
v_mov_b32_e32 v3, 0x7c
v_and_b32_e32 v2, v3, v2
ds_write_b32 v2, v5
v_mov_b32_e32 v3, 0x321089fe
ds_write_b32 v2, v3 offset:128
s_waitcnt lgkmcnt(0)
s_barrier
v_mov_b32_e32 v4, 0x9e3779b9
v_xor_b32_e32 v6, v5, v4
v_mov_b32_e32 v4, 0x85ebca6b
v_xor_b32_e32 v7, v5, v4
ds_wrxchg2_rtn_b32 v[8:9], v2, v6, v7 offset0:0 offset1:32
s_waitcnt lgkmcnt(0)
ds_read_b32 v10, v2 offset:0
s_waitcnt lgkmcnt(0)
ds_read_b32 v11, v2 offset:128
s_waitcnt lgkmcnt(0)
v_mov_b32_e32 v16, 3
v_lshlrev_b32_e32 v3, v16, v8
v_mov_b32_e32 v16, 7
v_lshlrev_b32_e32 v4, v16, v9
v_mov_b32_e32 v16, 11
v_lshlrev_b32_e32 v6, v16, v10
v_xor_b32_e32 v3, v3, v4
v_xor_b32_e32 v3, v3, v6
v_xor_b32_e32 v3, v3, v11
buffer_store_dword v3, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0x0
s_endpgm
