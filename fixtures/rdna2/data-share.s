// SPDX-License-Identifier: GPL-3.0-or-later
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v3, 0x3fc
v_and_b32_e32 v2, v1, v3
v_mov_b32_e32 v4, 1
v_add_nc_u32_e32 v5, v1, v4
ds_write_b32 v2, v5
s_barrier
v_mov_b32_e32 v6, 4
v_xor_b32_e32 v7, v2, v6
ds_read_b32 v8, v7
s_waitcnt lgkmcnt(0)
buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
