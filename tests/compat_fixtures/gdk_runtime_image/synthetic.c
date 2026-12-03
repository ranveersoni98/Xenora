// SPDX-License-Identifier: GPL-3.0-or-later
// Authored import-discovery probe; no private ABI calls are assumed.
typedef unsigned int u32;
typedef unsigned short u16;
typedef unsigned long long u64;
__declspec(dllimport) u64 LoadLibraryExW(const u16 *, u64, u32);
__declspec(dllimport) void *GetProcAddress(u64, const char *);
__declspec(dllimport) u32 GetLastError(void);
__declspec(dllimport) int FreeLibrary(u64);
static const u16 name[] = {'x','g','a','m','e','r','u','n','t','i','m','e','.','d','l','l',0};

int entry(void) {
    u64 module = LoadLibraryExW(name, 0, 0x800);
    if (!module) return 1;
    if (!GetProcAddress(module, "XGameRuntimeInitialize")) return 2;
    const char *private_names[] = {
        "QueryApiImpl", "InitializeApiImpl", "InitializeApiImplEx",
        "InitializeApiImplEx2", "XErrorReport", "UninitializeApiImpl"
    };
    for (u32 index = 0; index < sizeof(private_names) / sizeof(private_names[0]); ++index) {
        if (GetProcAddress(module, private_names[index]) || GetLastError() != 127) return 3;
    }
    if (!FreeLibrary(module)) return 4;
    return 0;
}
