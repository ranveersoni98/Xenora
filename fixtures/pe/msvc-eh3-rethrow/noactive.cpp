// SPDX-License-Identifier: GPL-3.0-or-later
// Control: a null rethrow without an active catch is an explicit boundary.
extern "C" __declspec(dllimport) void _CxxThrowException(void*, void*);
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned);

extern "C" void entry() {
    _CxxThrowException(nullptr, nullptr);
    ExitProcess(1);
}
