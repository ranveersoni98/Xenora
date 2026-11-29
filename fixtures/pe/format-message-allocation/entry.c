// SPDX-License-Identifier: GPL-3.0-or-later

typedef unsigned int u32;
typedef unsigned long long u64;
typedef unsigned short u16;

#define IMPORT __declspec(dllimport)
IMPORT u32 FormatMessageA(u32, const void *, u32, u32, char *, u32, void *);
IMPORT u32 FormatMessageW(u32, const void *, u32, u32, u16 *, u32, void *);
IMPORT u64 LocalSize(void *);
IMPORT void *LocalFree(void *);
IMPORT u32 GetLastError(void);
IMPORT __declspec(noreturn) void ExitProcess(u32);

#define FLAGS (0x100u | 0x200u | 0x400u)
#define CHECK(expr, code) do { if (!(expr)) ExitProcess(code); } while (0)

static const char narrow[] = "oak";
static const u16 wide[] = {0x03A9, 'K', 0};

static void check_narrow(u32 minimum, u32 code) {
    char *message = 0;
    CHECK(FormatMessageA(FLAGS, narrow, 0, 0, (char *)&message, minimum, 0) == 3 &&
          message && message[0] == 'o' && message[1] == 'a' && message[2] == 'k' &&
          message[3] == 0, code);
    CHECK(LocalSize(message) >= (minimum > sizeof narrow ? minimum : sizeof narrow), code + 1);
    CHECK(LocalFree(message) == 0, code + 2);
}

static void check_wide(u32 minimum, u32 code) {
    u16 *message = 0;
    CHECK(FormatMessageW(FLAGS, wide, 0, 0, (u16 *)&message, minimum, 0) == 2 &&
          message && message[0] == 0x03A9 && message[1] == 'K' && message[2] == 0, code);
    u64 bytes = (u64)minimum * sizeof(u16);
    CHECK(LocalSize(message) >= (bytes > sizeof wide ? bytes : sizeof wide), code + 1);
    CHECK(LocalFree(message) == 0, code + 2);
}

void entry(void) {
    // Keep this first so the old allocation-size behavior has one stable exit.
    check_narrow(8192, 9);
    check_narrow(0, 12);
    check_narrow(2, 15);
    check_narrow(65536, 18);
    check_wide(4096, 21);
    check_wide(0, 24);
    check_wide(1, 27);
    check_wide(32768, 30);

    char narrow_canary = 0;
    char *narrow_result = &narrow_canary;
    CHECK(FormatMessageA(FLAGS, narrow, 0, 0, (char *)&narrow_result, 65537, 0) == 0 &&
          GetLastError() == 122 && narrow_result == &narrow_canary, 33);

    u16 wide_canary = 0;
    u16 *wide_result = &wide_canary;
    CHECK(FormatMessageW(FLAGS, wide, 0, 0, (u16 *)&wide_result, 32769, 0) == 0 &&
          GetLastError() == 122 && wide_result == &wide_canary, 34);
    CHECK(FormatMessageA(FLAGS, narrow, 0, 0, 0, 8192, 0) == 0 && GetLastError() == 122, 35);
    ExitProcess(0);
}
