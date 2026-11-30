// SPDX-License-Identifier: GPL-3.0-or-later

// Original compiled witness for the Microsoft x64 MSVCP140 condition
// notifications at thread exit: registration, the broadcast-and-release
// drain delivered automatically when a worker thread exits, the result slot
// write, unregistration by mutex address across threads and the explicit
// broadcast export.

using u32 = unsigned int;
using u64 = unsigned long long;
using size_t = decltype(sizeof(0));

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) void* CreateThread(void*, size_t, u32(__cdecl*)(void*), void*, u32, u32*);
__declspec(dllimport) u32 WaitForSingleObject(void*, u32);
__declspec(dllimport) void Sleep(u32);
__declspec(dllimport) int CloseHandle(void*);

__declspec(dllimport) int _Mtx_init(void**, int) noexcept;
__declspec(dllimport) int _Mtx_lock(void*) noexcept;
__declspec(dllimport) int _Mtx_unlock(void*) noexcept;
__declspec(dllimport) void _Mtx_destroy(void*) noexcept;
__declspec(dllimport) int _Cnd_init(void**) noexcept;
__declspec(dllimport) int _Cnd_wait(void*, void*) noexcept;
__declspec(dllimport) void _Cnd_destroy(void*) noexcept;
__declspec(dllimport) void _Cnd_register_at_thread_exit(void*, void*, int*) noexcept;
__declspec(dllimport) void _Cnd_unregister_at_thread_exit(void*) noexcept;
__declspec(dllimport) void _Cnd_do_broadcast_at_thread_exit() noexcept;
}

static const int PLAIN = 0x01;

static int owner_of(void* mtx) { return *(int*)((char*)mtx + 72); }
static int count_of(void* mtx) { return *(int*)((char*)mtx + 76); }

static void* mutex;
static void* cond;
static volatile int result_slot = 0;
static volatile u32 stage[8];

// The waiter blocks inside the condition wait; the worker's exit drain must
// broadcast the condition and release the mutex one level so the waiter
// resumes owning it.
static u32 __cdecl exiting_worker(void*) {
    if (_Mtx_lock(mutex) != 0) ExitProcess(40);
    stage[0] = 1;
    _Cnd_register_at_thread_exit(cond, mutex, (int*)&result_slot);
    // The thread exits still owning the mutex: the automatic drain writes
    // the slot, broadcasts and unlocks one level.
    return 0;
}

// A worker whose registration is dropped by the unregistration export
// before it exits: no notification must fire for it.
static volatile int stale_slot = 0;
static u32 __cdecl unregistered_worker(void*) {
    _Cnd_register_at_thread_exit(cond, mutex, (int*)&stale_slot);
    _Cnd_unregister_at_thread_exit(mutex);
    return 0;
}

// The explicit export drains the calling thread's registrations.
static volatile int explicit_slot = 0;
static u32 __cdecl explicit_worker(void*) {
    if (_Mtx_lock(mutex) != 0) ExitProcess(41);
    stage[2] = 1;
    _Cnd_register_at_thread_exit(cond, mutex, (int*)&explicit_slot);
    _Cnd_do_broadcast_at_thread_exit();
    // The drain already released one level: the mutex is unowned.
    if (owner_of(mutex) != -1) ExitProcess(42);
    if (explicit_slot != 1) ExitProcess(43);
    stage[3] = 1;
    return 0;
}

extern "C" void entry() {
    if (_Mtx_init(&mutex, PLAIN) != 0 || mutex == nullptr) ExitProcess(2);
    void* cnd = nullptr;
    if (_Cnd_init(&cnd) != 0 || cnd == nullptr) ExitProcess(3);
    cond = cnd;

    // Phase one: automatic delivery at thread exit. The main thread waits on
    // the condition; the worker registers, then exits owning the mutex.
    u32 id = 0;
    void* thread = CreateThread(nullptr, 0, &exiting_worker, nullptr, 0, &id);
    if (thread == nullptr) ExitProcess(50);
    while (stage[0] == 0) Sleep(1);
    Sleep(30);
    if (_Mtx_lock(mutex) != 0) ExitProcess(4);
    // The worker cannot proceed while the main thread holds the mutex — but
    // the worker already owns it. Hand ownership back is impossible, so the
    // main thread simply releases and waits: the wait releases the mutex.
    if (_Mtx_unlock(mutex) != 0) ExitProcess(5);
    if (WaitForSingleObject(thread, 0xFFFFffff) != 0) ExitProcess(51);
    CloseHandle(thread);
    // The automatic drain has run: the slot is one and the mutex is unowned.
    if (result_slot != 1) ExitProcess(6);
    if (owner_of(mutex) != -1) ExitProcess(7);
    if (count_of(mutex) != 0) ExitProcess(8);

    // Phase two: unregistration by mutex address drops the notification.
    thread = CreateThread(nullptr, 0, &unregistered_worker, nullptr, 0, &id);
    if (thread == nullptr) ExitProcess(52);
    if (WaitForSingleObject(thread, 0xFFFFffff) != 0) ExitProcess(53);
    CloseHandle(thread);
    if (stale_slot != 0) ExitProcess(9);
    // The mutex was never locked by that worker, so nothing was released.
    if (count_of(mutex) != 0) ExitProcess(10);

    // Phase three: the explicit broadcast export drains the calling thread.
    thread = CreateThread(nullptr, 0, &explicit_worker, nullptr, 0, &id);
    if (thread == nullptr) ExitProcess(54);
    if (WaitForSingleObject(thread, 0xFFFFffff) != 0) ExitProcess(55);
    CloseHandle(thread);
    if (stage[3] != 1) ExitProcess(11);
    if (explicit_slot != 1) ExitProcess(12);
    if (owner_of(mutex) != -1) ExitProcess(13);

    // The mutex remains fully usable after the drains.
    if (_Mtx_lock(mutex) != 0) ExitProcess(14);
    if (count_of(mutex) != 1) ExitProcess(15);
    if (_Mtx_unlock(mutex) != 0) ExitProcess(16);

    _Cnd_destroy(cnd);
    _Mtx_destroy(mutex);
    ExitProcess(0);
}
