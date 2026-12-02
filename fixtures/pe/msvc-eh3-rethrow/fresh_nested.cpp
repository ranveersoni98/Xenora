// SPDX-License-Identifier: GPL-3.0-or-later
// A fresh scalar throw from an active class catch is outside the bounded rethrow subset.
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned);

static volatile unsigned destroyed;

struct Error {
    unsigned code;
    __declspec(noinline) ~Error() { destroyed = code; }
};

__declspec(noinline) static void inner() {
    try {
        throw Error{73};
    } catch (const Error& error) {
        if (error.code != 73) ExitProcess(12);
#ifndef FRESH_NESTED_CONTROL
        throw 42;
#endif
    }
}

extern "C" void entry() {
    try {
        inner();
    } catch (int) {
        ExitProcess(13);
    }
    ExitProcess(destroyed == 73 ? 11 : 14);
}
