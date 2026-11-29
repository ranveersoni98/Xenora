// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest declarations for the bounded Microsoft x64 basic_ios<char>
// lifecycle. Names and field offsets come only from the pinned public
// Microsoft STL sources at commit
// 0cabaf3c7e0a73fe3040aabce40cd8833e80392b and the Microsoft x64 ABI.
#pragma once

using u8 = unsigned char;
using u32 = unsigned int;
using u64 = unsigned long long;
#define offsetof(type, member) __builtin_offsetof(type, member)

namespace std {
template <class Elem>
struct char_traits {};
template <class Elem, class Traits>
class basic_streambuf;

class __declspec(dllimport) ios_base {
public:
    int rdstate() const;
    bool good() const;
    bool bad() const;

protected:
    ios_base();
    virtual ~ios_base() noexcept;
};

template <class Elem, class Traits>
class __declspec(dllimport) basic_ios : public ios_base {
public:
    ~basic_ios() noexcept override;

protected:
    basic_ios();
    void init(basic_streambuf<Elem, Traits>*, bool);
};
} // namespace std

using Probe = std::basic_ios<char, std::char_traits<char>>;
using Streambuf = std::basic_streambuf<char, std::char_traits<char>>;

// Public x64 field offsets. The vptr is guest-owned and never written by the
// Xenora services. The structure is a read-only mirror, not a vendor header.
struct Mirror {
    u64 vptr;
    u64 standard;
    u32 state;
    u32 exceptions;
    u32 flags;
    u32 reserved_flags;
    u64 precision;
    u64 width;
    u64 array;
    u64 callbacks;
    u64 locale;
    u64 streambuf;
    u64 tie;
    u8 fill;
    u8 padding[7];
};
static_assert(sizeof(Mirror) == 96, "x64 basic_ios<char> size");
static_assert(offsetof(Mirror, vptr) == 0, "vptr");
static_assert(offsetof(Mirror, standard) == 8, "_Stdstr");
static_assert(offsetof(Mirror, state) == 16, "_Mystate");
static_assert(offsetof(Mirror, exceptions) == 20, "_Except");
static_assert(offsetof(Mirror, flags) == 24, "_Fmtfl");
static_assert(offsetof(Mirror, precision) == 32, "_Prec");
static_assert(offsetof(Mirror, width) == 40, "_Wide");
static_assert(offsetof(Mirror, array) == 48, "_Arr");
static_assert(offsetof(Mirror, callbacks) == 56, "_Calls");
static_assert(offsetof(Mirror, locale) == 64, "_Ploc");
static_assert(offsetof(Mirror, streambuf) == 72, "_Mystrbuf");
static_assert(offsetof(Mirror, tie) == 80, "_Tiestr");
static_assert(offsetof(Mirror, fill) == 88, "_Fillch");

struct ProbeDerived final : Probe {
    ProbeDerived() {}
    ~ProbeDerived() noexcept override {}
    void initialize(Streambuf* buffer, bool standard) { init(buffer, standard); }
};

#if defined(XENORA_PRODUCER) || defined(XENORA_CONSUMER)
#define XENORA_API __declspec(dllexport)
#else
#define XENORA_API __declspec(dllimport)
#endif

// The producer constructs and initializes; the consumer reads state and
// destroys. Both modules bind the same exact msvcp140.dll imports.
extern "C" XENORA_API Probe* XenoraConstructIos(void* storage, Streambuf* buffer);
extern "C" XENORA_API u64 XenoraConsumerState(Probe* object);
extern "C" XENORA_API u64 XenoraConsumerDestroy(Probe* object);
