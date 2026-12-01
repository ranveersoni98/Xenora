// SPDX-License-Identifier: GPL-3.0-or-later
// Encoding inventory for a Wave32 sub-dword MUBUF halfword store under the
// lane-isolated synthetic memory ABI.
.text
buffer_load_dword v2, v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
buffer_store_short v2, v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
