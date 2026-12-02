// SPDX-License-Identifier: GPL-3.0-or-later
// A nested scalar catch returning normally releases its own exception object.
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned);

#pragma section(".gate", read, write)
__declspec(allocate(".gate")) static const int* volatile first_object;
__declspec(allocate(".gate")) static const int* volatile second_object;
__declspec(allocate(".gate")) static const int* volatile third_object;

__declspec(noinline) static void nested_return_release() {
    try {
        throw 11;
    } catch (int& first) {
        if (first != 11) ExitProcess(11);
        first_object = &first;
        try {
            throw 29;
        } catch (int& second) {
            if (second != 29) ExitProcess(29);
            second_object = &second;
            if (second_object == first_object) ExitProcess(30);
        }
        // The second object's canonical heap block is released when its catch
        // returns normally. Xenora's deterministic lowest-hole heap placement
        // then lets this third same-sized allocation reuse exactly that block.
        try {
            throw 7;
        } catch (int& third) {
            if (third != 7) ExitProcess(7);
            third_object = &third;
        }
        if (third_object != second_object) ExitProcess(41);
        if (third_object == first_object) ExitProcess(42);
        first = 40;
        throw;
    }
    ExitProcess(12);
}

extern "C" void entry() {
    try {
        nested_return_release();
        ExitProcess(13);
    } catch (const int& value) {
        if (value != 40) ExitProcess(31);
        if (&value != first_object) ExitProcess(32);
    } catch (...) {
        ExitProcess(34);
    }
    ExitProcess(0);
}
