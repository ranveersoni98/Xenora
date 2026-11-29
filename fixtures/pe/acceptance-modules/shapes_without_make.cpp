// SPDX-License-Identifier: GPL-3.0-or-later
//
// Negative control: shapes.dll without XsMake, so the app's and plugin's
// imports of it cannot bind.

#include "common.h"

EXPORT u32 XsCatalogReady(void) { return 1; }
EXPORT u32 XsTlsTag(void) { return 0x53484150u; }
EXPORT u32 XsTlsBump(void) { return 1; }
EXPORT u32 XsTlsIndex(void) { return 0; }

extern "C" int DllMain(void *, u32 reason, void *) {
    if (reason == 1) XcLog("shapes-without-make:attach");
    return 1;
}
