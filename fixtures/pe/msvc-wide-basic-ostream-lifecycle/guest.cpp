// SPDX-License-Identifier: GPL-3.0-or-later
// Original single-image guests for the bounded Microsoft x64
// basic_ostream<wchar_t> lifecycle. Each translation unit declares only the
// exact imports under test; no vendor header or binary is included.
#include "ios.hpp"

extern "C" {
__declspec(dllimport) void ExitProcess(u32);
__declspec(dllimport) void* GetProcessHeap();
__declspec(dllimport) u64 HeapSize(void* heap, u32 flags, const void* address);
__declspec(dllimport) void* malloc(unsigned long long);
__declspec(dllimport) void free(void*);

__declspec(dllimport) Ostream* raw_construct(Ostream* object, Streambuf* buffer, bool standard,
                                             int most_derived)
    __asm("??0?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAA@PEAV?$basic_streambuf@_WU?$char_traits@_W@std@@@1@_N@Z");
__declspec(dllimport) void raw_destroy_complete(Ostream* object)
    __asm("??_D?$basic_ostream@_WU?$char_traits@_W@std@@@std@@QEAAXXZ");
__declspec(dllimport) const int ostream_vbtable[2]
    __asm("??_8?$basic_ostream@_WU?$char_traits@_W@std@@@std@@7B@");
}

static_assert(sizeof(wchar_t) == 2, "Windows wchar_t");

[[maybe_unused]] static Mirror* view(Ostream* object) {
    return reinterpret_cast<Mirror*>(object);
}

[[maybe_unused]] static void fill_storage(Ostream* object) {
    u64* words = reinterpret_cast<u64*>(object);
    for (u64 i = 0; i < sizeof(Mirror) / 8; ++i) {
        words[i] = 0xA5A500000000ull + i;
    }
}

[[maybe_unused]] static bool heap_live(u64 address) {
    return HeapSize(GetProcessHeap(), 0, reinterpret_cast<const void*>(address)) != ~u64(0);
}

// The scalar deleting destructor is virtual-table slot 0, exactly as the
// compiler calls it for `delete stream`: entered with `this` at the virtual
// base and the flag word in rdx.
[[maybe_unused]] static void* deleting_destroy(Ostream* object, u32 flags) {
    void* ios_base = reinterpret_cast<u8*>(object) + 16;
    void** vftable = *reinterpret_cast<void***>(ios_base);
    auto deleter = reinterpret_cast<void* (*)(void*, u32)>(vftable[0]);
    return deleter(ios_base, flags);
}

[[maybe_unused]] static void check_initialized(Ostream* object, Streambuf* buffer, u32 state) {
    Mirror* fields = view(object);
    if (fields->vbtable != reinterpret_cast<u64>(&ostream_vbtable[0]) ||
        ostream_vbtable[0] != 0 || ostream_vbtable[1] != 16 || fields->vtordisp != 0) {
        ExitProcess(1);
    }
    if (fields->state != state || fields->exceptions != 0 || fields->flags != 0x0201 ||
        fields->reserved_flags != 0 || fields->precision != 6 || fields->width != 0 ||
        fields->array != 0 || fields->callbacks != 0 || fields->locale == 0 ||
        fields->streambuf != reinterpret_cast<u64>(buffer) || fields->tie != 0 ||
        fields->fill != 0x20) {
        ExitProcess(2);
    }
    // The Windows wchar_t fill member is two bytes. Its six trailing padding
    // bytes stay guest owned with their poison intact.
    const u8 expected_padding[6] = {0x00, 0x00, 0xA5, 0xA5, 0x00, 0x00};
    for (u64 index = 0; index < 6; ++index) {
        if (fields->padding[index] != expected_padding[index]) {
            ExitProcess(3);
        }
    }
    if (!heap_live(fields->locale)) {
        ExitProcess(4);
    }
}

#if !defined(XENORA_FAULT_CONSTRUCT) && !defined(XENORA_UNSUPPORTED_STANDARD) && \
    !defined(XENORA_UNSUPPORTED_DELETE_FLAGS)
extern "C" void entry() {
    alignas(8) static u8 storage[sizeof(Mirror)];
    auto* object = reinterpret_cast<Ostream*>(storage);
    alignas(8) u8 buffer[64] = {};

    // Ordinary construction in automatic storage, then complete destruction.
    fill_storage(object);
    Ostream* result =
        raw_construct(object, reinterpret_cast<Streambuf*>(buffer), false, 1);
    if (result != object) {
        ExitProcess(5);
    }
    check_initialized(object, reinterpret_cast<Streambuf*>(buffer), 0);
    u64 locale = view(object)->locale;
    raw_destroy_complete(object);
    if (heap_live(locale)) {
        ExitProcess(6);
    }

    // A null buffer constructs with badbit, exactly as init documents.
    fill_storage(object);
    result = raw_construct(object, nullptr, false, 1);
    if (result != object) {
        ExitProcess(7);
    }
    check_initialized(object, nullptr, 4);
    raw_destroy_complete(object);

    // Heap construction released through the scalar deleting destructor.
    void* storage_heap = malloc(sizeof(Mirror));
    if (storage_heap == nullptr) {
        ExitProcess(8);
    }
    auto* heap_object = reinterpret_cast<Ostream*>(storage_heap);
    fill_storage(heap_object);
    result = raw_construct(heap_object, reinterpret_cast<Streambuf*>(buffer), false, 1);
    if (result != heap_object) {
        ExitProcess(9);
    }
    u64 heap_locale = view(heap_object)->locale;
    if (deleting_destroy(heap_object, 1) != heap_object) {
        ExitProcess(10);
    }
    if (heap_live(heap_locale) || heap_live(reinterpret_cast<u64>(heap_object))) {
        ExitProcess(11);
    }

    // Deleting destruction without the storage flag keeps the block.
    storage_heap = malloc(sizeof(Mirror));
    if (storage_heap == nullptr) {
        ExitProcess(12);
    }
    heap_object = reinterpret_cast<Ostream*>(storage_heap);
    fill_storage(heap_object);
    result = raw_construct(heap_object, reinterpret_cast<Streambuf*>(buffer), false, 1);
    if (result != heap_object) {
        ExitProcess(13);
    }
    heap_locale = view(heap_object)->locale;
    deleting_destroy(heap_object, 0);
    if (heap_live(heap_locale)) {
        ExitProcess(14);
    }
    if (!heap_live(reinterpret_cast<u64>(heap_object))) {
        ExitProcess(15);
    }
    free(storage_heap);
    ExitProcess(0);
}
#endif

#if defined(XENORA_FAULT_CONSTRUCT)
extern "C" void entry() {
    raw_construct(reinterpret_cast<Ostream*>(~u64(0)), nullptr, false, 1);
    ExitProcess(16);
}
#endif

#if defined(XENORA_UNSUPPORTED_STANDARD)
extern "C" void entry() {
    alignas(8) static u8 storage[sizeof(Mirror)];
    auto* object = reinterpret_cast<Ostream*>(storage);
    fill_storage(object);
    raw_construct(object, nullptr, true, 1);
    ExitProcess(17);
}
#endif

#if defined(XENORA_UNSUPPORTED_DELETE_FLAGS)
extern "C" void entry() {
    alignas(8) static u8 storage[sizeof(Mirror)];
    auto* object = reinterpret_cast<Ostream*>(storage);
    alignas(8) u8 buffer[64] = {};
    fill_storage(object);
    raw_construct(object, reinterpret_cast<Streambuf*>(buffer), false, 1);
    deleting_destroy(object, 2);
    ExitProcess(18);
}
#endif
