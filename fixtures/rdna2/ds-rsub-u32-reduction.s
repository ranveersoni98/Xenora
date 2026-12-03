// SPDX-License-Identifier: GPL-3.0-or-later
//
// Synthetic Wave32 LLVM gfx1030 LDS fixture: ds_rsub_u32 reduction.
// Source: public AMD RDNA2 guide chapters 10.4.3 and 12.13.
// Original material; not copied from hardware output or external data.

.text

// Load per-lane input into v5. v0 is the buffer index only.
buffer_load_dword v5, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)

// Compute distinct byte address from lane input bits 18..22.
v_mov_b32_e32 v6, 16
v_lshrrev_b32_e32 v2, v6, v5
v_mov_b32_e32 v6, 0x7c
v_and_b32_e32 v2, v2, v6

// Seed LDS at the computed address.
v_mov_b32_e32 v3, 0x80000001
ds_write_b32 v2, v3
s_barrier

// Remove packed-address bits before atomic; host supplies identical operand.
v_mov_b32_e32 v4, 0xff83ffff
v_and_b32_e32 v5, v5, v4

// Apply ds_rsub_u32 reduction to address 0.
v_mov_b32_e32 v2, 0
ds_rsub_u32 v2, v5
s_barrier

// Read back reduction result and store to output buffer.
ds_read_b32 v8, v2
s_waitcnt lgkmcnt(0)
buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
