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

// Read-only mirror of the x64 basic_istream<char> layout. The virtual-table,
// vbtable and vtordisp words belong to the guest; only the data members the
// Microsoft constructor initializes may change. The pinned istream header
// specifies #pragma vtordisp(push, 2): the single virtual basic_ios base
// starts at offset 24 behind caller padding and the vtordisp word at 16/20,
// unlike basic_iostream's offset 32.
struct Mirror {
    u64 istream_vbtable; // 0
    u64 gcount; // 8
    u32 caller_padding; // 16
    u32 vtordisp; // 20
    u64 ios_vptr; // 24
    u64 standard; // 32
    u32 state; // 40
    u32 exceptions; // 44
    u32 flags; // 48
    u32 reserved_flags; // 52
    u64 precision; // 56
    u64 width; // 64
    u64 array; // 72
    u64 callbacks; // 80
    u64 locale; // 88
    u64 streambuf; // 96
    u64 tie; // 104
    u8 fill; // 112
    u8 padding[7];
};
static_assert(sizeof(Mirror) == 120, "x64 basic_istream<char> size");
static_assert(__builtin_offsetof(Mirror, gcount) == 8, "gcount");
static_assert(__builtin_offsetof(Mirror, vtordisp) == 20, "vtordisp");
static_assert(__builtin_offsetof(Mirror, ios_vptr) == 24, "virtual basic_ios");
static_assert(__builtin_offsetof(Mirror, state) == 40, "state");
static_assert(__builtin_offsetof(Mirror, locale) == 88, "locale");
static_assert(__builtin_offsetof(Mirror, streambuf) == 96, "streambuf");
static_assert(__builtin_offsetof(Mirror, fill) == 112, "fill");
