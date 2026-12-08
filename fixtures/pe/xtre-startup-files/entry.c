// SPDX-License-Identifier: GPL-3.0-or-later

// Original Win64 guest for the XTRE in-memory file handoff.
typedef unsigned int u32;
typedef unsigned short u16;
typedef unsigned long long Handle;

#define IMPORT __declspec(dllimport)
IMPORT Handle CreateFileW(const u16 *, u32, u32, void *, u32, u32, Handle);
IMPORT int ReadFile(Handle, void *, u32, u32 *, void *);
IMPORT int WriteFile(Handle, const void *, u32, u32 *, void *);
IMPORT int CloseHandle(Handle);
IMPORT u32 GetLastError(void);
IMPORT __declspec(noreturn) void ExitProcess(u32);
#ifdef PERSISTENT
IMPORT int XenoraSessionNextInput(u32 *);
IMPORT int XenoraSessionFinish(void);
#endif

#define CHECK(expr) do { if (!(expr)) ExitProcess(__LINE__); } while (0)
#define INVALID_HANDLE (~0ull)
#define GENERIC_READ 0x80000000u
#define GENERIC_WRITE 0x40000000u
#define CREATE_NEW 1u
#define OPEN_EXISTING 3u
#define FILE_NOT_FOUND 2u

static const unsigned char expected[] = {0, 0x96, 0x0d, 0x0a, 0xff, 1, 0, 0x73};

void entry(void) {
    u32 count;
#ifdef PRODUCER
    Handle file = CreateFileW(L"C:\\Journal.bin", GENERIC_WRITE, 0, 0, CREATE_NEW, 0, 0);
    CHECK(file != INVALID_HANDLE);
    CHECK(WriteFile(file, expected, sizeof(expected), &count, 0));
    CHECK(count == sizeof(expected) && CloseHandle(file));
#else
    const u16 *path = L"c:\\JOURNAL.BIN";
    Handle file = CreateFileW(path, GENERIC_READ, 0, 0, OPEN_EXISTING, 0, 0);
    if (file == INVALID_HANDLE) {
        CHECK(GetLastError() == FILE_NOT_FOUND);
        ExitProcess(FILE_NOT_FOUND);
    }

    unsigned char actual[sizeof(expected) + 1];
    CHECK(ReadFile(file, actual, sizeof(actual), &count, 0));
    CHECK(count == sizeof(expected));
    for (u32 index = 0; index < count; ++index)
        CHECK(actual[index] == expected[index]);
    CHECK(CloseHandle(file));

    file = CreateFileW(path, GENERIC_WRITE, 0, 0, OPEN_EXISTING, 0, 0);
    CHECK(file != INVALID_HANDLE);
    const unsigned char changed = 0xa5;
    CHECK(WriteFile(file, &changed, 1, &count, 0));
    CHECK(count == 1 && CloseHandle(file));
#endif

#ifdef PERSISTENT
    u32 input = 0x5a5a5a5a;
    CHECK(XenoraSessionNextInput(&input) == 0 && input == 0x5a5a5a5a);
    CHECK(XenoraSessionFinish() == 1);
#endif
    ExitProcess(0);
}
