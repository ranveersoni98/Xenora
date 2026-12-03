// SPDX-License-Identifier: GPL-3.0-or-later
// Original synthetic gfx1030 RDNA2 Wave32 fixture.
// Derived from public AMD RDNA2 guide descriptions of DS write2/read semantics
// (§10.4.3/12.13). No hardware claims.

.text

// Load input word v5 from buffer at index v0 (v0 is the sole buffer index).
buffer_load_dword v5, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)

// Address v2 = (v5 >> 15) & 0xf8.
// All e32 ALU inputs are VGPRs materialized with v_mov_b32_e32.
v_mov_b32_e32 v1, 15
v_lshrrev_b32_e32 v2, v1, v5
v_mov_b32_e32 v1, 0xf8
v_and_b32_e32 v2, v2, v1

// Four distinct u32 words in v[6:9], derived from v5.
// v6 = v5
// v7 = v5 ^ 0x13579bdf
// v8 = v5 ^ 0x2468ace0
// v9 = v5 ^ 0xdeadbeef
v_mov_b32_e32 v6, v5
v_mov_b32_e32 v1, 0x13579bdf
v_xor_b32_e32 v7, v5, v1
v_mov_b32_e32 v1, 0x2468ace0
v_xor_b32_e32 v8, v5, v1
v_mov_b32_e32 v1, 0xdeadbeef
v_xor_b32_e32 v9, v5, v1

// Write two qwords to LDS: offset0:0 receives v[6:7], offset1:32 receives v[8:9].
ds_write2_b64 v2, v[6:7], v[8:9] offset0:0 offset1:32
s_barrier

// Read back the first qword from LDS at address v2.
ds_read_b64 v[10:11], v2
s_waitcnt lgkmcnt(0)

// Read back the second qword from LDS at address v2 + 256 bytes.
ds_read_b64 v[12:13], v2 offset:256
s_waitcnt lgkmcnt(0)

// Output = (v10 << 5) ^ (v11 << 11) ^ (v12 << 17) ^ v13
// Shift amounts and XOR inputs are VGPRs.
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