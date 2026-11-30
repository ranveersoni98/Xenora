// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest exercising every released Microsoft x64 `_Yarn<char>`,
// `_Yarn<wchar_t>` and `_Yarn<unsigned short>` export through the exact
// decorated names. The mirror structs are the documented two-field layout;
// the calls use the Microsoft x64 member convention with `this` in RCX.

using u8 = unsigned char;
using u16 = unsigned short;
using u32 = unsigned int;
using u64 = unsigned long long;

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);

__declspec(dllimport) void* __cdecl yarn_char_default(void*) asm("??0?$_Yarn@D@std@@QEAA@XZ");
__declspec(dllimport) void* __cdecl yarn_char_pointer(void*, const char*) asm("??0?$_Yarn@D@std@@QEAA@PEBD@Z");
__declspec(dllimport) void* __cdecl yarn_char_copy(void*, const void*) asm("??0?$_Yarn@D@std@@QEAA@AEBV01@@Z");
__declspec(dllimport) void __cdecl yarn_char_destroy(void*) asm("??1?$_Yarn@D@std@@QEAA@XZ");
__declspec(dllimport) void* __cdecl yarn_char_assign_copy(void*, const void*) asm("??4?$_Yarn@D@std@@QEAAAEAV01@AEBV01@@Z");
__declspec(dllimport) void* __cdecl yarn_char_assign_pointer(void*, const char*) asm("??4?$_Yarn@D@std@@QEAAAEAV01@PEBD@Z");
__declspec(dllimport) bool __cdecl yarn_char_empty(const void*) asm("?empty@?$_Yarn@D@std@@QEBA_NXZ");
__declspec(dllimport) const char* __cdecl yarn_char_c_str(const void*) asm("?c_str@?$_Yarn@D@std@@QEBAPEBDXZ");
__declspec(dllimport) bool __cdecl yarn_char_hidden_empty(const void*) asm("?_Empty@?$_Yarn@D@std@@QEBA_NXZ");
__declspec(dllimport) const char* __cdecl yarn_char_hidden_c_str(const void*) asm("?_C_str@?$_Yarn@D@std@@QEBAPEBDXZ");
__declspec(dllimport) void __cdecl yarn_char_tidy(void*) asm("?_Tidy@?$_Yarn@D@std@@AEAAXXZ");

__declspec(dllimport) void* __cdecl yarn_wide_default(void*) asm("??0?$_Yarn@_W@std@@QEAA@XZ");
__declspec(dllimport) void* __cdecl yarn_wide_pointer(void*, const u16*) asm("??0?$_Yarn@_W@std@@QEAA@PEB_W@Z");
__declspec(dllimport) void* __cdecl yarn_wide_copy(void*, const void*) asm("??0?$_Yarn@_W@std@@QEAA@AEBV01@@Z");
__declspec(dllimport) void __cdecl yarn_wide_destroy(void*) asm("??1?$_Yarn@_W@std@@QEAA@XZ");
__declspec(dllimport) void* __cdecl yarn_wide_assign_copy(void*, const void*) asm("??4?$_Yarn@_W@std@@QEAAAEAV01@AEBV01@@Z");
__declspec(dllimport) void* __cdecl yarn_wide_assign_pointer(void*, const u16*) asm("??4?$_Yarn@_W@std@@QEAAAEAV01@PEB_W@Z");
__declspec(dllimport) bool __cdecl yarn_wide_empty(const void*) asm("?empty@?$_Yarn@_W@std@@QEBA_NXZ");
__declspec(dllimport) const u16* __cdecl yarn_wide_c_str(const void*) asm("?c_str@?$_Yarn@_W@std@@QEBAPEB_WXZ");
__declspec(dllimport) bool __cdecl yarn_wide_hidden_empty(const void*) asm("?_Empty@?$_Yarn@_W@std@@QEBA_NXZ");
__declspec(dllimport) const u16* __cdecl yarn_wide_hidden_c_str(const void*) asm("?_C_str@?$_Yarn@_W@std@@QEBAPEB_WXZ");
__declspec(dllimport) void __cdecl yarn_wide_tidy(void*) asm("?_Tidy@?$_Yarn@_W@std@@AEAAXXZ");

