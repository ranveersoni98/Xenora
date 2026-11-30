// SPDX-License-Identifier: GPL-3.0-or-later

// Original compiled witness for the Microsoft x64 MSVCP140 timed mutex
// service: immediate attempts, positive absolute deadlines, infinite waits,
// recursion accounting, the timed-out return code and cross-thread
// contention in which a worker acquires after release, expires while the
// owner still holds the mutex and subsequently uses the mutex again.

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
__declspec(dllimport) u32 GetCurrentThreadId();

__declspec(dllimport) int _Mtx_init(void**, int) noexcept;
__declspec(dllimport) int _Mtx_lock(void*) noexcept;
__declspec(dllimport) int _Mtx_timedlock(void*, void*) noexcept;
__declspec(dllimport) int _Mtx_unlock(void*) noexcept;
__declspec(dllimport) void _Mtx_destroy(void*) noexcept;
__declspec(dllimport) u64 _Xtime_get_ticks() noexcept;
}

static const int PLAIN = 0x01;
static const int TIMED = 0x04;
static const int RECURSIVE = 0x100;
static const int TIMEDOUT = 4;

struct xtime {
    long long sec;
    long nsec;
};

static int owner_of(void* mtx) { return *(int*)((char*)mtx + 72); }
static int count_of(void* mtx) { return *(int*)((char*)mtx + 76); }

// Absolute target `add_ms` milliseconds from now, in the documented
// seconds-plus-nanoseconds record.
static xtime target_in(long long add_ms) {
    u64 ticks = _Xtime_get_ticks();
    long long sec = (long long)(ticks / 10000000ull);
    long long nsec = (long long)(ticks % 10000000ull) * 100;
    nsec += add_ms * 1000000ll;
    xtime target;
    target.sec = sec + nsec / 1000000000ll;
    target.nsec = (long)(nsec % 1000000000ll);
    return target;
}

static void* mutex;
static volatile u32 stage[8];

static u32 __cdecl worker(void*) {
    // First contention: the timed wait blocks until the owner releases.
    stage[0] = 1;
    xtime generous = target_in(30000);
    if (_Mtx_timedlock(mutex, &generous) != 0) ExitProcess(40);
    stage[1] = 1;
    if (owner_of(mutex) != (int)GetCurrentThreadId()) ExitProcess(41);
    if (_Mtx_unlock(mutex) != 0) ExitProcess(42);
    stage[2] = 1;
    // Second contention: the owner holds the mutex past the deadline, the
    // wait expires timed-out.
    while (stage[3] == 0) Sleep(1);
    xtime short_target = target_in(30);
    if (_Mtx_timedlock(mutex, &short_target) != TIMEDOUT) ExitProcess(43);
    stage[4] = 1;
    // After the expiry the mutex is still usable: the null target is the
    // infinite wait, which acquires once the owner releases.
    while (stage[5] == 0) Sleep(1);
    if (_Mtx_timedlock(mutex, nullptr) != 0) ExitProcess(44);
    stage[6] = 1;
    if (_Mtx_unlock(mutex) != 0) ExitProcess(45);
    return 0;
}

extern "C" void entry() {
    void* mtx = nullptr;
    if (_Mtx_init(&mtx, PLAIN | TIMED) != 0 || mtx == nullptr) ExitProcess(2);

    // Uncontended positive deadline: immediate success, owner and count set.
    xtime soon = target_in(5000);
    if (_Mtx_timedlock(mtx, &soon) != 0) ExitProcess(3);
    if (count_of(mtx) != 1) ExitProcess(4);
    if (owner_of(mtx) != (int)GetCurrentThreadId()) ExitProcess(5);

    // Same-thread relock of a non-recursive timed mutex: the busy answer is
    // mapped to timed-out and the count is restored.
    if (_Mtx_timedlock(mtx, &soon) != TIMEDOUT) ExitProcess(6);
    if (count_of(mtx) != 1) ExitProcess(7);
    if (_Mtx_unlock(mtx) != 0) ExitProcess(8);

    // Zero target on a free mutex acquires without blocking.
    xtime zero = {0, 0};
    if (_Mtx_timedlock(mtx, &zero) != 0) ExitProcess(9);
    if (count_of(mtx) != 1) ExitProcess(10);
    // Zero target on the owned mutex refuses once, timed-out.
    if (_Mtx_timedlock(mtx, &zero) != TIMEDOUT) ExitProcess(11);
    if (count_of(mtx) != 1) ExitProcess(12);
    // An already-expired positive target shares the single-try path.
    xtime past = {1, 0};
    if (_Mtx_timedlock(mtx, &past) != TIMEDOUT) ExitProcess(13);
    if (_Mtx_unlock(mtx) != 0) ExitProcess(14);

    // Recursive timed mutex: the count tracks the repeated owner admission.
    void* rmtx = nullptr;
    if (_Mtx_init(&rmtx, PLAIN | TIMED | RECURSIVE) != 0) ExitProcess(15);
    if (_Mtx_timedlock(rmtx, &soon) != 0) ExitProcess(16);
    if (_Mtx_timedlock(rmtx, &soon) != 0) ExitProcess(17);
    if (_Mtx_timedlock(rmtx, nullptr) != 0) ExitProcess(18);
    if (count_of(rmtx) != 3) ExitProcess(19);
    if (_Mtx_unlock(rmtx) != 0) ExitProcess(20);
    if (_Mtx_unlock(rmtx) != 0) ExitProcess(21);
    if (_Mtx_unlock(rmtx) != 0) ExitProcess(22);
    if (owner_of(rmtx) != -1) ExitProcess(23);

    // Cross-thread contention: acquire after release, expiry while held,
    // subsequent reuse through the infinite wait.
    mutex = mtx;
    if (_Mtx_lock(mutex) != 0) ExitProcess(24);
    u32 id = 0;
    void* thread = CreateThread(nullptr, 0, &worker, nullptr, 0, &id);
    if (thread == nullptr) ExitProcess(50);
    while (stage[0] == 0) Sleep(1);
    Sleep(50);
    if (stage[1] != 0) ExitProcess(51);
    if (_Mtx_unlock(mutex) != 0) ExitProcess(52);
    while (stage[2] == 0) Sleep(1);
    // Reacquire for the expiry phase, then signal the worker.
    if (_Mtx_lock(mutex) != 0) ExitProcess(53);
    stage[3] = 1;
    while (stage[4] == 0) Sleep(1);
    // The worker expired while this thread owned the mutex throughout.
    if (owner_of(mutex) != (int)GetCurrentThreadId()) ExitProcess(54);
    stage[5] = 1;
    Sleep(50);
    if (stage[6] != 0) ExitProcess(55);
    if (_Mtx_unlock(mutex) != 0) ExitProcess(56);
    if (WaitForSingleObject(thread, 0xFFFFffff) != 0) ExitProcess(57);
    if (stage[6] != 1) ExitProcess(58);
    if (owner_of(mutex) != -1) ExitProcess(59);
    CloseHandle(thread);

    _Mtx_destroy(mtx);
    _Mtx_destroy(rmtx);
    ExitProcess(0);
}
