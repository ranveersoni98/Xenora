// SPDX-License-Identifier: GPL-3.0-or-later
#include "interfaces.h"
using BString = wchar_t*;
struct SafeArrayBound { u32 count; i32 lower; };
struct SafeArray {
    u16 dimensions, features;
    u32 element_size, locks;
    void* data;
    SafeArrayBound bounds[1];
};
static_assert(sizeof(SafeArray) == 32);
static_assert(__builtin_offsetof(SafeArray, data) == 16);
static_assert(__builtin_offsetof(SafeArray, bounds) == 24);
struct Variant {
    u16 type, reserved1, reserved2, reserved3;
    union {
        i32 integer;
        short boolean;
        u32 r4_bits;
        unsigned long long r8_bits;
        BString string;
        void* pointers[2];
    } value;
};
static_assert(sizeof(Variant) == 24);
static_assert(__builtin_offsetof(Variant, value) == 8);
constexpr u16 vt_empty = 0, vt_i4 = 3, vt_r4 = 4, vt_r8 = 5, vt_bstr = 8, vt_bool = 11;
constexpr u16 vt_array = 0x2000;
constexpr i32 array_locked = static_cast<i32>(0x8002000du);
constexpr i32 bad_index = static_cast<i32>(0x8002000bu);
constexpr i32 unexpected = static_cast<i32>(0x8000ffffu);
constexpr i32 overflow = static_cast<i32>(0x8002000au);
constexpr i32 type_mismatch = static_cast<i32>(0x80020005u);
extern "C" {
__declspec(dllimport) BString SysAllocStringLen(const wchar_t*, u32);
__declspec(dllimport) u32 SysStringLen(BString);
__declspec(dllimport) u32 SysStringByteLen(BString);
__declspec(dllimport) void SysFreeString(BString);
__declspec(dllimport) void VariantInit(Variant*);
__declspec(dllimport) i32 VariantClear(Variant*);
__declspec(dllimport) i32 VariantCopy(Variant*, const Variant*);
__declspec(dllimport) i32 VariantChangeType(Variant*, const Variant*, u16, u16);
__declspec(dllimport) SafeArray* SafeArrayCreateVector(u16, i32, u32);
__declspec(dllimport) u32 SafeArrayGetDim(SafeArray*);
__declspec(dllimport) i32 SafeArrayGetLBound(SafeArray*, u32, i32*);
__declspec(dllimport) i32 SafeArrayGetUBound(SafeArray*, u32, i32*);
__declspec(dllimport) i32 SafeArrayPutElement(SafeArray*, i32*, void*);
__declspec(dllimport) i32 SafeArrayGetElement(SafeArray*, i32*, void*);
__declspec(dllimport) i32 SafeArrayAccessData(SafeArray*, void**);
__declspec(dllimport) i32 SafeArrayUnaccessData(SafeArray*);
__declspec(dllimport) i32 SafeArrayDestroy(SafeArray*);
}
extern "C" void entry() {
    constexpr wchar_t embedded[] = {L'a', 0, L'b'};
    BString text = SysAllocStringLen(embedded, 3);
    CHECK(1, text && SysStringLen(text) == 3 && SysStringByteLen(text) == 6);
    CHECK(2, text[0] == L'a' && text[1] == 0 && text[2] == L'b' && text[3] == 0);
    // BSTR stores its byte length in the four bytes preceding the data pointer.
    const auto* prefix = reinterpret_cast<const u8*>(text) - sizeof(u32);
    CHECK(26, prefix[0] == 6 && prefix[1] == 0 && prefix[2] == 0 && prefix[3] == 0);
    Variant original, copy, converted;
    VariantInit(&original);
    VariantInit(&copy);
    VariantInit(&converted);
    CHECK(3, original.type == vt_empty && copy.type == vt_empty && converted.type == vt_empty);
    original.type = vt_bstr;
    original.value.string = text;
    CHECK(4, VariantCopy(&copy, &original) == 0 && copy.type == vt_bstr);
    CHECK(5, copy.value.string && copy.value.string != text && SysStringLen(copy.value.string) == 3);
    CHECK(6, VariantClear(&original) == 0 && original.type == vt_empty);
    CHECK(7, copy.value.string[0] == L'a' && copy.value.string[1] == 0 && copy.value.string[2] == L'b');
    CHECK(8, VariantClear(&copy) == 0 && copy.type == vt_empty);
    original.type = vt_i4;
    original.value.integer = -42;
    CHECK(9, VariantChangeType(&converted, &original, 0, vt_bstr) == 0 && converted.type == vt_bstr);
    CHECK(10, SysStringLen(converted.value.string) == 3 && converted.value.string[0] == L'-' && converted.value.string[1] == L'4' && converted.value.string[2] == L'2');
    CHECK(11, VariantChangeType(&copy, &converted, 0, vt_i4) == 0 && copy.type == vt_i4 && copy.value.integer == -42);
    CHECK(12, VariantChangeType(&copy, &original, 0, vt_bool) == 0 && copy.type == vt_bool && copy.value.boolean == -1);
    CHECK(13, VariantClear(&original) == 0 && VariantClear(&converted) == 0 && VariantClear(&copy) == 0);
    original.type = vt_bstr;
    original.value.string = SysAllocStringLen(L"x", 1);
    copy.type = vt_i4;
    copy.value.integer = 17;
    CHECK(34, VariantChangeType(&copy, &original, 0, vt_i4) == type_mismatch);
    CHECK(35, copy.type == vt_i4 && copy.value.integer == 17);
    CHECK(36, VariantClear(&original) == 0 && VariantClear(&copy) == 0);
    SysFreeString(SysAllocStringLen(nullptr, 0));

    // Use IEEE-754 bit patterns to exercise the imported floating conversions
    // without depending on guest floating-point arithmetic instructions.
    original.type = vt_r8;
    original.value.r8_bits = 0x3ff8000000000000ull; // +1.5
    CHECK(42, VariantChangeType(&copy, &original, 0, vt_i4) == 0 && copy.type == vt_i4 && copy.value.integer == 2);
    original.value.r8_bits = 0x4004000000000000ull; // +2.5
    CHECK(43, VariantChangeType(&copy, &original, 0, vt_i4) == 0 && copy.value.integer == 2);
    original.value.r8_bits = 0xbff8000000000000ull; // -1.5
    CHECK(44, VariantChangeType(&copy, &original, 0, vt_i4) == 0 && copy.value.integer == -2);
    original.value.r8_bits = 0xc004000000000000ull; // -2.5
    CHECK(45, VariantChangeType(&copy, &original, 0, vt_i4) == 0 && copy.value.integer == -2);
    original.value.r8_bits = 0x41e0000000000000ull; // +2^31, beyond the I4 maximum
    CHECK(46, VariantChangeType(&copy, &original, 0, vt_i4) == overflow);
    CHECK(47, copy.type == vt_i4 && copy.value.integer == -2);
    original.value.r8_bits = 0x3fe0000000000000ull; // +0.5
    CHECK(48, VariantChangeType(&copy, &original, 0, vt_bool) == 0 && copy.type == vt_bool && copy.value.boolean == -1);
    original.type = vt_i4;
    original.value.integer = -42;
    CHECK(49, VariantChangeType(&copy, &original, 0, vt_r8) == 0 && copy.type == vt_r8 && copy.value.r8_bits == 0xc045000000000000ull);
    original.type = vt_r8;
    original.value.r8_bits = 0x3ff8000000000000ull;
    CHECK(50, VariantChangeType(&copy, &original, 0, vt_r4) == 0 && copy.type == vt_r4 && copy.value.r4_bits == 0x3fc00000u);
    CHECK(51, VariantChangeType(&converted, &copy, 0, vt_r8) == 0 && converted.type == vt_r8 && converted.value.r8_bits == original.value.r8_bits);
    CHECK(52, VariantClear(&original) == 0 && VariantClear(&copy) == 0 && VariantClear(&converted) == 0);

    SafeArray* array = SafeArrayCreateVector(vt_i4, -2, 3);
    CHECK(14, array && SafeArrayGetDim(array) == 1);
    CHECK(27, array->dimensions == 1 && (array->features & 0x10) && array->element_size == sizeof(i32));
    CHECK(28, array->locks == 0 && array->bounds[0].count == 3 && array->bounds[0].lower == -2);
    i32 lower = 0, upper = 0;
    CHECK(15, SafeArrayGetLBound(array, 1, &lower) == 0 && lower == -2);
    CHECK(16, SafeArrayGetUBound(array, 1, &upper) == 0 && upper == 0);
    for (i32 index = -2; index <= 0; ++index) {
        i32 value = 10 + index;
        CHECK(17, SafeArrayPutElement(array, &index, &value) == 0);
        i32 actual = 0;
        CHECK(18, SafeArrayGetElement(array, &index, &actual) == 0 && actual == value);
    }
    i32 invalid = -3, unused = 0;
    CHECK(19, SafeArrayGetElement(array, &invalid, &unused) == bad_index);
    void* data = nullptr;
    CHECK(20, SafeArrayAccessData(array, &data) == 0 && data);
    CHECK(29, array->locks == 1 && array->data == data);
    void* second_access = nullptr;
    CHECK(30, SafeArrayAccessData(array, &second_access) == 0 && second_access == data && array->locks == 2);
    auto* elements = static_cast<i32*>(data);
    CHECK(21, elements[0] == 8 && elements[1] == 9 && elements[2] == 10);
    CHECK(22, SafeArrayDestroy(array) == array_locked);
    elements[1] = 42;
    CHECK(23, SafeArrayUnaccessData(array) == 0 && array->locks == 1);
    CHECK(31, SafeArrayDestroy(array) == array_locked);
    CHECK(32, SafeArrayUnaccessData(array) == 0 && array->locks == 0);
    CHECK(33, SafeArrayUnaccessData(array) == unexpected && array->locks == 0);
    i32 index = -1, result = 0;
    CHECK(24, SafeArrayGetElement(array, &index, &result) == 0 && result == 42);
    original.type = vt_array | vt_i4;
    original.value.pointers[0] = array;
    CHECK(37, VariantCopy(&copy, &original) == 0 && copy.type == original.type);
    auto* copied_array = static_cast<SafeArray*>(copy.value.pointers[0]);
    CHECK(38, copied_array && copied_array != array);
    CHECK(39, VariantClear(&original) == 0);
    CHECK(40, SafeArrayGetElement(copied_array, &index, &result) == 0 && result == 42);
    CHECK(41, VariantClear(&copy) == 0);
    array = SafeArrayCreateVector(vt_i4, 0, 1);
    CHECK(25, array && SafeArrayDestroy(array) == 0);
    ExitProcess(0);
}
