// SPDX-License-Identifier: GPL-3.0-or-later
// Wave32 VOP3/VOP3SDST select and carry chain. The compare derives VCC from
// the input; each explicit-mask carry output feeds the next operation.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_cmp_eq_u32_e32 vcc_lo, 0, v1
v_mov_b32_e32 v2, -1
v_cndmask_b32_e64 v2, v2, v1, vcc_lo
v_add_co_ci_u32_e64 v2, vcc_lo, v2, v1, vcc_lo
v_sub_co_ci_u32_e64 v3, vcc_lo, v2, v1, vcc_lo
v_subrev_co_ci_u32_e64 v3, vcc_lo, v3, v2, vcc_lo
v_mov_b32_e32 v4, vcc_lo
buffer_store_dword v4, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
