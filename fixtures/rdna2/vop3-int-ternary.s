// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP3A vectors for the scoped three-input integer forms.
// All operands are vector general-purpose registers (VGPRs), every modifier is
// clear, and XOR folds the results into one output word.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_add3_u32 v2, v1, v1, v1                 // Three-input wrapping unsigned sum.
v_lshl_or_b32 v3, v1, v2, v1              // Shift the input left and OR in the input.
v_and_or_b32 v4, v2, v3, v1               // AND the first two sources and OR the third.
v_or3_b32 v5, v4, v3, v2                  // OR all three sources.
v_bfe_u32 v6, v1, v1, v2                  // Extract an unsigned bit field.
v_bfe_i32 v7, v1, v2, v1                  // Extract a signed bit field.
v_bfi_b32 v8, v1, v6, v7                  // Insert bits under the input mask.
v_lshl_add_u32 v9, v1, v7, v8             // Shift left and add the third source.
v_add_lshl_u32 v10, v8, v9, v1            // Add and shift the sum left.
v_alignbit_b32 v11, v10, v9, v1               // Funnel-shift the high and low words by a bit count.
v_alignbyte_b32 v12, v1, v10, v2              // Funnel-shift the high and low words by a byte count.
v_min3_i32 v14, v1, v2, v3                    // Signed minimum of three inputs.
v_min3_u32 v15, v1, v2, v3                    // Unsigned minimum of three inputs.
v_max3_i32 v16, v1, v2, v3                    // Signed maximum of three inputs.
v_max3_u32 v17, v1, v2, v3                    // Unsigned maximum of three inputs.
v_med3_i32 v18, v1, v2, v3                    // Signed median of three inputs.
v_med3_u32 v19, v1, v2, v3                    // Unsigned median of three inputs.
v_xor_b32_e32 v13, v2, v3                 // Start the XOR fold.
v_xor_b32_e32 v13, v4, v13                // Fold the AND-OR result.
v_xor_b32_e32 v13, v5, v13                // Fold the OR3 result.
v_xor_b32_e32 v13, v6, v13                // Fold the unsigned bitfield extract.
v_xor_b32_e32 v13, v7, v13                // Fold the signed bitfield extract.
v_xor_b32_e32 v13, v8, v13                // Fold the bitfield insert.
v_xor_b32_e32 v13, v9, v13                // Fold the shift-then-add result.
v_xor_b32_e32 v13, v10, v13               // Fold the add-then-shift result.
v_xor_b32_e32 v13, v11, v13               // Fold the bit alignment result.
v_xor_b32_e32 v13, v12, v13               // Fold the byte alignment result.
v_xor_b32_e32 v13, v14, v13               // Fold the signed minimum.
v_xor_b32_e32 v13, v15, v13               // Fold the unsigned minimum.
v_xor_b32_e32 v13, v16, v13               // Fold the signed maximum.
v_xor_b32_e32 v13, v17, v13               // Fold the unsigned maximum.
v_xor_b32_e32 v13, v18, v13               // Fold the signed median.
v_xor_b32_e32 v13, v19, v13               // Fold the unsigned median.
buffer_store_dword v13, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                  // End the program.
