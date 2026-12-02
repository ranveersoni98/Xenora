// SPDX-License-Identifier: GPL-3.0-or-later
// Wave32 MIMG resource-information query: non-NSA IMAGE_GET_RESINFO on a 2D
// RGBA8 resource. The T# words are input words 0-7. Each lane's input word
// 8+lane is its integer mip selector. The bounded Xenora contract requires
// dmask:0xf and writes zero in all four results when the mip selector is
// outside the descriptor's mip range.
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
v_add_nc_u32_e32 v9, 8, v0
buffer_load_dword v1, v9, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
image_get_resinfo v[5:8], v1, s[8:15] dmask:0xf dim:SQ_RSRC_IMG_2D unorm
buffer_store_dword v5, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
