// SPDX-License-Identifier: GPL-3.0-or-later
// Independent DLL for the package diagnostic: it exports one entry point and
// requests a symbol no package module provides.
#include <stdint.h>

using u32 = uint32_t;

extern "C" {
__declspec(dllimport) void AbsentFromLibrary()
    __asm("AbsentFromLibrary");
__declspec(dllimport) void ExitProcess(u32);
}

extern "C" __declspec(dllexport) u32 DiagLibraryEntry() {
    AbsentFromLibrary();
    return 7;
}
