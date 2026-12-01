// SPDX-License-Identifier: GPL-3.0-or-later
// Encoding inventory for Wave32 sub-dword MUBUF loads and a byte store under
// the lane-isolated synthetic memory ABI.
.text
buffer_load_ubyte v2, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v3, v2
buffer_load_sbyte v2, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v4, v2
buffer_load_ushort v2, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v5, v2
buffer_load_sshort v2, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v6, v2
v_add_nc_u32_e32 v2, v3, v4
v_add_nc_u32_e32 v2, v2, v5
v_add_nc_u32_e32 v2, v2, v6
buffer_store_byte v2, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
