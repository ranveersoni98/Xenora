// SPDX-License-Identifier: GPL-3.0-or-later
// Static cycle consumer: imports both circular members statically, so package
// startup must initialize the strongly connected component before the process
// entry runs. Probes read the modules' own exported evidence.
typedef unsigned int u32;

__declspec(dllimport) u32 XenoraAInit;
__declspec(dllimport) u32 XenoraASeenB;
__declspec(dllimport) u32 XenoraBInit;
__declspec(dllimport) u32 XenoraBSeenA;
__declspec(dllimport) void ExitProcess(u32 status);

void entry(void) {
    /* Both members of the import cycle must have initialized before entry:
       their DllMain cross-calls bind through the batch-complete IAT. */
    if (XenoraAInit != 1) {
        ExitProcess(50);
    }
    if (XenoraBInit != 1) {
        ExitProcess(51);
    }
    if (XenoraASeenB != 13) {
        ExitProcess(52);
    }
    if (XenoraBSeenA != 7) {
        ExitProcess(53);
    }
    ExitProcess(99);
}
