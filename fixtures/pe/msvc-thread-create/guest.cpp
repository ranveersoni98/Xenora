// SPDX-License-Identifier: GPL-3.0-or-later

// Original compiled witness for the Microsoft x64 MSVCP140 legacy thread
// creation: the startup handoff, a worker waiting for the creator to
// continue, the signed exit status consumed through the sixteen-byte
// descriptor exactly as `_Thrd_join` would, the automatic condition
// notification delivery, the descriptor and handle lifetime and the failure
// answers for invalid arguments.

using u32 = unsigned int;
using u64 = unsigned long long;
using size_t = decltype(sizeof(0));

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) u32 WaitForSingleObject(void*, u32);
__declspec(dllimport) int GetExitCodeThread(void*, u32*);
__declspec(dllimport) int CloseHandle(void*);
__declspec(dllimport) void Sleep(u32);
__declspec(dllimport) u32 GetCurrentThreadId();

__declspec(dllimport) u32 _Thrd_create(void*, int(*)(void*), void*) noexcept;
__declspec(dllimport) int _Mtx_init(void**, int) noexcept;
__declspec(dllimport) int _Mtx_lock(void*) noexcept;
__declspec(dllimport) void _Mtx_destroy(void*) noexcept;
__declspec(dllimport) int _Cnd_init(void**) noexcept;
__declspec(dllimport) void _Cnd_destroy(void*) noexcept;
__declspec(dllimport) void _Cnd_register_at_thread_exit(void*, void*, int*) noexcept;
}

struct thrd {
    void* handle;
    u32 id;
    u32 padding;
};

static volatile u32 stage[8];
static volatile int result_slot = 0;
static void* mutex;
static void* cond;
static void* seen_parameter;
static int cookie;

// The worker verifies the caller parameter, waits until the creator has
// continued past `_Thrd_create`, registers its exit notification and
// returns a signed negative status while still owning the mutex.
static int worker(void* parameter) {
    seen_parameter = parameter;
    stage[0] = 1;
    while (stage[1] == 0) Sleep(1);
    if (_Mtx_lock(mutex) != 0) ExitProcess(40);
    _Cnd_register_at_thread_exit(cond, mutex, (int*)&result_slot);
    return -7;
}

extern "C" void entry() {
    if (_Mtx_init(&mutex, 0x01) != 0 || mutex == nullptr) ExitProcess(2);
    if (_Cnd_init(&cond) != 0 || cond == nullptr) ExitProcess(3);

    // Failure answers before any thread exists: null descriptor, null start.
    if (_Thrd_create(nullptr, &worker, nullptr) != 2) ExitProcess(4);
    thrd blank = {};
    if (_Thrd_create(&blank, nullptr, nullptr) != 2) ExitProcess(5);
    if (blank.handle != nullptr) ExitProcess(6);
    // Invalid storage: the descriptor in the never-mapped low page fails
    // without creating a thread.
    if (_Thrd_create((void*)0x1000, &worker, nullptr) != 2) ExitProcess(7);

    thrd thread = {};
    if (_Thrd_create(&thread, &worker, &cookie) != 0) ExitProcess(8);
    // The descriptor is filled: a handle, and an identifier distinct from
    // the creator's.
    if (thread.handle == nullptr) ExitProcess(9);
    if (thread.id == 0 || thread.id == GetCurrentThreadId()) ExitProcess(10);

    // Let the worker start, then continue: the worker waits for this point.
    while (stage[0] == 0) Sleep(1);
    if (seen_parameter != &cookie) ExitProcess(11);
    stage[1] = 1;

    // Consume the descriptor exactly as `_Thrd_join` does.
    if (WaitForSingleObject(thread.handle, 0xFFFFffff) != 0) ExitProcess(12);
    u32 code = 0;
    if (GetExitCodeThread(thread.handle, &code) != 1) ExitProcess(13);
    // The signed negative status survives bit-for-bit.
    if (code != (u32)-7) ExitProcess(14);
    if (CloseHandle(thread.handle) != 1) ExitProcess(15);

    // The automatic notification drain ran at the worker's exit: the result
    // slot is one and the mutex the worker owned is released one level.
    if (result_slot != 1) ExitProcess(16);
    if (*(int*)((char*)mutex + 72) != -1) ExitProcess(17);
    if (*(int*)((char*)mutex + 76) != 0) ExitProcess(18);

    _Cnd_destroy(cond);
    _Mtx_destroy(mutex);
    ExitProcess(0);
}
