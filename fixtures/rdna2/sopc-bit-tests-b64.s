// SPDX-License-Identifier: GPL-3.0-or-later
// AMD RDNA 2 ISA guide §12.4. Every output word is 1 on success.
.text
v_mov_b32_e32 v2, 0
s_mov_b32 s8, 1
s_mov_b32 s9, 0x80000002
// Bits 32 and 33 differ from bits 0 and 1 of the low word.
s_mov_b32 s10, 32
s_cmp_eq_u32 0, 1
s_bitcmp0_b64 s[8:9], s10
s_cbranch_scc0 .Lstore
s_mov_b32 s10, 33
s_cmp_eq_u32 0, 1
s_bitcmp1_b64 s[8:9], s10
s_cbranch_scc0 .Lstore
v_mov_b32_e32 v2, 1
.Lstore:
buffer_store_dword v2, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
