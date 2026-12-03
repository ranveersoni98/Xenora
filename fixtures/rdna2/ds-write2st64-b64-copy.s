// SPDX-License-Identifier: GPL-3.0-or-later
// From AMD RDNA2 guide §10.4.3/12.13. No hw claims.
.text
// Load v5 from buffer at index v0; v0 is the sole buffer index.
buffer_load_dword v5, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
// v2 = (v5 >> 15) & 0xf8; all e32 ALU inputs are VGPRs.
v_mov_b32_e32 v1, 15
v_lshrrev_b32_e32 v2, v1, v5
v_mov_b32_e32 v1, 0xf8
v_and_b32_e32 v2, v2, v1
v_mov_b32_e32 v6, v5
v_mov_b32_e32 v1, 0x13579bdf
v_xor_b32_e32 v7, v5, v1
v_mov_b32_e32 v1, 0x2468ace0
v_xor_b32_e32 v8, v5, v1
v_mov_b32_e32 v1, 0xdeadbeef
v_xor_b32_e32 v9, v5, v1
// ds_write2st64_b64 v2,v[6:7],v[8:9] offset0:0 offset1:1
ds_write2st64_b64 v2, v[6:7], v[8:9] offset0:0 offset1:1
s_barrier
// Read back 2 qwords: ds_read_b64 v[10:11],v2 and ds_read_b64 v[12:13],v2 offset:512, wait lgkmcnt(0) after each.
ds_read_b64 v[10:11], v2
s_waitcnt lgkmcnt(0)
ds_read_b64 v[12:13], v2 offset:512
s_waitcnt lgkmcnt(0)
// Output = (v10<<5) XOR (v11<<11) XOR (v12<<17) XOR v13 via v0+s[4:7].
v_mov_b32_e32 v1, 5
v_lshlrev_b32_e32 v14, v1, v10
v_mov_b32_e32 v1, 11
v_lshlrev_b32_e32 v15, v1, v11
v_xor_b32_e32 v14, v14, v15
v_mov_b32_e32 v1, 17
v_lshlrev_b32_e32 v15, v1, v12
v_xor_b32_e32 v14, v14, v15
v_xor_b32_e32 v14, v14, v13
// Store result through output buffer descriptor s[4:7], index v0.
buffer_store_dword v14, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null,0
s_endpgm