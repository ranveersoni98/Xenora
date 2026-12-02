// SPDX-License-Identifier: GPL-3.0-or-later
.text
buffer_load_dword v2, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v1, 4
scratch_store_dword v1, v2, off offset:4
v_mov_b32_e32 v3, 12
s_waitcnt_vscnt null, 0
scratch_load_dword v4, v3, off offset:-4
s_waitcnt vmcnt(0)
buffer_store_dword v4, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
