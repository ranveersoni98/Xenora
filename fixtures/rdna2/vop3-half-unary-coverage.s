// SPDX-License-Identifier: GPL-3.0-or-later
// Original gfx1030 Wave32 fixture pinning VOP3 binary16 integer conversions,
// rounding, fract and frexp encodings that have a VOP1 alternative.
.text
v_mov_b32 v1, 3
v_cvt_f16_u16_e64 v2, v1
v_cvt_u16_f16_e64 v3, v2
v_cvt_f16_i16_e64 v4, v1
v_cvt_i16_f16_e64 v5, v4
v_floor_f16_e64 v6, v2
v_fract_f16_e64 v7, v2
v_frexp_exp_i16_f16_e64 v8, v2
v_frexp_mant_f16_e64 v9, v2
v_trunc_f16_e64 v10, v2
v_ceil_f16_e64 v12, v2
v_rndne_f16_e64 v13, v2
v_add_nc_u32_e32 v11, v3, v5
v_add_nc_u32_e32 v11, v6, v11
v_add_nc_u32_e32 v11, v7, v11
v_add_nc_u32_e32 v11, v8, v11
v_add_nc_u32_e32 v11, v9, v11
v_add_nc_u32_e32 v11, v10, v11
v_add_nc_u32_e32 v11, v12, v11
v_add_nc_u32_e32 v11, v13, v11
buffer_store_dword v11, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
