// SPDX-License-Identifier: GPL-3.0-or-later
// Operandless rethrow selects the innermost active scalar EH3 catch.
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned);

#pragma section(".gate", read, write)
__declspec(allocate(".gate")) static volatile unsigned order;
__declspec(allocate(".gate")) static const int* volatile first_object;
__declspec(allocate(".gate")) static const int* volatile second_object;

struct Scope {
    unsigned digit;
    __declspec(noinline) ~Scope() {
        order = order * 10 + digit;
    }
};

__declspec(noinline) static void nested_rethrow() {
    Scope outer_scope{1};
    try {
        throw 11;
    } catch (int& first) {
        Scope outer_handler{2};
        if (first != 11) ExitProcess(11);
        first_object = &first;
        try {
            throw 29;
        } catch (int& second) {
            Scope inner_handler{3};
            if (second != 29) ExitProcess(29);
            second_object = &second;
            if (second_object == first_object) ExitProcess(30);
            throw;
        }
        ExitProcess(20);
    }
    ExitProcess(12);
}

extern "C" void entry() {
    try {
        nested_rethrow();
        ExitProcess(13);
    } catch (const int& value) {
        if (value != 29) ExitProcess(31);
        if (&value != second_object) ExitProcess(32);
        if (&value == first_object) ExitProcess(33);
        order = order * 10 + 4;
    } catch (...) {
        ExitProcess(34);
    }
    ExitProcess(order == 3214 ? 0 : order);
}
