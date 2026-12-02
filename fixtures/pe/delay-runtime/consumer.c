// SPDX-License-Identifier: GPL-3.0-or-later
// Original no-CRT witness for linker-generated delay import thunks.
typedef unsigned int u32;
typedef unsigned long long u64;

__declspec(dllimport) void *LoadLibraryA(const char *name);
__declspec(dllimport) void *GetProcAddress(void *module, const char *symbol);
__declspec(dllimport) void *GetModuleHandleA(const char *name);
__declspec(dllimport) u32 GetLastError(void);
__declspec(dllimport) char *GetCommandLineA(void);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32 status);
__declspec(dllimport) u32 DelayNamed(u32 value);
__declspec(dllimport) u32 DelayOrdinal(u32 value);
__declspec(dllimport) u32 DelayUnused(u32 value);

// The PE32+ delay directory holds eight 32-bit fields.
struct DelayDescriptor {
    u32 attributes;
    u32 dll_name;
    u32 module_handle;
    u32 iat;
    u32 names;
    u32 bound_iat;
    u32 unload_iat;
    u32 timestamp;
};

extern unsigned char __ImageBase;
static volatile u32 helper_calls;
static volatile u32 module_loads;
static volatile u32 call_unused;

// The helper intentionally implements only the original fixture's RVA-based,
// unbound imports. Errors stop this guest with distinct observable statuses.
void *__delayLoadHelper2(const struct DelayDescriptor *descriptor, void **slot) {
    ++helper_calls;
    u64 base = (u64)&__ImageBase;
    if (descriptor->attributes != 1 || descriptor->bound_iat ||
        descriptor->unload_iat || descriptor->timestamp) {
        ExitProcess(30);
    }
    void **handle = (void **)(base + descriptor->module_handle);
    u64 index = ((u64)slot - (base + descriptor->iat)) / sizeof(*slot);
    u64 name = ((const u64 *)(base + descriptor->names))[index];

    if (!*handle) {
        ++module_loads;
        *handle = LoadLibraryA((const char *)(base + descriptor->dll_name));
        if (!*handle) {
            ExitProcess(GetLastError() == 126 ? 21 : 31);
        }
    }
    const char *symbol = name >> 63
        ? (const char *)(name & 0xffff)
        : (const char *)(base + name + 2);
    void *address = GetProcAddress(*handle, symbol);
    if (!address) {
        ExitProcess(GetLastError() == 127 ? 22 : 32);
    }
    *slot = address;
    return address;
}

static int skip_requested(void) {
    const char *arg = GetCommandLineA();
    for (; *arg; ++arg) {
        if (arg[0] == ' ' && arg[1] == 's' && arg[2] == 'k' &&
            arg[3] == 'i' && arg[4] == 'p' && arg[5] == 0) {
            return 1;
        }
    }
    return 0;
}

void entry(void) {
    if (GetModuleHandleA("xenora_delay.dll") ||
        GetModuleHandleA("xenora_unused_delay.dll") || helper_calls || module_loads) {
        ExitProcess(11);
    }
    if (skip_requested()) {
        ExitProcess(10);
    }

    // Retain a real delayed import from a second unprovisioned DLL, but never
    // enter its thunk during any of the normal witness runs.
    if (call_unused) {
        ExitProcess(DelayUnused(1));
    }

    if (DelayNamed(4) != 112 || helper_calls != 1 || module_loads != 1 ||
        !GetModuleHandleA("xenora_delay.dll")) {
        ExitProcess(12);
    }
    if (DelayNamed(7) != 121 || helper_calls != 1 || module_loads != 1) {
        ExitProcess(13);
    }
    if (DelayOrdinal(5) != 125 || helper_calls != 2 || module_loads != 1) {
        ExitProcess(14);
    }
    if (DelayOrdinal(8) != 140 || helper_calls != 2 || module_loads != 1 ||
        GetModuleHandleA("xenora_unused_delay.dll")) {
        ExitProcess(15);
    }
    ExitProcess(70);
}
