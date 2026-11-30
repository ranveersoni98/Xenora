// SPDX-License-Identifier: GPL-3.0-or-later
// Refusing module: attach declines, so the loader must unwind it completely.
typedef unsigned int u32;

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) {
        return 0;
    }
    return 1;
}
