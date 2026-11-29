// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest declarations for the bounded Microsoft x64
// basic_istream<char> constructor and destructor. Names and field offsets
// come only from the pinned public Microsoft STL sources at commit
// 0cabaf3c7e0a73fe3040aabce40cd8833e80392b and the Microsoft x64 ABI.
#pragma once

using u8 = unsigned char;
using u32 = unsigned int;
using u64 = unsigned long long;

namespace std {
template <class Elem>
struct char_traits {};
template <class Elem, class Traits>
class basic_streambuf;
} // namespace std

struct Istream;
using Streambuf = std::basic_streambuf<char, std::char_traits<char>>;

// Read-only mirror of the x64 basic_istream<char> layout. The virtual-table
// and vbtable words belong to the guest; only the data members the Microsoft
// constructor initializes may change. The single virtual basic_ios base
// starts at offset 16, unlike basic_iostream's offset 32.
struct Mirror {
    u64 istream_vbtable; // 0
    u64 gcount; // 8
    u64 ios_vptr; // 16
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
    u8 fill; // 104
    u8 padding[7];
};
static_assert(sizeof(Mirror) == 112, "x64 basic_istream<char> size");
static_assert(__builtin_offsetof(Mirror, gcount) == 8, "gcount");
static_assert(__builtin_offsetof(Mirror, ios_vptr) == 16, "virtual basic_ios");
static_assert(__builtin_offsetof(Mirror, state) == 32, "state");
static_assert(__builtin_offsetof(Mirror, locale) == 80, "locale");
static_assert(__builtin_offsetof(Mirror, streambuf) == 88, "streambuf");
static_assert(__builtin_offsetof(Mirror, fill) == 104, "fill");
