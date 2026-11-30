/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "fixture.h"

__declspec(dllimport) handle LoadLibraryA(const char *);
__declspec(dllimport) handle GetModuleHandleA(const char *);
__declspec(dllimport) void *GetProcAddress(handle, const char *);
__declspec(dllimport) int FreeLibrary(handle);
__declspec(dllimport) dword GetLastError(void);
__declspec(dllimport) void SetLastError(dword);

typedef unsigned int (*boundary_value_fn)(void);

void entry(void) {
    static const char module[] = "xenora_runtime_boundary.dll";
    static const char export_name[] = "BoundaryValue";
    // A name the provisioned store does not admit stays unavailable, with the
    // module-not-found last error.
    SetLastError(0);
    if (LoadLibraryA("xenora_never_provisioned.dll") != 0 || GetLastError() != 126)
        ExitProcess(10);
    SetLastError(0);
    if (GetModuleHandleA(module) != 0)
        ExitProcess(11);
    handle loaded = LoadLibraryA(module);
    if (loaded == 0)
        ExitProcess(12);
    // The runtime-loaded module answers GetModuleHandleA with the same handle.
    if (GetModuleHandleA(module) != loaded)
        ExitProcess(13);
    boundary_value_fn boundary_value =
        (boundary_value_fn)GetProcAddress(loaded, export_name);
    if (boundary_value == 0)
        ExitProcess(14);
    if (boundary_value() != 42)
        ExitProcess(15);
    // A second load of the same module adds a reference and answers the same
    // handle rather than mapping a copy.
    if (LoadLibraryA(module) != loaded)
        ExitProcess(16);
    // The first release drops only the added reference: the module is still
    // loaded and answerable.
    if (!FreeLibrary(loaded))
        ExitProcess(17);
    if (GetModuleHandleA(module) != loaded)
        ExitProcess(18);
    // The second release drops the load reference: the module unloads, its
    // handle stops resolving, and a fresh load initializes a fresh copy.
    if (!FreeLibrary(loaded))
        ExitProcess(19);
    if (GetModuleHandleA(module) != 0)
        ExitProcess(20);
    handle reloaded = LoadLibraryA(module);
    if (reloaded == 0)
        ExitProcess(21);
    boundary_value = (boundary_value_fn)GetProcAddress(reloaded, export_name);
    if (boundary_value == 0 || boundary_value() != 42)
        ExitProcess(22);
    if (!FreeLibrary(reloaded))
        ExitProcess(23);
    if (GetModuleHandleA(module) != 0)
        ExitProcess(24);
    ExitProcess(MARKER("consumer: provisioned export returned 42\n") ? 0 : 25);
}
