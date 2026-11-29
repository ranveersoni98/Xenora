// SPDX-License-Identifier: GPL-3.0-or-later
//
// The V2 root executable. The exit status names the first failed check; the
// host computes the expected values itself and reads the journal.

#include "common.h"

IMPORT Shape *XsMake(u32 kind, u32 width, u32 height);
IMPORT u32 XsCatalogReady(void);
IMPORT u32 XsTlsTag(void);
IMPORT u32 XsTlsBump(void);
IMPORT u32 XsTlsIndex(void);
IMPORT u32 XpReady(void);
IMPORT u32 XpTotalArea(u32 count);
IMPORT u32 XpTlsTag(void);
IMPORT u32 XpTlsIndex(void);
IMPORT void ExitProcess(u32 status);

static void require(int holds, u32 check) {
    if (!holds) ExitProcess(check);
}

extern "C" void entry(void) {
    XcLog("app:entry");
    // Static constructors of both consumers ran before the entry point.
    require(XsCatalogReady() == 1, 1);
    require(XpReady() == 1, 2);
    // Each module has its own TLS index and its own initialized template.
    require(XsTlsTag() == 0x53484150u, 3);
    require(XpTlsTag() == 0x504c5547u, 4);
    require(XsTlsIndex() != XpTlsIndex(), 5);
    require(XsTlsBump() == 1 && XsTlsBump() == 2, 6);
    // Only the catalog is live before any shape exists.
    require(XcLive() == 1, 7);
    // 1 + 2*3 + 3*3 + 4*5 + 5*5 = 61, through cross-DLL virtual calls.
    require(XpTotalArea(5) == 61, 8);
    // An object made by one module and called and released by another.
    Shape *shape = XsMake(1, 7, 9);
    require(shape != nullptr && shape->area() == 63, 9);
    require(XcLive() == 2, 10);
    shape->release();
    require(XcLive() == 1, 11);
    XcLog("app:exit");
    ExitProcess(0);
}
