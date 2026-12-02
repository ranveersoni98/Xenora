// SPDX-License-Identifier: GPL-3.0-or-later
// Wave32 bounded MIMG 2D RGBA8 IMAGE_SAMPLE_B fixture. The T# and S# are the
// synthetic input's first twelve words. Coordinates are the wave-uniform
// constants u=0.25, v=0.75, so the derivative LOD is zero in the bounded
// contract. The instruction bias is the binary32 constant 1.0. DMASK 0xF.
.text
s_mov_b32 s8, 0
s_mov_b32 s9, 0
s_mov_b32 s10, 0
s_mov_b32 s11, 0
s_mov_b32 s12, 0
s_mov_b32 s13, 0
s_mov_b32 s14, 0
s_mov_b32 s15, 0
s_mov_b32 s16, 0
s_mov_b32 s17, 0
s_mov_b32 s18, 0
s_mov_b32 s19, 0
s_buffer_load_dwordx4 s[8:11], s[0:3], 0x0
s_buffer_load_dwordx4 s[12:15], s[0:3], 0x10
s_buffer_load_dwordx4 s[16:19], s[0:3], 0x20
s_waitcnt lgkmcnt(0)
v_mov_b32_e32 v1, 0x3f800000
v_mov_b32_e32 v2, 0x3e800000
v_mov_b32_e32 v3, 0x3f400000
v_mov_b32_e32 v5, 0
v_mov_b32_e32 v6, 0
v_mov_b32_e32 v7, 0
v_mov_b32_e32 v8, 0
image_sample_b v[5:8], v[1:3], s[8:15], s[16:19] dmask:0xf dim:SQ_RSRC_IMG_2D
buffer_store_dword v5, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
