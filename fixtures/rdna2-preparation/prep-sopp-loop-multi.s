// SPDX-License-Identifier: GPL-3.0-or-later
// Research preparation only: a uniform backward branch with three iterations.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
s_mov_b32 s8, 0
s_mov_b32 s9, 3
v_mov_b32_e32 v2, 1
loop_multi:
s_cmp_lt_u32 s8, s9
s_cbranch_scc0 done_multi
v_add_nc_u32_e64 v1, v1, v2
s_add_i32 s8, s8, 1
s_branch loop_multi
done_multi:
buffer_store_dword v1, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
