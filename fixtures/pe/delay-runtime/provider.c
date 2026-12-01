// SPDX-License-Identifier: GPL-3.0-or-later
typedef unsigned int u32;

static volatile u32 attach_marker;

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) {
        attach_marker += 100;
    }
    return 1;
}

u32 DelayNamed(u32 value) {
    return attach_marker + 3 * value;
}

u32 DelayOrdinal(u32 value) {
    return attach_marker + 5 * value;
}
