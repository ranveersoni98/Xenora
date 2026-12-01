// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP3P vectors for the six integer dot-product forms (guide 12.10,
// printed pages 164-165; encoding 13.3.6). Every form keeps the default
// element-wise OP_SEL/OP_SEL_HI fields and clear CLAMP/NEG modifiers. The lane
// sources are the loaded word and two packed constants; each result feeds the
// next dot product's lane operand so the fold depends on every form.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_mov_b32_e32 v2, 0x3c01b2a1              // First packed lane source.
v_mov_b32_e32 v3, 0x80017fff              // Second packed lane source and accumulator seed.
v_dot2_i32_i16 v4, v1, v2, v3             // Signed 16-bit lane dot product.
v_dot2_u32_u16 v5, v4, v1, v2             // Unsigned 16-bit lane dot product.
v_dot4_i32_i8 v6, v5, v1, v3              // Signed 8-bit lane dot product.
v_dot4_u32_u8 v7, v6, v2, v1              // Unsigned 8-bit lane dot product.
v_dot8_i32_i4 v8, v7, v1, v3              // Signed 4-bit lane dot product.
v_dot8_u32_u4 v9, v8, v2, v1              // Unsigned 4-bit lane dot product.
v_xor_b32_e32 v10, v4, v5                 // Start the XOR fold of every result.
v_xor_b32_e32 v10, v6, v10
v_xor_b32_e32 v10, v7, v10
v_xor_b32_e32 v10, v8, v10
v_xor_b32_e32 v10, v9, v10
buffer_store_dword v10, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                    // End the program.
