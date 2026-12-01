// SPDX-License-Identifier: GPL-3.0-or-later
// VOP3A encodings of five per-lane unary integer bit-manipulation forms.
// Every source is an initialized VGPR. XOR folds the results into one word.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_not_b32_e64 v2, v1                      // Complement every bit.
v_bfrev_b32_e64 v3, v2                    // Reverse the complemented bits.
v_ffbh_u32_e64 v4, v3                     // Count leading zeros before the first one.
v_ffbl_b32_e64 v5, v4                     // Find the first one from the least-significant bit.
v_ffbh_i32_e64 v6, v5                     // Count sign bits before the first sign change.
v_xor_b32_e32 v7, v2, v3                  // Start the XOR fold.
v_xor_b32_e32 v7, v4, v7                  // Fold the unsigned bit scan.
v_xor_b32_e32 v7, v5, v7                  // Fold the least-significant bit scan.
v_xor_b32_e32 v7, v6, v7                  // Fold the signed bit scan.
buffer_store_dword v7, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                  // End the program.
