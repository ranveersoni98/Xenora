// SPDX-License-Identifier: GPL-3.0-or-later
// Cycle experiment consumer: loads only module A; the batch contains the
// import cycle. Probes verify both modules initialized and cross-calls bind.
typedef unsigned int u32;

__declspec(dllimport) void *LoadLibraryA(const char *name);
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
    ExitProcess(99);
}
