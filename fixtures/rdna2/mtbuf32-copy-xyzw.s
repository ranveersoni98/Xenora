# Non-D16 typed-buffer xyzw copy in the tightly packed 32-bit subset.
tbuffer_load_format_xyzw v[8:11], v0, s[0:3], 0 format:[BUF_FMT_32_32_32_32_SINT] idxen
s_waitcnt vmcnt(0)
tbuffer_store_format_xyzw v[8:11], v0, s[4:7], 0 format:[BUF_FMT_32_32_32_32_SINT] idxen
s_waitcnt_vscnt null, 0
s_endpgm
