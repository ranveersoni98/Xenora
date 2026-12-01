// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP1 binary32 fractional-part and free-exponent vectors (AMD RDNA 2
// ISA guide section 12.8, printed page 148): the DX fractional part, the binary
// significant and the free exponent (zero for infinity and NaN).
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_fract_f32 v2, v1                        // DX fractional part.
v_frexp_mant_f32 v3, v1                   // Binary significant.
v_frexp_exp_i32_f32 v4, v1                // Free exponent (zero for inf/NaN).
v_xor_b32_e32 v5, v2, v3                  // Start the XOR fold of every result.
v_xor_b32_e32 v5, v4, v5
buffer_store_dword v5, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                    // End the program.
