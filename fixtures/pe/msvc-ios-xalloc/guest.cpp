// SPDX-License-Identifier: GPL-3.0-or-later
// Original compiled guest for the bounded Microsoft x64 ios_base xalloc and
// sparse iword/pword storage. Ordinary C++ allocates indices, reaches the
// sparse long and pointer fields through the member functions and destroys
// initialized streams; the compiler chooses every runtime call and every
// inline expansion. Exit status 0 means every check passed; each other
// status names the first failed check.
#include "xalloc.hpp"

// The exported _Index data cell: the same import the inlined xalloc body
// reaches, named here so the guest can audit the sharing directly.
extern "C" __declspec(dllimport) int index_cell __asm("?_Index@ios_base@std@@0HA");

static Mirror* view(void* object) {
    return reinterpret_cast<Mirror*>(object);
}

static void check(bool condition, u32 status) {
    if (!condition) {
        ExitProcess(status);
    }
}

static u64 node_of(const void* lo_field) {
    return reinterpret_cast<u64>(lo_field) - NODE_LO_OFFSET;
}

extern "C" void entry() {
    // A fresh guest process starts its index source at zero, and the data
    // cell the member function shares advances in lockstep with it.
    check(std::ios_base::xalloc() == 0, 10);
    check(index_cell == 1, 11);
    check(std::ios_base::xalloc() == 1, 12);
    check(index_cell == 2, 13);

    alignas(8) static u8 storage_a[sizeof(ProbeDerived)];
    alignas(8) static u8 storage_b[sizeof(ProbeDerived)];
    alignas(8) static u8 buffer[64];
    auto* stream_a = new (storage_a) ProbeDerived();
    stream_a->initialize(reinterpret_cast<Streambuf*>(buffer), false);
    check(view(stream_a)->array == 0, 14);

    // xalloc answers monotonically increasing consecutive indices.
    const int ia = std::ios_base::xalloc();
    const int ib = std::ios_base::xalloc();
    check(ib == ia + 1, 15);

    // First access allocates a zeroed node; repeated access answers the
    // identical address, and the pointer field lives four bytes past the
    // long field inside the same node.
    long* la = &stream_a->iword(ia);
    check(view(stream_a)->array != 0, 16);
    check(*la == 0, 17);
    check(&stream_a->iword(ia) == la, 18);
    void** pa = &stream_a->pword(ia);
    check(reinterpret_cast<u8*>(pa) - reinterpret_cast<u8*>(la) == 4, 19);
    check(*pa == nullptr, 20);
    check(&stream_a->pword(ia) == pa, 21);

    // The long and pointer fields correspond but stay independent.
    void* borrowed = malloc(64);
    check(borrowed != nullptr && heap_live(reinterpret_cast<u64>(borrowed)), 22);
    stream_a->iword(ia) = 0x11223344;
    stream_a->pword(ia) = borrowed;
    check(stream_a->iword(ia) == 0x11223344, 23);
    check(stream_a->pword(ia) == borrowed, 24);

    // Indices need not come from xalloc: the signed 32-bit key space is
    // open-ended, including negative values.
    long* negative = &stream_a->iword(-7);
    check(*negative == 0 && negative != la, 25);
    stream_a->iword(-7) = -1;
    check(stream_a->iword(-7) == -1, 26);

    // Zero-value slot reuse: a node whose long and pointer are both zero is
    // retitled to the next fresh index instead of allocating another node.
    const int ic = std::ios_base::xalloc();
    long* lc = &stream_a->iword(ic);
    check(lc != la && lc != negative, 27);
    const int id = std::ios_base::xalloc();
    long* ld = &stream_a->iword(id);
    check(ld == lc, 28);
    // The retitled node is still all zero, so reaching back for its first
    // index recycles the same node once more.
    check(&stream_a->iword(ic) == lc, 29);
    stream_a->iword(ic) = 42;
    // With no all-zero node left, the next fresh index allocates a distinct
    // zeroed node.
    const int ie = std::ios_base::xalloc();
    long* le = &stream_a->iword(ie);
    check(le != lc && le != la && le != negative, 30);
    check(*le == 0, 31);
    stream_a->iword(ie) = 99;

    // Per-stream isolation: the same index in a second stream is a distinct
    // node with independent values.
    auto* stream_b = new (storage_b) ProbeDerived();
    stream_b->initialize(reinterpret_cast<Streambuf*>(buffer), false);
    long* lb = &stream_b->iword(ia);
    check(lb != la, 32);
    check(*lb == 0, 33);
    stream_b->iword(ia) = 77;
    check(stream_a->iword(ia) == 0x11223344, 34);
    check(stream_b->iword(ia) == 77, 35);
    check(view(stream_a)->array != view(stream_b)->array, 36);

    // The data cell agrees with every index the process drew.
    const int last = std::ios_base::xalloc();
    check(index_cell == last + 1, 37);

    // Destruction releases the runtime-owned nodes and the locale but never
    // the borrowed pointees the pointer fields reference.
    const u64 nodes_a[] = {node_of(la), node_of(negative), node_of(lc), node_of(le)};
    const u64 locale_a = view(stream_a)->locale;
    const u64 borrowed_address = reinterpret_cast<u64>(borrowed);
    stream_a->~ProbeDerived();
    for (u64 node : nodes_a) {
        check(!heap_live(node), 40);
    }
    check(!heap_live(locale_a), 41);
    check(heap_live(borrowed_address), 42);

    const u64 node_b = node_of(lb);
    const u64 locale_b = view(stream_b)->locale;
    stream_b->~ProbeDerived();
    check(!heap_live(node_b), 43);
    check(!heap_live(locale_b), 44);

    free(borrowed);
    ExitProcess(0);
}
