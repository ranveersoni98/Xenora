// SPDX-License-Identifier: GPL-3.0-or-later
.text
buffer_load_dword v10, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v2, 0x81
v_mov_b32_e32 v1, 1
scratch_store_byte v1, v2, off
v_mov_b32_e32 v3, 0x8002
v_mov_b32_e32 v4, 3
scratch_store_short v4, v3, off
s_waitcnt_vscnt null, 0
scratch_load_ubyte v5, v1, off
s_waitcnt vmcnt(0)
scratch_load_sbyte v6, v1, off
s_waitcnt vmcnt(0)
scratch_load_ushort v7, v4, off
s_waitcnt vmcnt(0)
scratch_load_sshort v8, v4, off
s_waitcnt vmcnt(0)
v_add_nc_u32_e64 v9, v5, v6
v_add_nc_u32_e64 v9, v9, v7
v_add_nc_u32_e64 v9, v9, v8
v_add_nc_u32_e64 v9, v9, v10
buffer_store_dword v9, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
