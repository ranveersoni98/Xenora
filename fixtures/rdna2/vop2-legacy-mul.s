// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP2 legacy multiply vectors (AMD RDNA 2 ISA guide section 12.7,
// printed page 131): the DX9 product where a zero operand wins over an
// infinity. The forced-zero sign is not pinned by the guide, so the fixture
// clears the sign bit of that result before folding.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen // Load the lane's input word.
s_waitcnt vmcnt(0)                        // Wait for the load.
v_mov_b32_e32 v2, 0x3fc00000              // Binary32 1.5.
v_mul_legacy_f32 v3, v1, v2               // Nonzero DX9 product.
v_mov_b32_e32 v4, 0                       // +0, an ordinary zero operand.
v_mov_b32_e32 v5, 0x7f800000              // +infinity.
v_mul_legacy_f32 v4, v4, v5               // The zero operand wins over infinity.
v_mov_b32_e32 v7, 0x7fffffff              // Magnitude mask.
v_and_b32_e32 v4, v4, v7                  // Drop the unpinned forced-zero sign.
v_xor_b32_e32 v6, v3, v4                  // Fold both results.
buffer_store_dword v6, v0, s[4:7], 0 idxen // Store the folded word.
s_waitcnt_vscnt null, 0                     // Wait for the store.
s_endpgm                                    // End the program.
