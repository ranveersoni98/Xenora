// SPDX-License-Identifier: GPL-3.0-or-later
.text
buffer_load_dword v5, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v8, 0x97531031
s_mov_b32 exec_lo, 0x55555555
ds_swizzle_b32 v8, v5 offset:0xc020
s_waitcnt lgkmcnt(0)
s_mov_b32 exec_lo, -1
buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
