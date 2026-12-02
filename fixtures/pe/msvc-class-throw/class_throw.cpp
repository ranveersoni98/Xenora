// SPDX-License-Identifier: GPL-3.0-or-later
//
// Exercise the recovered MSVC standard-library throw helpers through the
// guest C++ EH3 personality. The exception classes are declared with the
// public Microsoft ABI names and layout only; no Microsoft headers or
// libraries are used. The handler never constructs a guest exception object:
// Xenora's private arena supplies the thrown object and its `what()` slot.
#ifndef CASE
#define CASE 1
#endif

namespace std {
class exception {
public:
    // The Microsoft STL vtable has the deleting destructor at slot zero and
    // what() at slot one. Mirroring that layout makes the virtual call in the
    // handler read Xenora's private What slot.
    virtual ~exception() = default;
    virtual const char* what() const = 0;
};
class logic_error : public exception {};
class out_of_range : public logic_error {};
class bad_alloc : public exception {};

// These are the Microsoft C++ decorated names in msvcp140.dll. Declaring
// them in namespace std gives Clang the same mangling without any headers.
__declspec(dllimport) void _Throw_C_error(int);
__declspec(dllimport) void _Xout_of_range(const char*);
__declspec(dllimport) void _Xbad_alloc();
} // namespace std
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned);

static int equal(const char* actual, const char* expected) {
    if (actual == nullptr) {
        return 0;
    }
    for (unsigned i = 0;; ++i) {
        if (actual[i] != expected[i]) {
            return 0;
        }
        if (actual[i] == 0) {
            return 1;
        }
    }
}

extern "C" void entry(void) {
    unsigned code = 99;
    try {
#if CASE == 1
        // _Thrd_result::_Error maps to std::invalid_argument, which derives
        // from std::logic_error and std::exception.
        std::_Throw_C_error(4);
        ExitProcess(20);
#elif CASE == 2
        std::_Xout_of_range("custom bounds message");
        ExitProcess(30);
#elif CASE == 3
        std::_Xbad_alloc();
        ExitProcess(40);
#endif
    } catch (const std::logic_error& error) {
        code = (!equal(error.what(), "custom bounds message") &&
                !equal(error.what(), "invalid argument: invalid argument"))
                   ? 51
                   : 0;
    } catch (const std::bad_alloc& error) {
        code = equal(error.what(), "bad allocation") ? 0 : 52;
    } catch (const std::exception& error) {
        code = equal(error.what(), "invalid argument: invalid argument") ? 0 : 53;
    } catch (...) {
        code = 99;
    }
    // Returning from the handler retires the private exception object and its
    // owned message before this call.
    ExitProcess(code);
}
