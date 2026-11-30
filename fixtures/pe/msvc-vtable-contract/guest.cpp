// SPDX-License-Identifier: GPL-3.0-or-later
// Original x86-64 guests for the basic_ios virtual-table contracts.
//
// A virtual table is an array of function slots in read-only image storage,
// not a pointer-valued global. The runtime exports the address of slot 0 as a
// data import, so the guest declares each table as an opaque byte array. This
// makes the imported value the table address itself; declaring it as
// `void*` would add a dllimport pointer indirection and read slot 0 as the
// table address. Every import is one a normal Microsoft-targeting C++
// compiler emits for these declarations; raw aliases drive the refusal modes.
#include <stdint.h>

using u8 = uint8_t;
using u32 = uint32_t;
using u64 = uint64_t;

extern "C" {
__declspec(dllimport) void ExitProcess(u32);
__declspec(dllimport) void* GetProcessHeap();
__declspec(dllimport) u64 HeapSize(void*, u32, const void*);
__declspec(dllimport) void* HeapAlloc(void*, u32, u64);

// Data imports: the runtime answers the address of virtual-function slot 0.
// Slot -1 is the type-information locator, which Xenora leaves zero.
__declspec(dllimport) extern u8 narrow_table[]
    __asm("??_7?$basic_ios@DU?$char_traits@D@std@@@std@@6B@");
__declspec(dllimport) extern u8 wide_table[]
    __asm("??_7?$basic_ios@_WU?$char_traits@_W@std@@@std@@6B@");
__declspec(dllimport) extern u8 base_table[]
    __asm("??_7ios_base@std@@6B@");

__declspec(dllimport) void* construct(void*)
    __asm("??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ");
__declspec(dllimport) void* construct_wide(void*)
    __asm("??0?$basic_ios@_WU?$char_traits@_W@std@@@std@@IEAA@XZ");
__declspec(dllimport) void* base_construct(void*)
    __asm("??0ios_base@std@@IEAA@XZ");
__declspec(dllimport) void init(void*, void*, bool)
    __asm("?init@?$basic_ios@DU?$char_traits@D@std@@@std@@IEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@_N@Z");
}

using Delete = void (*)(void*, u64);

/// Address of virtual-function slot 0 of an imported table.
[[maybe_unused]] static u8* slots(u8* table) { return table; }

[[maybe_unused]] static u64* field(void* object, u64 offset) {
    return reinterpret_cast<u64*>(reinterpret_cast<u8*>(object) + offset);
}

[[maybe_unused]] static void* live(void* object, u64 offset) {
    return reinterpret_cast<void*>(*field(object, offset));
}

extern "C" void entry() {
#if defined(XENORA_READONLY)
    // A guest write to the read-only table page must fault before the exit.
    narrow_table[0] = 0;
    ExitProcess(99);
#elif defined(XENORA_UNSUPPORTED_FLAGS)
    alignas(8) u8 storage[128] = {};
    void* object = construct(storage);
    init(object, nullptr, false);
    *reinterpret_cast<u8**>(object) = slots(narrow_table);
    const u64 entry = *reinterpret_cast<const u64*>(slots(narrow_table));
    reinterpret_cast<Delete>(entry)(object, 2);
    ExitProcess(99);
#else
    if (+narrow_table == nullptr || +wide_table == nullptr || +base_table == nullptr) {
        ExitProcess(1);
    }
    if (+narrow_table == +wide_table || +narrow_table == +base_table ||
        +wide_table == +base_table) {
        ExitProcess(2);
    }
    // The type-information locator immediately before slot 0 is zero.
    u8* narrow_slots = slots(narrow_table);
    const u64 rtti = *reinterpret_cast<const u64*>(narrow_slots - 8);
#if defined(XENORA_RTTI)
    ExitProcess(rtti == 0 ? 0 : 1);
#else
    if (rtti != 0) {
        ExitProcess(3);
    }
    void* heap = GetProcessHeap();

    // Narrow table, flags = 0: base destruction frees the locale but leaves
    // the caller's storage alone.
    alignas(8) u8 narrow_storage[128] = {};
    void* narrow = construct(narrow_storage);
    init(narrow, nullptr, false);
    void* locale = live(narrow, 64);
    if (locale == nullptr || HeapSize(heap, 0, locale) == ~u64(0)) {
        ExitProcess(4);
    }
    *reinterpret_cast<u8**>(narrow) = slots(narrow_table);
    const u64 narrow_delete = *reinterpret_cast<const u64*>(slots(narrow_table));
    reinterpret_cast<Delete>(narrow_delete)(narrow, 0);
    if (HeapSize(heap, 0, locale) != ~u64(0)) {
        ExitProcess(5);
    }

    // Wide table, flags = 1: destruction also releases the object's own
    // process-heap block.
    void* wide = HeapAlloc(heap, 0, 128);
    if (wide == nullptr) {
        ExitProcess(6);
    }
    construct_wide(wide);
    *reinterpret_cast<u8**>(wide) = slots(wide_table);
    const u64 wide_delete = *reinterpret_cast<const u64*>(slots(wide_table));
    reinterpret_cast<Delete>(wide_delete)(wide, 1);
    if (HeapSize(heap, 0, wide) != ~u64(0)) {
        ExitProcess(7);
    }

    // ios_base table, flags = 0: destroy the virtual base in place.
    alignas(8) u8 base_storage[64] = {};
    void* base = base_construct(base_storage);
    *reinterpret_cast<u8**>(base) = slots(base_table);
    const u64 base_delete = *reinterpret_cast<const u64*>(slots(base_table));
    reinterpret_cast<Delete>(base_delete)(base, 0);

    ExitProcess(0);
#endif
#endif
}
