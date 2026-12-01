// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP3 binary16 arithmetic vectors (AMD RDNA 2 ISA guide section
// 12.7 page 135 and 12.12 page 167): the _e64 encodings of add, subtract,
// reversed subtract, multiply, fused accumulate, three-source fused
// multiply-add, maximum, minimum, bitwise pack, power-of-two scaling and the
// three-source min/max/median reductions with default fields.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_mov_b32_e32 v2, 0x3c003c00              // Binary16 1.0 in both halves.
v_add_f16_e64 v3, v1, v2
v_sub_f16_e64 v4, v1, v2
v_subrev_f16_e64 v5, v1, v2
v_mul_f16_e64 v6, v1, v2
v_mov_b32_e32 v10, 0x38003800             // Accumulator 0.5 in both halves.
v_fmac_f16_e64 v10, v1, v2
v_mov_b32_e32 v20, 0x38003800
v_fma_f16_e64 v11, v1, v2, v20
v_max_f16_e64 v12, v1, v2
v_min_f16_e64 v13, v1, v2
v_pack_b32_f16 v14, v1, v2
v_mov_b32_e32 v15, 0x00040004             // Signed exponent 4 in the low half.
v_ldexp_f16_e64 v16, v1, v15
v_min3_f16_e64 v17, v1, v2, v20
v_max3_f16_e64 v18, v1, v2, v20
v_med3_f16_e64 v19, v1, v2, v20
v_add_nc_u32_e32 v7, v3, v4               // Fold the scalar results modulo 2^32.
v_add_nc_u32_e32 v7, v5, v7
v_add_nc_u32_e32 v7, v6, v7
v_add_nc_u32_e32 v7, v10, v7
v_add_nc_u32_e32 v7, v11, v7
v_add_nc_u32_e32 v7, v12, v7
v_add_nc_u32_e32 v7, v13, v7
v_add_nc_u32_e32 v7, v14, v7
v_add_nc_u32_e32 v7, v16, v7
v_add_nc_u32_e32 v7, v17, v7
v_add_nc_u32_e32 v7, v18, v7
v_add_nc_u32_e32 v7, v19, v7
buffer_store_dword v7, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                    // End the program.
