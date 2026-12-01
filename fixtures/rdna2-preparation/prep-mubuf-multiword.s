// SPDX-License-Identifier: GPL-3.0-or-later
// Research preparation only: MUBUF dwordx2 and dwordx4 encoding shapes. The
// lane-isolated one-word ABI does not yet define these cross-word accesses.
.text
buffer_load_dwordx2 v[2:3], v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
buffer_load_dwordx4 v[4:7], v0, s[0:3], 0 idxen
s_waitcnt vmcnt(0)
buffer_store_dwordx2 v[2:3], v0, s[4:7], 0 idxen
buffer_store_dwordx4 v[4:7], v0, s[4:7], 0 idxen
s_waitcnt_vscnt null, 0
s_endpgm
