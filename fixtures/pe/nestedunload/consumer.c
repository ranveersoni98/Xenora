// SPDX-License-Identifier: GPL-3.0-or-later
//
// Nested-unload experiment consumer: loads only the outer module, arms both
// detach probes against one shared counter in this image's memory, frees the
// outer module and verifies the nested unload ordering — inner first.

typedef unsigned int u32;
typedef unsigned long long u64;

__declspec(dllimport) void *LoadLibraryA(const char *name);
__declspec(dllimport) void *GetProcAddress(void *module, const char *name);
__declspec(dllimport) void *GetModuleHandleA(const char *name);
__declspec(dllimport) int FreeLibrary(void *module);
__declspec(dllimport) void ExitProcess(u32 status);

typedef void (*XenoraArmFn)(u32 *slot, u32 *counter);

static XenoraArmFn as_arm(void *address) {
    union {
        void *object;
        XenoraArmFn function;
    } convert;
    convert.object = address;
    return convert.function;
}

void entry(void) {
    void *outer = LoadLibraryA("xenora_nested_outer.dll");
    if (outer == (void *)0) {
        ExitProcess(31);
    }
    u32 *load_ok = (u32 *)GetProcAddress(outer, "XenoraOuterLoadOk");
    if (load_ok == (u32 *)0 || *load_ok != 1) {
        ExitProcess(32);
    }

    u32 inner_position = 0;
    u32 outer_position = 0;
    u32 counter = 0;

    XenoraArmFn outer_arm = as_arm(GetProcAddress(outer, "XenoraOuterArm"));
    if (outer_arm == (XenoraArmFn)0) {
        ExitProcess(33);
    }
    outer_arm(&outer_position, &counter);

    void *inner = GetModuleHandleA("xenora_nested_inner.dll");
    if (inner == (void *)0) {
        ExitProcess(34);
    }
    XenoraArmFn inner_arm = as_arm(GetProcAddress(inner, "XenoraInnerArm"));
    if (inner_arm == (XenoraArmFn)0) {
        ExitProcess(35);
    }
    inner_arm(&inner_position, &counter);

    if (FreeLibrary(outer) == 0) {
        ExitProcess(36);
    }
    if (inner_position == 0 || outer_position == 0) {
        ExitProcess(40);
    }
    if (inner_position >= outer_position) {
        ExitProcess(41);
    }
    ExitProcess(99);
}
