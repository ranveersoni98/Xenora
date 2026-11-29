// SPDX-License-Identifier: GPL-3.0-or-later

typedef __WCHAR_TYPE__ wchar_t;
_Static_assert(sizeof(wchar_t) == 2, "Windows wchar_t must be one UTF-16 code unit");

__declspec(dllimport) wchar_t *wcsrchr(const wchar_t *, wchar_t);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned int);

static const wchar_t text[] = {
    0x0041, 0x0141, 0xd83d, 0xde80, 0x0141, 0xd83d, 0x0041, 0, 0x0141,
};
static const wchar_t empty[] = {0};

void entry(void) {
    if (wcsrchr(text, 0x0141) != text + 4 || wcsrchr(text, 0x0041) != text + 6)
        ExitProcess(31);
    if (wcsrchr(text, 0xd83d) != text + 5 || wcsrchr(text, 0xde80) != text + 3)
        ExitProcess(32);
    if (wcsrchr(text, 0) != text + 7 || wcsrchr(empty, 0) != empty)
        ExitProcess(33);
    if (wcsrchr(text, 0x0241) != 0 || wcsrchr(empty, 0x0041) != 0)
        ExitProcess(34);
    ExitProcess(0);
}
