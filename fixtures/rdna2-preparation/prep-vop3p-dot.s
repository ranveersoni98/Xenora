// SPDX-License-Identifier: GPL-3.0-or-later
// Research preparation only: Wave32 VOP3P packed-half dot product. Element 0 is
// the low half of each packed source and element 1 the high half (guide 12.10).
// v1=(2.0,3.0), v2=(5.0,0.0); the lane input is the binary32 accumulator S2.
.text
buffer_load_dword v3, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v1, 0x42004000
v_mov_b32_e32 v2, 0x00004500
v_dot2_f32_f16 v4, v1, v2, v3
buffer_store_dword v4, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
