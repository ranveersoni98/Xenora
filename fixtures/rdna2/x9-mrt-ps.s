// SPDX-License-Identifier: GPL-3.0-or-later
// Three independent color exports. AMD RDNA 2 Table 56 requires DONE only on
// the final pixel export; every export carries VM in this bounded contract.
.text
v_mov_b32_e32 v8, 1.0
v_mov_b32_e32 v9, 0
exp mrt0, v8, v9, v9, v8 vm
exp mrt1, v9, v8, v9, v8 vm
exp mrt2, v9, v9, v8, v8 done vm
s_endpgm
