// SPDX-License-Identifier: GPL-3.0-or-later
// Wave32 bounded MIMG 2D RGBA8 IMAGE_SAMPLE_D fixture. The T# and S# are the
// synthetic input's first twelve words. Each lane's packed coordinate word is
// input[lane]. The explicit derivatives are constants in v[1:4]: scaled
// footprints 0.5, 1, 2 and 0.5 texels, so Xenora's bounded maximum-footprint
// contract selects mip 1. The coordinate body is in v[5:6]. DMASK 0xF.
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
buffer_load_dword v7, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v10, 16
v_lshlrev_b32_e32 v5, v10, v7
v_mov_b32_e32 v9, 0xffff0000
v_and_b32_e32 v6, v9, v7
v_mov_b32_e32 v1, 0x3e000000
v_mov_b32_e32 v2, 0x3e800000
v_mov_b32_e32 v3, lit(0x3f000000)
v_mov_b32_e32 v4, 0
v_mov_b32_e32 v8, 0
v_mov_b32_e32 v9, 0
v_mov_b32_e32 v10, 0
v_mov_b32_e32 v11, 0
image_sample_d v[8:11], v[1:6], s[8:15], s[16:19] dmask:0xf dim:SQ_RSRC_IMG_2D
buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
