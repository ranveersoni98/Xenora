// SPDX-License-Identifier: GPL-3.0-or-later
// VOP3A encodings of the six integer-to-binary32 conversion forms. Every
// source is the initialized lane-input VGPR. XOR folds the raw result bits.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_cvt_f32_i32_e64 v2, v1                  // Convert the input as a signed integer.
v_cvt_f32_u32_e64 v3, v1                  // Convert the input as an unsigned integer.
v_cvt_f32_ubyte0_e64 v4, v1               // Convert input byte 0.
v_cvt_f32_ubyte1_e64 v5, v1               // Convert input byte 1.
v_cvt_f32_ubyte2_e64 v6, v1               // Convert input byte 2.
v_cvt_f32_ubyte3_e64 v7, v1               // Convert input byte 3.
v_xor_b32_e32 v8, v2, v3                  // Start the XOR fold.
v_xor_b32_e32 v8, v4, v8                  // Fold byte 0.
v_xor_b32_e32 v8, v5, v8                  // Fold byte 1.
v_xor_b32_e32 v8, v6, v8                  // Fold byte 2.
v_xor_b32_e32 v8, v7, v8                  // Fold byte 3.
buffer_store_dword v8, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                  // End the program.
