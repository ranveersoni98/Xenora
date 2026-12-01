// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP1 binary16 rounding and packed saturation vectors (AMD RDNA 2
// ISA guide section 12.8, printed pages 147-149): truncate, floor, ceiling and
// round-to-nearest-even on binary16 values, and the signed 16-to-8-bit packed
// saturation.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_trunc_f16 v2, v1                        // Round the binary16 lane toward zero.
v_floor_f16 v3, v1                        // Round toward -infinity.
v_ceil_f16 v4, v1                         // Round toward +infinity.
v_rndne_f16 v5, v1                        // Round to nearest even.
v_mov_b32_e32 v6, 0x7fff8001              // Lanes -32767 and 32767.
v_sat_pk_u8_i16 v7, v6                    // Saturate to 0x80 and 0x7f.
v_mov_b32_e32 v8, 0x0080ff80              // Lanes -128 and 128.
v_sat_pk_u8_i16 v9, v8                    // 0x80 and 0x7f.
v_fract_f16 v11, v1                       // DX fractional part.
v_frexp_mant_f16 v12, v1                  // Binary significant.
v_frexp_exp_i16_f16 v13, v1               // Free exponent (zero for inf/NaN).
v_xor_b32_e32 v10, v2, v3                 // Start the XOR fold of every result.
v_xor_b32_e32 v10, v4, v10
v_xor_b32_e32 v10, v5, v10
v_xor_b32_e32 v10, v7, v10
v_xor_b32_e32 v10, v9, v10
v_xor_b32_e32 v10, v11, v10
v_xor_b32_e32 v10, v12, v10
v_xor_b32_e32 v10, v13, v10
buffer_store_dword v10, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                    // End the program.
