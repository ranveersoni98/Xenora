// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP3P vectors for the per-half OP_SEL/OP_SEL_HI selection and the
// CLAMP field (guide 13.3.6 Table 86 and guide 6.5). The integer forms use the
// selection with and without saturation; the binary16 forms combine selection,
// negation and the [0.0, 1.0] clamp.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_mov_b32_e32 v2, 0x3c01b2a1              // Two finite binary16 halves.
v_mov_b32_e32 v3, 0x80017bff              // Negative subnormal and maximum finite.
v_pk_add_i16 v4, v1, v2 op_sel:[1,0] op_sel_hi:[0,1] clamp
v_pk_sub_u16 v5, v4, v2 op_sel:[0,1] op_sel_hi:[1,0]
v_pk_mad_i16 v6, v5, v1, v2 op_sel:[1,1,0] op_sel_hi:[0,1,1] clamp
v_pk_lshlrev_b16 v7, v1, v5 op_sel:[1,0] op_sel_hi:[0,1]
v_pk_min_u16 v8, v7, v2 op_sel:[1,1] op_sel_hi:[0,0]
v_pk_add_f16 v9, v8, v2 op_sel:[1,0] op_sel_hi:[0,1] clamp
v_pk_mul_f16 v10, v9, v3 op_sel:[0,1] op_sel_hi:[1,0] neg_lo:[1,0] clamp
v_pk_fma_f16 v11, v10, v2, v3 op_sel:[0,1,0] op_sel_hi:[1,0,1] neg_lo:[0,0,1] neg_hi:[1,0,0] clamp
v_xor_b32_e32 v12, v4, v5                 // Start the XOR fold of every result.
v_xor_b32_e32 v12, v6, v12
v_xor_b32_e32 v12, v7, v12
v_xor_b32_e32 v12, v8, v12
v_xor_b32_e32 v12, v9, v12
v_xor_b32_e32 v12, v10, v12
v_xor_b32_e32 v12, v11, v12
buffer_store_dword v12, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                    // End the program.
