// SPDX-License-Identifier: GPL-3.0-or-later
.text
v_mov_b32_e32 v8, 2
v_lshlrev_b32_e32 v1, v8, v0
v_mov_b32_e32 v4, v0
v_mov_b32_e32 v9, 1
v_add_nc_u32_e64 v5, v0, v9
v_mov_b32_e32 v9, 2
v_add_nc_u32_e64 v6, v0, v9
v_mov_b32_e32 v9, 3
v_add_nc_u32_e64 v7, v0, v9
buffer_store_dwordx4 v[4:7], v1, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
