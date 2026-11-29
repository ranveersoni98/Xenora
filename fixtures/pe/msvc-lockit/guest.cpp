// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest exercising the Microsoft x64 _Lockit guards, the mutex
// helpers and the shared CRT locale lock: the four-byte guard, recursive
// ownership, independent lock slots, blocking and resumption of a competing
// guest thread, the legacy mask-to-slot rule and borrowed guard storage.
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
__declspec(dllimport) void _Mtxinit(void*) noexcept;
__declspec(dllimport) void _Mtxdst(void*) noexcept;
__declspec(dllimport) void _Mtxlock(void*) noexcept;
__declspec(dllimport) void _Mtxunlock(void*) noexcept;
__declspec(dllimport) void _lock_locales() noexcept;
__declspec(dllimport) void _unlock_locales() noexcept;
}

namespace std {
// The class shape follows only the pinned public Microsoft STL yvals.h:
// normal consumers import the thiscall members rather than inlining them.
class __declspec(dllimport) _Lockit {
public:
    _Lockit() noexcept;
    explicit _Lockit(int) noexcept;
    ~_Lockit() noexcept;
    static void __cdecl _Lockit_ctor(int) noexcept;
    static void __cdecl _Lockit_dtor(int) noexcept;

private:
    int _Locktype;
};
static_assert(sizeof(_Lockit) == 4, "four-byte guard");
} // namespace std

static volatile u32 stage[4];

static u32 __cdecl worker(void*) {
    // Contention on raw slot 2: signal, then block until the main thread
    // releases its guard.
    stage[0] = 1;
    {
        std::_Lockit contested(2);
        stage[1] = 1;
    }
    // The legacy helper with kind 9 masks to slot 1, which the main thread
    // holds through a kind-1 guard: block again until it is released.
    stage[2] = 1;
    std::_Lockit::_Lockit_ctor(9);
    std::_Lockit::_Lockit_dtor(9);
    stage[3] = 1;
    return 0;
}

extern "C" void entry() {
#ifdef XENORA_UNOWNED
    _unlock_locales();
    ExitProcess(20);
#endif
#ifdef XENORA_NEGATIVE
    {
        std::_Lockit invalid(-1);
    }
    ExitProcess(21);
#endif
    // The mutex helpers operate on borrowed guest storage.
    u8 storage[40] = {};
    _Mtxinit(storage);
    _Mtxlock(storage);
    _Mtxlock(storage); // recursive ownership
    _Mtxunlock(storage);
    _Mtxunlock(storage);
    _Mtxdst(storage);

    // The default guard takes the locale lock and supports recursion.
    {
        std::_Lockit outer;
        {
            std::_Lockit inner;
        }
    }
    // A kind-2 guard and a kind-3 guard are independent lock slots.
    {
        std::_Lockit two(2);
        {
            std::_Lockit three(3);
            // Recursive ownership of the same slot.
            std::_Lockit two_again(2);
        }
    }
    // Kinds beyond the seven raw slots lock nothing.
    {
        std::_Lockit noop(9);
    }
    // Blocking and resumption of a competing guest thread: the worker
    // contends on raw slot 2 first, then on the legacy masked slot 1.
    u32 id = 0;
    void* thread = nullptr;
    {
        std::_Lockit legacy(1);
        {
            std::_Lockit held(2);
            thread = CreateThread(nullptr, 0, &worker, nullptr, 0, &id);
            if (thread == nullptr) ExitProcess(1);
            for (int spin = 0; spin < 400 && stage[0] == 0; ++spin) {
                Sleep(1);
            }
            if (stage[0] != 1) ExitProcess(2);
            for (int spin = 0; spin < 200; ++spin) {
                Sleep(1);
            }
            // The worker must still be blocked on raw slot 2.
            if (stage[1] != 0) ExitProcess(3);
        }
        // Slot 2 is released: the worker passes the first contention and
        // blocks again on the masked legacy slot.
        for (int spin = 0; spin < 400 && stage[2] == 0; ++spin) {
            Sleep(1);
        }
        if (stage[2] != 1) ExitProcess(4);
        for (int spin = 0; spin < 200; ++spin) {
            Sleep(1);
        }
        if (stage[3] != 0) ExitProcess(5);
    }
    if (WaitForSingleObject(thread, 0xFFFFffff) != 0) ExitProcess(6);
    if (stage[1] != 1 || stage[3] != 1) ExitProcess(7);
    CloseHandle(thread);
    ExitProcess(0);
}
