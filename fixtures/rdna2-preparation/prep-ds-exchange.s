// SPDX-License-Identifier: GPL-3.0-or-later
// Research preparation only: lane-local DS write, completion wait, then an
// adjacent-lane read. Addresses are byte addresses lane*4; the xor-one partner
// makes cross-lane write/read ordering observable inside one Wave32 wave.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v4, 31
v_and_b32_e32 v5, v4, v0
v_mov_b32_e32 v6, 1
v_xor_b32_e32 v7, v6, v5
v_mov_b32_e32 v8, 2
v_lshlrev_b32_e32 v9, v8, v5
v_lshlrev_b32_e32 v10, v8, v7
ds_write_b32 v9, v1
s_waitcnt lgkmcnt(0)
ds_read_b32 v11, v10
s_waitcnt lgkmcnt(0)
buffer_store_dword v11, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
