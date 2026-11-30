// SPDX-License-Identifier: GPL-3.0-or-later
//
// Nested-load fixture consumer. This no-CRT EXE loads only the outer module
// by name and inspects what its DllMain observed. Distinct small statuses
// identify each outcome; success exits exactly 66. Nothing here is derived
// from any commercial binary.

typedef unsigned int u32;

__declspec(dllimport) void *LoadLibraryA(const char *name);
__declspec(dllimport) void *GetProcAddress(void *module, const char *name);
__declspec(dllimport) void ExitProcess(u32 status);

void entry(void) {
    void *outer = LoadLibraryA("xenora_nested_outer.dll");
    if (outer == (void *)0) {
        ExitProcess(50);
    }
    u32 *ok = (u32 *)GetProcAddress(outer, "XenoraOuterLoadOk");
    u32 *gpa = (u32 *)GetProcAddress(outer, "XenoraOuterGpaOk");
    u32 *seen = (u32 *)GetProcAddress(outer, "XenoraOuterInnerInitSeen");
    if (ok == (u32 *)0 || gpa == (u32 *)0 || seen == (u32 *)0) {
        ExitProcess(55);
    }
    /* 51 means the nested load itself returned null — the honest outcome
       when the inner module is not provisioned. */
    if (*ok == 0) {
        ExitProcess(51);
    }
    if (*gpa == 0) {
        ExitProcess(53);
    }
    /* The inner initialization must have completed before the outer DllMain
       continued: anything else is a nested-ordering violation. */
    if (*seen != 42) {
        ExitProcess(54);
    }
    ExitProcess(66);
}
