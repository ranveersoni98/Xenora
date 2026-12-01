// SPDX-License-Identifier: GPL-3.0-or-later
.text
v_mov_b32_e32 v4, 2
v_lshlrev_b32_e32 v1, v4, v0
v_mov_b32_e32 v5, 1
v_add_nc_u32_e64 v2, v1, v5
v_mov_b32_e32 v3, 1
buffer_atomic_add v3, v2, s[4:7], 0 idxen
v_mov_b32_e32 v4, 2
v_add_nc_u32_e64 v2, v1, v4
v_add_nc_u32_e64 v6, v0, v5
v_mov_b32_e32 v7, 0
buffer_atomic_cmpswap v[6:7], v2, s[4:7], 0 idxen glc
s_waitcnt vmcnt(0)
buffer_store_dword v6, v1, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
