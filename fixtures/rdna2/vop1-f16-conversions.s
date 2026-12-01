// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP1 half-precision conversion vectors (AMD RDNA 2 ISA guide
// section 12.8, printed pages 138-139): binary32 to binary16, binary16 to
// binary32, and the two integer to binary16 conversions, on the pinned
// round-to-nearest-even and allow-denormals modes (guide 6.4).
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_cvt_f16_f32 v2, v1                      // Round a binary32 lane to binary16.
v_cvt_f32_f16 v3, v1                      // Widen the low binary16 half exactly.
v_mov_b32_e32 v4, 0x477ff000              // 65520, the binary16 overflow midpoint.
v_cvt_f16_f32 v5, v4                      // Rounds to +infinity.
v_mov_b32_e32 v6, 0x33800000              // 2^-24, the smallest binary16 subnormal.
v_cvt_f16_f32 v7, v6                      // Rounds to 0x0001.
v_mov_b32_e32 v8, 0x3f800000              // 1.0f.
v_cvt_f16_f32 v9, v8                      // Rounds to 0x3c00.
v_mov_b32_e32 v10, 0x0000ffff             // 65535 as an unsigned 16-bit integer.
v_cvt_f16_u16 v11, v10                    // Rounds to +infinity.
v_mov_b32_e32 v12, 0x00008000             // -32768 as a signed 16-bit integer.
v_cvt_f16_i16 v13, v12                    // Exactly -32768.
v_cvt_u16_f16 v14, v1                     // Truncate the FP16 lane to unsigned.
v_cvt_i16_f16 v15, v1                     // Truncate the FP16 lane to signed.
v_xor_b32_e32 v16, v2, v3                 // Start the XOR fold of every result.
v_xor_b32_e32 v16, v5, v16
v_xor_b32_e32 v16, v7, v16
v_xor_b32_e32 v16, v9, v16
v_xor_b32_e32 v16, v11, v16
v_xor_b32_e32 v16, v13, v16
v_xor_b32_e32 v16, v14, v16
v_xor_b32_e32 v16, v15, v16
buffer_store_dword v16, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                    // End the program.
