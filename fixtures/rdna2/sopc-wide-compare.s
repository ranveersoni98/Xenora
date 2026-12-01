// SPDX-License-Identifier: GPL-3.0-or-later
// AMD RDNA 2 ISA guide §12.4. Every output word is 1 on success.
.text
v_mov_b32_e32 v2, 0
// The same 64-bit value in both pairs, with bit 63 set.
s_mov_b32 s8, 1
s_mov_b32 s9, 0x80000000
s_mov_b32 s10, 1
s_mov_b32 s11, 0x80000000
s_cmp_eq_u32 0, 1
s_cmp_eq_u64 s[8:9], s[10:11]
s_cbranch_scc0 .Lstore
// A difference in the high word only.
s_mov_b32 s11, 0
s_cmp_eq_u32 0, 1
s_cmp_lg_u64 s[8:9], s[10:11]
s_cbranch_scc0 .Lstore
v_mov_b32_e32 v2, 1
.Lstore:
buffer_store_dword v2, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
