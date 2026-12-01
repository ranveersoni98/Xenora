// SPDX-License-Identifier: GPL-3.0-or-later
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v3, 0x3f8
v_and_b32_e32 v2, v1, v3
v_mov_b32_e32 v4, 1
v_add_nc_u32_e32 v5, v1, v4
v_mov_b32_e32 v6, 2
v_add_nc_u32_e32 v7, v1, v6
ds_write2_b32 v2, v5, v7 offset0:0 offset1:1
s_barrier
ds_read2_b32 v[8:9], v2 offset0:0 offset1:1
s_waitcnt lgkmcnt(0)
v_add_nc_u32_e32 v10, v8, v9
buffer_store_dword v10, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
