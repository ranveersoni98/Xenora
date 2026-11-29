// SPDX-License-Identifier: GPL-3.0-or-later

// Original AMD64 guest for the Win32 environment and optional SessionV1.
typedef unsigned int u32;
typedef unsigned short u16;

#define IMPORT __declspec(dllimport)
IMPORT u32 GetEnvironmentVariableW(const u16 *, u16 *, u32);
IMPORT int SetEnvironmentVariableW(const u16 *, const u16 *);
IMPORT u16 *GetEnvironmentStringsW(void);
IMPORT int FreeEnvironmentStringsW(u16 *);
IMPORT u32 GetLastError(void);
IMPORT __declspec(noreturn) void ExitProcess(u32);
#ifdef PERSISTENT
IMPORT int XenoraSessionNextInput(u32 *);
IMPORT int XenoraSessionFinish(void);
#endif

#define CHECK(expr) do { if (!(expr)) ExitProcess(__LINE__); } while (0)
#define UNITS(array) (sizeof(array) / sizeof((array)[0]))
#define ERROR_ENVVAR_NOT_FOUND 203u

static const u16 unicode_value[] = {0x0394, 0xd83d, 0xde80, 0};

static int same(const u16 *actual, const u16 *expected) {
    while (*actual == *expected) {
        if (!*expected)
            return 1;
        ++actual;
        ++expected;
    }
    return 0;
}

static u16 folded(u16 unit) {
    return unit >= 'a' && unit <= 'z' ? (u16)(unit - 'a' + 'A') : unit;
}

static const u16 *value_if_key(const u16 *entry, const u16 *key) {
    for (; *key; ++entry, ++key)
        if (!*entry || folded(*entry) != folded(*key))
            return 0;
    return *entry == '=' ? entry + 1 : 0;
}

void entry(void) {
    const u16 *unicode_key = L"xTrE_uNiCoDe";
    CHECK(GetEnvironmentVariableW(unicode_key, 0, 0) == UNITS(unicode_value));
    u16 value[9] = {0, 0, 0, 0, 0x5a5a};
    CHECK(GetEnvironmentVariableW(unicode_key, value, UNITS(unicode_value)) ==
          UNITS(unicode_value) - 1);
    CHECK(same(value, unicode_value) && value[4] == 0x5a5a);
    CHECK(GetEnvironmentVariableW(L"PATH", 0, 0) == 0);
    CHECK(GetLastError() == ERROR_ENVVAR_NOT_FOUND);

    u16 *block = GetEnvironmentStringsW();
    CHECK(block);
    unsigned seen = 0;
    for (const u16 *entry = block; *entry;) {
        const u16 *empty = value_if_key(entry, L"XTRE_EMPTY");
        const u16 *scope = value_if_key(entry, L"XENORA_STORAGE_SCOPE");
        const u16 *unicode = value_if_key(entry, unicode_key);
        CHECK(!value_if_key(entry, L"PATH"));
        if (empty) {
            CHECK(!*empty && !(seen & 1));
            seen |= 1;
        }
        if (scope) {
            CHECK(same(scope, L"env-scope") && !(seen & 2));
            seen |= 2;
        }
        if (unicode) {
            CHECK(same(unicode, unicode_value) && !(seen & 4));
            seen |= 4;
        }
        while (*entry)
            ++entry;
        ++entry;
    }
    CHECK(seen == 7 && FreeEnvironmentStringsW(block));

    CHECK(SetEnvironmentVariableW(L"XTRE_UNICODE", L"changed"));
    CHECK(GetEnvironmentVariableW(unicode_key, value, UNITS(value)) == 7);
    CHECK(same(value, L"changed"));

#ifdef PERSISTENT
    u32 input = 0xa5a5a5a5;
    CHECK(XenoraSessionNextInput(&input) == 0 && input == 0xa5a5a5a5);
    CHECK(XenoraSessionFinish() == 1);
#endif
    ExitProcess(0);
}
