// SPDX-License-Identifier: GPL-3.0-or-later
// Research preparation only: witness which lanes remain active after
// v_cmpx_eq_u32. v3 starts at zero, EXEC starts with even lanes active, lanes
// still active after the compare write one, and scalar state restores EXEC so
// the per-lane witness can be stored.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v2, 7
v_mov_b32_e32 v3, 0
s_mov_b32 exec_lo, 0x55555555
v_cmpx_eq_u32 v1, v2
v_mov_b32_e32 v3, 1
s_mov_b32 exec_lo, -1
buffer_store_dword v3, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
