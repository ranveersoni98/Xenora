// SPDX-License-Identifier: GPL-3.0-or-later

__declspec(dllimport) char *strchr(const char *, int);
__declspec(dllimport) char *strrchr(const char *, int);
__declspec(dllimport) char *strstr(const char *, const char *);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned int);

static const char text[] = "abracadabra";

void entry(void) {
    if (strchr(text, 'a') != text || strchr(text, 'r') != text + 2 ||
        strchr(text, 0) != text + 11 || strchr(text, 'x') != 0)
        ExitProcess(31);
    if (strrchr(text, 'a') != text + 10 || strrchr(text, 'r') != text + 9 ||
        strrchr(text, 0) != text + 11 || strrchr(text, 'x') != 0)
        ExitProcess(32);
    if (strstr(text, "abra") != text || strstr(text, "cad") != text + 4 ||
        strstr(text, "") != text || strstr(text, "bad") != 0)
        ExitProcess(33);
    ExitProcess(0);
}
