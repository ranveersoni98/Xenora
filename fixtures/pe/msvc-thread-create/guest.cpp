// SPDX-License-Identifier: GPL-3.0-or-later

// Original compiled witness for the Microsoft x64 MSVCP140 legacy thread
// creation: the startup handoff, a worker waiting for the creator to
// continue, the signed exit status consumed by the actual `_Thrd_join`
// import, the automatic condition
// notification delivery, the descriptor and handle lifetime and the failure
// answers for invalid arguments.

using u32 = unsigned int;
using u64 = unsigned long long;
using size_t = decltype(sizeof(0));

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) int CloseHandle(void*);
__declspec(dllimport) void Sleep(u32);
__declspec(dllimport) u32 GetCurrentThreadId();
__declspec(dllimport) u32 GetLastError();
__declspec(dllimport) void* VirtualAlloc(void*, size_t, u32, u32);
__declspec(dllimport) int VirtualProtect(void*, size_t, u32, u32*);
__declspec(dllimport) int VirtualFree(void*, size_t, u32);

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

extern "C" {
__declspec(dllimport) u32 _Thrd_create(thrd*, int(*)(void*), void*) noexcept;
__declspec(dllimport) u32 _Thrd_join(thrd, int*) noexcept;
}

static constexpr u32 thrd_error = 4;
static constexpr size_t page_size = 4096;
static constexpr u32 page_read_only = 0x02;
static constexpr u32 page_read_write = 0x04;
static constexpr u32 reserve_and_commit = 0x3000;
static constexpr u32 release = 0x8000;
static constexpr u32 error_no_access = 998;

static volatile u32 stage[8];
static u32 worker_id;
static volatile int result_slot = 0;
static void* mutex;
static void* cond;
static void* seen_parameter;
static int cookie;

// The worker verifies the caller parameter, waits until the creator has
// continued past `_Thrd_create`, registers its exit notification and
// returns a signed negative status while still owning the mutex.
static int worker(void* parameter) {
    worker_id = GetCurrentThreadId();
    stage[0] = 1;
    while (stage[1] == 0) Sleep(1);
    seen_parameter = parameter;
    if (_Mtx_lock(mutex) != 0) ExitProcess(40);
    _Cnd_register_at_thread_exit(cond, mutex, (int*)&result_slot);
    return -7;
}

extern "C" void entry() {
    if (_Mtx_init(&mutex, 0x01) != 0 || mutex == nullptr) ExitProcess(2);
    if (_Cnd_init(&cond) != 0 || cond == nullptr) ExitProcess(3);

    // Failure answers before any thread exists: null descriptor, null start.
    if (_Thrd_create(nullptr, &worker, nullptr) != thrd_error) ExitProcess(4);
    thrd blank = {nullptr, 123, 456};
    if (_Thrd_create(&blank, nullptr, nullptr) != thrd_error) ExitProcess(5);
    if (blank.handle != nullptr || blank.id != 123 || blank.padding != 456) ExitProcess(6);

    auto* pages = static_cast<unsigned char*>(
        VirtualAlloc(nullptr, 2 * page_size, reserve_and_commit, page_read_write));
    if (pages == nullptr) ExitProcess(7);
    auto* split = reinterpret_cast<thrd*>(pages + page_size - sizeof(void*));
    *split = {nullptr, 123, 456};
    u32 previous = 0;
    if (!VirtualProtect(pages, page_size, page_read_only, &previous)
        || previous != page_read_write) ExitProcess(12);
    if (_Thrd_create(split, &worker, nullptr) != thrd_error
        || GetLastError() != error_no_access) ExitProcess(13);
    if (split->handle != nullptr || split->id != 123 || split->padding != 456) ExitProcess(19);
    if (!VirtualFree(pages, 0, release)) ExitProcess(20);

    thrd thread = {};
    if (_Thrd_create(&thread, &worker, &cookie) != 0) ExitProcess(8);
    // The descriptor is filled: a handle, and an identifier distinct from
    // the creator's.
    if (thread.handle == nullptr) ExitProcess(9);
    if (thread.id == 0 || thread.id == GetCurrentThreadId()) ExitProcess(10);

    // Let the worker observe the copied parameter after the creator continues.
    while (stage[0] == 0) Sleep(1);
    if (worker_id != thread.id) ExitProcess(11);
    stage[1] = 1;

    int code = 0;
    if (_Thrd_join(thread, &code) != 0 || code != -7 || seen_parameter != &cookie) ExitProcess(14);
    if (CloseHandle(thread.handle) != 0) ExitProcess(15);

    // The automatic notification drain ran at the worker's exit: the result
    // slot is one and the mutex the worker owned is released one level.
    if (result_slot != 1) ExitProcess(16);
    if (*(int*)((char*)mutex + 72) != -1) ExitProcess(17);
    if (*(int*)((char*)mutex + 76) != 0) ExitProcess(18);

    _Cnd_destroy(cond);
    _Mtx_destroy(mutex);
    ExitProcess(0);
}
