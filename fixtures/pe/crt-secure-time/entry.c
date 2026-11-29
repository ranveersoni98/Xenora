// SPDX-License-Identifier: GPL-3.0-or-later

// Original AMD64 guest for the secure CRT time conversions. Each failed
// check exits with its source line.
typedef unsigned int u32;
typedef unsigned long long u64;
typedef long long i64;
typedef unsigned short u16;

struct tm {
    int sec, min, hour, mday, mon, year, wday, yday, isdst;
};
_Static_assert(sizeof(struct tm) == 36, "Win64 struct tm width");

typedef void (*invalid_handler)(const u16 *, const u16 *, const u16 *, u32, u64);

#define IMPORT __declspec(dllimport)
IMPORT int _gmtime64_s(struct tm *, const i64 *);
IMPORT int _localtime64_s(struct tm *, const i64 *);
IMPORT int ucrt_gmtime64_s(struct tm *, const i64 *);
IMPORT int ucrt_localtime64_s(struct tm *, const i64 *);
IMPORT int *_errno(void);
IMPORT invalid_handler _set_invalid_parameter_handler(invalid_handler);
IMPORT __declspec(noreturn) void ExitProcess(u32);

#define CHECK(condition) do { if (!(condition)) ExitProcess(__LINE__); } while (0)

#ifndef DEFAULT_INVALID
static volatile u32 handler_calls;
static volatile int errno_in_handler;
static int *errno_slot;

static void invalid_parameter(const u16 *expression, const u16 *function,
                              const u16 *file, u32 line, u64 reserved) {
    CHECK(expression == 0 && function == 0 && file == 0 && line == 0 && reserved == 0);
    errno_in_handler = *errno_slot;
    ++handler_calls;
}

static void poison(struct tm *value) {
    unsigned char *bytes = (unsigned char *)value;
    for (u32 i = 0; i < sizeof(*value); ++i)
        bytes[i] = 0xa5;
}

static int tm_is(const struct tm *value, int sec, int min, int hour, int mday,
                 int mon, int year, int wday, int yday, int isdst) {
    return value->sec == sec && value->min == min && value->hour == hour &&
           value->mday == mday && value->mon == mon && value->year == year &&
           value->wday == wday && value->yday == yday && value->isdst == isdst;
}

static int sentinel(const struct tm *value) {
    return tm_is(value, -1, -1, -1, -1, -1, -1, -1, -1, -1);
}

static void expect_invalid_value(int result, const struct tm *value, int *error) {
    CHECK(result == 22);
    CHECK(*error == 22);
    CHECK(sentinel(value));
    CHECK(handler_calls == 0);
}
#endif

#ifdef DEFAULT_INVALID
void entry(void) {
    i64 zero = 0;
    _gmtime64_s(0, &zero);
    ExitProcess(99);
}
#else
void entry(void) {
    struct tm out;
    int *error = _errno();
    errno_slot = error;
    *error = 73;
    invalid_handler previous = _set_invalid_parameter_handler(invalid_parameter);
    CHECK(previous == 0);

    // Both the API-set spelling and the canonical UCRT export use the same
    // conversion. The leap-day fields are checked through both routes.
    i64 leap = 1709210096ll; // 2024-02-29 12:34:56 UTC
    CHECK(_gmtime64_s(&out, &leap) == 0);
    CHECK(tm_is(&out, 56, 34, 12, 29, 1, 124, 4, 59, 0));
    poison(&out);
    CHECK(ucrt_gmtime64_s(&out, &leap) == 0);
    CHECK(tm_is(&out, 56, 34, 12, 29, 1, 124, 4, 59, 0));
    poison(&out);
    CHECK(_localtime64_s(&out, &leap) == 0);
    CHECK(tm_is(&out, 56, 34, 12, 29, 1, 124, 4, 59, 0));
    poison(&out);
    CHECK(ucrt_localtime64_s(&out, &leap) == 0);
    CHECK(tm_is(&out, 56, 34, 12, 29, 1, 124, 4, 59, 0));

    // The secure UCRT validation interval for gmtime is wider than the
    // documented 1970-through-3000 calendar interval because it also accepts
    // the extreme local-time adjustments used internally by localtime.
    i64 gmtime_low = -43200ll; // 1969-12-31 12:00:00 UTC
    poison(&out);
    CHECK(_gmtime64_s(&out, &gmtime_low) == 0);
    CHECK(tm_is(&out, 0, 0, 12, 31, 11, 69, 3, 364, 0));

    i64 gmtime_high = 32536850399ll; // 3001-01-19 21:59:59 UTC
    poison(&out);
    CHECK(ucrt_gmtime64_s(&out, &gmtime_high) == 0);
    CHECK(tm_is(&out, 59, 59, 21, 19, 0, 1101, 1, 18, 0));

    // Local time remains the input 64-bit bound. Xenora's documented local
    // zone is UTC, so no clock or DST adjustment changes these fields.
    i64 epoch = 0;
    poison(&out);
    CHECK(_localtime64_s(&out, &epoch) == 0);
    CHECK(tm_is(&out, 0, 0, 0, 1, 0, 70, 4, 0, 0));

    i64 local_high = 32536799999ll; // 3001-01-19 07:59:59 UTC
    poison(&out);
    CHECK(ucrt_localtime64_s(&out, &local_high) == 0);
    CHECK(tm_is(&out, 59, 59, 7, 19, 0, 1101, 1, 18, 0));

    // Values directly outside each function's interval are EINVAL, fill the
    // caller's structure with -1 and do not invoke the parameter handler.
    i64 gmtime_too_low = -43201ll;
    poison(&out);
    *error = 7;
    expect_invalid_value(_gmtime64_s(&out, &gmtime_too_low), &out, error);

    i64 gmtime_too_high = 32536850400ll;
    poison(&out);
    *error = 7;
    expect_invalid_value(ucrt_gmtime64_s(&out, &gmtime_too_high), &out, error);

    i64 local_negative = -1ll;
    poison(&out);
    *error = 7;
    expect_invalid_value(_localtime64_s(&out, &local_negative), &out, error);

    i64 local_too_high = 32536800000ll;
    poison(&out);
    *error = 7;
    expect_invalid_value(ucrt_localtime64_s(&out, &local_too_high), &out, error);

    // A null source invokes the guest handler. errno is still the caller's
    // old value inside the handler and becomes EINVAL when the handler returns.
    poison(&out);
    handler_calls = 0;
    errno_in_handler = -1;
    *error = 73;
    CHECK(_gmtime64_s(&out, 0) == 22);
    CHECK(handler_calls == 1);
    CHECK(errno_in_handler == 73);
    CHECK(*error == 22);
    CHECK(sentinel(&out));

    // A null destination uses the same callback path even though there is no
    // structure to clear.
    handler_calls = 0;
    errno_in_handler = -1;
    *error = 74;
    CHECK(ucrt_localtime64_s(0, &leap) == 22);
    CHECK(handler_calls == 1);
    CHECK(errno_in_handler == 74);
    CHECK(*error == 22);

    CHECK(_set_invalid_parameter_handler(previous) == invalid_parameter);
    ExitProcess(0);
}
#endif
