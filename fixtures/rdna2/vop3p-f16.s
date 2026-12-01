// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP3P vectors for the five packed binary16 forms (guide 12.10,
// printed pages 164-165; encoding 13.3.6). Every form keeps the default
// element-wise OP_SEL/OP_SEL_HI pairing and exercises the per-half NEG and
// NEG_HI source modifiers. The lane word feeds the first source of each form;
// the two packed constants provide the other sources.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_mov_b32_e32 v2, 0x3c01b2a1              // Two finite binary16 halves.
v_mov_b32_e32 v3, 0x80017bff              // Negative subnormal and maximum finite.
v_pk_add_f16 v4, v1, v2 neg_lo:[1,0]      // Negate the low half of SRC0.
v_pk_mul_f16 v5, v1, v3 neg_hi:[1,1]      // Negate both high halves.
v_pk_min_f16 v6, v4, v5 neg_lo:[1,1] neg_hi:[1,0]
v_pk_max_f16 v7, v6, v1 neg_hi:[0,1]
v_pk_fma_f16 v8, v7, v2, v3 neg_lo:[1,1,0] neg_hi:[0,1,1]
v_xor_b32_e32 v9, v4, v5                  // Start the XOR fold of every result.
v_xor_b32_e32 v9, v6, v9
v_xor_b32_e32 v9, v7, v9
v_xor_b32_e32 v9, v8, v9
buffer_store_dword v9, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                    // End the program.
