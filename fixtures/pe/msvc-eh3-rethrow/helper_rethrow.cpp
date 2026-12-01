// SPDX-License-Identifier: GPL-3.0-or-later
// A rethrow from an ordinary callee inside an active scalar handler must
// unwind that callee's own objects, before the parent catch funclet's RAII.
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned);

static volatile unsigned order;
static const int* volatile first_object;

struct Scope {
    unsigned digit;
    __declspec(noinline) ~Scope() {
        order = order * 10 + digit;
    }
};

__declspec(noinline) static void throwing() {
    Scope guard{1};
    throw 21;
}

__declspec(noinline) static void helper() {
    Scope helper_guard{5};
    throw;
}

__declspec(noinline) static void middle() {
    Scope middle_guard{2};
    try {
        throwing();
    } catch (int& first) {
        Scope handler_guard{3};
        if (first != 21) ExitProcess(21);
        first_object = &first;
        first *= 2;
        helper();
        ExitProcess(22);
    }
    ExitProcess(23);
}

extern "C" void entry() {
    try {
        middle();
        ExitProcess(30);
    } catch (const int& final) {
        if (final != 42 || &final != first_object) ExitProcess(31);
        order = order * 10 + 4;
    } catch (...) {
        ExitProcess(32);
    }
    ExitProcess(order == 15324 ? 0 : order);
}
