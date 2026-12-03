// SPDX-License-Identifier: GPL-3.0-or-later
.text
buffer_load_dword v5, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v1, 16
v_lshrrev_b32_e32 v2, v1, v5
v_mov_b32_e32 v1, 0x7c
v_and_b32_e32 v2, v1, v2
ds_write_b32 v2, v5
v_mov_b32_e32 v1, 0x321089fe
ds_write_b32 v2, v1 offset:256
s_waitcnt lgkmcnt(0)
s_barrier
v_mov_b32_e32 v1, 0x9e3779b9
v_xor_b32_e32 v6, v5, v1
v_mov_b32_e32 v1, 0x85ebca6b
v_xor_b32_e32 v7, v5, v1
ds_wrxchg2st64_rtn_b32 v[8:9], v2, v6, v7 offset0:0 offset1:1
s_waitcnt lgkmcnt(0)
ds_read_b32 v10, v2 offset:0
s_waitcnt lgkmcnt(0)
ds_read_b32 v11, v2 offset:256
s_waitcnt lgkmcnt(0)
v_mov_b32_e32 v1, 3
v_lshlrev_b32_e32 v6, v1, v8
v_mov_b32_e32 v1, 7
v_lshlrev_b32_e32 v7, v1, v9
v_xor_b32_e32 v6, v6, v7
v_mov_b32_e32 v1, 11
v_lshlrev_b32_e32 v7, v1, v10
v_xor_b32_e32 v6, v6, v7
v_xor_b32_e32 v6, v6, v11
buffer_store_dword v6, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0x0
s_endpgm
