// SPDX-License-Identifier: GPL-3.0-or-later

// Original compiled witness for the Microsoft x64 MSVCP140 thread
// compatibility exports: the hardware-concurrency topology matching the
// Win32 system information result, and the abrupt abort exit taken from
// both the main thread and a worker thread.

using u32 = unsigned int;
using u64 = unsigned long long;
using size_t = decltype(sizeof(0));

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) void* CreateThread(void*, size_t, u32(__cdecl*)(void*), void*, u32, u32*);
__declspec(dllimport) u32 WaitForSingleObject(void*, u32);
__declspec(dllimport) void GetSystemInfo(void*);

__declspec(dllimport) __declspec(noreturn) void _Thrd_abort(const char*) noexcept;
__declspec(dllimport) u32 _Thrd_hardware_concurrency() noexcept;
}

#ifndef MODE
#define MODE 0
#endif

[[maybe_unused]] static u32 __cdecl aborting_worker(void*) {
    _Thrd_abort("worker diagnostic");
    return 0;
}

extern "C" void entry() {
#if MODE == 0
    // The topology matches the Win32 system information processor count.
    unsigned char info[48] = {};
    GetSystemInfo(info);
    u32 win32_count = *(u32*)(info + 32);
    u32 stl_count = _Thrd_hardware_concurrency();
    if (stl_count != win32_count) ExitProcess(2);
    if (stl_count == 0 || stl_count > 64) ExitProcess(3);
    // Repeated calls are stable.
    if (_Thrd_hardware_concurrency() != stl_count) ExitProcess(4);
    ExitProcess(0);
#elif MODE == 1
    // The main thread aborts: the process ends abruptly with the abort
    // status and never reaches the trailing exit.
    _Thrd_abort("main diagnostic");
    ExitProcess(90);
#else
    // A worker aborts: the process ends abruptly wherever the main thread
    // is, again without reaching the trailing exit.
    u32 id = 0;
    void* thread = CreateThread(nullptr, 0, &aborting_worker, nullptr, 0, &id);
    if (thread == nullptr) ExitProcess(91);
    WaitForSingleObject(thread, 0xFFFFffff);
    ExitProcess(92);
#endif
}
