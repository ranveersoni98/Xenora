// SPDX-License-Identifier: GPL-3.0-or-later
// Wave32 MIMG partial-DMASK typed texel store followed by an in-shader typed
// readback. IMAGE_STORE uses dmask:0x5, so v5 is red and v6 is blue; green and
// alpha must preserve the existing texel bytes. Only lanes 0-1 of each wave
// store/read; inactive lanes preserve their zero-initialized readback result.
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
v_mov_b32_e32 v11, 16
v_lshlrev_b32_e32 v2, v11, v1
v_ashrrev_i32_e32 v2, v11, v2
v_ashrrev_i32_e32 v3, v11, v1
v_mov_b32_e32 v12, 0
v_mov_b32_e32 v13, 0
v_mov_b32_e32 v14, 0
v_mov_b32_e32 v15, 0
v_add_nc_u32_e32 v17, 1, v0
v_cvt_f32_u32_e32 v5, v17
v_mul_f32_e32 v5, 0x3b808081, v5
v_mov_b32_e32 v6, 0x3e800000
s_mov_b32 exec_lo, 0x3
image_store v[5:6], v[2:3], s[8:15] dmask:0x5 dim:SQ_RSRC_IMG_2D unorm
s_waitcnt_vscnt null, 0
image_load v[12:15], v[2:3], s[8:15] dmask:0xf dim:SQ_RSRC_IMG_2D unorm
s_waitcnt vmcnt(0)
s_mov_b32 exec_lo, -1
buffer_store_dword v12, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
