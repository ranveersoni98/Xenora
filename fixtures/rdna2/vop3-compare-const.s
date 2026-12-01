// SPDX-License-Identifier: GPL-3.0-or-later
// Encoding inventory for Wave32 constant compares re-encoded in VOP3A.
// Operand, source-readiness and execution cases are in
// tests/validation/tests/vop3_compare_const.rs.
.text
buffer_load_dword v2, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v3, 0
v_mov_b32_e32 v4, 7
v_mov_b32_e32 v5, 0
v_cmp_f_f32_e64 vcc_lo, v2, v3
v_cmp_tru_f32_e64 s8, v2, v3
v_cmp_f_i64_e64 vcc_lo, v[2:3], v[4:5]
v_cmp_t_i64_e64 vcc_lo, v[2:3], v[4:5]
v_cmp_f_u64_e64 vcc_lo, v[2:3], v[4:5]
v_cmp_t_u64_e64 vcc_lo, v[2:3], v[4:5]
v_mov_b32_e32 v2, vcc_lo
buffer_store_dword v2, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
