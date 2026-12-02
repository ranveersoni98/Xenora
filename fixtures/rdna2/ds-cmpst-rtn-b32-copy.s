// SPDX-License-Identifier: GPL-3.0-or-later
.text
// Load input value; v0 is the buffer index only.
buffer_load_dword v5, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)

// Derive a disjoint LDS address from input bits 18..22.
v_mov_b32_e32 v6, 16
v_lshrrev_b32_e32 v2, v6, v5
v_mov_b32_e32 v6, 0x7c
v_and_b32_e32 v2, v2, v6

// Initialize LDS lane slot.
v_mov_b32_e32 v3, 0x80000001
ds_write_b32 v2, v3
s_barrier

// ds_cmpst_rtn_b32: compare then replacement.
// Derive v4 = INITIAL XOR (v5&1).
v_mov_b32_e32 v6, 1
v_and_b32_e32 v4, v5, v6
v_xor_b32_e32 v4, v4, v3
ds_cmpst_rtn_b32 v9, v2, v4, v5
s_waitcnt lgkmcnt(0)

// Read back LDS and combine with returned value.
s_barrier
ds_read_b32 v8, v2
s_waitcnt lgkmcnt(0)
v_xor_b32_e32 v8, v8, v9

// Store result.
buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
