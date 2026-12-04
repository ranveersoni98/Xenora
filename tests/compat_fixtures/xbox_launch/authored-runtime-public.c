// SPDX-License-Identifier: GPL-3.0-or-later
// Original fixture for the documented public runtime lifecycle. It loads the
// synthetic xgameruntime module by name, resolves only public exports and
// verifies that the runtime-info query reports no installed service version.
typedef unsigned long long u64;

__declspec(dllimport) void *LoadLibraryA(const char *);
__declspec(dllimport) void *GetProcAddress(void *, const char *);
__declspec(dllimport) unsigned int FreeLibrary(void *);

typedef u64 (*fn_init)(void);
typedef void (*fn_uninit)(void);
typedef struct {
    u64 current;
    u64 available;
} runtime_info;
typedef runtime_info *(*fn_info)(runtime_info *);

int launch_entry(void) {
    void *module = LoadLibraryA("xgameruntime.dll");
    if (module == 0) return 1;

    fn_init initialize = (fn_init)GetProcAddress(module, "XGameRuntimeInitialize");
    fn_uninit uninitialize = (fn_uninit)GetProcAddress(module, "XGameRuntimeUninitialize");
    fn_info query_info = (fn_info)GetProcAddress(module, "XSystemGetRuntimeInfo");
    if (initialize == 0 || uninitialize == 0 || query_info == 0) return 2;

    if (initialize() != 0) return 3;
    runtime_info info = {0xffffffffffffffffULL, 0xffffffffffffffffULL};
    if (query_info(&info) != &info) return 4;
    // Xenora represents no installed Gaming Runtime service version.
    if (info.current != 0 || info.available != 0) return 5;
    uninitialize();
    if (FreeLibrary(module) != 1) return 6;
    return 0;
}
