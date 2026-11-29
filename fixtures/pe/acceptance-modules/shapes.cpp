// SPDX-License-Identifier: GPL-3.0-or-later
//
// shapes.dll: constructs C++ objects in core's allocations and releases them
// itself. Its static catalog allocates during attach, so core must already be
// initialized.

#include "runtime.h"

#define TLS_TAG 0x53484150u
#define TLS_NAME "shapes"
#include "tls.h"

struct Square final : Shape {
    explicit Square(u32 side) : side_(side) {}
    u32 area() const override { return side_ * side_; }
    void release() override { XcFree(this); }
    u32 side_;
};

struct Rectangle final : Shape {
    Rectangle(u32 width, u32 height) : width_(width), height_(height) {}
    u32 area() const override { return width_ * height_; }
    void release() override { XcFree(this); }
    u32 width_;
    u32 height_;
};

struct Catalog {
    Catalog() : entries_((u32 *)XcAlloc(4 * sizeof(u32))) {
        if (entries_) entries_[0] = 0x43415441u;
        XcLog("shapes:ctor");
    }
    ~Catalog() {
        XcFree(entries_);
        XcLog("shapes:dtor");
    }
    u32 *entries_;
};
static Catalog catalog;

EXPORT Shape *XsMake(u32 kind, u32 width, u32 height) {
    if (kind == 0) {
        void *block = XcAlloc(sizeof(Square));
        return block ? new (block) Square(width) : nullptr;
    }
    void *block = XcAlloc(sizeof(Rectangle));
    return block ? new (block) Rectangle(width, height) : nullptr;
}

EXPORT u32 XsCatalogReady(void) { return catalog.entries_ && catalog.entries_[0] == 0x43415441u; }

// Returns the tag the template held, then counts in this thread's copy.
EXPORT u32 XsTlsTag(void) { return tls_block()[0]; }
EXPORT u32 XsTlsBump(void) {
    volatile u32 *block = tls_block();
    block[1] = block[1] + 1;
    return block[1];
}
EXPORT u32 XsTlsIndex(void) { return tls_slot_index; }

extern "C" int DllMain(void *, u32 reason, void *) {
    if (reason == DLL_PROCESS_ATTACH) {
        run_static_constructors();
        XcLog("shapes:attach");
    } else if (reason == DLL_PROCESS_DETACH) {
        run_static_destructors();
        XcLog("shapes:detach");
    }
    return 1;
}
