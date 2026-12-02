// SPDX-License-Identifier: GPL-3.0-or-later
.text
buffer_load_dword v5, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v3, 15
v_lshrrev_b32_e32 v2, v3, v5
v_mov_b32_e32 v3, 0xf8
v_and_b32_e32 v2, v2, v3
v_mov_b32_e32 v6, v5
v_mov_b32_e32 v3, 0x55
v_xor_b32_e32 v7, v5, v3
v_mov_b32_e32 v3, 0xaa
v_xor_b32_e32 v8, v5, v3
v_mov_b32_e32 v3, 0x33
v_xor_b32_e32 v9, v5, v3
ds_write_b64 v2, v[6:7]
ds_write_b64 v2, v[8:9] offset:512
s_barrier
ds_read2st64_b64 v[10:13], v2 offset1:1
s_waitcnt lgkmcnt(0)
v_mov_b32_e32 v3, 5
v_lshlrev_b32_e32 v14, v3, v10
v_mov_b32_e32 v3, 11
v_lshlrev_b32_e32 v15, v3, v11
v_mov_b32_e32 v3, 17
v_lshlrev_b32_e32 v16, v3, v12
v_xor_b32_e32 v14, v14, v15
v_xor_b32_e32 v14, v14, v16
v_xor_b32_e32 v14, v14, v13
buffer_store_dword v14, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
