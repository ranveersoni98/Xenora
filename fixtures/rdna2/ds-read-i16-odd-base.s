// SPDX-License-Identifier: GPL-3.0-or-later
//
// Synthetic Wave32 RDNA2/GFX10.3 fixture: read a signed high halfword from LDS.
//
// The host provides disjoint LDS word addresses per Wave32 in input bits 2..9.
// Each lane loads its packed input word, derives a per-wave LDS word address,
// stores the word to LDS, reads the signed high halfword at offset:2, and writes
// the sign-extended 32-bit result to the output buffer.

.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v3, 0x3fc
v_and_b32_e32 v2, v1, v3
ds_write_b32 v2, v1
s_barrier
v_mov_b32_e32 v4, 1
v_or_b32_e32 v4, v4, v2
ds_read_i16 v8, v4 offset:1
s_waitcnt lgkmcnt(0)
buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
