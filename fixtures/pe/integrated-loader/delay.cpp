// SPDX-License-Identifier: GPL-3.0-or-later
#include "fixture.h"

// The public PE/COFF delay-import descriptor and helper ABI describe an RVA
// name, module-handle location, delay IAT and lookup table. The helper here is
// limited to this fixture's immutable linker-produced descriptor and two slots.
// See https://learn.microsoft.com/en-us/windows/win32/debug/pe-format#delay-load-import-tables
// and https://learn.microsoft.com/en-us/cpp/build/reference/understanding-the-helper-function
struct DelayDescriptor {
    unsigned int attributes, name, handle, iat, lookup, bound, unload, timestamp;
};
static_assert(sizeof(DelayDescriptor) == 32);

extern "C" char __ImageBase;
static void **module_slot;
static unsigned int resolutions;

template <typename T> static T *at(unsigned int rva, unsigned int count = 1) {
    // The fixture image and each linker-created table are below 64 KiB.
    if (rva == 0 || rva >= 0x10000 || count * sizeof(T) > 0x10000 - rva)
        ExitProcess(70);
    return reinterpret_cast<T *>(reinterpret_cast<unsigned long long>(&__ImageBase) + rva);
}

extern "C" void *__delayLoadHelper2(const DelayDescriptor *descriptor, void **slot) {
    if (descriptor->attributes != 1 || descriptor->bound || descriptor->unload || descriptor->timestamp)
        ExitProcess(71);
    const char *name = at<char>(descriptor->name, sizeof(provider_name));
    for (unsigned int i = 0; i < sizeof(provider_name); ++i)
        if (name[i] != provider_name[i])
            ExitProcess(72);
    void **handle = at<void *>(descriptor->handle);
    void **iat = at<void *>(descriptor->iat, 2);
    const auto *lookup = at<unsigned long long>(descriptor->lookup, 3);
    if ((slot != iat && slot != iat + 1) || !lookup[0] || !lookup[1] || lookup[2])
        ExitProcess(73);
    if (module_slot && module_slot != handle)
        ExitProcess(74);
    module_slot = handle;
    if (!*handle) {
        *handle = LoadLibraryExA(name, nullptr, 0);
        if (!*handle)
            ExitProcess(75);
    }
    const unsigned long long entry = lookup[slot == iat ? 0 : 1];
    const char *symbol;
    if (entry == 0x8000000000000007ULL) {
        symbol = reinterpret_cast<const char *>(7ULL);
    } else {
        if (entry >> 32)
            ExitProcess(76);
        constexpr char expected[] = "NamedValue";
        symbol = at<char>(static_cast<unsigned int>(entry), 2 + sizeof(expected)) + 2;
        for (unsigned int i = 0; i < sizeof(expected); ++i)
            if (symbol[i] != expected[i])
                ExitProcess(77);
    }
    void *address = GetProcAddress(*handle, symbol);
    if (!address || ++resolutions > 2)
        ExitProcess(78);
    *slot = address;
    return address;
}

extern "C" __declspec(dllexport) unsigned int Resolutions() { return resolutions; }

extern "C" __declspec(dllexport) int ReleaseProvider() {
    // The guest uses no delay thunk after this final release. The owning root
    // image is unloaded next, discarding both patched slots.
    if (!module_slot || !*module_slot || resolutions != 2 || !FreeLibrary(*module_slot))
        return 0;
    *module_slot = nullptr;
    return 1;
}
