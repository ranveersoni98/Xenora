// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest declarations for the bounded Microsoft x64
// basic_ostream<wchar_t> lifecycle. Names and field offsets come only from
// the pinned public Microsoft STL sources at commit
// 0cabaf3c7e0a73fe3040aabce40cd8833e80392b and the Microsoft x64 ABI.
#pragma once

using u8 = unsigned char;
using u16 = unsigned short;
using u32 = unsigned int;
using u64 = unsigned long long;

namespace std {
template <class Elem>
struct char_traits {};
template <class Elem, class Traits>
class basic_streambuf;
} // namespace std

struct Ostream;
using Streambuf = std::basic_streambuf<wchar_t, std::char_traits<wchar_t>>;

// Read-only mirror of a complete x64 basic_ostream<wchar_t>: the vbtable
// pointer at 0, the hidden vtordisp construction displacement immediately
// before the virtual base, and the single virtual basic_ios base at 16. The
// element width changes only the fill member, not the offsets.
struct Mirror {
    u64 vbtable; // 0
    u32 padding_before_vtordisp; // 8
    u32 vtordisp; // 12
    u64 vftable; // 16
    u64 standard; // 24
    u32 state; // 32
    u32 exceptions; // 36
    u32 flags; // 40
    u32 reserved_flags; // 44
    u64 precision; // 48
    u64 width; // 56
    u64 array; // 64
    u64 callbacks; // 72
    u64 locale; // 80
    u64 streambuf; // 88
    u64 tie; // 96
    u16 fill; // 104
    u8 padding[6];
};
static_assert(sizeof(Mirror) == 112, "x64 basic_ostream<wchar_t> size");
static_assert(__builtin_offsetof(Mirror, vtordisp) == 12, "vtordisp");
static_assert(__builtin_offsetof(Mirror, vftable) == 16, "virtual basic_ios");
static_assert(__builtin_offsetof(Mirror, state) == 32, "state");
static_assert(__builtin_offsetof(Mirror, locale) == 80, "locale");
static_assert(__builtin_offsetof(Mirror, streambuf) == 88, "streambuf");
static_assert(__builtin_offsetof(Mirror, fill) == 104, "fill");
