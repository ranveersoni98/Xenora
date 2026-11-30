// SPDX-License-Identifier: GPL-3.0-or-later
// Outer module: its attach loads the refusing module, then probes whether the
// failed batch fully unregistered — GetModuleHandle must return null.
typedef unsigned int u32;

__declspec(dllimport) void *LoadLibraryA(const char *name);
__declspec(dllimport) void *GetModuleHandleA(const char *name);

__declspec(dllexport) u32 XenoraOuterLoadNull;
__declspec(dllexport) u32 XenoraOuterUnregistered;

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) {
        void *failed = LoadLibraryA("xenora_nested_fail.dll");
        XenoraOuterLoadNull = failed == (void *)0 ? 1 : 0;
        XenoraOuterUnregistered =
            GetModuleHandleA("xenora_nested_fail.dll") == (void *)0 ? 1 : 0;
    }
    return 1;
}
