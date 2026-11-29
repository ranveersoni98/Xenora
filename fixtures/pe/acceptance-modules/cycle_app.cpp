// SPDX-License-Identifier: GPL-3.0-or-later
//
// Root of the cyclic pair. It must never run.

#include "common.h"

IMPORT u32 LeftValue(void);
IMPORT void ExitProcess(u32 status);

extern "C" void entry(void) { ExitProcess(LeftValue() + 40); }
