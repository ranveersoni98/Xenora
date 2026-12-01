// SPDX-License-Identifier: GPL-3.0-or-later
// VOP3A encodings of the six VOP2 binary32 arithmetic forms. The input and an
// initialized 1.25 VGPR are the two sources; XOR folds the raw result bits.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_mov_b32_e32 v3, 0x3fa00000              // 1.25 in every lane.
v_add_f32_e64 v2, v1, v3                  // input + 1.25.
v_sub_f32_e64 v4, v1, v3                  // input - 1.25.
v_subrev_f32_e64 v5, v1, v3               // 1.25 - input.
v_mul_f32_e64 v6, v1, v3                  // input * 1.25.
v_min_f32_e64 v7, v1, v3                  // minimum.
v_mov_b32_e32 v8, v1                      // Initialize the partial-EXEC destination.
s_mov_b32 exec_lo, 0xaaaaaaaa             // Odd lanes only.
v_max_f32_e64 v8, v1, v3                  // Maximum in odd lanes.
s_mov_b32 exec_lo, -1                     // Restore all lanes.
v_xor_b32_e32 v9, v2, v4                  // Start the XOR fold.
v_xor_b32_e32 v9, v5, v9                  // Fold reverse subtraction.
v_xor_b32_e32 v9, v6, v9                  // Fold multiplication.
v_xor_b32_e32 v9, v7, v9                  // Fold minimum.
v_xor_b32_e32 v9, v8, v9                  // Fold maximum.
buffer_store_dword v9, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                  // End the program.
