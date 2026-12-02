// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once

extern "C" {
__declspec(dllimport) void *CreateThread(void *, unsigned long long, void *, void *, unsigned int, unsigned int *);
__declspec(dllimport) unsigned long ResumeThread(void *);
__declspec(dllimport) unsigned long WaitForSingleObject(void *, unsigned long);
__declspec(dllimport) int CloseHandle(void *);
__declspec(dllimport) void *LoadLibraryExA(const char *, void *, unsigned int);
__declspec(dllimport) void *LoadLibraryExW(const wchar_t *, void *, unsigned int);
__declspec(dllimport) void *GetModuleHandleA(const char *);
__declspec(dllimport) void *GetProcAddress(void *, const char *);
__declspec(dllimport) int FreeLibrary(void *);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned int);
__declspec(dllimport) unsigned long GetEnvironmentVariableA(const char *, char *, unsigned long);
__declspec(dllimport) int SetEnvironmentVariableA(const char *, const char *);
__declspec(dllimport) unsigned long GetLastError();
__declspec(dllimport) unsigned long GetCurrentThreadId();
}

inline constexpr char root_name[] = "xenora_integrated_root.dll";
inline constexpr char provider_name[] = "xenora_integrated_provider.dll";

inline bool environment_is(const char *name, char expected) {
    char value[2];
    return GetEnvironmentVariableA(name, value, sizeof(value)) == 1 && value[0] == expected;
}
