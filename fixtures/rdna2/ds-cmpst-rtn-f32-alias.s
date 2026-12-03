// SPDX-License-Identifier: GPL-3.0-or-later
.text
v_mov_b32_e32 v2, v0
buffer_load_dword v5, v2, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v1, 2
v_lshlrev_b32_e32 v2, v1, v2
v_mov_b32_e32 v3, 0x7c
v_and_b32_e32 v2, v3, v2
ds_write_b32 v2, v5 offset:128
s_waitcnt lgkmcnt(0)
s_barrier
v_mov_b32_e32 v9, 0x80000000
v_mov_b32_e32 v10, 0x3f80100f
ds_cmpst_rtn_f32 v10, v2, v9, v10 offset:128
s_waitcnt lgkmcnt(0)
ds_read_b32 v8, v2 offset:128
s_waitcnt lgkmcnt(0)
v_xor_b32_e32 v8, v10, v8
buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
