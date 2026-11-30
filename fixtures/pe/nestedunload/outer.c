// SPDX-License-Identifier: GPL-3.0-or-later
//
// Outer module of the nested-unload experiment: attach loads the inner module
// and keeps the handle; detach frees it — the inner unload must complete
// nested inside this detach frame before it resumes.

typedef unsigned int u32;

__declspec(dllimport) void *LoadLibraryA(const char *name);
__declspec(dllimport) int FreeLibrary(void *module);

__declspec(dllexport) u32 XenoraOuterLoadOk;

static void *inner_handle;
static u32 *outer_probe_slot;
static u32 *outer_probe_counter;

__declspec(dllexport) void XenoraOuterArm(u32 *slot, u32 *counter) {
    outer_probe_slot = slot;
    outer_probe_counter = counter;
    if (slot != (u32 *)0) {
        *slot = 0;
    }
}

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) {
        inner_handle = LoadLibraryA("xenora_nested_inner.dll");
        XenoraOuterLoadOk = inner_handle != (void *)0 ? 1 : 0;
    } else if (reason == 0) {
        if (inner_handle != (void *)0) {
            FreeLibrary(inner_handle);
            inner_handle = (void *)0;
        }
        /* The inner detach must already have completed when this write
           lands: positions prove the nesting order. */
        if (outer_probe_slot != (u32 *)0 && outer_probe_counter != (u32 *)0) {
            *outer_probe_counter += 1;
            *outer_probe_slot = *outer_probe_counter;
        }
    }
    return 1;
}
