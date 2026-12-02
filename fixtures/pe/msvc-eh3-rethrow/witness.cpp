// SPDX-License-Identifier: GPL-3.0-or-later
// Original Microsoft x64 EH3 scalar rethrow witness.
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned);

#pragma section(".gate", read, write)
__declspec(allocate(".gate")) static volatile unsigned destruction_order;
__declspec(allocate(".gate")) static const int* volatile inner_object;

struct Scope {
    unsigned digit;
    __declspec(noinline) ~Scope() {
        destruction_order = destruction_order * 10 + digit;
    }
};

__declspec(noinline) static void throwing() {
    Scope first{1};
    throw 21;
}

#ifdef RETHROW_HELPER
__declspec(noinline) static void relay() {
    Scope helper{5};
    throw;
}
#endif

__declspec(noinline) static void middle() {
    Scope second{2};
    try {
        throwing();
    } catch (int& value) {
        Scope third{3};
        if (value != 21) ExitProcess(21);
        inner_object = &value;
        value *= 2;
#ifdef RETHROW_HELPER
        relay();
#else
        throw;
#endif
    }
    ExitProcess(22);
}

extern "C" void entry() {
    try {
        middle();
        ExitProcess(30);
    } catch (const int& value) {
        if (value != 42) ExitProcess(31);
        if (&value != inner_object) ExitProcess(32);
        destruction_order = destruction_order * 10 + 4;
    } catch (...) {
        ExitProcess(33);
    }
#ifdef RETHROW_HELPER
    ExitProcess(destruction_order == 15324 ? 0 : 1);
#else
    ExitProcess(destruction_order == 1324 ? 0 : 1);
#endif
}
