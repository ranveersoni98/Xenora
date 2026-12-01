// SPDX-License-Identifier: GPL-3.0-or-later
// Original SOPP vector for s_cbranch_execnz: with a full execution mask the
// branch is taken, so the stored word is the loaded input word rather than
// the fallthrough zero.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
s_mov_b32 exec_lo, 0xffffffff
s_cbranch_execnz .Lnonzero
v_mov_b32_e32 v2, 0
s_branch .Ldone
.Lnonzero:
v_mov_b32_e32 v2, v1
.Ldone:
buffer_store_dword v2, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
