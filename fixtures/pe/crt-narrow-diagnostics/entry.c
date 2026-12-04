/* SPDX-License-Identifier: GPL-3.0-or-later */
typedef unsigned long long u64;
typedef __WCHAR_TYPE__ wide;
__declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned int);
__declspec(dllimport) int __stdio_common_vsprintf(
    u64, char *, u64, const char *, void *, __builtin_ms_va_list);
static int render(u64 options, char *out, u64 cap, const char *fmt, ...) {
    __builtin_ms_va_list ap;
    __builtin_ms_va_start(ap, fmt);
    int n = __stdio_common_vsprintf(options, out, cap, fmt, 0, ap);
    __builtin_ms_va_end(ap);
    return n;
}
static int equal(const char *a, const char *b, unsigned count) {
    for (unsigned i = 0; i < count; ++i)
        if (a[i] != b[i]) return 0;
    return 1;
}
void entry(void) {
    char out[16];
    for (unsigned i = 0; i < sizeof(out); ++i) out[i] = 'Q';
    int n;
#if TEST_CASE == 0
    n = render(2, out, sizeof(out), "%s:%d", "abc", 42);
    if (n != 6 || !equal(out, "abc:42\0Q", 8)) ExitProcess(91);
    n = render(2, out, 4, "%s", "abcdef");
    if (n != 6 || !equal(out, "abc\0", 4)) ExitProcess(92);
    ExitProcess(0);
#elif TEST_CASE == 1
    n = render(2, out, sizeof(out), "%ls", L"abc");
    ExitProcess(n == 3 && equal(out, "abc\0Q", 5) ? 0 : 93);
#elif TEST_CASE == 2
    n = render(2, out, sizeof(out), "%lc", (int)L'A');
    ExitProcess(n == 1 && equal(out, "A\0Q", 3) ? 0 : 94);
#elif TEST_CASE == 3
    n = render(2, out, sizeof(out), "%S", L"abc");
    ExitProcess(n == 3 && equal(out, "abc\0Q", 5) ? 0 : 95);
#elif TEST_CASE == 4
    n = render(2, out, sizeof(out), "%C", (int)L'A');
    ExitProcess(n == 1 && equal(out, "A\0Q", 3) ? 0 : 96);
#elif TEST_CASE == 5
    n = render(2 | 8, out, sizeof(out), "%s", "abc");
    ExitProcess(n == 3 && equal(out, "abc\0Q", 5) ? 0 : 97);
#else
#error unknown test case
#endif
}
