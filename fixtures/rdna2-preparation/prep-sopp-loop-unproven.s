// SPDX-License-Identifier: GPL-3.0-or-later
// Research preparation only: the backward-branch bound is loaded at run time,
// so translation cannot prove the iteration count or termination bound.
.text
s_buffer_load_dword s9, s[0:3], 0x0
s_waitcnt lgkmcnt(0)
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
s_mov_b32 s8, 0
v_mov_b32_e32 v2, 1
loop_unproven:
s_cmp_lt_u32 s8, s9
s_cbranch_scc0 done_unproven
v_add_nc_u32_e64 v1, v1, v2
s_add_i32 s8, s8, 1
s_branch loop_unproven
done_unproven:
buffer_store_dword v1, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
