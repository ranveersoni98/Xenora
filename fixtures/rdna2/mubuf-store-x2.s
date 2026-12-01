// SPDX-License-Identifier: GPL-3.0-or-later
.text
v_mov_b32_e32 v4, 1
v_lshlrev_b32_e32 v1, v4, v0
v_mov_b32_e32 v2, v0
v_add_nc_u32_e64 v3, v0, v4
buffer_store_dwordx2 v[2:3], v1, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
