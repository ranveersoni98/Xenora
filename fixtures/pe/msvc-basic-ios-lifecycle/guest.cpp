// SPDX-License-Identifier: GPL-3.0-or-later
// Original single-image guests for the bounded Microsoft x64 basic_ios<char>
// lifecycle. Every variant declares only imports a normal hosted C++ compiler
// emits for these declarations; raw aliases drive the invalid-object controls
// without writing a virtual-table pointer first.
#include "ios.hpp"

extern "C" {
__declspec(dllimport) void ExitProcess(u32);
__declspec(dllimport) void* GetProcessHeap();
__declspec(dllimport) u64 HeapSize(void* heap, u32 flags, const void* address);

__declspec(dllimport) Probe* raw_construct(Probe* object)
    __asm("??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ");
__declspec(dllimport) void raw_destroy(Probe* object)
    __asm("??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ");
__declspec(dllimport) void raw_init(Probe* object, Streambuf* buffer, bool standard)
    __asm("?init@?$basic_ios@DU?$char_traits@D@std@@@std@@IEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@_N@Z");
__declspec(dllimport) void* raw_base_construct(void* object)
    __asm("??0ios_base@std@@IEAA@XZ");
__declspec(dllimport) void raw_base_destroy(void* object)
    __asm("??1ios_base@std@@UEAA@XZ");
}

inline void* operator new(u64, void* address) noexcept { return address; }
void operator delete(void*, void*) noexcept {}
void operator delete(void*, u64) noexcept {}

[[maybe_unused]] static Mirror* view(Probe* object) { return reinterpret_cast<Mirror*>(object); }

[[maybe_unused]] static void zero_storage(ProbeDerived* object) {
    u8* bytes = reinterpret_cast<u8*>(object);
    for (u64 i = 0; i < sizeof(ProbeDerived); ++i) {
        bytes[i] = 0;
    }
}

[[maybe_unused]] static void check_constructed(Probe* object) {
    Mirror* fields = view(object);
    if (fields->standard != 0 || fields->state != 0 || fields->exceptions != 0 ||
        fields->flags != 0 || fields->precision != 0 || fields->width != 0 ||
        fields->array != 0 || fields->callbacks != 0 || fields->locale != 0 ||
        fields->streambuf != 0 || fields->tie != 0 || fields->fill != 0) {
        ExitProcess(1);
    }
}

[[maybe_unused]] static void check_initialized(Probe* object, Streambuf* buffer, u32 state) {
    Mirror* fields = view(object);
    if (fields->standard != 0 || fields->state != state || fields->exceptions != 0 ||
        fields->flags != 0x0201 || fields->precision != 6 || fields->width != 0 ||
        fields->array != 0 || fields->callbacks != 0 || fields->locale == 0 ||
        fields->streambuf != reinterpret_cast<u64>(buffer) || fields->tie != 0 ||
        fields->fill != 0x20) {
        ExitProcess(2);
    }
    if (object->rdstate() != static_cast<int>(state) || object->good() != (state == 0) ||
        object->bad() != (state == 4)) {
        ExitProcess(3);
    }
}

[[maybe_unused]] static void check_locale_freed(u64 locale) {
    if (HeapSize(GetProcessHeap(), 0, reinterpret_cast<const void*>(locale)) != ~u64(0)) {
        ExitProcess(4);
    }
}

#if !defined(XENORA_FAULT_CONSTRUCT) && !defined(XENORA_FAULT_INIT) && \
    !defined(XENORA_FAULT_DESTROY) && !defined(XENORA_UNSUPPORTED_STANDARD) && \
    !defined(XENORA_UNSUPPORTED_TIDY) && !defined(XENORA_BASE_LIFECYCLE)
static void normal_case() {
    alignas(8) static u8 storage[sizeof(ProbeDerived) + 128];
    auto* object = reinterpret_cast<ProbeDerived*>(storage);
    zero_storage(object);
    ProbeDerived* base = new (object) ProbeDerived();
    check_constructed(base);
    base->initialize(nullptr, false);
    check_initialized(base, nullptr, 4);
    u64 first_locale = view(base)->locale;
    base->~ProbeDerived();
    check_locale_freed(first_locale);

    zero_storage(object);
    base = new (object) ProbeDerived();
    check_constructed(base);
    alignas(8) u8 buffer[64] = {};
    base->initialize(reinterpret_cast<Streambuf*>(buffer), false);
    check_initialized(base, reinterpret_cast<Streambuf*>(buffer), 0);
    u64 second_locale = view(base)->locale;
    if (second_locale == 0) {
        ExitProcess(5);
    }
    base->~ProbeDerived();
    check_locale_freed(second_locale);
    ExitProcess(0);
}
#endif

