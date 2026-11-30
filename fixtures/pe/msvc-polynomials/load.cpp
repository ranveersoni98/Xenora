// SPDX-License-Identifier: GPL-3.0-or-later

// The executable calls only kernel32. The provisioned DLL computes the
// polynomial result while its process-attach callback is running.
using u32 = unsigned int;

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32 status);
__declspec(dllimport) void *LoadLibraryA(const char *name);
__declspec(dllimport) void *GetModuleHandleA(const char *name);
__declspec(dllimport) void *GetProcAddress(void *module, const char *name);
__declspec(dllimport) u32 GetLastError();
__declspec(dllimport) int FreeLibrary(void *module);
}

extern "C" void entry() {
    const char *name = "msvc-polynomial-provider.dll";
    constexpr u32 error_mod_not_found = 126;
    volatile u32 detached = 0;
    if (GetModuleHandleA(name) != nullptr) ExitProcess(10);
    for (u32 cycle = 1; cycle <= 2; ++cycle) {
        void *module = LoadLibraryA(name);
        if (module == nullptr) {
            const bool missing_at_first_load = cycle == 1 && GetLastError() == error_mod_not_found;
            ExitProcess(missing_at_first_load ? 11 : 12);
        }
        if (GetModuleHandleA(name) != module) ExitProcess(18);
        auto *result = static_cast<volatile u32 *>(GetProcAddress(module, "PolynomialResult"));
        if (result == nullptr) ExitProcess(13);
        const u32 failure = *result;
        if (failure != 0) ExitProcess(failure);

        auto *detach_slot = static_cast<volatile u32 **>(
            GetProcAddress(module, "PolynomialDetachCount"));
        if (detach_slot == nullptr || *detach_slot != nullptr) ExitProcess(14);
        *detach_slot = &detached;
        // The next load must rerun the witness in fresh module storage.
        *result = 15;
        if (!FreeLibrary(module) || detached != cycle) ExitProcess(16);
        if (GetModuleHandleA(name) != nullptr) ExitProcess(17);
    }
    ExitProcess(0);
}
