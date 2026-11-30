// SPDX-License-Identifier: GPL-3.0-or-later

// The same leap-day calendar check is built with both character widths.
struct tm {
    int tm_sec, tm_min, tm_hour, tm_mday, tm_mon, tm_year;
    int tm_wday, tm_yday, tm_isdst;
};

typedef __SIZE_TYPE__ size_t;
__declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned int);

#if WIDE_CALENDAR
typedef unsigned short character;
__declspec(dllimport) size_t wcsftime(character *, size_t, const character *, const struct tm *);
typedef void (*invalid_parameter_handler)(const character *, const character *, const character *,
                                          unsigned int, size_t);
__declspec(dllimport) invalid_parameter_handler
_set_invalid_parameter_handler(invalid_parameter_handler);
__declspec(dllimport) int *_errno(void);

static volatile unsigned int invalid_calls;

static void invalid_parameter(const character *expression, const character *function,
                              const character *file, unsigned int line, size_t reserved) {
    (void)expression;
    (void)function;
    (void)file;
    (void)line;
    (void)reserved;
    ++invalid_calls;
}

#define FORMAT_TIME wcsftime
#define CALENDAR_TEXT(text) L##text
#else
typedef char character;
__declspec(dllimport) size_t strftime(character *, size_t, const character *, const struct tm *);
#define FORMAT_TIME strftime
#define CALENDAR_TEXT(text) text
#endif

#define UNITS(array) (sizeof(array) / sizeof((array)[0]))

static void check_centuries(void) {
    const struct tm dates[] = {
        {0, 0, 0, 31, 11, 99, 5, 364, 0},
        {0, 0, 0, 1, 0, 100, 6, 0, 0},
    };
    const character format[] = {'%', 'C', '/', '%', 'y', 0};
    const character expected[][6] = {
        {'1', '9', '/', '9', '9', 0},
        {'2', '0', '/', '0', '0', 0},
    };
    const character guard = 0x5a;
    const size_t capacity = UNITS(expected[0]);
    for (size_t date = 0; date < UNITS(dates); ++date) {
        character buffer[UNITS(expected[0]) + 2];
        for (size_t i = 0; i < UNITS(buffer); ++i)
            buffer[i] = guard;
        if (FORMAT_TIME(buffer + 1, capacity, format, &dates[date]) != capacity - 1)
            ExitProcess(40);
        for (size_t i = 0; i < capacity; ++i)
            if (buffer[i + 1] != expected[date][i])
                ExitProcess(41);
        if (buffer[0] != guard || buffer[capacity + 1] != guard)
            ExitProcess(42);
    }
}

static void check_iso_weeks(void) {
    static const struct {
        struct tm date;
        const character *expected;
    } cases[] = {
        {{0, 0, 0, 1, 0, 116, 5, 0, 0}, CALENDAR_TEXT("2015-W53-5/15")},
        {{0, 0, 0, 1, 0, 117, 0, 0, 0}, CALENDAR_TEXT("2016-W52-7/16")},
        {{0, 0, 0, 31, 11, 118, 1, 364, 0}, CALENDAR_TEXT("2019-W01-1/19")},
        {{0, 0, 0, 3, 0, 121, 0, 2, 0}, CALENDAR_TEXT("2020-W53-7/20")},
        {{0, 0, 0, 29, 1, 124, 4, 59, 0}, CALENDAR_TEXT("2024-W09-4/24")},
    };
    const character format[] = CALENDAR_TEXT("%G-W%V-%u/%g");
    const size_t capacity = UNITS(CALENDAR_TEXT("2015-W53-5/15"));
    const character guard = 0x5a;
    for (size_t date = 0; date < UNITS(cases); ++date) {
        character buffer[UNITS(CALENDAR_TEXT("2015-W53-5/15")) + 2];
        for (size_t i = 0; i < UNITS(buffer); ++i)
            buffer[i] = guard;
        if (FORMAT_TIME(buffer + 1, capacity, format, &cases[date].date) != capacity - 1)
            ExitProcess(43);
        for (size_t i = 0; i < capacity; ++i)
            if (buffer[i + 1] != cases[date].expected[i])
                ExitProcess(44);
        if (buffer[0] != guard || buffer[capacity + 1] != guard)
            ExitProcess(45);

        for (size_t i = 0; i < UNITS(buffer); ++i)
            buffer[i] = guard;
        if (FORMAT_TIME(buffer + 1, capacity - 1, format, &cases[date].date) != 0 ||
            buffer[0] != guard || buffer[capacity] != guard || buffer[capacity + 1] != guard)
            ExitProcess(46);
    }
}

