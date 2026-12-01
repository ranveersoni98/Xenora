// SPDX-License-Identifier: GPL-3.0-or-later
// Original Microsoft x64 EH3 nested scalar exception witness crossing a function.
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

__declspec(noinline) static void throw_second() {
    Scope nested_throw{5};
    throw 29;
}

__declspec(noinline) static void nested_across_function() {
    Scope outer_scope{1};
    try {
        throw 11;
    } catch (int& first) {
        Scope outer_handler{2};
        if (first != 11) ExitProcess(11);
        first_object = &first;
        try {
            throw_second();
            ExitProcess(20);
        } catch (int& second) {
            Scope inner_handler{3};
            if (second != 29) ExitProcess(29);
            second_object = &second;
            if (second_object == first_object) ExitProcess(30);
        }
        first = 40;
        throw;
    }
    ExitProcess(12);
}

extern "C" void entry() {
    try {
        nested_across_function();
        ExitProcess(13);
    } catch (const int& value) {
        if (value != 40) ExitProcess(31);
        if (&value != first_object) ExitProcess(32);
        order = order * 10 + 4;
    } catch (...) {
        ExitProcess(33);
    }
    ExitProcess(order == 53214 ? 0 : order);
}
