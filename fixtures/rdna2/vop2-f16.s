// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP2 binary16 arithmetic vectors (AMD RDNA 2 ISA guide section
// 12.7, printed page 135): add, subtract, reversed subtract, multiply, minimum
// and maximum on the low FP16 halves, with a constant 1.0 as VSRC1.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_mov_b32_e32 v2, 0x3c003c00              // Binary16 1.0 in both halves.
v_add_f16 v3, v1, v2
v_sub_f16 v4, v1, v2
v_subrev_f16 v5, v1, v2
v_mul_f16 v6, v1, v2
v_min_f16 v7, v1, v2
v_max_f16 v8, v1, v2
v_mov_b32_e32 v10, 0x38003800             // Accumulator 0.5 in both halves.
v_fmac_f16 v10, v1, v2
v_xor_b32_e32 v9, v3, v4                  // Start the XOR fold of every result.
v_xor_b32_e32 v9, v5, v9
v_xor_b32_e32 v9, v6, v9
v_xor_b32_e32 v9, v7, v9
v_xor_b32_e32 v9, v8, v9
v_xor_b32_e32 v9, v10, v9
buffer_store_dword v9, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                    // End the program.
