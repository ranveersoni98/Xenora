// SPDX-License-Identifier: GPL-3.0-or-later
//
// Inner module of the Xenora nested-load fixture. This no-CRT DLL exists only
// to be loaded from inside another module's DllMain: its initialization
// evidence variable lets the outer module prove the nested initialization
// completed before the outer attach continued. Nothing here is derived from
// any commercial binary.

typedef unsigned int u32;

__declspec(dllexport) u32 XenoraInnerInit;

__declspec(dllexport) u32 XenoraInnerValue(void) {
    return 5;
}

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) {
        XenoraInnerInit = 42;
    }
    return 1;
}
