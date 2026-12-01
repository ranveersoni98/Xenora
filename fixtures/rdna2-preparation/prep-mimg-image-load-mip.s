// SPDX-License-Identifier: GPL-3.0-or-later
// Research preparation only: non-NSA IMAGE_LOAD_MIP on a 2D resource. The T#
// words are input words 0-7; the lane coordinate word at input word
// 8+lane packs signed 16-bit integer x in bits 15:0 and y in bits 31:16, and the explicit mip is fixed at one for the
// two-level synthetic texture contract.
.text
s_mov_b32 s8, 0
s_mov_b32 s9, 0
s_mov_b32 s10, 0
s_mov_b32 s11, 0
s_mov_b32 s12, 0
s_mov_b32 s13, 0
s_mov_b32 s14, 0
s_mov_b32 s15, 0
s_buffer_load_dwordx4 s[8:11], s[0:3], 0x0
s_buffer_load_dwordx4 s[12:15], s[0:3], 0x10
s_waitcnt lgkmcnt(0)
buffer_load_dword v1, v0, s[0:3], 0x20 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v11, 16
v_lshlrev_b32_e32 v2, v11, v1
v_ashrrev_i32_e32 v2, v11, v2
v_ashrrev_i32_e32 v3, v11, v1
v_mov_b32_e32 v4, 1
image_load_mip v[5:8], v[2:4], s[8:15] dmask:0xf dim:SQ_RSRC_IMG_2D unorm
buffer_store_dword v5, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
