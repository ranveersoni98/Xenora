// SPDX-License-Identifier: GPL-3.0-or-later
// Research preparation only: DPP16 and DPP8 lane-selection syntax. Execution
// semantics are not implemented in Xenora; expected lane tables live in
// docs/shaders/rdna2-preparation.md.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_dpp v2, v1 quad_perm:[1,0,3,2] row_mask:0xf bank_mask:0xf
v_add_f32_dpp v3, v1, v2 row_shl:1 row_mask:0xf bank_mask:0xf
v_mov_b32_dpp v4, v1 dpp8:[1,0,3,2,5,4,7,6]
buffer_store_dword v4, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
