// SPDX-License-Identifier: GPL-3.0-or-later

#include <cstdint>
#include <cstddef>

using Dword = std::uint32_t;
using Handle = void *;
using ThreadStart = Dword (*)(void *);

extern "C" {
__declspec(dllimport) Handle CreateThread(void *, std::size_t, ThreadStart, void *, Dword, Dword *);
__declspec(dllimport) Dword WaitForSingleObject(Handle, Dword);
__declspec(dllimport) int GetExitCodeThread(Handle, Dword *);
__declspec(dllimport) int CloseHandle(Handle);
__declspec(dllimport) void ExitProcess(Dword);
}

constexpr Dword wait_signaled = 0;

extern "C" __declspec(dllimport) unsigned ReadAndReplaceTls(unsigned, std::uintptr_t *);
extern "C" __declspec(dllimport) unsigned TlsLifecycle(unsigned *, unsigned *);

struct Worker {
    std::uintptr_t address;
};

static Dword run_worker(void *context) {
    auto &worker = *static_cast<Worker *>(context);
    if (ReadAndReplaceTls(82, &worker.address) != 42 || !worker.address)
        return 20;
    std::uintptr_t second = 0;
    if (ReadAndReplaceTls(83, &second) != 82 || second != worker.address)
        return 21;
    return 0;
}

static unsigned check() {
    unsigned initialized = 99;
    unsigned destroyed = 99;
    if (TlsLifecycle(&initialized, &destroyed) != 40 || initialized != 0 || destroyed != 0)
        return 10;
    std::uintptr_t main_address = 0;
    if (ReadAndReplaceTls(81, &main_address) != 41 || !main_address)
        return 11;
    Worker worker{};
    Handle thread = CreateThread(nullptr, 0, run_worker, &worker, 0, nullptr);
    if (!thread)
        return 12;
    if (WaitForSingleObject(thread, 100) != wait_signaled)
        return 13;
    Dword status = 0;
    if (!GetExitCodeThread(thread, &status) || !CloseHandle(thread))
        return 14;
    if (status)
        return status;
    if (worker.address == main_address)
        return 15;

    std::uintptr_t second = 0;
    if (ReadAndReplaceTls(84, &second) != 81 || second != main_address)
        return 16;
    if (TlsLifecycle(&initialized, &destroyed) != 40 || initialized != 2 || destroyed != 0)
        return 17;
    return 0;
}

extern "C" void entry() { ExitProcess(check()); }
