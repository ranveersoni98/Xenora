// SPDX-License-Identifier: GPL-3.0-or-later

#if defined(_WIN32)
namespace std {
class type_info;
}
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned);
#define NOINLINE __declspec(noinline)
#else
#include <cstdio>
#include <typeinfo>
#define NOINLINE __attribute__((noinline))
#endif

namespace {
volatile unsigned long long trace;
volatile unsigned exception_destructions;

NOINLINE void record(unsigned digit) {
    trace = trace * 10 + digit;
}

struct Scope {
    unsigned digit;

    NOINLINE ~Scope() {
        record(digit);
    }
};

struct Left {
    virtual unsigned left() const { return 11; }
};

struct Right {
    virtual unsigned right() const { return 13; }
};

struct Derived final : Left, Right {
    unsigned value;

    explicit Derived(unsigned number) : value(number) {}
    unsigned left() const override { return value + 1; }
    unsigned right() const override { return value; }

    NOINLINE ~Derived() {
        exception_destructions = exception_destructions + 1;
        record(0);
    }
};

NOINLINE void leaf(bool throwing) {
    Scope guard{1};
#if !defined(_WIN32) || !defined(NORMAL_WITNESS)
    if (throwing)
        throw Derived{73};
#else
    (void)throwing;
#endif
}

NOINLINE void middle(bool throwing) {
    Scope guard{2};
    leaf(throwing);
}

#if !defined(_WIN32) || defined(NORMAL_WITNESS)
unsigned run_normal() {
    trace = 0;
    exception_destructions = 0;
    record(9);
    middle(false);
    record(3);
    return trace == 9123 && exception_destructions == 0 ? 0 : 10;
}
#endif

#if !defined(_WIN32) || !defined(NORMAL_WITNESS)
NOINLINE unsigned dispatch(const Right* value) {
    return value->right();
}

NOINLINE const Derived* downcast(const Right* value) {
    return dynamic_cast<const Derived*>(value);
}

NOINLINE const Left* crosscast(const Right* value) {
    return dynamic_cast<const Left*>(value);
}

NOINLINE const std::type_info* dynamic_type(const Right* value) {
    return &typeid(*value);
}

NOINLINE void inner_throw() {
    Scope guard{4};
    throw 29u;
}

// The secondary-base catch must refer to the original exception object.
// Keep its address while the enclosing catch is active and check it again
// after operandless rethrow.
NOINLINE void bridge(const Right*& original, unsigned& failure) {
    try {
        middle(true);
        failure = 20;
    } catch (const Right& caught) {
        Scope guard{7};
        original = &caught;
        record(3);
        const Derived* complete = downcast(&caught);
        const Left* left = crosscast(&caught);
        if (!complete || !left || dispatch(&caught) != 73 ||
            left->left() != 74 || complete->value != 73 ||
            static_cast<const Right*>(complete) != &caught ||
            static_cast<const Left*>(complete) != left ||
            static_cast<const void*>(&caught) == static_cast<const void*>(complete) ||
            dynamic_type(&caught) != &typeid(Derived))
            failure = 21;

        // A second, distinct exception is active inside the first handler.
        try {
            inner_throw();
            failure = 22;
        } catch (const unsigned& inner) {
            if (inner != 29 || exception_destructions != 0)
                failure = 23;
            record(5);
        }
        record(6);
        if (exception_destructions != 0)
            failure = 24;
        throw;
    }
}

unsigned run_throwing() {
    trace = 0;
    exception_destructions = 0;
    unsigned failure = 0;
    const Right* original = nullptr;
    try {
        bridge(original, failure);
        failure = 25;
    } catch (...) {
        record(8);
        if (exception_destructions != 0)
            failure = 26;
        try {
            throw;
        } catch (const Derived& caught) {
            if (static_cast<const Right*>(&caught) != original ||
                caught.value != 73 || exception_destructions != 0)
                failure = 27;
            record(9);
        }
        // The enclosing catch-all still keeps the exception object alive.
        if (exception_destructions != 0)
            failure = 28;
    }
    // The object is destroyed after the final handler, before execution
    // reaches this marker.
    record(1);
    if (failure != 0)
        return failure;
    return trace == 12345678901ULL && exception_destructions == 1 ? 0 : 29;
}
#endif
} // namespace

#if defined(_WIN32)
extern "C" void entry() {
#ifdef NORMAL_WITNESS
    ExitProcess(run_normal());
#else
    ExitProcess(run_throwing());
#endif
}
#else
int main() {
    const unsigned normal = run_normal();
    std::printf("normal: status=%u trace=%llu exception_destructions=%u\n",
                normal, trace, exception_destructions);
    const unsigned throwing = run_throwing();
    std::printf("throwing: status=%u trace=%llu exception_destructions=%u\n",
                throwing, trace, exception_destructions);
    return static_cast<int>(normal != 0 ? normal : throwing);
}
#endif
