// SPDX-License-Identifier: GPL-3.0-or-later

typedef void *Handle;
typedef unsigned int Dword;

enum { GENERIC_WRITE = 0x40000000, CREATE_ALWAYS = 2, FILE_ATTRIBUTE_NORMAL = 0x80 };

__declspec(dllimport) Dword AttachTrace(void);
__declspec(dllimport) Handle CreateFileA(const char *, Dword, Dword, void *, Dword, Dword, Handle);
__declspec(dllimport) int WriteFile(Handle, const void *, Dword, Dword *, void *);
__declspec(dllimport) int CloseHandle(Handle);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(Dword);

void entry(void) {
    static const char bytes[] = "package-ready\n";
    if (AttachTrace() != 123)
        ExitProcess(81);
    Handle file = CreateFileA("C:\\package-shutdown.bin", GENERIC_WRITE, 0, 0,
                              CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, 0);
    if (file == (Handle)-1)
        ExitProcess(82);
    Dword written = 0;
    const int write_ok = WriteFile(file, bytes, sizeof bytes - 1, &written, 0);
    const int close_ok = CloseHandle(file);
    if (!write_ok || written != sizeof bytes - 1 || !close_ok)
        ExitProcess(83);
    ExitProcess(0);
}
