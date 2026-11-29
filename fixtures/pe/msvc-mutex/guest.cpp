// SPDX-License-Identifier: GPL-3.0-or-later

// Original compiled witness for the Microsoft x64 MSVCP140 mutex services:
// allocated and in-situ lifetime, the 80-byte object layout, plain and
// recursive locking, trylock refusal and cross-thread contention through the
// cooperative scheduler.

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
__declspec(dllimport) void _Mtx_init_in_situ(void*, int) noexcept;
__declspec(dllimport) void _Mtx_destroy_in_situ(void*) noexcept;
__declspec(dllimport) void _Mtx_destroy(void*) noexcept;
__declspec(dllimport) int _Mtx_lock(void*) noexcept;
__declspec(dllimport) int _Mtx_trylock(void*) noexcept;
__declspec(dllimport) int _Mtx_unlock(void*) noexcept;
__declspec(dllimport) int _Mtx_current_owns(void*) noexcept;
__declspec(dllimport) void* _Mtx_getconcrtcs(void*) noexcept;
}

static const int PLAIN = 0x01;
static const int RECURSIVE = 0x101;

static int type_of(void* mtx) { return *(int*)mtx; }
static int owner_of(void* mtx) { return *(int*)((char*)mtx + 72); }
static int count_of(void* mtx) { return *(int*)((char*)mtx + 76); }

static void* mutex;
static volatile u32 stage[8];

static u32 __cdecl worker(void*) {
    // The main thread owns the mutex: the try fails busy, the lock blocks
    // until the main thread releases it.
    stage[0] = 1;
    if (_Mtx_trylock(mutex) != 3) ExitProcess(40);
    stage[1] = 1;
    if (_Mtx_current_owns(mutex) != 0) ExitProcess(41);
    if (_Mtx_lock(mutex) != 0) ExitProcess(42);
    stage[2] = 1;
    if (_Mtx_current_owns(mutex) != 1) ExitProcess(43);
    if (owner_of(mutex) != (int)GetCurrentThreadId()) ExitProcess(44);
    if (_Mtx_unlock(mutex) != 0) ExitProcess(45);
    stage[3] = 1;
    return 0;
}

extern "C" void entry() {
    // Allocated plain mutex: lifetime, layout and the fast locking path.
    void* mtx = nullptr;
    if (_Mtx_init(&mtx, PLAIN) != 0 || mtx == nullptr) ExitProcess(2);
    if (type_of(mtx) != PLAIN) ExitProcess(3);
    if (owner_of(mtx) != -1) ExitProcess(4);
    if (count_of(mtx) != 0) ExitProcess(5);
    if (_Mtx_getconcrtcs(mtx) != (char*)mtx + 8) ExitProcess(6);

    if (_Mtx_lock(mtx) != 0) ExitProcess(7);
    if (_Mtx_current_owns(mtx) != 1) ExitProcess(8);
    if (owner_of(mtx) != (int)GetCurrentThreadId()) ExitProcess(9);
    if (count_of(mtx) != 1) ExitProcess(10);
    // A non-recursive mutex refuses the same-thread relock and restores the count.
    if (_Mtx_trylock(mtx) != 3) ExitProcess(11);
    if (count_of(mtx) != 1) ExitProcess(12);
    if (_Mtx_unlock(mtx) != 0) ExitProcess(13);
    if (_Mtx_current_owns(mtx) != 0) ExitProcess(14);
    if (owner_of(mtx) != -1) ExitProcess(15);
    if (_Mtx_trylock(mtx) != 0) ExitProcess(16);
    if (count_of(mtx) != 1) ExitProcess(17);
    if (_Mtx_unlock(mtx) != 0) ExitProcess(18);

    // Recursive mutex: the count tracks repeated admission of the owner.
    void* rmtx = nullptr;
    if (_Mtx_init(&rmtx, PLAIN | 0x100) != 0 || rmtx == nullptr) ExitProcess(19);
    if (type_of(rmtx) != RECURSIVE) ExitProcess(20);
    if (_Mtx_lock(rmtx) != 0) ExitProcess(21);
    if (_Mtx_lock(rmtx) != 0) ExitProcess(22);
    if (_Mtx_trylock(rmtx) != 0) ExitProcess(23);
    if (count_of(rmtx) != 3) ExitProcess(24);
    if (_Mtx_unlock(rmtx) != 0) ExitProcess(25);
    if (_Mtx_current_owns(rmtx) != 1) ExitProcess(26);
    if (count_of(rmtx) != 2) ExitProcess(27);
    if (_Mtx_unlock(rmtx) != 0) ExitProcess(28);
    if (_Mtx_unlock(rmtx) != 0) ExitProcess(29);
    if (owner_of(rmtx) != -1) ExitProcess(30);
    if (_Mtx_current_owns(rmtx) != 0) ExitProcess(31);

    // In-situ lifetime inside caller storage.
    alignas(8) u8 storage[80];
    for (int i = 0; i < 80; ++i) storage[i] = 0xCC;
    _Mtx_init_in_situ(storage, PLAIN);
    if (type_of(storage) != PLAIN) ExitProcess(32);
    if (owner_of(storage) != -1) ExitProcess(33);
    if (count_of(storage) != 0) ExitProcess(34);
    if (*(u64*)(storage + 8) != 0) ExitProcess(35);
    if (*(u64*)(storage + 16) != 0) ExitProcess(36);
    if (_Mtx_lock(storage) != 0) ExitProcess(37);
    if (_Mtx_unlock(storage) != 0) ExitProcess(38);
    _Mtx_destroy_in_situ(storage);

    // Cross-thread contention on the allocated mutex.
    mutex = mtx;
    if (_Mtx_lock(mutex) != 0) ExitProcess(39);
    u32 id = 0;
    void* thread = CreateThread(nullptr, 0, &worker, nullptr, 0, &id);
    if (thread == nullptr) ExitProcess(50);
    // Yield so the worker reaches its blocking lock, then release the mutex.
    Sleep(50);
    if (stage[0] != 1 || stage[1] != 1) ExitProcess(51);
    if (stage[2] != 0) ExitProcess(52);
    if (_Mtx_unlock(mutex) != 0) ExitProcess(53);
    if (WaitForSingleObject(thread, 0xFFFFffff) != 0) ExitProcess(54);
    if (stage[2] != 1 || stage[3] != 1) ExitProcess(55);
    if (owner_of(mutex) != -1) ExitProcess(56);
    CloseHandle(thread);

    // Null destruction is a no-op; owned destruction ends the witnesses.
    _Mtx_destroy(nullptr);
    _Mtx_destroy(mtx);
    _Mtx_destroy(rmtx);
    ExitProcess(0);
}