static void check_twelve_hour_clock(void) {
    static const struct {
        int hour;
        const character *expected;
    } cases[] = {
        {0, CALENDAR_TEXT("12:01:02 AM")},
        {1, CALENDAR_TEXT("01:01:02 AM")},
        {11, CALENDAR_TEXT("11:01:02 AM")},
        {12, CALENDAR_TEXT("12:01:02 PM")},
        {13, CALENDAR_TEXT("01:01:02 PM")},
        {23, CALENDAR_TEXT("11:01:02 PM")},
    };
    const character format[] = CALENDAR_TEXT("%r");
    const size_t capacity = UNITS(CALENDAR_TEXT("12:01:02 AM"));
    const character guard = 0x5a;
    struct tm time = {2, 1, 0, 29, 1, 124, 4, 59, 0};
    for (size_t index = 0; index < UNITS(cases); ++index) {
        character buffer[UNITS(CALENDAR_TEXT("12:01:02 AM")) + 2];
        time.tm_hour = cases[index].hour;
        for (size_t unit = 0; unit < UNITS(buffer); ++unit)
            buffer[unit] = guard;
        if (FORMAT_TIME(buffer + 1, capacity, format, &time) != capacity - 1)
            ExitProcess(47);
        for (size_t unit = 0; unit < capacity; ++unit)
            if (buffer[unit + 1] != cases[index].expected[unit])
                ExitProcess(48);
        if (buffer[0] != guard || buffer[capacity + 1] != guard)
            ExitProcess(49);

        for (size_t unit = 0; unit < UNITS(buffer); ++unit)
            buffer[unit] = guard;
        if (FORMAT_TIME(buffer + 1, capacity - 1, format, &time) != 0 ||
            buffer[0] != guard || buffer[capacity] != guard || buffer[capacity + 1] != guard)
            ExitProcess(50);
    }
}

static void check_padding_modifier(void) {
    const struct tm time = {0, 2, 1, 2, 0, 103, 4, 1, 0};
    static const struct {
        const character *format;
        const character *expected;
    } cases[] = {
        {CALENDAR_TEXT("%#d|%#e|%#H|%#I|%#j|%#m|%#M|%#S|%#U|%#V|%#W|%#y|%#Y"),
         CALENDAR_TEXT("2|2|1|1|2|1|2|0|0|1|0|3|2003")},
        {CALENDAR_TEXT("%#a|%#A|%#b|%#B|%#g|%#G|%#h|%#n|%#p|%#t|%#u|%#w|%#X|%#z|%#Z|%#%"),
         CALENDAR_TEXT("Thu|Thursday|Jan|January|03|2003|Jan|\n|AM|\t|4|4|01:02:00|+0000|UTC|%")},
#if !WIDE_CALENDAR
        {CALENDAR_TEXT("%#Q|%#"), CALENDAR_TEXT("%#Q|%#")},
#endif
    };
    const character guard = 0x5a;
    for (size_t index = 0; index < UNITS(cases); ++index) {
        character buffer[96];
        size_t length = 0;
        while (cases[index].expected[length] != 0)
            ++length;
        for (size_t unit = 0; unit < UNITS(buffer); ++unit)
            buffer[unit] = guard;
        if (FORMAT_TIME(buffer + 1, length + 1, cases[index].format, &time) != length)
            ExitProcess(51);
        for (size_t unit = 0; unit <= length; ++unit)
            if (buffer[unit + 1] != cases[index].expected[unit])
                ExitProcess(52);
        if (buffer[0] != guard || buffer[length + 2] != guard)
            ExitProcess(53);

        for (size_t unit = 0; unit < UNITS(buffer); ++unit)
            buffer[unit] = guard;
        if (FORMAT_TIME(buffer + 1, length, cases[index].format, &time) != 0 ||
            buffer[0] != guard || buffer[length + 1] != guard || buffer[length + 2] != guard)
            ExitProcess(54);
    }
}

