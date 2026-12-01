// SPDX-License-Identifier: GPL-3.0-or-later
// Original translated pixel stage exercising the packed 16-bit integer and
// dot forms accepted by the graphics compiler: a binary16 0.5 pair
// (0x38003800) plus an integer 1024 pair (0x04000400) gives 0x3c00 in each
// half, which widens to 1.0 and exports as a white pixel. The dot product
// result feeds the second channel through the integer-to-float conversion.
.text
v_mov_b32_e32 v8, 0x38003800 // Packed binary16 0.5 in both halves.
v_mov_b32_e32 v9, 0x04000400 // Integer 1024 in both halves.
v_pk_add_i16 v10, v8, v9     // Each half becomes 0x3c00, binary16 1.0.
v_cvt_f32_f16 v11, v10
v_mov_b32_e32 v12, 0x00010001 // Packed 16-bit ones.
v_mov_b32_e32 v13, 0x00000000 // Zero accumulator.
v_dot2_i32_i16 v14, v12, v12, v13
v_cvt_f32_i32 v15, v14        // The dot product is 2.0, clamped on export.
exp mrt0, v11, v15, v11, v11 done vm
s_endpgm
