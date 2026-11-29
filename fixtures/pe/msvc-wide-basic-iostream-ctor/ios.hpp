// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest declarations for the bounded Microsoft x64
// basic_iostream<wchar_t> constructor and destructor. Names and field offsets
// come only from the pinned public Microsoft STL sources at commit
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

struct Iostream;
using WideElem = wchar_t;
using Streambuf = std::basic_streambuf<WideElem, std::char_traits<WideElem>>;

// Read-only mirror of the x64 basic_iostream<wchar_t> layout. The virtual-table,
// vbtable and vtordisp words belong to the guest; only the data members the
// Microsoft constructor initializes may change. The element width changes the
// fill member from one byte to one Windows wchar_t, not the offsets.
struct Mirror {
    u64 istream_vbtable; // 0
    u64 gcount; // 8
    u64 ostream_vbtable; // 16
    u32 padding24; // 24
    u32 vtordisp; // 28
    u64 ios_vptr; // 32
    u64 standard; // 40
    u32 state; // 48
    u32 exceptions; // 52
    u32 flags; // 56
    u32 reserved_flags; // 60
    u64 precision; // 64
    u64 width; // 72
    u64 array; // 80
    u64 callbacks; // 88
    u64 locale; // 96
    u64 streambuf; // 104
    u64 tie; // 112
    u16 fill; // 120
    u8 padding[6];
};
static_assert(sizeof(Mirror) == 128, "x64 basic_iostream<wchar_t> size");
static_assert(__builtin_offsetof(Mirror, gcount) == 8, "gcount");
static_assert(__builtin_offsetof(Mirror, ios_vptr) == 32, "virtual basic_ios");
static_assert(__builtin_offsetof(Mirror, state) == 48, "state");
static_assert(__builtin_offsetof(Mirror, locale) == 96, "locale");
static_assert(__builtin_offsetof(Mirror, streambuf) == 104, "streambuf");
static_assert(__builtin_offsetof(Mirror, fill) == 120, "fill");
