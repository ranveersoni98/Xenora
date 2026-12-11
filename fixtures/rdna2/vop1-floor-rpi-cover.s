// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP1 binary32 floor and nearest (ties toward +infinity) vectors
// (AMD RDNA 2 ISA guide section 12.8, printed page 138). The two VOP1 forms run
// on the lane and on two literal sources, so the XOR fold keeps every result
// instead of cancelling the two identical conversions.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_cvt_flr_i32_f32 v2, v1                  // floor of the lane.
v_cvt_rpi_i32_f32 v3, v1                  // nearest integer, ties toward +infinity.
v_cvt_flr_i32_f32 v4, 0xc0490000          // floor(-3.140625) = -4.
v_cvt_rpi_i32_f32 v5, 0x3fc00000          // nearest(1.5) = 2.
v_xor_b32_e32 v6, v2, v3                  // Start the XOR fold of every result.
v_xor_b32_e32 v6, v4, v6
v_xor_b32_e32 v6, v5, v6
buffer_store_dword v6, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                    // End the program.
