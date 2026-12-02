// SPDX-License-Identifier: GPL-3.0-or-later
// Negative controls: class exception nesting is outside the scalar slice.
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned);

static volatile unsigned destructions;
#pragma section(".gate", read, write)
__declspec(allocate(".gate")) static volatile unsigned progress;

struct Tracked {
    unsigned value;
    __declspec(noinline) ~Tracked() {
        destructions = destructions + 1;
    }
};

__declspec(noinline) static void nested() {
    progress = 1;
#if CASE == 0
    try {
        throw 11;
    } catch (const int& first) {
        if (first != 11) ExitProcess(11);
        progress = 2;
        throw Tracked{29};
    }
#elif CASE == 1
    try {
        throw Tracked{11};
    } catch (const Tracked& first) {
        if (first.value != 11) ExitProcess(11);
        progress = 2;
        throw 29;
    }
#else
#error Unsupported case
#endif
    ExitProcess(12);
}

extern "C" void entry() {
    try {
        nested();
        ExitProcess(20);
    } catch (...) {
        // A nested class shape must be refused before this catch runs, even
        // if the outer handler would be abandoned by the new exception.
        ExitProcess(21);
    }
    ExitProcess(22);
}
