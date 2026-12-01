// SPDX-License-Identifier: GPL-3.0-or-later
// A nested handler of the rethrown *same* scalar object must not release
// its canonical storage while the enclosing handler remains active.
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned);

static volatile unsigned order;
static volatile unsigned long long first_address;

static unsigned long long address(const int& value) {
    return reinterpret_cast<unsigned long long>(&value);
}

struct Scope {
    unsigned digit;
    __declspec(noinline) ~Scope() {
        order = order * 10 + digit;
    }
};

__declspec(noinline) static void resume_outer_handler() {
    Scope function_guard{1};
    try {
        throw 11;
    } catch (int& first) {
        Scope outer_guard{2};
        if (first != 11) ExitProcess(11);
        first_address = address(first);
        try {
            throw;
        } catch (int& same) {
            Scope inner_guard{3};
            if (same != 11 || &same != &first) ExitProcess(12);
            same = 40;
        }
        // The inner handler returned normally. Its handler lifetime ended,
        // but the original handler and shared exception object remain live.
        if (first != 40 || address(first) != first_address) ExitProcess(13);
        try {
            throw 7;
        } catch (int& distinct) {
            Scope distinct_guard{5};
            if (distinct != 7 || address(distinct) == first_address) ExitProcess(14);
        }
        if (first != 40) ExitProcess(15);
        first = 42;
        throw;
    }
    ExitProcess(16);
}

extern "C" void entry() {
    try {
        resume_outer_handler();
        ExitProcess(20);
    } catch (const int& final) {
        if (final != 42 || address(final) != first_address) ExitProcess(21);
        order = order * 10 + 4;
    } catch (...) {
        ExitProcess(22);
    }
    // White-box Xenora allocation witness: only after the final handler has
    // returned may the lowest free canonical heap block be reused.
    try {
        throw 19;
    } catch (const int& replacement) {
        if (replacement != 19 || address(replacement) != first_address) ExitProcess(23);
        order = order * 10 + 6;
    }
    ExitProcess(order == 352146 ? 0 : order);
}
