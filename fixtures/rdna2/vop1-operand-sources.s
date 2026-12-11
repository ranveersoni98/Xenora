// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP1 SRC0 operand-class coverage (AMD RDNA 2 ISA guide Table 20 and
// section 12.8). The kernel reads vcc_hi, m0 and NULL, and the inline float
// selectors 240-248 as binary32 and binary16 sources, then folds every result
// so no two conversions cancel.
.text
s_mov_b32 vcc_hi, 0x00ff00ff            // Known VCC_HI source (selector 107).
v_not_b32_e32 v1, vcc_hi                // ~0x00ff00ff.
s_mov_b32 m0, 0xdeadbeef                // Known M0 source (selector 124).
v_bfrev_b32_e32 v2, m0                  // Bit reverse of 0xdeadbeef.
v_not_b32_e32 v3, null                  // NULL reads zero (selector 125).
v_trunc_f32_e32 v4, 0.5                 // Selector 240, +0.5 -> +0.0.
v_ceil_f32_e32 v5, -0.5                 // Selector 241, -0.5 -> -0.0.
v_floor_f32_e32 v6, 1.0                 // Selector 242, +1.0 -> +1.0.
v_rndne_f32_e32 v7, -1.0                // Selector 243, -1.0 -> -1.0.
v_fract_f32_e32 v8, 2.0                 // Selector 244, fract(+2.0) -> +0.0.
v_cvt_f32_f16_e32 v9, 4.0               // Selector 246 as binary16, -> +4.0f.
v_cvt_f16_f32_e32 v10, 1.0              // Selector 242 as binary32, -> 0x3c00.
v_trunc_f16_e32 v11, -0.5               // Selector 241 as binary16, -> -0.0h.
v_xor_b32_e32 v12, v1, v2               // Fold every result.
v_xor_b32_e32 v12, v3, v12
v_xor_b32_e32 v12, v4, v12
v_xor_b32_e32 v12, v5, v12
v_xor_b32_e32 v12, v6, v12
v_xor_b32_e32 v12, v7, v12
v_xor_b32_e32 v12, v8, v12
v_xor_b32_e32 v12, v9, v12
v_xor_b32_e32 v12, v10, v12
v_xor_b32_e32 v12, v11, v12
buffer_store_dword v12, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
