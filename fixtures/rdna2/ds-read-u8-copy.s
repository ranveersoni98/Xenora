// SPDX-License-Identifier: GPL-3.0-or-later
//
// Synthetic RDNA2 Wave32 shader: read an unsigned byte from LDS.
// The host provides disjoint LDS word addresses per Wave32 in input bits 2..9.

.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v3, 0x3fc
v_and_b32_e32 v2, v1, v3
ds_write_b32 v2, v1
s_barrier
ds_read_u8 v8, v2 offset:3
s_waitcnt lgkmcnt(0)
buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
