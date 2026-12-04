// SPDX-License-Identifier: GPL-3.0-or-later
// Original fixture for dynamic runtime discovery: LoadLibrary, named and
// ordinal GetProcAddress, initialization, interface acquisition and unload.
typedef unsigned long long u64;

__declspec(dllimport) void *LoadLibraryA(const char *);
__declspec(dllimport) void *GetProcAddress(void *, const char *);
__declspec(dllimport) unsigned int FreeLibrary(void *);

typedef u64 (*fn_init)(u64, u64, u64, void *);
typedef u64 (*fn_query)(const void *, const void *, void **);
typedef u64 (*fn_uninit)(void);
typedef u64 (*fn_unload)(void);

static const unsigned char diagnostics_class[16] = {
    0x58, 0x45, 0x4e, 0x4f, 0x52, 0x41, 0x52, 0x54,
    0x44, 0x49, 0x41, 0x47, 0x00, 0x00, 0x00, 0x01,
};
static const unsigned char diagnostics_iid[16] = {
    0x58, 0x45, 0x4e, 0x4f, 0x52, 0x41, 0x52, 0x54,
    0x49, 0x44, 0x45, 0x4e, 0x54, 0x00, 0x00, 0x02,
};

int launch_entry(void) {
    void *module = LoadLibraryA("xgameruntime.dll");
    if (module == 0) return 1;

    fn_init init = (fn_init)GetProcAddress(module, "InitializeApiImplEx2");
    fn_query query = (fn_query)GetProcAddress(module, "QueryApiImpl");
    fn_uninit uninit = (fn_uninit)GetProcAddress(module, "UninitializeApiImpl");
    fn_unload unload = (fn_unload)GetProcAddress(module, "DllCanUnloadNow");
    if (init == 0 || query == 0 || uninit == 0 || unload == 0) return 2;
    // Ordinal 4 names the same InitializeApiImplEx2 entry as the named lookup.
    if (GetProcAddress(module, (const char *)4) != (void *)init) return 3;
    // A missing name stays missing.
    if (GetProcAddress(module, "NotARuntimeExport") != 0) return 4;

    if (init(1, 2, 2, 0) != 0) return 5;
    void *object = 0;
    if (query(diagnostics_class, diagnostics_iid, &object) != 0 || object == 0) return 6;
    unsigned int refs = ((unsigned int (*)(void *))(*(void ***)object)[2])(object);
    if (refs != 0) return 7;
    if (uninit() != 0) return 8;
    if (unload() != 0) return 9;
    if (FreeLibrary(module) != 1) return 10;
    return 0;
}
