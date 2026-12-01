// SPDX-License-Identifier: GPL-3.0-or-later
// Original Microsoft x64 guest for wide basic_ostream formatted insertion.
//
// The object is built by hand from the public Microsoft x64 ios_base and
// basic_ios field offsets; no vendor header or binary is used. The guest
// imports the exact decorated wide insertion exports and checks that ASCII
// digits, signs, prefixes and the wide fill are emitted as UTF-16 code units.

using u16 = unsigned short;
using u32 = unsigned int;
using u64 = unsigned long long;

#define IMPORT __declspec(dllimport)
#define WIDE_CLASS "?$basic_ostream@_WU?$char_traits@_W@std@@@std@@"

extern "C" int _fltused = 0;

extern "C" {
IMPORT __declspec(noreturn) void ExitProcess(u32 status);
IMPORT void *insert_i32(void *, int) __asm("??6" WIDE_CLASS "QEAAAEAV01@H@Z");
IMPORT void *insert_u32(void *, unsigned int) __asm("??6" WIDE_CLASS "QEAAAEAV01@I@Z");
IMPORT void *insert_bool(void *, bool) __asm("??6" WIDE_CLASS "QEAAAEAV01@_N@Z");
IMPORT void *insert_double(void *, double) __asm("??6" WIDE_CLASS "QEAAAEAV01@N@Z");
IMPORT void *insert_ptr(void *, const void *) __asm("??6" WIDE_CLASS "QEAAAEAV01@PEBX@Z");
}

static constexpr u32 DEC = 0x0200u;
static constexpr u32 HEX = 0x0800u;
static constexpr u32 SHOWBASE = 0x0002u;
static constexpr u32 UPPERCASE = 0x0008u;
static constexpr u32 BOOLALPHA = 0x4000u;

// Offsets inside the ostream object and its ios_base/basic_ios subobject.
static constexpr u64 OSTREAM_IOS = 16;
static constexpr u64 IOS_STATE = OSTREAM_IOS + 16;
static constexpr u64 IOS_FLAGS = OSTREAM_IOS + 24;
static constexpr u64 IOS_PRECISION = OSTREAM_IOS + 32;
static constexpr u64 IOS_WIDTH = OSTREAM_IOS + 40;
static constexpr u64 IOS_RDBUF = OSTREAM_IOS + 72;
static constexpr u64 IOS_FILL = OSTREAM_IOS + 88;
static constexpr u64 STREAMBUF_PNEXT = 48;
static constexpr u64 STREAMBUF_PCOUNT = 64;

static void put64(void *base, u64 offset, u64 value) {
    *reinterpret_cast<u64 *>(reinterpret_cast<unsigned char *>(base) + offset) = value;
}
static void put32(void *base, u64 offset, u32 value) {
    *reinterpret_cast<u32 *>(reinterpret_cast<unsigned char *>(base) + offset) = value;
}
static void put16(void *base, u64 offset, u16 value) {
    *reinterpret_cast<u16 *>(reinterpret_cast<unsigned char *>(base) + offset) = value;
}
static u32 get32(const void *base, u64 offset) {
    return *reinterpret_cast<const u32 *>(reinterpret_cast<const unsigned char *>(base) + offset);
}

static bool matches(const u16 *actual, const u16 *expected, u32 count) {
    for (u32 i = 0; i < count; ++i) {
        if (actual[i] != expected[i]) {
            return false;
        }
    }
    return true;
}

extern "C" void entry() {
    alignas(8) unsigned char stream[128] = {};
    alignas(8) unsigned char rdbuf[128] = {};
    alignas(2) u16 output[64] = {};
    u32 remaining = 64;
    u16 *next = output;

    put64(rdbuf, STREAMBUF_PNEXT, reinterpret_cast<u64>(&next));
    put64(rdbuf, STREAMBUF_PCOUNT, reinterpret_cast<u64>(&remaining));
    put64(stream, IOS_STATE, 0);
    put32(stream, IOS_FLAGS, DEC);
    put64(stream, IOS_PRECISION, 0);
    put64(stream, IOS_WIDTH, 5);
    put64(stream, IOS_RDBUF, reinterpret_cast<u64>(rdbuf));
    put16(stream, IOS_FILL, u16('0'));

    if (insert_i32(stream, -42) != stream) {
        ExitProcess(1);
    }
    if (get32(stream, IOS_WIDTH) != 0) {
        ExitProcess(2);
    }

    put32(stream, IOS_FLAGS, HEX | SHOWBASE | UPPERCASE);
    if (insert_u32(stream, 0x2a) != stream) {
        ExitProcess(3);
    }
    put32(stream, IOS_FLAGS, BOOLALPHA);
    if (insert_bool(stream, true) != stream) {
        ExitProcess(4);
    }
    put32(stream, IOS_FLAGS, DEC);
    if (insert_double(stream, 2.5) != stream) {
        ExitProcess(5);
    }
    if (insert_ptr(stream, reinterpret_cast<const void *>(0x1234u)) != stream) {
        ExitProcess(6);
    }

    static const u16 expected[] = {
        '0', '0', '-', '4', '2',
        '0', 'X', '2', 'A',
        't', 'r', 'u', 'e',
        '2', '.', '5',
        '0', '0', '0', '0', '0', '0', '0', '0', '0', '0', '0', '0', '1', '2', '3', '4',
    };
    if (!matches(output, expected, sizeof(expected) / sizeof(expected[0]))) {
        ExitProcess(7);
    }
    if (remaining != 64 - (sizeof(expected) / sizeof(expected[0]))) {
        ExitProcess(8);
    }
    if (get32(stream, IOS_STATE) != 0) {
        ExitProcess(9);
    }
    ExitProcess(0);
}
