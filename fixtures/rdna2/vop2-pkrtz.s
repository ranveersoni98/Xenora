// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP2 packed binary16 conversion vectors (AMD RDNA 2 ISA guide
// section 12.7, printed page 135): two binary32 values convert to packed
// binary16 with round-toward-zero, including the 65520 overflow midpoint.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_mov_b32_e32 v2, 0x3f800000              // Binary32 1.0 in VSRC1.
v_cvt_pkrtz_f16_f32 v3, v1, v2            // Packed conversion of the lane and 1.0.
v_mov_b32_e32 v4, 0x477ff000              // 65520, the binary16 overflow midpoint.
v_cvt_pkrtz_f16_f32 v5, v4, v2            // RTZ keeps 65504 in the low half.
v_xor_b32_e32 v6, v3, v5                  // Fold both results.
buffer_store_dword v6, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                    // End the program.
