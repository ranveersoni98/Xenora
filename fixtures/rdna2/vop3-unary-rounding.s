// SPDX-License-Identifier: GPL-3.0-or-later
// VOP3A encodings of the four unary binary32 rounding forms. Every source is
// the initialized lane-input VGPR. XOR folds the raw result bits.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_trunc_f32_e64 v2, v1                    // Round toward zero.
v_ceil_f32_e64 v3, v1                     // Round toward positive infinity.
v_rndne_f32_e64 v4, v1                    // Round to nearest, ties to even.
v_floor_f32_e64 v5, v1                    // Round toward negative infinity.
v_xor_b32_e32 v8, v2, v3                  // Start the XOR fold.
v_xor_b32_e32 v8, v4, v8                  // Fold round-to-nearest-even.
v_xor_b32_e32 v8, v5, v8                  // Fold floor.
buffer_store_dword v8, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                  // End the program.
