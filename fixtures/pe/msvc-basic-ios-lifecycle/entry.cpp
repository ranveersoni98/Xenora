// SPDX-License-Identifier: GPL-3.0-or-later
#include "ios.hpp"

extern "C" {
__declspec(dllimport) void ExitProcess(u32);
__declspec(dllimport) void* GetProcessHeap();
__declspec(dllimport) u64 HeapSize(void* heap, u32 flags, const void* address);
}

static void zero(void* address, u64 size) {
    u8* bytes = static_cast<u8*>(address);
    for (u64 index = 0; index < size; ++index) {
        bytes[index] = 0;
    }
}

extern "C" int entry() {
    alignas(8) static u8 storage[sizeof(ProbeDerived) + 128];
    alignas(8) u8 buffer[64] = {};
    void* heap = GetProcessHeap();

    for (u32 pass = 0; pass < 2; ++pass) {
        zero(storage, sizeof(storage));
        Probe* object = XenoraConstructIos(storage, reinterpret_cast<Streambuf*>(buffer));
        if (object == nullptr) {
            return 11;
        }
        Mirror* fields = reinterpret_cast<Mirror*>(object);
        u64 locale = fields->locale;
        if (locale == 0 || XenoraConsumerState(object) != 0) {
            return 12;
        }
        if (HeapSize(heap, 0, reinterpret_cast<const void*>(locale)) == ~u64(0)) {
            return 13;
        }
        if (XenoraConsumerDestroy(object) != 0) {
            return 14;
        }
        if (HeapSize(heap, 0, reinterpret_cast<const void*>(locale)) != ~u64(0)) {
            return 15;
        }
    }
    return 70;
}