__declspec(dllimport) void* __cdecl yarn_ushort_default(void*) asm("??0?$_Yarn@G@std@@QEAA@XZ");
__declspec(dllimport) void* __cdecl yarn_ushort_pointer(void*, const u16*) asm("??0?$_Yarn@G@std@@QEAA@PEBG@Z");
__declspec(dllimport) void* __cdecl yarn_ushort_copy(void*, const void*) asm("??0?$_Yarn@G@std@@QEAA@AEBV01@@Z");
__declspec(dllimport) void __cdecl yarn_ushort_destroy(void*) asm("??1?$_Yarn@G@std@@QEAA@XZ");
__declspec(dllimport) void* __cdecl yarn_ushort_assign_copy(void*, const void*) asm("??4?$_Yarn@G@std@@QEAAAEAV01@AEBV01@@Z");
__declspec(dllimport) void* __cdecl yarn_ushort_assign_pointer(void*, const u16*) asm("??4?$_Yarn@G@std@@QEAAAEAV01@PEBG@Z");
__declspec(dllimport) bool __cdecl yarn_ushort_empty(const void*) asm("?empty@?$_Yarn@G@std@@QEBA_NXZ");
__declspec(dllimport) const u16* __cdecl yarn_ushort_c_str(const void*) asm("?c_str@?$_Yarn@G@std@@QEBAPEBGXZ");
__declspec(dllimport) bool __cdecl yarn_ushort_hidden_empty(const void*) asm("?_Empty@?$_Yarn@G@std@@QEBA_NXZ");
__declspec(dllimport) const u16* __cdecl yarn_ushort_hidden_c_str(const void*) asm("?_C_str@?$_Yarn@G@std@@QEBAPEBGXZ");
__declspec(dllimport) void __cdecl yarn_ushort_tidy(void*) asm("?_Tidy@?$_Yarn@G@std@@AEAAXXZ");
}

struct CharYarn {
    const char* pointer;
    char terminator;
    u8 padding[7];
};

struct WideYarn {
    const u16* pointer;
    u16 terminator;
    u8 padding[6];
};

static_assert(sizeof(CharYarn) == 16, "narrow _Yarn x64 layout");
static_assert(sizeof(WideYarn) == 16, "wide _Yarn x64 layout");
static_assert(__builtin_offsetof(CharYarn, terminator) == 8, "narrow embedded NUL");
static_assert(__builtin_offsetof(WideYarn, terminator) == 8, "wide embedded NUL");

static void require(bool condition, u32 code) {
    if (!condition) ExitProcess(code);
}

static u64 narrow_length(const char* text) {
    u64 length = 0;
    while (text[length] != 0) ++length;
    return length;
}

static bool narrow_equal(const char* left, const char* right) {
    if (left == right) return true;
    u64 index = 0;
    while (left[index] != 0 && left[index] == right[index]) ++index;
    return left[index] == 0 && right[index] == 0;
}

static u64 wide_length(const u16* text) {
    u64 length = 0;
    while (text[length] != 0) ++length;
    return length;
}

static bool wide_equal(const u16* left, const u16* right) {
    if (left == right) return true;
    u64 index = 0;
    while (left[index] != 0 && left[index] == right[index]) ++index;
    return left[index] == 0 && right[index] == 0;
}

static void exercise_char() {
    CharYarn first = {};
    yarn_char_default(&first);
    require(first.pointer == nullptr, 10);
    require(first.terminator == 0, 11);
    require(yarn_char_empty(&first), 12);
    require(yarn_char_hidden_empty(&first), 13);
    require(yarn_char_c_str(&first) == &first.terminator, 14);
    require(yarn_char_hidden_c_str(&first) == &first.terminator, 15);

    require(yarn_char_assign_pointer(&first, "alpha") == &first, 16);
    require(first.pointer != nullptr, 17);
    require(narrow_length(first.pointer) == 5, 18);
    require(narrow_equal(first.pointer, "alpha"), 19);
    require(!yarn_char_empty(&first), 20);
    require(yarn_char_c_str(&first) == first.pointer, 21);
    const char* original = first.pointer;

    CharYarn copy = {};
    require(yarn_char_copy(&copy, &first) == &copy, 22);
    require(copy.pointer != nullptr && copy.pointer != original, 23);
    require(narrow_equal(copy.pointer, "alpha"), 24);

    require(yarn_char_assign_copy(&first, &first) == &first, 25);
    require(first.pointer == original, 26);
    require(yarn_char_assign_copy(&copy, &first) == &copy, 27);
    require(copy.pointer != original, 28);
    require(narrow_equal(copy.pointer, "alpha"), 29);

    require(yarn_char_assign_pointer(&first, first.pointer) == &first, 30);
    require(first.pointer == original, 31);
    require(yarn_char_assign_pointer(&first, "b") == &first, 32);
    // The allocator may reuse the just-freed block, so identity is not a
    // valid check here; the owned contents and terminator are.
    require(narrow_equal(first.pointer, "b"), 33);
    require(narrow_length(first.pointer) == 1, 34);

    yarn_char_tidy(&copy);
    require(copy.pointer == nullptr && copy.terminator == 0, 35);
    require(yarn_char_empty(&copy), 36);
    yarn_char_destroy(&copy);

    require(yarn_char_assign_pointer(&first, nullptr) == &first, 37);
    require(first.pointer == nullptr, 38);
    require(yarn_char_c_str(&first) == &first.terminator, 39);
    require(*yarn_char_c_str(&first) == 0, 40);
    require(yarn_char_assign_pointer(&first, "") == &first, 41);
    require(first.pointer != nullptr && *first.pointer == 0, 42);
    require(!yarn_char_empty(&first), 43);
    yarn_char_destroy(&first);

    CharYarn constructed = {};
    require(yarn_char_pointer(&constructed, "constructed") == &constructed, 44);
    require(narrow_equal(constructed.pointer, "constructed"), 45);
    yarn_char_destroy(&constructed);
    require(constructed.pointer == nullptr, 46);
}

