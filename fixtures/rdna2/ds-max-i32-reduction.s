// SPDX-License-Identifier: GPL-3.0-or-later
//
// Original synthetic gfx1030 Wave32 LDS reduction fixture.
// Source material: public AMD RDNA2 ISA guide, chapters 10.4.3 and 12.13.
//
// ds_max_i32 reduction: initialize per-lane disjoint dwords with the
// signed i32 maximum identity (0x80000000), then reduce lane inputs
// into shared word zero with ds_max_i32.

.text

buffer_load_dword v5, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)

v_mov_b32_e32 v6, 16
v_lshrrev_b32_e32 v2, v6, v5
v_mov_b32_e32 v6, 0x7c
v_and_b32_e32 v2, v2, v6

v_mov_b32_e32 v3, 0x80000000
ds_write_b32 v2, v3
s_waitcnt lgkmcnt(0)
s_barrier

v_mov_b32_e32 v2, 0
ds_max_i32 v2, v5
s_waitcnt lgkmcnt(0)
s_barrier

v_mov_b32_e32 v2, 0
ds_read_b32 v8, v2
s_waitcnt lgkmcnt(0)

buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
