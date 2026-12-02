// SPDX-License-Identifier: GPL-3.0-or-later
.text
buffer_load_dword v2, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v8, 0x40
v_add_nc_u32_e64 v2, v2, v8
v_mov_b32_e32 v9, 1
v_add_nc_u32_e64 v3, v2, v9
v_add_nc_u32_e64 v4, v3, v9
v_mov_b32_e32 v1, 0
scratch_store_dwordx3 v1, v[2:4], off
s_waitcnt_vscnt null, 0
scratch_load_dwordx3 v[5:7], v1, off
s_waitcnt vmcnt(0)
v_add_nc_u32_e64 v10, v5, v7
buffer_store_dword v10, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
