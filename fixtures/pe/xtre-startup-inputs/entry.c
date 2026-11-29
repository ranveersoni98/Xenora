// SPDX-License-Identifier: GPL-3.0-or-later

// Original AMD64 guest for Windows startup, UCRT argv, and optional SessionV1.
typedef unsigned int u32;
typedef unsigned short u16;
typedef unsigned long long u64;
typedef unsigned char byte;

#define IMPORT __declspec(dllimport)
IMPORT const u16 *GetCommandLineW(void);
IMPORT __declspec(noreturn) void ExitProcess(u32);
IMPORT int _configure_narrow_argv(int);
IMPORT int *__p___argc(void);
IMPORT char ***__p___argv(void);
IMPORT int _read(int, void *, u32);
#ifdef PERSISTENT
IMPORT void GetSystemTimeAsFileTime(u64 *);
IMPORT int XenoraSessionNextInput(u32 *);
IMPORT int XenoraSessionFinish(void);
#endif

static const u16 default_line[] = L"\"Boot guest.exe\"";
static const u16 expected_line[] =
    L"\"Boot guest.exe\" \"two words\" \"\" \"say\\\"hello\" \u0394\U0001f680";
static const byte expected_input[] = {0x41, 0, 0x0a, 0xff, 0x0d, 0x42, 0x0a};
static const char *const expected_argv[] = {
    "Boot guest.exe", "two words", "", "say\"hello", "\xce\x94\xf0\x9f\x9a\x80",
};

enum { DEFAULT_INPUTS = 80, EXPLICIT_ARGUMENTS_WITH_EMPTY_INPUT = 81 };

#define CHECK(expr) do { if (!(expr)) ExitProcess(__LINE__); } while (0)

static int same_wide(const u16 *actual, const u16 *expected) {
    while (*actual == *expected) {
        if (!*expected)
            return 1;
        ++actual;
        ++expected;
    }
    return 0;
}

static int same_narrow(const char *actual, const char *expected) {
    while (*actual == *expected) {
        if (!*expected)
            return 1;
        ++actual;
        ++expected;
    }
    return 0;
}

void entry(void) {
    const u16 *command_line = GetCommandLineW();
    CHECK(command_line != 0);
    const int defaults = same_wide(command_line, default_line);
    CHECK(defaults || same_wide(command_line, expected_line));

    const int expected_count = defaults ? 1 : 5;
    CHECK(_configure_narrow_argv(1) == 0);
    CHECK(*__p___argc() == expected_count);
    char **argv = *__p___argv();
    CHECK(argv && !argv[expected_count]);
    for (int index = 0; index < expected_count; ++index)
        CHECK(argv[index] && same_narrow(argv[index], expected_argv[index]));

    byte buffer[3];
    if (defaults) {
        CHECK(_read(0, buffer, sizeof buffer) == 0);
        ExitProcess(DEFAULT_INPUTS);
    }
    u32 total = 0;
    while (total < sizeof expected_input) {
        int received = _read(0, buffer, sizeof buffer);
        if (total == 0 && received == 0)
            ExitProcess(EXPLICIT_ARGUMENTS_WITH_EMPTY_INPUT);
        CHECK(received > 0 && (u32)received <= sizeof buffer &&
              (u32)received <= sizeof expected_input - total);
        for (u32 index = 0; index < (u32)received; ++index)
            CHECK(buffer[index] == expected_input[total + index]);
        total += (u32)received;
    }
    for (u32 attempt = 0; attempt < 2; ++attempt)
        CHECK(_read(0, buffer, sizeof buffer) == 0);

#ifdef PERSISTENT
    u32 input_value = 0x5a5a5a5a;
    CHECK(XenoraSessionNextInput(&input_value) == 0);
    CHECK(input_value == 0x5a5a5a5a);
    u64 clock;
    GetSystemTimeAsFileTime(&clock);
    CHECK(clock == 116444736000000000ull);
    CHECK(XenoraSessionFinish() == 1);
#endif
    ExitProcess(0);
}
