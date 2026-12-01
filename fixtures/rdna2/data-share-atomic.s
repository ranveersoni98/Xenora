// SPDX-License-Identifier: GPL-3.0-or-later
.text
v_mov_b32_e32 v2, 0
v_mov_b32_e32 v4, 1
ds_add_u32 v2, v4
s_barrier
ds_add_rtn_u32 v9, v2, v4
s_waitcnt lgkmcnt(0)
s_barrier
ds_read_b32 v8, v2
s_waitcnt lgkmcnt(0)
buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
