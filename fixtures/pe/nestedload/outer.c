// SPDX-License-Identifier: GPL-3.0-or-later
//
// Outer module of the Xenora nested-load fixture. This no-CRT DLL exercises
// the loader-reentrancy contract: its process attach loads the inner module
// by name, resolves the initialization evidence export and records what it
// observed, so the consumer can prove Windows nested-loader ordering —
// the inner initialization must complete before this DllMain continues.
// Nothing here is derived from any commercial binary.

typedef unsigned int u32;

__declspec(dllimport) void *LoadLibraryA(const char *name);
__declspec(dllimport) void *GetProcAddress(void *module, const char *name);

__declspec(dllexport) u32 XenoraOuterLoadOk;
__declspec(dllexport) u32 XenoraOuterGpaOk;
__declspec(dllexport) u32 XenoraOuterInnerInitSeen;

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) {
        void *inner = LoadLibraryA("xenora_nested_inner.dll");
        XenoraOuterLoadOk = inner != (void *)0 ? 1 : 0;
        if (inner != (void *)0) {
            u32 *init = (u32 *)GetProcAddress(inner, "XenoraInnerInit");
            XenoraOuterGpaOk = init != (u32 *)0 ? 1 : 0;
            if (init != (u32 *)0) {
                XenoraOuterInnerInitSeen = *init;
            }
        }
    }
    return 1;
}
