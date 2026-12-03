// SPDX-License-Identifier: GPL-3.0-or-later
typedef unsigned int u32;
typedef unsigned short u16;
typedef unsigned long long u64;
struct runtime_info { u64 runtime_version; u64 available_version; };
struct runtime_options { u32 source; u32 padding; const char *config; };
__declspec(dllimport) u64 LoadLibraryExW(const u16 *, u64, u32);
__declspec(dllimport) void *GetProcAddress(u64, const char *);
__declspec(dllimport) u32 GetLastError(void);
__declspec(dllimport) int FreeLibrary(u64);
static const u16 name[] = {'x','g','a','m','e','r','u','n','t','i','m','e','.','d','l','l',0};

int entry(void) {
    if (LoadLibraryExW(name, 0, 0x80000000u) != 0 || GetLastError() != 50) return 1;
    u64 module = LoadLibraryExW(name, 0, 0x800);
    if (!module) return 2;
    typedef u32 (*init_fn)(void);
    typedef u32 (*options_fn)(const struct runtime_options *);
    typedef void (*uninit_fn)(void);
    typedef struct runtime_info (*info_fn)(void);
    typedef u32 (*state_fn)(void);
    init_fn init = (init_fn)GetProcAddress(module, "XGameRuntimeInitialize");
    options_fn options = (options_fn)GetProcAddress(module, "XGameRuntimeInitializeWithOptions");
    uninit_fn uninit = (uninit_fn)GetProcAddress(module, "XGameRuntimeUninitialize");
    info_fn info = (info_fn)GetProcAddress(module, "XSystemGetRuntimeInfo");
    state_fn state = (state_fn)GetProcAddress(module, "XenoraFixtureInitialized");
    if (!init || !options || !uninit || !info || !state) return 3;
    if (GetProcAddress(module, "XenoraMissingExport") || GetLastError() != 127) return 4;
    const char *private_names[] = {
        "QueryApiImpl", "InitializeApiImpl", "InitializeApiImplEx",
        "InitializeApiImplEx2", "XErrorReport", "UninitializeApiImpl"
    };
    for (u32 index = 0; index < sizeof(private_names) / sizeof(private_names[0]); ++index) {
        if (GetProcAddress(module, private_names[index]) || GetLastError() != 127) return 9;
    }
    struct runtime_options defaults = {0, 0, 0};
    if (options(&defaults) || !state() || init()) return 5;
    struct runtime_info versions = info();
    if (versions.runtime_version || versions.available_version) return 6;
    uninit();
    if (state()) return 7;
    if (!FreeLibrary(module)) return 8;
    return 0;
}