static void check_composite_padding(void) {
    static const struct {
        int hour;
        const character *expected;
    } cases[] = {
        {0, CALENDAR_TEXT("1/02/03|2003-01-02|12:02:03 AM|0:02|0:02:03|"
                          "01/02/03|2003-01-02|12:02:03 AM|00:02|00:02:03|00:02:03")},
        {1, CALENDAR_TEXT("1/02/03|2003-01-02|1:02:03 AM|1:02|1:02:03|"
                          "01/02/03|2003-01-02|01:02:03 AM|01:02|01:02:03|01:02:03")},
        {23, CALENDAR_TEXT("1/02/03|2003-01-02|11:02:03 PM|23:02|23:02:03|"
                           "01/02/03|2003-01-02|11:02:03 PM|23:02|23:02:03|23:02:03")},
    };
    const character format[] = CALENDAR_TEXT("%#D|%#F|%#r|%#R|%#T|%D|%F|%r|%R|%T|%#X");
    const character guard = 0x5a;
    struct tm time = {3, 2, 0, 2, 0, 103, 4, 1, 0};
    for (size_t index = 0; index < UNITS(cases); ++index) {
        character buffer[128];
        size_t length = 0;
        while (cases[index].expected[length] != 0)
            ++length;
        if (length > UNITS(buffer) - 3)
            ExitProcess(66);
        time.tm_hour = cases[index].hour;
        for (size_t unit = 0; unit < UNITS(buffer); ++unit)
            buffer[unit] = guard;
        if (FORMAT_TIME(buffer + 1, length + 1, format, &time) != length)
            ExitProcess(58 + (unsigned int)index);
        for (size_t unit = 0; unit <= length; ++unit)
            if (buffer[unit + 1] != cases[index].expected[unit])
                ExitProcess(61 + (unsigned int)index);
        if (buffer[0] != guard || buffer[length + 2] != guard)
            ExitProcess(64);

        for (size_t unit = 0; unit < UNITS(buffer); ++unit)
            buffer[unit] = guard;
        if (FORMAT_TIME(buffer + 1, length, format, &time) != 0 ||
            buffer[0] != guard || buffer[length + 1] != guard || buffer[length + 2] != guard)
            ExitProcess(65);
    }
}

void entry(void) {
    const struct tm leap_day = {0, 0, 0, 29, 1, 124, 4, 59, 0};
#if WIDE_CALENDAR
    const character format[] = L"\u03a9:%Y-%m-%d:\U0001f680";
    const character expected[] = {0x03a9, ':', '2', '0', '2', '4', '-', '0', '2', '-',
                                  '2', '9', ':', 0xd83d, 0xde80, 0};
    _Static_assert(UNITS(expected) == 16, "15 UTF-16 units and NUL");
#else
    const character format[] = "%Y-%m-%d";
    const character expected[] = "2024-02-29";
#endif
    character buffer[UNITS(expected) + 2];
    const character guard = 0x5a;
    for (size_t i = 0; i < UNITS(buffer); ++i)
        buffer[i] = guard;

    if (FORMAT_TIME(buffer + 1, UNITS(expected), format, &leap_day) != UNITS(expected) - 1)
        ExitProcess(31);
    for (size_t i = 0; i < UNITS(expected); ++i)
        if (buffer[i + 1] != expected[i])
            ExitProcess(32);
    if (buffer[0] != guard || buffer[UNITS(buffer) - 1] != guard)
        ExitProcess(33);

    for (size_t i = 0; i < UNITS(buffer); ++i)
        buffer[i] = guard;
    if (FORMAT_TIME(buffer + 1, UNITS(expected) - 1, format, &leap_day) != 0)
        ExitProcess(34);
    // Windows leaves the contents inside the short capacity indeterminate.
    if (buffer[0] != guard || buffer[UNITS(expected)] != guard ||
        buffer[UNITS(buffer) - 1] != guard)
        ExitProcess(35);
#if WIDE_CALENDAR
    invalid_parameter_handler previous = _set_invalid_parameter_handler(invalid_parameter);
    int *errno_value = _errno();
    *errno_value = 0;
    if (wcsftime(buffer + 1, UNITS(expected), L"%Q", &leap_day) != 0 ||
        *errno_value != 22 || invalid_calls != 1)
        ExitProcess(36);

    struct tm invalid_month = leap_day;
    invalid_month.tm_mon = 12;
    *errno_value = 0;
    if (wcsftime(buffer + 1, UNITS(expected), format, &invalid_month) != 0 ||
        *errno_value != 22 || invalid_calls != 2)
        ExitProcess(37);

    *errno_value = 0;
    if (wcsftime(buffer + 1, UNITS(expected), 0, &leap_day) != 0 ||
        *errno_value != 22 || invalid_calls != 3)
        ExitProcess(38);
#endif
    check_centuries();
    check_iso_weeks();
    check_twelve_hour_clock();
    check_padding_modifier();
    check_composite_padding();
#if WIDE_CALENDAR
    if (invalid_calls != 3)
        ExitProcess(39);
    *errno_value = 0;
    if (wcsftime(buffer + 1, UNITS(expected), L"%#Q", &leap_day) != 0 ||
        *errno_value != 22 || invalid_calls != 4)
        ExitProcess(55);
    *errno_value = 0;
    if (wcsftime(buffer + 1, UNITS(expected), L"%#", &leap_day) != 0 ||
        *errno_value != 22 || invalid_calls != 5)
        ExitProcess(56);
    if (_set_invalid_parameter_handler(previous) != invalid_parameter)
        ExitProcess(57);
#endif
    ExitProcess(0);
}
