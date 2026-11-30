// SPDX-License-Identifier: GPL-3.0-or-later
// Entry image of the diagnostic package. It calls the independent DLL's only
// export; the package is expected to be refused because that DLL imports an
// absent symbol.
#include <stdint.h>

using u32 = uint32_t;

extern "C" {
__declspec(dllimport) u32 DiagLibraryEntry();
__declspec(dllimport) void ExitProcess(u32);
}

extern "C" void entry() {
    ExitProcess(DiagLibraryEntry());
}
