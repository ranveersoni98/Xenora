# gfx1030 Wave32 flat memory copy through the bounded apertures

# Each lane reads four consecutive dwords of the synthetic input aperture
# through a flat_load_dwordx4 at byte address lane*16 and stores them through
# a global_store_dwordx4 at the same byte address in the output aperture.
# v0 is the immutable dispatch lane index in the flat memory contract.

v_mov_b32 v3, 4
v_lshlrev_b32 v1, v3, v0
v_mov_b32 v2, 0
flat_load_dwordx4 v[4:7], v[1:2]
s_waitcnt vmcnt(0)
v_mov_b32 v2, 1
global_store_dwordx4 v[1:2], v[4:7], off
s_waitcnt_vscnt null, 0
s_endpgm
