// SPDX-License-Identifier: GPL-3.0-or-later
// Original C++ source for the Microsoft x64 exception boundary.
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned);

#pragma section(".gate", read, write)
__declspec(allocate(".gate")) static volatile unsigned destruction_order;

struct Scope {
    unsigned digit;
    __declspec(noinline) ~Scope() {
        destruction_order = destruction_order * 10 + digit;
    }
};

#if defined(CLASS_WITNESS) || defined(CLASS_VALUE_WITNESS)
struct Error {
    unsigned code;
    __declspec(noinline) ~Error() {
        destruction_order = destruction_order * 10 + (code == 74 ? 5 : 3);
    }
};
#endif

#if defined(CLASS_COPY_WITNESS)
struct CopyError {
    unsigned code;
    CopyError(unsigned value) : code(value) {}
    CopyError(const CopyError &other) : code(other.code) {}
    __declspec(noinline) ~CopyError() {
        destruction_order = destruction_order * 10 + 3;
    }
};
#endif

#if defined(RETHROW_WITNESS)
static void return_normally() {}
// An indirect potentially throwing call keeps the real catch and cleanup
// code in the linked witness without a dependency on runtime type data.
static void (*volatile next)() = return_normally;
#endif

__declspec(noinline) static void inner() {
    Scope first{1};
#if defined(THROW_WITNESS)
    throw 73;
#elif defined(CLASS_WITNESS) || defined(CLASS_VALUE_WITNESS)
    throw Error{73};
#elif defined(CLASS_COPY_WITNESS)
    throw CopyError{73};
#elif defined(RETHROW_WITNESS)
    next();
#endif
}

__declspec(noinline) static void outer() {
    Scope second{2};
    inner();
}

extern "C" void entry() {
#if defined(THROW_WITNESS)
    try {
        outer();
        ExitProcess(3);
    } catch (int code) {
        if (code != 73)
            ExitProcess(2);
    }
#elif defined(CLASS_WITNESS)
    try {
        outer();
        ExitProcess(3);
    } catch (const Error &error) {
        if (error.code != 73)
            ExitProcess(2);
        destruction_order = destruction_order * 10 + 4;
    }
#elif defined(CLASS_VALUE_WITNESS)
    try {
        outer();
        ExitProcess(3);
    } catch (Error error) {
        if (error.code != 73)
            ExitProcess(2);
        error.code = 74;
    }
#elif defined(CLASS_COPY_WITNESS)
    try {
        outer();
        ExitProcess(3);
    } catch (CopyError error) {
        if (error.code != 73)
            ExitProcess(2);
    }
#elif defined(RETHROW_WITNESS)
    try {
        outer();
    } catch (...) {
        throw;
    }
#else
    outer();
#endif
#if defined(CLASS_WITNESS)
    ExitProcess(destruction_order == 1243 ? 0 : 1);
#elif defined(CLASS_VALUE_WITNESS)
    ExitProcess(destruction_order == 1253 ? 0 : 1);
#elif defined(CLASS_COPY_WITNESS)
    ExitProcess(1);
#else
    ExitProcess(destruction_order == 12 ? 0 : 1);
#endif
}
