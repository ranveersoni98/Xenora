// SPDX-License-Identifier: GPL-3.0-or-later
// gfx1030 Wave32 ds-write-b16-packed

.text

buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v3, 16
v_lshrrev_b32_e32 v2, v3, v1
v_mov_b32_e32 v3, 0x3fe
v_and_b32_e32 v2, v2, v3
ds_write_b16 v2, v1
s_barrier
v_mov_b32_e32 v3, 0x3fc
v_and_b32_e32 v2, v2, v3
ds_read_b32 v8, v2
s_waitcnt lgkmcnt(0)
buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
