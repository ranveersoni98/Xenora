// SPDX-License-Identifier: GPL-3.0-or-later
// Control: a synchronous EH3 catch(...) must not catch a non-C++ exception.

using u32 = unsigned int;
using u64 = unsigned long long;
extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) __declspec(noreturn) void RaiseException(u32, u32, u32, const u64*);
}

extern "C" void entry() {
    try {
        RaiseException(0xE0000045, 0, 0, nullptr);
    } catch (...) {
        ExitProcess(90);
    }
    ExitProcess(91);
}
