// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP1 binary32/integer conversion vectors (AMD RDNA 2 ISA guide
// section 12.8, printed pages 138-139): truncating conversions to unsigned and
// signed 32-bit integers with saturation and the guide's NaN-to-zero rule, and
// the exact signed 4-bit offset table.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_cvt_u32_f32 v2, v1                      // Truncate the lane to unsigned.
v_cvt_i32_f32 v3, v1                      // Truncate the lane to signed.
v_mov_b32_e32 v4, 0xcf000000              // -2147483648.0f, exactly the signed minimum.
v_cvt_i32_f32 v5, v4                      // Saturation boundary.
v_mov_b32_e32 v6, 0x4f800000              // 4294967296.0f, beyond the unsigned range.
v_cvt_u32_f32 v7, v6                      // Saturates to 0xffffffff.
v_mov_b32_e32 v8, 0x7fc00000              // Quiet NaN.
v_cvt_i32_f32 v9, v8                      // Converts to zero.
v_mov_b32_e32 v10, 0x0000000f             // Signed nibble -1 (0.0625 below zero).
v_cvt_off_f32_i4 v11, v10                 // -0.0625f.
v_mov_b32_e32 v12, 0x00000008             // Signed nibble -8.
v_cvt_off_f32_i4 v13, v12                 // -0.5f.
v_xor_b32_e32 v14, v2, v3                 // Start the XOR fold of every result.
v_xor_b32_e32 v14, v5, v14
v_xor_b32_e32 v14, v7, v14
v_xor_b32_e32 v14, v9, v14
v_xor_b32_e32 v14, v11, v14
v_xor_b32_e32 v14, v13, v14
buffer_store_dword v14, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                    // End the program.
