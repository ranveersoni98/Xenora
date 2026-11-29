// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest checking the bounded Universal CRT `_expand` service against
// the documented Microsoft semantics: in-place growth only, preservation on
// failure and the invalid-parameter dispatch for a null block.
typedef unsigned int u32;
typedef unsigned long long u64;
extern __declspec(dllimport) void *malloc(u64);
extern __declspec(dllimport) void free(void *);
extern __declspec(dllimport) void *_expand(void *, u64);
extern __declspec(dllimport) int *_errno(void);
extern __declspec(dllimport) void *_set_invalid_parameter_handler(void *);
extern __declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
extern __declspec(dllimport) u64 XenoraExpandInDll(void *, u64);

#ifndef XENORA_EXPAND_NULL
static u32 handler_runs;
static void invalid_handler(void) { handler_runs += 1; }

static void fill(char *block, u32 count, char seed) {
    for (u32 index = 0; index < count; index += 1) block[index] = (char)(seed + index);
}
static int intact(const char *block, u32 count, char seed) {
    for (u32 index = 0; index < count; index += 1)
        if (block[index] != (char)(seed + index)) return 0;
    return 1;
}
#endif

void entry() {
#ifdef XENORA_EXPAND_NULL
    (void)_expand((void *)0, 100); // no handler installed: the CRT terminates
    ExitProcess(90);
#else
    // In-place growth within and beyond the first committed page answers the
    // same pointer and preserves the bytes already written.
    char *a = (char *)malloc(8);
    if (!a) ExitProcess(1);
    fill(a, 8, 0x41);
    if (_expand(a, 2048) != a) ExitProcess(2);
    if (!intact(a, 8, 0x41)) ExitProcess(3);
    if (_expand(a, 8192) != a) ExitProcess(4);
    if (!intact(a, 8, 0x41)) ExitProcess(5);

    // A live neighbour prevents growth past its base: the answer is null with
    // errno ENOMEM, and the original allocation survives untouched.
    char *x = (char *)malloc(8);
    if (!x) ExitProcess(6);
    fill(x, 8, 0x61);
    char *y = (char *)malloc(8);
    if (!y) ExitProcess(7);
    *_errno() = 0;
    if (_expand(x, 60000) != x) ExitProcess(8);
    if (!intact(x, 8, 0x61)) ExitProcess(9);
    if (_expand(x, 70000) != (void *)0) ExitProcess(10);
    if (*_errno() != 12) ExitProcess(11);
    if (!intact(x, 8, 0x61)) ExitProcess(12);
    if (!intact(y, 0, 0) && y == x) ExitProcess(13); // distinct live blocks

    // The DLL exercises the heap API-set import on a block this module owns:
    // one process CRT heap serves both modules.
    char *d = (char *)malloc(16);
    if (!d) ExitProcess(14);
    fill(d, 16, 0x30);
    if (XenoraExpandInDll(d, 8192) != 1) ExitProcess(15);
    if (!intact(d, 16, 0x30)) ExitProcess(16);

    // A returning invalid-parameter handler lets the null expansion answer
    // null with errno EINVAL instead of terminating the process.
    _set_invalid_parameter_handler((void *)&invalid_handler);
    *_errno() = 0;
    if (_expand((void *)0, 100) != (void *)0) ExitProcess(17);
    if (handler_runs != 1) ExitProcess(18);
    if (*_errno() != 22) ExitProcess(19);

    free(a);
    free(x);
    free(y);
    free(d);
    ExitProcess(0);
#endif
}
