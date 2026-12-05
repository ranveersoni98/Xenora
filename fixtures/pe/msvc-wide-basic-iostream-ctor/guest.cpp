// SPDX-License-Identifier: GPL-3.0-or-later
// Original single-image guests for the bounded Microsoft x64
// basic_iostream<wchar_t> constructor and destructor. Each translation unit
// declares only the exact imports under test; no vendor header or binary is
// included.
#include "ios.hpp"

extern "C" {
__declspec(dllimport) void ExitProcess(u32);
__declspec(dllimport) void* GetProcessHeap();
__declspec(dllimport) u64 HeapSize(void* heap, u32 flags, const void* address);

__declspec(dllimport) Iostream* raw_construct(Iostream* object, Streambuf* buffer, int most_derived)
    __asm("??0?$basic_iostream@_WU?$char_traits@_W@std@@@std@@QEAA@PEAV?$basic_streambuf@_WU?$char_traits@_W@std@@@1@@Z");
__declspec(dllimport) void raw_destroy(Iostream* object)
    __asm("??1?$basic_iostream@_WU?$char_traits@_W@std@@@std@@UEAA@XZ");
}

static_assert(sizeof(Iostream*) == 8, "x64 pointer");
static_assert(sizeof(WideElem) == 2, "Windows wchar_t");

[[maybe_unused]] static Mirror* view(Iostream* object) {
    return reinterpret_cast<Mirror*>(object);
}

[[maybe_unused]] static void fill_storage(Iostream* object) {
    u64* words = reinterpret_cast<u64*>(object);
    for (u64 i = 0; i < sizeof(Mirror) / 8; ++i) {
        words[i] = 0xA5A500000000ull + i;
    }
}

[[maybe_unused]] static void check_guest_owned_words(Mirror* fields) {
    u64* words = reinterpret_cast<u64*>(fields);
    const u64 preserved[] = {0, 2, 3, 4};
    for (u64 index = 0; index < sizeof(preserved) / sizeof(preserved[0]); ++index) {
        const u64 i = preserved[index];
        if (words[i] != 0xA5A500000000ull + i) {
            ExitProcess(1);
        }
    }
}

[[maybe_unused]] static void check_initialized(Iostream* object, Streambuf* buffer, u32 state) {
    Mirror* fields = view(object);
    check_guest_owned_words(fields);
    if (fields->gcount != 0 || fields->state != state || fields->exceptions != 0 ||
        fields->flags != 0x0201 || fields->reserved_flags != 0 || fields->precision != 6 ||
        fields->width != 0 || fields->array != 0 || fields->callbacks != 0 ||
        fields->locale == 0 || fields->streambuf != reinterpret_cast<u64>(buffer) ||
        fields->tie != 0 || fields->fill != 0x20) {
        ExitProcess(2);
    }
    // The Windows wchar_t fill member is two bytes. The trailing padding is
    // not initialized by the Microsoft constructor and stays guest owned.
    const u8 expected_padding[6] = {0x00, 0x00, 0xA5, 0xA5, 0x00, 0x00};
    for (u64 index = 0; index < 6; ++index) {
        if (fields->padding[index] != expected_padding[index]) {
            ExitProcess(2);
        }
    }
}

[[maybe_unused]] static void check_locale_live(u64 locale) {
    if (HeapSize(GetProcessHeap(), 0, reinterpret_cast<const void*>(locale)) == ~u64(0)) {
        ExitProcess(3);
    }
}

[[maybe_unused]] static void check_locale_freed(u64 locale) {
    if (HeapSize(GetProcessHeap(), 0, reinterpret_cast<const void*>(locale)) != ~u64(0)) {
        ExitProcess(4);
    }
}

#if !defined(XENORA_FAULT_CONSTRUCT) && !defined(XENORA_FAULT_DESTROY) && \
    !defined(XENORA_UNSUPPORTED_STANDARD) && !defined(XENORA_UNSUPPORTED_TIDY)
static void normal_case() {
    alignas(8) static u8 storage[sizeof(Mirror) + 64];
    auto* object = reinterpret_cast<Iostream*>(storage);
    alignas(8) u8 buffer[64] = {};

    fill_storage(object);
    Iostream* result = raw_construct(object, reinterpret_cast<Streambuf*>(buffer), 1);
    if (result != object) {
        ExitProcess(5);
    }
    check_initialized(object, reinterpret_cast<Streambuf*>(buffer), 0);
    u64 first_locale = view(object)->locale;
    check_locale_live(first_locale);
    raw_destroy(object);
    check_locale_freed(first_locale);

    fill_storage(object);
    result = raw_construct(object, nullptr, 1);
    if (result != object) {
        ExitProcess(6);
    }
    check_initialized(object, nullptr, 4);
    u64 second_locale = view(object)->locale;
    check_locale_live(second_locale);
    raw_destroy(object);
    check_locale_freed(second_locale);

    // A second construction in the same storage must not depend on prior state.
    fill_storage(object);
    result = raw_construct(object, reinterpret_cast<Streambuf*>(buffer), 1);
    if (result != object) {
        ExitProcess(7);
    }
    check_initialized(object, reinterpret_cast<Streambuf*>(buffer), 0);
    raw_destroy(object);
    ExitProcess(0);
}
#endif

extern "C" void entry() {
#if defined(XENORA_FAULT_CONSTRUCT)
    raw_construct(reinterpret_cast<Iostream*>(~u64(0)), nullptr, 1);
    ExitProcess(9);
#elif defined(XENORA_FAULT_DESTROY)
    raw_destroy(reinterpret_cast<Iostream*>(~u64(0)));
    ExitProcess(9);
#elif defined(XENORA_UNSUPPORTED_STANDARD)
    alignas(8) static u8 storage[sizeof(Mirror) + 64];
    auto* object = reinterpret_cast<Iostream*>(storage);
    fill_storage(object);
    raw_construct(object, nullptr, 1);
    view(object)->standard = 1;
    raw_destroy(object);
    ExitProcess(9);
#elif defined(XENORA_UNSUPPORTED_TIDY)
    alignas(8) static u8 storage[sizeof(Mirror) + 64];
    auto* object = reinterpret_cast<Iostream*>(storage);
    fill_storage(object);
    raw_construct(object, nullptr, 1);
    view(object)->callbacks = reinterpret_cast<u64>(storage);
    raw_destroy(object);
    ExitProcess(9);
#else
    normal_case();
#endif
}
