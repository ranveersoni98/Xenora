// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP3 binary16/binary32 conversion vectors (AMD RDNA 2 ISA guide
// section 12.8, printed pages 138 and 146): narrow/widen binary32 and
// round-trip unsigned and signed 16-bit integers through binary16.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_cvt_f16_f32_e64 v2, v1
v_cvt_f32_f16_e64 v3, v2
v_cvt_f16_u16 v4, v1
v_cvt_u16_f16 v5, v4
v_cvt_f16_i16 v6, v1
v_cvt_i16_f16 v7, v6
v_xor_b32_e32 v8, v3, v5
v_xor_b32_e32 v8, v7, v8
buffer_store_dword v8, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