static void exercise_wide() {
    static const u16 wide_text[] = {0x77, 0x69, 0x64, 0x65, 0};
    static const u16 short_text[] = {0x75, 0x76, 0};
    WideYarn first = {};
    yarn_wide_default(&first);
    require(first.pointer == nullptr && first.terminator == 0, 50);
    require(yarn_wide_empty(&first) && yarn_wide_hidden_empty(&first), 51);
    require(yarn_wide_c_str(&first) == &first.terminator, 52);
    require(yarn_wide_hidden_c_str(&first) == &first.terminator, 53);

    require(yarn_wide_assign_pointer(&first, wide_text) == &first, 54);
    require(wide_length(first.pointer) == 4, 55);
    require(wide_equal(first.pointer, wide_text), 56);
    const u16* original = first.pointer;

    WideYarn copy = {};
    require(yarn_wide_copy(&copy, &first) == &copy, 57);
    require(copy.pointer != original && wide_equal(copy.pointer, wide_text), 58);
    require(yarn_wide_assign_copy(&copy, &first) == &copy, 59);
    require(copy.pointer != original && wide_equal(copy.pointer, wide_text), 60);
    yarn_wide_tidy(&copy);
    require(copy.pointer == nullptr && yarn_wide_empty(&copy), 61);
    yarn_wide_destroy(&copy);

    require(yarn_wide_assign_pointer(&first, short_text) == &first, 62);
    // A freed block may be reused, so verify the owned contents, not identity.
    require(wide_equal(first.pointer, short_text), 63);
    require(wide_length(first.pointer) == 2, 64);
    yarn_wide_destroy(&first);

    WideYarn constructed = {};
    require(yarn_wide_pointer(&constructed, wide_text) == &constructed, 65);
    require(wide_equal(constructed.pointer, wide_text), 66);
    yarn_wide_destroy(&constructed);
}

static void exercise_ushort() {
    static const u16 text[] = {0x41, 0x42, 0x43, 0};
    WideYarn first = {};
    yarn_ushort_default(&first);
    require(first.pointer == nullptr && first.terminator == 0, 70);
    require(yarn_ushort_empty(&first) && yarn_ushort_hidden_empty(&first), 71);
    require(yarn_ushort_c_str(&first) == &first.terminator, 72);
    require(yarn_ushort_hidden_c_str(&first) == &first.terminator, 73);

    require(yarn_ushort_assign_pointer(&first, text) == &first, 74);
    require(wide_length(first.pointer) == 3, 75);
    require(wide_equal(first.pointer, text), 76);
    const u16* original = first.pointer;

    WideYarn copy = {};
    require(yarn_ushort_copy(&copy, &first) == &copy, 77);
    require(copy.pointer != original && wide_equal(copy.pointer, text), 78);
    require(yarn_ushort_assign_copy(&copy, &first) == &copy, 79);
    require(copy.pointer != original && wide_equal(copy.pointer, text), 80);
    yarn_ushort_tidy(&copy);
    require(copy.pointer == nullptr && yarn_ushort_empty(&copy), 81);
    yarn_ushort_destroy(&copy);

    require(yarn_ushort_assign_pointer(&first, nullptr) == &first, 82);
    require(first.pointer == nullptr, 83);
    require(first.pointer != original, 84);
    yarn_ushort_destroy(&first);

    WideYarn constructed = {};
    require(yarn_ushort_pointer(&constructed, text) == &constructed, 85);
    require(wide_equal(constructed.pointer, text), 86);
    yarn_ushort_destroy(&constructed);
}

extern "C" void entry() {
#ifdef XENORA_BAD_FREE
    CharYarn bad = {};
    yarn_char_default(&bad);
    // A pointer the object does not own must be rejected rather than freed.
    bad.pointer = reinterpret_cast<const char*>(0x140000000ull);
    yarn_char_destroy(&bad);
    ExitProcess(90);
#endif
    exercise_char();
    exercise_wide();
    exercise_ushort();
    ExitProcess(0);
}
