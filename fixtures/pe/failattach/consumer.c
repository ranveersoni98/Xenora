// SPDX-License-Identifier: GPL-3.0-or-later
// Consumer: loads the outer module and checks both unwind probes.
typedef unsigned int u32;

__declspec(dllimport) void *LoadLibraryA(const char *name);
__declspec(dllimport) void *GetProcAddress(void *module, const char *name);
__declspec(dllimport) void ExitProcess(u32 status);

void entry(void) {
    void *outer = LoadLibraryA("xenora_nested_outer.dll");
    if (outer == (void *)0) {
        ExitProcess(31);
    }
    u32 *load_null = (u32 *)GetProcAddress(outer, "XenoraOuterLoadNull");
    u32 *unregistered = (u32 *)GetProcAddress(outer, "XenoraOuterUnregistered");
    if (load_null == (u32 *)0 || unregistered == (u32 *)0) {
        ExitProcess(32);
    }
    if (*load_null != 1) {
        ExitProcess(41);
    }
    if (*unregistered != 1) {
        ExitProcess(42);
    }
    ExitProcess(99);
}
