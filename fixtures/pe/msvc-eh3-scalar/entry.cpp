// SPDX-License-Identifier: GPL-3.0-or-later
// Original executable verifying EH3 scalar reference and catch-all selection.

using u32 = unsigned int;
using u64 = unsigned long long;
using size_t = decltype(sizeof(0));

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) void* CreateThread(void*, size_t, u32(__cdecl*)(void*), void*, u32, u32*);
__declspec(dllimport) u32 WaitForSingleObject(void*, u32);
__declspec(dllimport) int CloseHandle(void*);
__declspec(dllimport) void RelayScalar(int);
__declspec(dllimport) void RelayLockedScalar(int);
}

namespace std {
class __declspec(dllimport) _Lockit {
public:
    explicit _Lockit(int) noexcept;
    ~_Lockit() noexcept;

private:
    int _Locktype;
};
static_assert(sizeof(_Lockit) == 4, "four-byte guard");
} // namespace std

static volatile u32 worker_stage;

static u32 __cdecl lock_worker(void*) {
    {
        std::_Lockit guard(2);
        worker_stage = 1;
    }
    return 0;
}

__declspec(noinline) static void mutable_reference() {
    try {
        RelayScalar(73);
    } catch (int& value) {
        if (value != 73) ExitProcess(11);
        value = 74;
        if (value != 74) ExitProcess(12);
        return;
    } catch (...) {
        ExitProcess(13);
    }
    ExitProcess(14);
}

__declspec(noinline) static void const_reference() {
    try {
        RelayScalar(75);
    } catch (const int& value) {
        if (value != 75) ExitProcess(21);
        return;
    } catch (...) {
        ExitProcess(22);
    }
    ExitProcess(23);
}

__declspec(noinline) static void ellipsis_after_mismatch() {
    try {
        RelayScalar(76);
    } catch (unsigned int& value) {
        (void)value;
        ExitProcess(31);
    } catch (...) {
        return;
    }
    ExitProcess(32);
}

__declspec(noinline) static void unused_value_parameter() {
    try {
        RelayScalar(77);
    } catch (int) {
        return;
    } catch (...) {
        ExitProcess(41);
    }
    ExitProcess(42);
}

extern "C" void entry() {
    mutable_reference();
    const_reference();
    ellipsis_after_mismatch();
    unused_value_parameter();

    try {
        RelayLockedScalar(78);
    } catch (const int& value) {
        if (value != 78) ExitProcess(51);
    } catch (...) {
        ExitProcess(52);
    }

    u32 id = 0;
    void* thread = CreateThread(nullptr, 0, &lock_worker, nullptr, 0, &id);
    if (thread == nullptr) ExitProcess(53);
    if (WaitForSingleObject(thread, 0xFFFFffff) != 0) ExitProcess(54);
    if (worker_stage != 1) ExitProcess(55);
    CloseHandle(thread);
    ExitProcess(0);
}
