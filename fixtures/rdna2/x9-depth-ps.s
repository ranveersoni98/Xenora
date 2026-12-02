// SPDX-License-Identifier: GPL-3.0-or-later
// One color export followed by a final depth export. MRTZ X carries depth.
.text
v_mov_b32_e32 v8, 1.0
v_mov_b32_e32 v9, 0
v_mov_b32_e32 v10, 1.0
exp mrt0, v8, v9, v9, v8 vm
exp mrtz, v10, v9, v9, v9 done vm
s_endpgm
