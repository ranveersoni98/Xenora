// SPDX-License-Identifier: GPL-3.0-or-later
#include <stdint.h>

int _fltused = 0;

__declspec(dllimport) void __stdcall ExitProcess(uint32_t code);
__declspec(dllimport) int64_t __cdecl atoll(const char* s);
__declspec(dllimport) float __cdecl exp2f(float x);
__declspec(dllimport) float __cdecl log2f(float x);
__declspec(dllimport) int __cdecl strcpy_s(char* dst, size_t dstsz, const char* src);
__declspec(dllimport) int __cdecl strcat_s(char* dst, size_t dstsz, const char* src);

void entry(void) {
    char buf[64];
    if (strcpy_s(buf, sizeof(buf), "  -9876543210") != 0) {
        ExitProcess(10);
    }
    if (atoll(buf) != -9876543210LL) {
        ExitProcess(11);
    }
    if (strcat_s(buf, sizeof(buf), "99") != 0) {
        ExitProcess(12);
    }
    if (exp2f(4.0f) != 16.0f) {
        ExitProcess(13);
    }
    if (log2f(32.0f) != 5.0f) {
        ExitProcess(14);
    }
    ExitProcess(0);
}
