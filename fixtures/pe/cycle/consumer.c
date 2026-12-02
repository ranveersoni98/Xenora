// SPDX-License-Identifier: GPL-3.0-or-later
// Cycle experiment consumer: loads only module A; the batch contains the
// import cycle. Probes verify both modules initialized and cross-calls bind.
typedef unsigned int u32;

__declspec(dllimport) void *LoadLibraryA(const char *name);
__declspec(dllimport) void *LoadLibraryW(const unsigned short *name);
__declspec(dllimport) void *LoadLibraryExA(const char *name, void *file, u32 flags);
__declspec(dllimport) void *LoadLibraryExW(const unsigned short *name, void *file, u32 flags);
__declspec(dllimport) int GetModuleHandleExA(u32 flags, const char *name, void **module);
__declspec(dllimport) int GetModuleHandleExW(u32 flags, const unsigned short *name, void **module);
__declspec(dllimport) u32 GetLastError(void);
__declspec(dllimport) void *GetProcAddress(void *module, const char *name);
__declspec(dllimport) void *GetModuleHandleA(const char *name);
__declspec(dllimport) int FreeLibrary(void *module);
__declspec(dllimport) void ExitProcess(u32 status);

void entry(void) {
    void *a = LoadLibraryA("xenora_cycle_a.dll");
    if (a == (void *)0) {
        ExitProcess(31);
    }
    u32 *a_init = (u32 *)GetProcAddress(a, "XenoraAInit");
    u32 *a_seen = (u32 *)GetProcAddress(a, "XenoraASeenB");
    if (a_init == (u32 *)0 || a_seen == (u32 *)0) {
        ExitProcess(32);
    }
    void *b = GetModuleHandleA("xenora_cycle_b.dll");
    if (b == (void *)0) {
        ExitProcess(33);
    }
    u32 *b_init = (u32 *)GetProcAddress(b, "XenoraBInit");
    u32 *b_seen = (u32 *)GetProcAddress(b, "XenoraBSeenA");
    if (b_init == (u32 *)0 || b_seen == (u32 *)0) {
        ExitProcess(34);
    }
    if (*a_init != 1 || *b_init != 1) {
        ExitProcess(40);
    }
    /* Each module's DllMain called across the cycle: whichever initialized
       first saw the other's pure-code function through its IAT binding. */
    if (*a_seen != 13 || *b_seen != 7) {
        ExitProcess(41);
    }

    /* The non-root module is only batch-owned. Counting or releasing it
       independently could leave a live IAT referring to an unmapped peer. */
    const char *b_name = "xenora_cycle_b.dll";
    const unsigned short *b_wide = L"xenora_cycle_b.dll";
    if (LoadLibraryA(b_name) != (void *)0 || GetLastError() != 50 ||
        LoadLibraryW(b_wide) != (void *)0 || GetLastError() != 50 ||
        LoadLibraryExA(b_name, (void *)0, 0) != (void *)0 || GetLastError() != 50 ||
        LoadLibraryExW(b_wide, (void *)0, 0) != (void *)0 || GetLastError() != 50) {
        ExitProcess(45);
    }
    void *probe = b;
    if (GetModuleHandleExA(0, b_name, &probe) || probe != (void *)0 || GetLastError() != 50) {
        ExitProcess(46);
    }
    probe = b;
    if (GetModuleHandleExW(1, b_wide, &probe) || probe != (void *)0 || GetLastError() != 50) {
        ExitProcess(47);
    }
    probe = b;
    if (GetModuleHandleExA(4, (const char *)b_seen, &probe) ||
        probe != (void *)0 || GetLastError() != 50) {
        ExitProcess(48);
    }
    if (!GetModuleHandleExW(2, b_wide, &probe) || probe != b ||
        FreeLibrary(b) || GetLastError() != 50 || GetModuleHandleA(b_name) != b ||
        *b_init != 1 || *b_seen != 7) {
        ExitProcess(49);
    }

    /* Counting the root again keeps the entire batch live. */
    if (LoadLibraryA("xenora_cycle_a.dll") != a || !FreeLibrary(a) ||
        GetModuleHandleA("xenora_cycle_a.dll") != a || GetModuleHandleA(b_name) != b) {
        ExitProcess(54);
    }

    /* Unload side: freeing the root must cascade through the circular batch
       — both members fully release, no deadlock, no leak. */
    if (FreeLibrary(a) == 0) {
        ExitProcess(42);
    }
    if (GetModuleHandleA("xenora_cycle_a.dll") != (void *)0) {
        ExitProcess(43);
    }
    if (GetModuleHandleA("xenora_cycle_b.dll") != (void *)0) {
        ExitProcess(44);
    }
    /* A former non-root can be the root of a new batch after teardown. */
    b = LoadLibraryA(b_name);
    if (b == (void *)0 || LoadLibraryA(b_name) != b || !FreeLibrary(b) ||
        GetModuleHandleA(b_name) != b || !FreeLibrary(b) ||
        GetModuleHandleA(b_name) != (void *)0 ||
        GetModuleHandleA("xenora_cycle_a.dll") != (void *)0) {
        ExitProcess(55);
    }
    ExitProcess(99);
}
