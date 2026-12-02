// SPDX-License-Identifier: GPL-3.0-or-later
.text
buffer_load_dword v2, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v8, 0x40
v_add_nc_u32_e64 v2, v2, v8
v_mov_b32_e32 v9, 1
v_add_nc_u32_e64 v3, v2, v9
v_add_nc_u32_e64 v4, v3, v9
v_add_nc_u32_e64 v5, v4, v9
v_mov_b32_e32 v1, 0
scratch_store_dword v1, v2, off
v_mov_b32_e32 v6, 8
scratch_store_dwordx2 v6, v[2:3], off
v_mov_b32_e32 v7, 16
scratch_store_dwordx4 v7, v[2:5], off
s_waitcnt_vscnt null, 0
scratch_load_dword v10, v1, off
s_waitcnt vmcnt(0)
scratch_load_dwordx2 v[11:12], v6, off
s_waitcnt vmcnt(0)
scratch_load_dwordx4 v[13:16], v7, off
s_waitcnt vmcnt(0)
v_add_nc_u32_e64 v17, v10, v11
v_add_nc_u32_e64 v17, v17, v13
buffer_store_dword v17, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
