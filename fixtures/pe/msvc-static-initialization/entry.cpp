// SPDX-License-Identifier: GPL-3.0-or-later
using U32 = unsigned int;
using Size = decltype(sizeof(0));
using Handle = void *;
#define IMPORT __declspec(dllimport)

extern "C" {
IMPORT Handle CreateEventW(void *, int, int, const wchar_t *);
IMPORT int SetEvent(Handle);
IMPORT void AcquireSRWLockExclusive(void *);
IMPORT void ReleaseSRWLockExclusive(void *);
IMPORT int SleepConditionVariableSRW(void *, void *, U32, U32);
IMPORT void WakeConditionVariable(void *);
IMPORT U32 WaitForSingleObject(Handle, U32);
IMPORT Handle CreateThread(void *, Size, U32 (*)(void *), void *, U32, U32 *);
IMPORT int GetExitCodeThread(Handle, U32 *);
IMPORT int CloseHandle(Handle);
IMPORT Handle CreateFileW(const wchar_t *, U32, U32, void *, U32, U32, Handle);
IMPORT int WriteFile(Handle, const void *, U32, U32 *, void *);
IMPORT __declspec(noreturn) void ExitProcess(U32);
IMPORT __declspec(noreturn) void exit(int);
IMPORT U32 read_provider_tls();
IMPORT void write_provider_tls(U32);
}

// Fail the witness if a throw escapes a noexcept compiler-generated boundary.
extern "C" __declspec(noreturn) void __std_terminate() { ExitProcess(50); }

static thread_local volatile U32 local_tls = 41;
static Handle entered, waiting, journal;
static void *retry_lock;
static void *retry_condition;
static bool retry_allowed;
static unsigned attempts;
static unsigned headers;
static bool aborted;

static void require(bool condition, U32 code) {
    if (!condition)
        ExitProcess(code);
}

static void mark(char byte) {
    U32 written = 0;
    require(WriteFile(journal, &byte, 1, &written, nullptr) && written == 1, 10);
}

static void wait(Handle event) {
    require(WaitForSingleObject(event, 0xffffffffu) == 0, 11);
}

// Fixture-local definitions for the compiler-generated guard calls. The
// lock and condition variable order this specific initializer and waiter.
extern "C" {
thread_local int _Init_thread_epoch = (-2147483647 - 1);
void _Init_thread_header(int *guard) noexcept {
    AcquireSRWLockExclusive(&retry_lock);
    ++headers;
    if (*guard == -1) {
        mark('W');
        require(SetEvent(waiting) != 0, 12);
        while (!retry_allowed)
            require(SleepConditionVariableSRW(&retry_condition, &retry_lock, 0xffffffffu, 0) != 0, 25);
        require(*guard == 0 && aborted, 13);
    }
    if (*guard == 0)
        *guard = -1;
    else
        _Init_thread_epoch = *guard;
    ReleaseSRWLockExclusive(&retry_lock);
}
void _Init_thread_abort(int *guard) noexcept {
    AcquireSRWLockExclusive(&retry_lock);
    require(*guard == -1 && !aborted, 14);
    *guard = 0;
    aborted = true;
    ReleaseSRWLockExclusive(&retry_lock);
}
void _Init_thread_footer(int *guard) noexcept {
    AcquireSRWLockExclusive(&retry_lock);
    require(*guard == -1 && aborted, 15);
    *guard = 1;
    _Init_thread_epoch = 1;
    ReleaseSRWLockExclusive(&retry_lock);
}
}

struct Object {
    int value;
    Object();
    ~Object();
};

Object::Object() : value(42) {
    ++attempts;
    if (attempts == 1) {
        mark('A');
        require(SetEvent(entered) != 0, 16);
        wait(waiting);
        // The contender holds the lock until its condition wait releases it.
        AcquireSRWLockExclusive(&retry_lock);
        ReleaseSRWLockExclusive(&retry_lock);
        throw 73;
    }
    require(attempts == 2 && aborted, 17);
    mark('C');
}

Object::~Object() {
    require(value == 42 && attempts == 2, 18);
    mark('D');
    require(CloseHandle(journal) != 0, 19);
}

__declspec(noinline) static Object &shared_object() {
    static Object object;
    return object;
}

struct Worker { U32 index; };

static U32 run_worker(void *parameter) {
    const auto index = static_cast<const Worker *>(parameter)->index;
    require(local_tls == 41 && read_provider_tls() == 7, 20 + index);
    local_tls = 100 + index;
    write_provider_tls(200 + index);
    if (index == 1) {
        try {
            (void)shared_object();
            ExitProcess(23);
        } catch (int value) {
            require(value == 73 && aborted, 24);
            mark('H');
            AcquireSRWLockExclusive(&retry_lock);
            retry_allowed = true;
            WakeConditionVariable(&retry_condition);
            ReleaseSRWLockExclusive(&retry_lock);
        }
    } else {
        require(shared_object().value == 42, 26);
        require(shared_object().value == 42 && attempts == 2, 27);
        require(headers == 2, 29);
    }
    require(local_tls == 100 + index && read_provider_tls() == 200 + index, 28);
    return 30 + index;
}

extern "C" void entry() {
    require(local_tls == 41 && read_provider_tls() == 7, 40);
    local_tls = 77;
    write_provider_tls(17);
    journal = CreateFileW(L"C:\\msvc-static-initialization.bin", 0x40000000, 0, nullptr, 2, 0, nullptr);
    require(journal && journal != reinterpret_cast<Handle>(-1), 49);
    entered = CreateEventW(nullptr, 0, 0, nullptr);
    waiting = CreateEventW(nullptr, 0, 0, nullptr);
    require(entered && waiting, 41);
    Worker first{1}, second{2};
    Handle a = CreateThread(nullptr, 0, run_worker, &first, 0, nullptr);
    require(a != nullptr, 42);
    wait(entered);
    Handle b = CreateThread(nullptr, 0, run_worker, &second, 0, nullptr);
    require(b != nullptr, 43);
    wait(a);
    wait(b);
    U32 a_code = 0, b_code = 0;
    require(GetExitCodeThread(a, &a_code) && a_code == 31, 44);
    require(GetExitCodeThread(b, &b_code) && b_code == 32, 45);
    require(local_tls == 77 && read_provider_tls() == 17, 46);
    require(shared_object().value == 42 && attempts == 2, 47);
    require(shared_object().value == 42 && headers == 3, 51);
    require(CloseHandle(a) && CloseHandle(b) && CloseHandle(entered) &&
            CloseHandle(waiting), 48);
    mark('R');
    exit(0);
}
