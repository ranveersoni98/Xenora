// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest exercising the Microsoft xtime and performance-clock ABI:
// the time-kind result, the 16-byte timespec64 layout, target-only
// normalization, upward millisecond rounding, expired deadlines, signed
// 32-bit returns and consistency with the Win32 guest clock, with write
// and read fault controls.
using i64 = long long;
using u32 = unsigned int;
using u64 = unsigned long long;

struct timespec64 {
    i64 tv_sec;
    long tv_nsec;
    // The Microsoft x64 long is 32 bits: 4 padding bytes follow at offset 12.
};
static_assert(sizeof(timespec64) == 16, "x64 timespec64 is 16 bytes");
static_assert(__builtin_offsetof(timespec64, tv_nsec) == 8, "tv_nsec at offset 8");

extern "C" {
__declspec(dllimport) i64 _Xtime_get_ticks() noexcept;
__declspec(dllimport) long _Xtime_diff_to_millis(const timespec64*) noexcept;
__declspec(dllimport) long _Xtime_diff_to_millis2(const timespec64*, const timespec64*) noexcept;
__declspec(dllimport) int xtime_get(timespec64*, int) noexcept;
__declspec(dllimport) i64 _Query_perf_counter() noexcept;
__declspec(dllimport) i64 _Query_perf_frequency() noexcept;
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) void Sleep(u32);
__declspec(dllimport) void GetSystemTimeAsFileTime(u64*) noexcept;
__declspec(dllimport) int QueryPerformanceCounter(i64*) noexcept;
__declspec(dllimport) int QueryPerformanceFrequency(i64*) noexcept;
}

// 100-nanosecond intervals between the file-time epoch of 1601 and the
// Unix epoch of 1970, the documented conversion constant.
[[maybe_unused]] const u64 FILETIME_UNIX_EPOCH_TICKS = 116444736000000000ULL;

