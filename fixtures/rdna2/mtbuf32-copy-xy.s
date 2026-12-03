# Non-D16 typed-buffer xy copy in the tightly packed 32-bit subset.
tbuffer_load_format_xy v[4:5], v0, s[0:3], 0 format:[BUF_FMT_32_32_UINT] idxen
s_waitcnt vmcnt(0)
tbuffer_store_format_xy v[4:5], v0, s[4:7], 0 format:[BUF_FMT_32_32_UINT] idxen
s_waitcnt_vscnt null, 0
s_endpgm