#if defined(XENORA_BASE_LIFECYCLE)
static void base_lifecycle_case() {
    alignas(8) static u8 storage[sizeof(ProbeDerived) + 128];
    auto* object = reinterpret_cast<ProbeDerived*>(storage);
    zero_storage(object);
    Mirror* fields = view(object);
    fields->vptr = 0x1111;
    fields->standard = 0x2222;
    fields->state = 0x3333;
    fields->exceptions = 0x4444;
    fields->flags = 0x5555;
    fields->precision = 0x6666;
    fields->width = 0x7777;
    fields->array = 0x8888;
    fields->callbacks = 0x9999;
    fields->locale = 0xaaaa;
    fields->streambuf = 0xbbbb;
    fields->tie = 0xcccc;
    fields->fill = 0xdd;

    void* base = raw_base_construct(object);
    if (base != object || fields->vptr != 0x1111 || fields->standard != 0 ||
        fields->state != 0 || fields->exceptions != 0 || fields->flags != 0 ||
        fields->precision != 0 || fields->width != 0 || fields->array != 0 ||
        fields->callbacks != 0 || fields->locale != 0 || fields->streambuf != 0xbbbb ||
        fields->tie != 0xcccc || fields->fill != 0xdd) {
        ExitProcess(6);
    }
    raw_base_destroy(base);

    zero_storage(object);
    ProbeDerived* derived = new (object) ProbeDerived();
    alignas(8) u8 buffer[64] = {};
    derived->initialize(reinterpret_cast<Streambuf*>(buffer), false);
    u64 locale = view(derived)->locale;
    if (locale == 0) {
        ExitProcess(7);
    }
    raw_base_destroy(derived);
    check_locale_freed(locale);
    ExitProcess(0);
}
#endif

extern "C" void entry() {
#if defined(XENORA_FAULT_CONSTRUCT)
    raw_construct(reinterpret_cast<Probe*>(~u64(0)));
    ExitProcess(9);
#elif defined(XENORA_FAULT_INIT)
    alignas(8) static u8 storage[sizeof(ProbeDerived) + 128];
    auto* object = reinterpret_cast<ProbeDerived*>(storage);
    Probe* base = new (object) ProbeDerived();
    raw_init(reinterpret_cast<Probe*>(~u64(0)), nullptr, false);
    (void)base;
    ExitProcess(9);
#elif defined(XENORA_FAULT_DESTROY)
    alignas(8) static u8 storage[sizeof(ProbeDerived) + 128];
    auto* object = reinterpret_cast<ProbeDerived*>(storage);
    ProbeDerived* base = new (object) ProbeDerived();
    base->initialize(nullptr, false);
    raw_destroy(reinterpret_cast<Probe*>(~u64(0)));
    ExitProcess(9);
#elif defined(XENORA_UNSUPPORTED_STANDARD)
    alignas(8) static u8 storage[sizeof(ProbeDerived) + 128];
    auto* object = reinterpret_cast<ProbeDerived*>(storage);
    ProbeDerived* base = new (object) ProbeDerived();
    alignas(8) u8 buffer[64] = {};
    base->initialize(reinterpret_cast<Streambuf*>(buffer), true);
    ExitProcess(9);
#elif defined(XENORA_UNSUPPORTED_TIDY)
    alignas(8) static u8 storage[sizeof(ProbeDerived) + 128];
    auto* object = reinterpret_cast<ProbeDerived*>(storage);
    ProbeDerived* base = new (object) ProbeDerived();
    base->initialize(nullptr, false);
    view(base)->callbacks = reinterpret_cast<u64>(storage);
    base->~ProbeDerived();
    ExitProcess(9);
#elif defined(XENORA_BASE_LIFECYCLE)
    base_lifecycle_case();
#else
    normal_case();
#endif
}
