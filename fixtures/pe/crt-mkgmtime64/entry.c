// SPDX-License-Identifier: GPL-3.0-or-later

struct tm {
    int sec, min, hour, day, month, year, weekday, yearday, isdst;
};
_Static_assert(sizeof(struct tm) == 36, "Win64 struct tm width");

__declspec(dllimport) long long _mkgmtime64(struct tm *);
__declspec(dllimport) int *_errno(void);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned int);

#define CHECK(expr) do { if (!(expr)) ExitProcess(__LINE__); } while (0)

void entry(void) {
    struct tm leap = {56, 34, 12, 29, 1, 124, -1, -1, 1};
    CHECK(_mkgmtime64(&leap) == 1709210096ll);
    CHECK(leap.sec == 56 && leap.min == 34 && leap.hour == 12);
    CHECK(leap.day == 29 && leap.month == 1 && leap.year == 124);
    CHECK(leap.weekday == 4 && leap.yearday == 59 && leap.isdst == 0);

    struct tm month = {0, 0, 0, 1, 12, 69, -1, -1, -1};
    CHECK(_mkgmtime64(&month) == 0);
    CHECK(month.day == 1 && month.month == 0 && month.year == 70);
    CHECK(month.weekday == 4 && month.yearday == 0 && month.isdst == 0);

    struct tm before = {60, 59, 23, 0, 0, 70, -1, -1, 0};
    CHECK(_mkgmtime64(&before) == 0);
    CHECK(before.sec == 0 && before.min == 0 && before.hour == 0);
    CHECK(before.day == 1 && before.month == 0 && before.year == 70);

    struct tm after = {59, 59, 23, 31, 11, 1100, -1, -1, 0};
    CHECK(_mkgmtime64(&after) == 32535215999ll);
    CHECK(after.sec == 59 && after.min == 59 && after.hour == 23);
    CHECK(after.day == 31 && after.month == 11 && after.year == 1100);
    CHECK(after.weekday == 3 && after.yearday == 364 && after.isdst == 0);

    int *error = _errno();
    struct tm too_early = {-1, 0, 0, 1, 0, 70, -1, -1, 0};
    struct tm too_late = {0, 0, 0, 1, 0, 1101, -1, -1, 0};
    *error = 0;
    CHECK(_mkgmtime64(&too_early) == -1 && *error == 22);
    *error = 0;
    CHECK(_mkgmtime64(&too_late) == -1 && *error == 22);
    ExitProcess(0);
}
