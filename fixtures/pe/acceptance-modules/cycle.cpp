// SPDX-License-Identifier: GPL-3.0-or-later
//
// Negative control: left.dll and right.dll import from each other.

#include "common.h"

#ifdef SIDE_LEFT
IMPORT u32 RightValue(void);
EXPORT u32 LeftValue(void) { return 1; }
extern "C" int DllMain(void *, u32, void *) { return RightValue() != 0; }
#else
IMPORT u32 LeftValue(void);
EXPORT u32 RightValue(void) { return 2; }
extern "C" int DllMain(void *, u32, void *) { return LeftValue() != 0; }
#endif
