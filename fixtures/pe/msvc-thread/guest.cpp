// SPDX-License-Identifier: GPL-3.0-or-later

// Original compiled witness for the Microsoft x64 MSVCP140 thread services:
// the sixteen-byte aggregate passed by value and returned through the hidden
// slot exactly as the compiler emits it, worker parameters and signed exit
// codes, handle ownership after join and detach, deterministic elapsed sleep
// time, the thread-exit export and the invalid-case answers.

using u32 = unsigned int;
using u64 = unsigned long long;
using size_t = decltype(sizeof(0));

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) u32 GetCurrentThreadId();
__declspec(dllimport) void* OpenThread(u32 access, int inherit, u32 id);
__declspec(dllimport) void Sleep(u32);

}

struct thrd_t {
    void* handle;
    u32 id;
    u32 pad;
};

struct timespec64 {
    long long sec;
    long nsec;
};

extern "C" {
__declspec(dllimport) int _Thrd_start(thrd_t*, u32(*)(void*), void*) noexcept;
__declspec(dllimport) int _Thrd_join(thrd_t, int*) noexcept;
__declspec(dllimport) int _Thrd_detach(thrd_t) noexcept;
__declspec(dllimport) __declspec(noreturn) void _Thrd_exit(int) noexcept;
__declspec(dllimport) int _Thrd_equal(thrd_t, thrd_t) noexcept;
__declspec(dllimport) thrd_t _Thrd_current() noexcept;
__declspec(dllimport) u32 _Thrd_id() noexcept;
__declspec(dllimport) void _Thrd_yield() noexcept;
__declspec(dllimport) void _Thrd_sleep(const timespec64*) noexcept;
__declspec(dllimport) u64 _Xtime_get_ticks() noexcept;
}

static constexpr int thrd_error = 4;
static constexpr u32 synchronize = 0x00100000;
static volatile u32 stage[8];
static volatile u32 allow_worker_exit;
static void* seen_parameter;
static int cookie;

static timespec64 target_in(long long add_ms) {
    u64 ticks = _Xtime_get_ticks();
    long long sec = (long long)(ticks / 10000000ull);
    long long nsec = (long long)(ticks % 10000000ull) * 100;
    nsec += add_ms * 1000000ll;
    timespec64 target;
    target.sec = sec + nsec / 1000000000ll;
    target.nsec = (long)(nsec % 1000000000ll);
    return target;
}

static long long ticks_now() {
    return (long long)_Xtime_get_ticks();
}

// The worker verifies its parameter, yields once and returns a signed
// negative status.
static u32 worker(void* parameter) {
    seen_parameter = parameter;
    stage[0] = 1;
    while (allow_worker_exit == 0) Sleep(1);
    _Thrd_yield();
    return (u32)-3;
}

// The detached worker only records its start.
static u32 detached(void*) {
    stage[1] = 1;
    return 11;
}

// The exiting worker terminates through the thread-exit export with its
// own status rather than returning.
static u32 exiting(void*) {
    stage[2] = 1;
    _Thrd_exit(42);
    return 0;
}

extern "C" void entry() {
    // The identity exports agree with the Win32 thread identifier.
    thrd_t self = _Thrd_current();
    if (self.handle != nullptr) ExitProcess(2);
    if (self.id != GetCurrentThreadId()) ExitProcess(3);
    if (_Thrd_id() != GetCurrentThreadId()) ExitProcess(4);
    if (_Thrd_equal(self, self) != 1) ExitProcess(5);

    // Invalid cases before any thread exists.
    thrd_t blank = {};
    if (_Thrd_start(&blank, nullptr, nullptr) != thrd_error) ExitProcess(6);
    if (_Thrd_start(nullptr, &worker, nullptr) != thrd_error) ExitProcess(7);
    int rejected_code = 123;
    if (_Thrd_join(blank, &rejected_code) != thrd_error || rejected_code != 123) ExitProcess(8);
    if (_Thrd_detach(blank) != thrd_error) ExitProcess(9);

    // Raw start: the descriptor is filled, the worker takes its parameter.
    thrd_t thread = {};
    if (_Thrd_start(&thread, &worker, &cookie) != 0) ExitProcess(10);
    if (thread.handle == nullptr) ExitProcess(11);
    if (thread.id == 0 || thread.id == self.id) ExitProcess(12);
    if (_Thrd_equal(thread, self) != 0) ExitProcess(13);
    if (_Thrd_equal(thread, thread) != 1) ExitProcess(14);
    while (stage[0] == 0) Sleep(1);
    if (seen_parameter != &cookie) ExitProcess(15);

    // Waiting and querying the exit status require separate access rights.
    thrd_t wait_only = {OpenThread(synchronize, 0, thread.id), thread.id, 0};
    if (wait_only.handle == nullptr) ExitProcess(27);
    allow_worker_exit = 1;
    if (_Thrd_join(wait_only, &rejected_code) != thrd_error || rejected_code != 123) ExitProcess(28);
    if (_Thrd_join(wait_only, nullptr) != 0) ExitProcess(29);

    // Join consumes the descriptor: success, the signed status bit-for-bit,
    // the handle closed afterwards.
    int code = 0;
    if (_Thrd_join(thread, &code) != 0) ExitProcess(16);
    if (code != -3) ExitProcess(17);
    // The handle is closed: a second join of the stale copy fails.
    if (_Thrd_join(thread, &rejected_code) != thrd_error || rejected_code != 123) ExitProcess(18);

    // Detach releases the handle without waiting.
    thrd_t orphan = {};
    if (_Thrd_start(&orphan, &detached, nullptr) != 0) ExitProcess(19);
    if (_Thrd_detach(orphan) != 0) ExitProcess(20);
    if (_Thrd_detach(orphan) != thrd_error) ExitProcess(21);
    while (stage[1] == 0) Sleep(1);

    // The thread-exit export publishes its status exactly like a return.
    thrd_t quitter = {};
    if (_Thrd_start(&quitter, &exiting, nullptr) != 0) ExitProcess(22);
    int exit_code = 0;
    if (_Thrd_join(quitter, &exit_code) != 0) ExitProcess(23);
    if (exit_code != 42) ExitProcess(24);

    // The sleep honors the target time: the elapsed ticks reach the request.
    long long before = ticks_now();
    timespec64 target = target_in(40);
    _Thrd_sleep(&target);
    long long elapsed = ticks_now() - before;
    if (elapsed < 350000) ExitProcess(25); // 35 ms in 100-ns units
    before = ticks_now();
    target = target_in(40);
    _Thrd_sleep(&target);
    if (ticks_now() - before < 350000) ExitProcess(30);
    // The deterministic clock advances through the signed 32-bit boundary.
    constexpr long long long_wait_ms = 2147483648LL;
    before = ticks_now();
    target = target_in(long_wait_ms);
    _Thrd_sleep(&target);
    if (ticks_now() - before < long_wait_ms * 10000LL) ExitProcess(31);

    before = ticks_now();
    target = target_in(40);
    _Thrd_sleep(&target);
    if (ticks_now() - before < 350000) ExitProcess(32);
    // An already-expired target gives up its turn without a timed wait.
    before = ticks_now();
    timespec64 past = {1, 0};
    _Thrd_sleep(&past);
    if (ticks_now() - before > 100000) ExitProcess(26); // 10 ms bound

    ExitProcess(0);
}
