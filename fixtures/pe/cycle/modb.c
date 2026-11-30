// SPDX-License-Identifier: GPL-3.0-or-later
// Cycle experiment module B: imports from A, initializing the cycle.
typedef unsigned int u32;

__declspec(dllimport) u32 XenoraAValue(void);

__declspec(dllexport) u32 XenoraBValue(void) {
    return 13;
}

__declspec(dllexport) u32 XenoraBSeenA;
__declspec(dllexport) u32 XenoraBInit;

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) {
        XenoraBSeenA = XenoraAValue();
        XenoraBInit = 1;
    }
    return 1;
}
