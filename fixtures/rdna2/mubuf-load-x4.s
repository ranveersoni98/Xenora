// SPDX-License-Identifier: GPL-3.0-or-later
.text
v_mov_b32_e32 v4, 2
v_lshlrev_b32_e32 v1, v4, v0
buffer_load_dwordx4 v[8:11], v1, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_add_nc_u32_e64 v5, v8, v9
v_add_nc_u32_e64 v6, v10, v11
v_add_nc_u32_e64 v5, v5, v6
buffer_store_dword v5, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
