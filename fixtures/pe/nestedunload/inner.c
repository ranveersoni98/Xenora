// SPDX-License-Identifier: GPL-3.0-or-later
//
// Inner module of the nested-unload experiment: loaded by the outer module's
// attach, then freed by the outer module's DETACH — its own detach must run
// nested inside the outer detach frame. Probe armed by the consumer.

typedef unsigned int u32;

__declspec(dllexport) u32 XenoraInnerInit;

static u32 *inner_probe_slot;
static u32 *inner_probe_counter;

__declspec(dllexport) void XenoraInnerArm(u32 *slot, u32 *counter) {
    inner_probe_slot = slot;
    inner_probe_counter = counter;
    if (slot != (u32 *)0) {
        *slot = 0;
    }
}

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) {
        XenoraInnerInit = 42;
    } else if (reason == 0) {
        if (inner_probe_slot != (u32 *)0 && inner_probe_counter != (u32 *)0) {
            *inner_probe_counter += 1;
            *inner_probe_slot = *inner_probe_counter;
        }
    }
    return 1;
}
