// SPDX-License-Identifier: GPL-3.0-or-later

// Original AMD64 guest for the UCRT time API set and Win64 timeb layout.
typedef unsigned int u32;
typedef unsigned long long u64;
typedef long long i64;
typedef unsigned short u16;

struct timeb64 {
    i64 time;
    u16 millitm;
    short timezone;
    short dstflag;
};

_Static_assert(sizeof(struct timeb64) == 16, "timeb size");
_Static_assert(__builtin_offsetof(struct timeb64, millitm) == 8, "millitm offset");
_Static_assert(__builtin_offsetof(struct timeb64, timezone) == 10, "timezone offset");
_Static_assert(__builtin_offsetof(struct timeb64, dstflag) == 12, "dstflag offset");

#define IMPORT __declspec(dllimport)
IMPORT void _ftime64(struct timeb64 *);
IMPORT __declspec(noreturn) void ExitProcess(u32);

#define CHECK(condition) do { if (!(condition)) ExitProcess(__LINE__); } while (0)

#ifdef DEFAULT_INVALID
void ftime_default_entry(void) {
    _ftime64(0);
    ExitProcess(99);
}
#else
typedef void (*invalid_handler)(const u16 *, const u16 *, const u16 *, u32, u64);
IMPORT invalid_handler _set_invalid_parameter_handler(invalid_handler);
IMPORT int *_errno(void);
IMPORT int _write(int, const void *, u32);

static volatile u32 invalid_calls;

static void invalid_parameter(const u16 *expression, const u16 *function,
                              const u16 *file, u32 line, u64 reserved) {
    CHECK(!expression && !function && !file && !line && !reserved);
    ++invalid_calls;
}

void ftime_entry(void) {
    struct {
        u64 before;
        struct timeb64 result;
        u64 after;
    } output;
    unsigned char *bytes = (unsigned char *)&output;
    for (u32 i = 0; i < sizeof output; ++i)
        bytes[i] = 0xa5;
    output.before = 0x0123456789abcdefull;
    output.after = 0xfedcba9876543210ull;

    int *errno_value = _errno();
    *errno_value = 73;
    CHECK(!_set_invalid_parameter_handler(invalid_parameter));
    _ftime64(&output.result);
    CHECK(invalid_calls == 0 && *errno_value == 73);
    CHECK(output.before == 0x0123456789abcdefull && output.after == 0xfedcba9876543210ull);
    CHECK(_write(1, &output, sizeof output) == sizeof output);

    _ftime64(0);
    CHECK(invalid_calls == 1 && *errno_value == 22);
    CHECK(_set_invalid_parameter_handler(0) == invalid_parameter);
    ExitProcess(0);
}
#endif
