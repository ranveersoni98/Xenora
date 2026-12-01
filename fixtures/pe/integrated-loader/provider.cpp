// SPDX-License-Identifier: GPL-3.0-or-later
#include "fixture.h"

extern "C" int ProviderMain(void *, unsigned int reason, void *) {
    if (reason == 1)
        return SetEnvironmentVariableA("XENORA_INTEGRATED_PROVIDER", "a");
    if (reason == 0)
        return SetEnvironmentVariableA("XENORA_INTEGRATED_PROVIDER", "d");
    return 1;
}

extern "C" unsigned int NamedValue(unsigned int value) { return value + 19; }
extern "C" unsigned int OrdinalValue(unsigned int value) { return value * 3; }
