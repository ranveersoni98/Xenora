// SPDX-License-Identifier: GPL-3.0-or-later
.text
// Synthetic gfx1030 RDNA2 Wave32 fixture: LDS 64-bit copy with shifted-XOR output.
// Load v5 via buffer_load_dword using v0 index only.
buffer_load_dword v5, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)

// v2 = (v5 >> 15) & 0xf8 using register-only e32 ALU.
v_mov_b32_e32 v1, 15
v_lshrrev_b32_e32 v2, v1, v5
v_mov_b32_e32 v1, 0xf8
v_and_b32_e32 v2, v2, v1

// v[6:7] = {v5, v5 ^ 0x321089fe} with constant materialization.
v_mov_b32_e32 v6, v5
v_mov_b32_e32 v7, 0x321089fe
v_xor_b32_e32 v7, v5, v7

// Write 64 bits to LDS and synchronize.
ds_write_b64 v2, v[6:7]
s_barrier

// Read 64 bits back from LDS.
ds_read_b64 v[8:9], v2
s_waitcnt lgkmcnt(0)

// result = (lo << 5) ^ hi using register-only shift and XOR.
v_mov_b32_e32 v1, 5
v_lshlrev_b32_e32 v8, v1, v8
v_xor_b32_e32 v8, v8, v9

// Store result with s[4:7] via v0.
buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
