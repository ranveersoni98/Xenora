// SPDX-License-Identifier: GPL-3.0-or-later
// Cycle experiment module A: imports from B, initializes against it.
typedef unsigned int u32;

__declspec(dllimport) u32 XenoraBValue(void);

__declspec(dllexport) u32 XenoraAValue(void) {
    return 7;
}

__declspec(dllexport) u32 XenoraASeenB;
__declspec(dllexport) u32 XenoraAInit;

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) {
        XenoraASeenB = XenoraBValue();
        XenoraAInit = 1;
    }
    return 1;
}
