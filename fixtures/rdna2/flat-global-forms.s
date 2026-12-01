# gfx1030 Wave32 encoding-only matrix including the highest VGPR span.
# This stream is a decoder fixture; its address registers are uninitialized.
flat_load_dword v4, v[1:2]
flat_load_dwordx4 v[252:255], v[254:255]
flat_store_dword v[1:2], v4
flat_store_dwordx4 v[254:255], v[252:255]
global_load_dword v4, v[1:2], off
global_load_dwordx4 v[252:255], v[254:255], off
global_store_dword v[1:2], v4, off
global_store_dwordx4 v[254:255], v[252:255], off
s_endpgm
