// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP3P vectors for the fourteen packed 16-bit integer forms of the
// first batch (guide 12.10, printed pages 162-164; encoding 13.3.6). Every
// form keeps the default element-wise OP_SEL/OP_SEL_HI pairing and clear
// CLAMP/NEG modifiers. SRC0 is the lane's loaded word for the arithmetic
// forms, while the shifts take their per-half count from the packed constant
// in v2 and their value from SRC1, as the guide pseudocode requires.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_mov_b32_e32 v2, 0x3c01b2a1              // Packed constant: two independent halfwords.
v_pk_add_u16 v3, v1, v2                   // Unsigned per-half addition.
v_pk_add_i16 v4, v3, v2                   // Signed per-half addition.
v_pk_sub_u16 v5, v4, v2                   // Unsigned per-half subtraction.
v_pk_sub_i16 v6, v5, v1                   // Signed per-half subtraction.
v_pk_mul_lo_u16 v7, v6, v2                // Low halfwords of the unsigned products.
v_pk_min_i16 v8, v7, v1                   // Signed per-half minimum.
v_pk_max_i16 v9, v8, v2                   // Signed per-half maximum.
v_pk_min_u16 v10, v9, v1                  // Unsigned per-half minimum.
v_pk_max_u16 v11, v10, v2                 // Unsigned per-half maximum.
v_pk_lshlrev_b16 v12, v2, v11             // Shift v11 left by v2's per-half counts.
v_pk_lshrrev_b16 v13, v1, v12             // Shift v12 right logically by v1's counts.
v_pk_ashrrev_i16 v14, v2, v13             // Shift v13 right arithmetically by v2's counts.
v_pk_mad_i16 v15, v14, v1, v2             // Signed per-half multiply-add.
v_pk_mad_u16 v16, v15, v2, v1             // Unsigned per-half multiply-add.
v_xor_b32_e32 v17, v3, v4                 // Start the XOR fold of every result.
v_xor_b32_e32 v17, v5, v17
v_xor_b32_e32 v17, v6, v17
v_xor_b32_e32 v17, v7, v17
v_xor_b32_e32 v17, v8, v17
v_xor_b32_e32 v17, v9, v17
v_xor_b32_e32 v17, v10, v17
v_xor_b32_e32 v17, v11, v17
v_xor_b32_e32 v17, v12, v17
v_xor_b32_e32 v17, v13, v17
v_xor_b32_e32 v17, v14, v17
v_xor_b32_e32 v17, v15, v17
v_xor_b32_e32 v17, v16, v17
buffer_store_dword v17, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                    // End the program.
