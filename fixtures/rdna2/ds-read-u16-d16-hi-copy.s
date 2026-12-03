// SPDX-License-Identifier: GPL-3.0-or-later
.text
buffer_load_dword v5, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v1, 25
v_lshrrev_b32_e32 v2, v1, v5
v_mov_b32_e32 v3, 0x7c
v_and_b32_e32 v2, v3, v2
ds_write_b32 v2, v5 offset:128
s_waitcnt lgkmcnt(0)
s_barrier
v_mov_b32_e32 v8, 0x11223344
ds_read_u16_d16_hi v8, v2 offset:130
s_waitcnt lgkmcnt(0)
buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
