// SPDX-License-Identifier: GPL-3.0-or-later
// An exception escaping a catch releases the catch's scalar exception object.
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned);

#pragma section(".gate", read, write)
__declspec(allocate(".gate")) static volatile unsigned order;
__declspec(allocate(".gate")) static const int* volatile first_object;
__declspec(allocate(".gate")) static const int* volatile second_object;
__declspec(allocate(".gate")) static const int* volatile third_object;

struct Scope {
    unsigned digit;
    __declspec(noinline) ~Scope() {
        order = order * 10 + digit;
    }
};

__declspec(noinline) static void abandoned_catch() {
    Scope outer_scope{1};
    try {
        throw 11;
    } catch (int& first) {
        Scope outer_handler{2};
        if (first != 11) ExitProcess(11);
        first_object = &first;
        throw 29;
    }
    ExitProcess(12);
}

extern "C" void entry() {
    try {
        abandoned_catch();
        ExitProcess(13);
    } catch (const int& value) {
        if (value != 29) ExitProcess(31);
        second_object = &value;
        try {
            throw 7;
        } catch (int& third) {
            if (third != 7) ExitProcess(7);
            third_object = &third;
        }
        // All three scalar objects have the same small size. This third
        // canonical allocation happens after the unwinding out of the first
        // catch, so it can reuse the first object's heap block only if that
        // abandoned catch released the block during the unwind.
        if (third_object != first_object) ExitProcess(41);
        if (third_object == second_object) ExitProcess(42);
        order = order * 10 + 4;
    } catch (...) {
        ExitProcess(34);
    }
    ExitProcess(order == 214 ? 0 : order);
}