extern "C" void entry() {
#if defined(XENORA_WRITE_FAULT)
    // Control: the time-kind write into unmapped memory must fault the
    // guest rather than corrupt or fabricate memory.
    xtime_get(reinterpret_cast<timespec64*>(0x1234), 1);
    ExitProcess(90);
#elif defined(XENORA_READ_FAULT)
    // Control: reading the target record from unmapped memory must fault.
    timespec64 now{100, 0};
    _Xtime_diff_to_millis2(reinterpret_cast<const timespec64*>(0x1234), &now);
    ExitProcess(91);
#else
    // The time-kind result: only TIME_UTC (1) with a real destination is
    // accepted, and rejected calls leave the record untouched.
    union {
        timespec64 ts;
        u32 words[4];
    } record{};
    for (u32& word : record.words) word = 0xAAAAAAAA;
    if (xtime_get(&record.ts, 0) != 0) ExitProcess(1);
    if (xtime_get(&record.ts, 2) != 0) ExitProcess(2);
    if (xtime_get(nullptr, 1) != 0) ExitProcess(3);
    for (u32 word : record.words) {
        if (word != 0xAAAAAAAA) ExitProcess(4); // rejected kinds write nothing
    }
    if (xtime_get(&record.ts, 1) != 1) ExitProcess(5); // TIME_UTC answers its kind
    // The 16-byte ABI: the padding bytes at offset 12 keep the sentinel,
    // exactly as the public implementation never writes them.
    if (record.words[3] != 0xAAAAAAAA) ExitProcess(6);

    // Consistency with the Win32 guest clock: the tick count is the file
    // time minus the epoch constant, and the timespec64 fields are the
    // unsigned division of that count into seconds and nanoseconds.
    const i64 ticks0 = _Xtime_get_ticks();
    u64 filetime = 0;
    GetSystemTimeAsFileTime(&filetime);
    if ((filetime - FILETIME_UNIX_EPOCH_TICKS) != u64(ticks0)) ExitProcess(7);
    const timespec64 captured = record.ts;
    const u64 uticks = u64(ticks0);
    if (captured.tv_sec != i64(uticks / 10000000)) ExitProcess(8);
    if (captured.tv_nsec != long((uticks % 10000000) * 100)) ExitProcess(9);
    if (xtime_get(&record.ts, 1) != 1) ExitProcess(10);
    if (record.ts.tv_sec != captured.tv_sec || record.ts.tv_nsec != captured.tv_nsec) {
        ExitProcess(11); // the deterministic clock stands still between calls
    }

    // _Xtime_diff_to_millis2 arithmetic, all against the fixed operand
    // now = {100, 200 000 000}: no clock involvement.
    const timespec64 now{100, 200000000};
    const timespec64 plain{103, 700000000};
    if (_Xtime_diff_to_millis2(&plain, &now) != 3500) ExitProcess(12);
    // Only the target is normalized: positive nanosecond overflow carries.
    const timespec64 overflow{103, 1700000000};
    if (_Xtime_diff_to_millis2(&overflow, &now) != 4500) ExitProcess(13);
    // Negative nanoseconds borrow in the other direction.
    const timespec64 negative{103, -300000000};
    if (_Xtime_diff_to_millis2(&negative, &now) != 2500) ExitProcess(14);
    // Upward millisecond rounding: one nanosecond rounds up to a whole
    // millisecond, exact milliseconds stay exact, one more rounds up again.
    const timespec64 one_ns{100, 200000001};
    if (_Xtime_diff_to_millis2(&one_ns, &now) != 1) ExitProcess(15);
    const timespec64 exact_ms{100, 201000000};
    if (_Xtime_diff_to_millis2(&exact_ms, &now) != 1) ExitProcess(16);
    const timespec64 exact_plus{100, 201000001};
    if (_Xtime_diff_to_millis2(&exact_plus, &now) != 2) ExitProcess(17);
    const timespec64 under_ms{100, 200999999};
    if (_Xtime_diff_to_millis2(&under_ms, &now) != 1) ExitProcess(18);
    // Expired deadlines clamp to zero: past, exactly now and a nanosecond
    // short all answer zero rather than a negative count.
    const timespec64 past{99, 900000000};
    if (_Xtime_diff_to_millis2(&past, &now) != 0) ExitProcess(19);
    if (_Xtime_diff_to_millis2(&now, &now) != 0) ExitProcess(20);
    const timespec64 just_short{100, 199999999};
    if (_Xtime_diff_to_millis2(&just_short, &now) != 0) ExitProcess(21);
    // The second operand is not normalized: an out-of-range now enters the
    // subtraction as it stands, here answering 501 where normalizing it
    // would answer 500.
    const timespec64 rough_now{100, 1500000000};
    const timespec64 zero_nsec{102, 0};
    if (_Xtime_diff_to_millis2(&zero_nsec, &rough_now) != 501) ExitProcess(22);
    // Multi-second normalization chains through one out-of-range field.
    const timespec64 chained{100, 2000000001};
    if (_Xtime_diff_to_millis2(&chained, &now) != 1801) ExitProcess(23);
    // The signed 32-bit long result truncates the exact count: 4 294 968
    // whole seconds are 704 milliseconds once truncated, and 2 147 484
    // seconds pass the sign bit and answer a negative number.
    const timespec64 wraps{100 + 4294968, 200000000};
    if (_Xtime_diff_to_millis2(&wraps, &now) != 704) ExitProcess(24);
    const timespec64 negative_result{100 + 2147484, 200000000};
    if (_Xtime_diff_to_millis2(&negative_result, &now) != -2147483296L) ExitProcess(25);

    // _Xtime_diff_to_millis converts against the current system time. The
    // deterministic clock stands still, so two whole seconds ahead answer
    // exactly 2 000, one nanosecond more rounds up, and the past is zero.
    const timespec64 ahead{captured.tv_sec + 2, captured.tv_nsec};
    if (_Xtime_diff_to_millis(&ahead) != 2000) ExitProcess(26);
    const timespec64 ahead_ns{captured.tv_sec + 2, captured.tv_nsec + 1};
    if (_Xtime_diff_to_millis(&ahead_ns) != 2001) ExitProcess(27);
    const timespec64 behind{captured.tv_sec - 1, captured.tv_nsec};
    if (_Xtime_diff_to_millis(&behind) != 0) ExitProcess(28);

    // The performance clock: the documented fixed frequency, the same
    // counter the Win32 service answers, frozen until the guest sleeps.
    if (_Query_perf_frequency() != 10000000) ExitProcess(29);
    i64 win_frequency = 0;
    if (!QueryPerformanceFrequency(&win_frequency)) ExitProcess(30);
    if (win_frequency != _Query_perf_frequency()) ExitProcess(31);
    const i64 counter0 = _Query_perf_counter();
    i64 win_counter = 0;
    if (!QueryPerformanceCounter(&win_counter)) ExitProcess(32);
    if (win_counter != counter0) ExitProcess(33);

    // Sleeping one second advances the wall clock, the performance counter
    // and the remaining milliseconds in exact 100-nanosecond steps.
    Sleep(1000);
    if (_Xtime_diff_to_millis(&ahead) != 1000) ExitProcess(34);
    if (_Xtime_get_ticks() - ticks0 != 10000000) ExitProcess(35);
    if (_Query_perf_counter() - counter0 != 10000000) ExitProcess(36);
    Sleep(250);
    if (_Xtime_diff_to_millis(&ahead) != 750) ExitProcess(37);
    if (_Query_perf_counter() - counter0 != 12500000) ExitProcess(38);
    u64 filetime_later = 0;
    GetSystemTimeAsFileTime(&filetime_later);
    if (filetime_later - filetime != 12500000) ExitProcess(39);
    // After the deadline passes, the one-argument form clamps to zero.
    Sleep(750);
    if (_Xtime_diff_to_millis(&ahead) != 0) ExitProcess(40);
    ExitProcess(0);
#endif
}
