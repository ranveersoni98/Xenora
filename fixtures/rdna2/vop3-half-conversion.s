// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP3 binary16/binary32 conversion vectors (AMD RDNA 2 ISA guide
// section 12.8, printed page 138): narrow to binary16 then widen back.
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_cvt_f16_f32_e64 v2, v1
v_cvt_f32_f16_e64 v3, v2
buffer_store_dword v3, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
