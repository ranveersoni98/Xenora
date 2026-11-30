// SPDX-License-Identifier: GPL-3.0-or-later

// Original compiled witness for the Microsoft x64 MSVCP140 thread
// compatibility exports: the hardware-concurrency topology matching the
// Win32 system information result, and the abrupt abort exit taken from
// both the main thread and a worker thread.

using u32 = unsigned int;
using size_t = decltype(sizeof(0));

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) void* CreateThread(void*, size_t, u32(__cdecl*)(void*), void*, u32, u32*);
__declspec(dllimport) u32 WaitForSingleObject(void*, u32);
__declspec(dllimport) void GetSystemInfo(void*);
__declspec(dllimport) void GetNativeSystemInfo(void*);
__declspec(dllimport) int _write(int, const void*, unsigned int);
__declspec(dllimport) int atexit(void (__cdecl*)());
__declspec(dllimport) __declspec(noreturn) void exit(int);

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

[[maybe_unused]] static void __cdecl normal_exit_callback() {
    const char marker[] = "normal-exit";
    if (_write(1, marker, sizeof(marker) - 1) != static_cast<int>(sizeof(marker) - 1)) {
        ExitProcess(93);
    }
}

extern "C" void entry() {
#if MODE == 0
    // SYSTEM_INFO is 48 bytes on Win64. The processor count starts at byte 32.
    alignas(8) u32 info[12] = {};
    alignas(8) u32 native_info[12] = {};
    GetSystemInfo(info);
    GetNativeSystemInfo(native_info);
    u32 stl_count = _Thrd_hardware_concurrency();
    if (stl_count != info[8] || stl_count != native_info[8]) ExitProcess(2);
    if (stl_count == 0 || stl_count > 64) ExitProcess(3);
    if (_Thrd_hardware_concurrency() != stl_count) ExitProcess(4);
    ExitProcess(0x100 + stl_count);
#else
    if (atexit(normal_exit_callback) != 0) ExitProcess(90);
#if MODE == 1
    _Thrd_abort(nullptr);
#elif MODE == 2
    u32 id = 0;
    void* thread = CreateThread(nullptr, 0, &aborting_worker, nullptr, 0, &id);
    if (thread == nullptr) ExitProcess(91);
    WaitForSingleObject(thread, 0xFFFFFFFF);
    ExitProcess(92);
#else
    exit(0);
#endif
#endif
}
