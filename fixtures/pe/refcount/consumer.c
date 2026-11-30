// SPDX-License-Identifier: GPL-3.0-or-later
//
// Reference-counting evidence consumer: loads the same runtime module twice,
// drops one reference and proves the module stays loaded, then drops the
// second and proves it fully unloads. Pure handle arithmetic — the proof
// needs no cooperation from the module itself.

typedef unsigned int u32;

__declspec(dllimport) void *LoadLibraryA(const char *name);
__declspec(dllimport) void *GetModuleHandleA(const char *name);
__declspec(dllimport) int FreeLibrary(void *module);
__declspec(dllimport) void ExitProcess(u32 status);

void entry(void) {
    void *first = LoadLibraryA("xenora_loadlib.dll");
    if (first == (void *)0) {
        ExitProcess(31);
    }
    void *second = LoadLibraryA("xenora_loadlib.dll");
    if (second == (void *)0) {
        ExitProcess(32);
    }
    /* The same module returns the same handle. */
    if (second != first) {
        ExitProcess(33);
    }
    if (FreeLibrary(first) == 0) {
        ExitProcess(34);
    }
    /* One reference remains: the module must stay loaded. */
    if (GetModuleHandleA("xenora_loadlib.dll") == (void *)0) {
        ExitProcess(35);
    }
    if (FreeLibrary(second) == 0) {
        ExitProcess(36);
    }
    /* Count reached zero: the module must fully unload. */
    if (GetModuleHandleA("xenora_loadlib.dll") != (void *)0) {
        ExitProcess(37);
    }
    ExitProcess(99);
}
