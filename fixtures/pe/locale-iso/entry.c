// SPDX-License-Identifier: GPL-3.0-or-later

typedef unsigned int u32;
typedef unsigned short u16;

#define IMPORT __declspec(dllimport)
#define CHECK(condition) do { if (!(condition)) ExitProcess(__LINE__); } while (0)

IMPORT __declspec(noreturn) void ExitProcess(u32);
IMPORT u32 GetLastError(void);
IMPORT int GetLocaleInfoA(u32, u32, char *, int);
IMPORT int GetLocaleInfoW(u32, u32, u16 *, int);
IMPORT int GetLocaleInfoEx(const u16 *, u32, u16 *, int);

enum {
    EN_US = 0x0409, FR_FR = 0x040c,
    INSUFFICIENT_BUFFER = 122, INVALID_PARAMETER = 87,
    ISO_LANGUAGE = 0x0059, ISO_COUNTRY = 0x005a,
    ISO_LANGUAGE3 = 0x0067, ISO_COUNTRY3 = 0x0068, WINDOWS_LANGUAGE3 = 0x0003
};
static const u16 en_us[] = L"en-US";
static const u16 fr_fr[] = L"fr-FR";

static int query_wide(int named, u32 type, u16 *out, int length) {
    return named ? GetLocaleInfoEx(en_us, type, out, length)
                 : GetLocaleInfoW(EN_US, type, out, length);
}

static void check_value(u32 type, const char *expected, int length) {
    char narrow[6];
    u16 wide[6];
    const char narrow_guard = 0x51;
    const u16 wide_guard = 0xb37d;
    for (int i = 0; i < 6; ++i) narrow[i] = narrow_guard;
    if (GetLocaleInfoA(EN_US, type, 0, 0) != length) ExitProcess(41);
    CHECK(GetLocaleInfoA(EN_US, type, narrow + 1, length - 1) == 0);
    CHECK(GetLastError() == INSUFFICIENT_BUFFER);
    for (int i = 0; i < 6; ++i) CHECK(narrow[i] == narrow_guard);
    CHECK(GetLocaleInfoA(EN_US, type, narrow + 1, length) == length);
    for (int i = 0; i < length; ++i) CHECK(narrow[1 + i] == expected[i]);
    CHECK(narrow[0] == narrow_guard);
    for (int i = 1 + length; i < 6; ++i) CHECK(narrow[i] == narrow_guard);

    for (int named = 0; named < 2; ++named) {
        for (int i = 0; i < 6; ++i) wide[i] = wide_guard;
        CHECK(query_wide(named, type, 0, 0) == length);
        CHECK(query_wide(named, type, wide + 1, length - 1) == 0);
        CHECK(GetLastError() == INSUFFICIENT_BUFFER);
        for (int i = 0; i < 6; ++i) CHECK(wide[i] == wide_guard);
        CHECK(query_wide(named, type, wide + 1, length) == length);
        for (int i = 0; i < length; ++i) CHECK(wide[1 + i] == (u16)expected[i]);
        CHECK(wide[0] == wide_guard);
        for (int i = 1 + length; i < 6; ++i) CHECK(wide[i] == wide_guard);
    }
}

void entry(void) {
    check_value(ISO_LANGUAGE, "en", 3);
    check_value(ISO_COUNTRY, "US", 3);
    check_value(ISO_LANGUAGE3, "eng", 4);
    check_value(ISO_COUNTRY3, "USA", 4);
    check_value(WINDOWS_LANGUAGE3, "ENU", 4);

    char narrow = 'Z';
    u16 wide = 0xb37d;
    CHECK(GetLocaleInfoA(FR_FR, ISO_LANGUAGE, &narrow, 1) == 0);
    CHECK(GetLastError() == INVALID_PARAMETER && narrow == 'Z');
    CHECK(GetLocaleInfoW(FR_FR, ISO_COUNTRY, &wide, 1) == 0);
    CHECK(GetLastError() == INVALID_PARAMETER && wide == 0xb37d);
    CHECK(GetLocaleInfoEx(fr_fr, ISO_LANGUAGE3, &wide, 1) == 0);
    CHECK(GetLastError() == INVALID_PARAMETER && wide == 0xb37d);
    ExitProcess(0);
}
