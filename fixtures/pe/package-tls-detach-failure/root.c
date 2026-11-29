// SPDX-License-Identifier: GPL-3.0-or-later

__declspec(dllimport) unsigned int AttachTrace(void);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned int);

void entry(void) {
    ExitProcess(AttachTrace() == 123 ? 42 : 81);
}
