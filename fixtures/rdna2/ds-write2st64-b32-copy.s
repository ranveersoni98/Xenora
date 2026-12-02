// SPDX-License-Identifier: GPL-3.0-or-later
.text
buffer_load_dword v5,v0,s[0:3],0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v6,16
v_lshrrev_b32_e32 v2,v6,v5
v_mov_b32_e32 v6,0x7c
v_and_b32_e32 v2,v2,v6
v_mov_b32_e32 v4,0x321089fe
ds_write2st64_b32 v2,v5,v4 offset0:0 offset1:1
s_barrier
ds_read_b32 v8,v2
s_waitcnt lgkmcnt(0)
ds_read_b32 v9,v2 offset:256
s_waitcnt lgkmcnt(0)
v_mov_b32_e32 v6,5
v_lshlrev_b32_e32 v8,v6,v8
v_xor_b32_e32 v8,v8,v9
buffer_store_dword v8,v0,s[4:7],0 idxen
s_waitcnt_vscnt null,0
s_endpgm
