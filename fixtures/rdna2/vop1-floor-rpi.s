// SPDX-License-Identifier: GPL-3.0-or-later
// Original VOP1/VOP3 binary32 floor and nearest (ties toward +infinity) to i32
// conversions (AMD RDNA 2 ISA guide section 12.8, printed page 138).
.text
buffer_load_dword v1, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
v_cvt_flr_i32_f32 v2, v1
v_cvt_rpi_i32_f32 v3, v1
v_cvt_flr_i32_f32_e64 v4, v1
v_cvt_rpi_i32_f32_e64 v5, v1
v_xor_b32_e32 v6, v2, v3
v_xor_b32_e32 v6, v4, v6
v_xor_b32_e32 v6, v5, v6
buffer_store_dword v6, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
