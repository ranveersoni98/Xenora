// SPDX-License-Identifier: GPL-3.0-or-later
//
// plugin.dll: consumes shapes.dll through virtual calls and keeps its own TLS
// block. Built with FAIL_ATTACH, its DllMain refuses the process.

#include "runtime.h"

#define TLS_TAG 0x504c5547u
#define TLS_NAME "plugin"
#include "tls.h"

IMPORT Shape *XsMake(u32 kind, u32 width, u32 height);

struct Ready {
    Ready() : value_(0x5245u) { XcLog("plugin:ctor"); }
    ~Ready() { XcLog("plugin:dtor"); }
    volatile u32 value_;
};
static Ready ready;

EXPORT u32 XpReady(void) { return ready.value_ == 0x5245u; }

// Alternating squares of side i + 1 and rectangles (i + 1) by (i + 2).
EXPORT u32 XpTotalArea(u32 count) {
    u32 total = 0;
    for (u32 i = 0; i < count; ++i) {
        Shape *shape = XsMake(i & 1, i + 1, i + 2);
        if (!shape) return 0;
        total += shape->area();
        shape->release();
    }
    return total;
}

EXPORT u32 XpTlsTag(void) { return tls_block()[0]; }
EXPORT u32 XpTlsIndex(void) { return tls_slot_index; }

extern "C" int DllMain(void *, u32 reason, void *) {
    if (reason == DLL_PROCESS_ATTACH) {
        run_static_constructors();
#ifdef FAIL_ATTACH
        XcLog("plugin:attach-refused");
        return 0;
#else
        XcLog("plugin:attach");
#endif
    } else if (reason == DLL_PROCESS_DETACH) {
        run_static_destructors();
        XcLog("plugin:detach");
    }
    return 1;
}
