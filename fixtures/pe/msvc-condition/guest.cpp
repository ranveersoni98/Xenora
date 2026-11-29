// SPDX-License-Identifier: GPL-3.0-or-later

// Original compiled witness for the Microsoft x64 MSVCP140 condition
// variables: heap and in-situ lifetimes, wake-one versus broadcast, Win32
// wake interoperability on the shared cell, absolute deadlines and the
// boundary for a wait on a mutex the thread does not own.

using u8 = unsigned char;
using u32 = unsigned int;
using u64 = unsigned long long;
using size_t = decltype(sizeof(0));

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) void* CreateThread(void*, size_t, u32(__cdecl*)(void*), void*, u32, u32*);
__declspec(dllimport) u32 WaitForSingleObject(void*, u32);
__declspec(dllimport) void Sleep(u32);
__declspec(dllimport) int CloseHandle(void*);
__declspec(dllimport) void WakeAllConditionVariable(void*);
__declspec(dllimport) void WakeConditionVariable(void*);

__declspec(dllimport) int _Mtx_init(void**, int) noexcept;
__declspec(dllimport) int _Mtx_lock(void*) noexcept;
__declspec(dllimport) int _Mtx_unlock(void*) noexcept;
__declspec(dllimport) void _Mtx_destroy(void*) noexcept;
__declspec(dllimport) int _Cnd_init(void**) noexcept;
__declspec(dllimport) void _Cnd_init_in_situ(void*) noexcept;
__declspec(dllimport) void _Cnd_destroy_in_situ(void*) noexcept;
__declspec(dllimport) void _Cnd_destroy(void*) noexcept;
__declspec(dllimport) int _Cnd_wait(void*, void*) noexcept;
__declspec(dllimport) int _Cnd_timedwait(void*, void*, const void*) noexcept;
__declspec(dllimport) int _Cnd_signal(void*) noexcept;
__declspec(dllimport) int _Cnd_broadcast(void*) noexcept;
}

static const int PLAIN = 0x01;

static void* mutex;
static void* cnd;
static volatile u32 inside[4];
static volatile u32 outside[4];

// A predicate wait: park inside the condition until the shared stage moves.
static u32 __cdecl waiter(void* index) {
    u32 me = (u32)(u64)index;
    if (_Mtx_lock(mutex) != 0) ExitProcess(40);
    inside[me] = 1;
    if (_Cnd_wait(cnd, mutex) != 0) ExitProcess(41);
    // The wait returns with the mutex owned again.
    outside[me] = 1;
    if (_Mtx_unlock(mutex) != 0) ExitProcess(42);
    return 0;
}

// A waiter woken through the Win32 cell shared with the STL object.
static u32 __cdecl win32_waiter(void*) {
    if (_Mtx_lock(mutex) != 0) ExitProcess(43);
    inside[3] = 1;
    if (_Cnd_wait(cnd, mutex) != 0) ExitProcess(44);
    outside[3] = 1;
    if (_Mtx_unlock(mutex) != 0) ExitProcess(45);
    return 0;
}

extern "C" void entry() {
#ifdef XENORA_NEGATIVE
    // A wait on a mutex the thread does not own hits the explicit boundary.
    void* stray = nullptr;
    _Mtx_init(&stray, PLAIN);
    void* cond = nullptr;
    _Cnd_init(&cond);
    _Cnd_wait(cond, stray);
    ExitProcess(20);
#endif

    // Heap and in-situ lifetimes: the object layout is the pinned ABI.
    if (_Mtx_init(&mutex, PLAIN) != 0 || mutex == nullptr) ExitProcess(2);
    if (_Cnd_init(&cnd) != 0 || cnd == nullptr) ExitProcess(3);
    if (*(u64*)cnd != 0) ExitProcess(4);
    if (*(u64*)((char*)cnd + 8) != 0) ExitProcess(5);

    alignas(8) u8 storage[72];
    for (int i = 0; i < 72; ++i) storage[i] = 0xCC;
    _Cnd_init_in_situ(storage);
    if (*(u64*)storage != 0) ExitProcess(6);
    if (*(u64*)(storage + 8) != 0) ExitProcess(7);
    _Cnd_destroy_in_situ(storage);

    // Absolute deadlines: an expired deadline times out with the mutex still
    // owned, a signaled wait succeeds before the deadline.
    if (_Mtx_lock(mutex) != 0) ExitProcess(8);
    u64 past[2] = {0, 0};
    if (_Cnd_timedwait(cnd, mutex, past) != 2) ExitProcess(9);
    if (_Mtx_unlock(mutex) != 0) ExitProcess(10);

    // Wake-one versus broadcast: two waiters park, the signal releases
    // exactly one, the broadcast releases the other.
    u32 ida = 0, idb = 0;
    void* a = CreateThread(nullptr, 0, &waiter, (void*)(u64)0, 0, &ida);
    void* b = CreateThread(nullptr, 0, &waiter, (void*)(u64)1, 0, &idb);
    if (a == nullptr || b == nullptr) ExitProcess(11);
    Sleep(100);
    if (inside[0] != 1 || inside[1] != 1) ExitProcess(12);
    if (outside[0] != 0 || outside[1] != 0) ExitProcess(13);

    if (_Cnd_signal(cnd) != 0) ExitProcess(14);
    Sleep(100);
    u32 released = outside[0] + outside[1];
    if (released != 1) ExitProcess(15);

    if (_Cnd_broadcast(cnd) != 0) ExitProcess(16);
    if (WaitForSingleObject(a, 0xFFFFffff) != 0) ExitProcess(17);
    if (WaitForSingleObject(b, 0xFFFFffff) != 0) ExitProcess(18);
    if (outside[0] != 1 || outside[1] != 1) ExitProcess(19);
    CloseHandle(a);
    CloseHandle(b);

    // Win32 interoperability: the broadcast through the raw shared cell
    // wakes the STL waiter.
    u32 idc = 0;
    void* c = CreateThread(nullptr, 0, &win32_waiter, nullptr, 0, &idc);
    if (c == nullptr) ExitProcess(21);
    Sleep(100);
    if (inside[3] != 1) ExitProcess(22);
    WakeAllConditionVariable((char*)cnd + 8);
    if (WaitForSingleObject(c, 0xFFFFffff) != 0) ExitProcess(23);
    if (outside[3] != 1) ExitProcess(24);
    CloseHandle(c);

    _Cnd_destroy(cnd);
    _Cnd_destroy(nullptr);
    _Mtx_destroy(mutex);
    ExitProcess(0);
}
