// SPDX-License-Identifier: GPL-3.0-or-later
//
// An original freestanding x86-64 guest for file handle states on the synthetic
// drive: 32-bit seeks and handles that have no file content behind them. The
// scenario is named by XENORA_SCENARIO. Every failed expectation exits with the
// line it stands on. Expected values follow the public Win32 and C runtime
// documentation; where the documentation names no answer, the comment says that
// the expectation is Xenora's choice.

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef long long i64;
typedef unsigned long long u64;
typedef u16 wchar;
typedef void *handle;
typedef struct stream stream;

#define IMPORT __declspec(dllimport)
IMPORT __declspec(noreturn) void ExitProcess(u32);
IMPORT u32 GetEnvironmentVariableA(const char *, char *, u32);
IMPORT u32 GetLastError(void);
IMPORT handle CreateFileW(const wchar *, u32, u32, void *, u32, u32, handle);
IMPORT int ReadFile(handle, void *, u32, u32 *, void *);
IMPORT int WriteFile(handle, const void *, u32, u32 *, void *);
IMPORT int CloseHandle(handle);
IMPORT u32 SetFilePointer(handle, int, int *, u32);
IMPORT int SetFilePointerEx(handle, i64, i64 *, u32);
IMPORT int SetEndOfFile(handle);
IMPORT u32 GetFileSize(handle, u32 *);
IMPORT int GetFileSizeEx(handle, i64 *);
IMPORT int CreateDirectoryW(const wchar *, void *);
IMPORT u8 CreateSymbolicLinkW(const wchar *, const wchar *, u32);

IMPORT int _open(const char *, int, ...);
IMPORT int _write(int, const void *, u32);
IMPORT int _close(int);
IMPORT int remove(const char *);
IMPORT int _unlink(const char *);
IMPORT int _wunlink(const wchar *);
IMPORT int rename(const char *, const char *);
IMPORT int *_errno(void);

#define INVALID_HANDLE ((handle)(i64) - 1)
#define INVALID_POSITION 0xffffffffu
#define INVALID_SIZE 0xffffffffu

#define GENERIC_READ 0x80000000u
#define GENERIC_WRITE 0x40000000u
#define SHARE_READ_WRITE 3u

#define CREATE_NEW 1u
#define OPEN_EXISTING 3u
#define ATTRIBUTE_NORMAL 0x80u
#define BACKUP_SEMANTICS 0x02000000u
#define OPEN_REPARSE_POINT 0x00200000u

#define FILE_BEGIN 0u
#define FILE_CURRENT 1u
#define FILE_END 2u

#define ERROR_FILE_NOT_FOUND 2u
#define ERROR_ACCESS_DENIED 5u
#define ERROR_INVALID_PARAMETER 87u
#define ERROR_NEGATIVE_SEEK 131u

#define EACCES_VALUE 13

#define CHECK(condition)                                                       \
    do {                                                                       \
        if (!(condition))                                                      \
            ExitProcess(__LINE__);                                             \
    } while (0)

static u8 buffer[64];

static handle open_file(const wchar *name, u32 share, u32 disposition, u32 flags) {
    return CreateFileW(name, GENERIC_READ | GENERIC_WRITE, share, 0, disposition,
                       flags, 0);
}

static handle ten_bytes(const wchar *name) {
    u32 written = 0;
    handle file = open_file(name, SHARE_READ_WRITE, CREATE_NEW, ATTRIBUTE_NORMAL);
    CHECK(file != INVALID_HANDLE);
    CHECK(WriteFile(file, "0123456789", 10, &written, 0) && written == 10);
    return file;
}

static u32 tell(handle file) { return SetFilePointer(file, 0, 0, FILE_CURRENT); }

// Without a high pointer the distance is a signed 32-bit value, and the new
// position has to fit in 32 bits.
static void seek_scenario(void) {
    u32 read = 0;
    int high = -1;
    handle file = ten_bytes(L"C:\\seek.bin");

    CHECK(SetFilePointer(file, -2, 0, FILE_END) == 8);
    CHECK(ReadFile(file, buffer, 4, &read, 0) && read == 2);
    CHECK(buffer[0] == '8' && buffer[1] == '9');
    CHECK(SetFilePointer(file, -3, 0, FILE_CURRENT) == 7);
    CHECK(ReadFile(file, buffer, 1, &read, 0) && read == 1 && buffer[0] == '7');

    CHECK(SetFilePointer(file, -100, 0, FILE_CURRENT) == INVALID_POSITION &&
          GetLastError() == ERROR_NEGATIVE_SEEK);
    CHECK(SetFilePointer(file, -1, 0, FILE_BEGIN) == INVALID_POSITION &&
          GetLastError() == ERROR_NEGATIVE_SEEK);
    CHECK(tell(file) == 8);

    // With a high pointer the pair is one signed 64-bit distance.
    CHECK(SetFilePointer(file, -2, &high, FILE_END) == 8 && high == 0);

    CHECK(SetFilePointer(file, 0x7fffffff, 0, FILE_BEGIN) == 0x7fffffffu);
    CHECK(SetFilePointer(file, 0x7fffffff, 0, FILE_CURRENT) == 0xfffffffeu);
    // 0xffffffff still fits. It is also the failure value, so a success has to
    // leave no error behind.
    CHECK(SetFilePointer(file, -1, 0, FILE_BEGIN) == INVALID_POSITION);
    CHECK(SetFilePointer(file, 1, 0, FILE_CURRENT) == 0xffffffffu &&
          GetLastError() == 0);
    // One more byte does not fit. The documentation names no error code;
    // ERROR_INVALID_PARAMETER is Xenora's choice.
    CHECK(SetFilePointer(file, 1, 0, FILE_CURRENT) == INVALID_POSITION &&
          GetLastError() == ERROR_INVALID_PARAMETER);
    high = 0;
    CHECK(SetFilePointer(file, 0, &high, FILE_CURRENT) == 0xffffffffu &&
          high == 0 && GetLastError() == 0);
    CHECK(SetFilePointer(file, 1, &high, FILE_CURRENT) == 0 && high == 1);
    CHECK(CloseHandle(file));
}

// A handle with no content of its own answers size queries and end-relative
// seeks with zero, as GetFileSize and SetFilePointer already did.
static void expect_empty(handle file, u32 line) {
    i64 size = 1, position = 1;
    int high = 0;
    if (!GetFileSizeEx(file, &size) || size != 0 || GetFileSize(file, 0) != 0 ||
        !SetFilePointerEx(file, 0, &position, FILE_END) || position != 0 ||
        SetFilePointer(file, 0, &high, FILE_END) != 0 || high != 0)
        ExitProcess(line);
}
#define EMPTY(file) expect_empty(file, __LINE__)

// A directory, the NUL device and a link opened as itself. The refusals of
// SetEndOfFile and of transfers through a link are Xenora's choices.
static void devices_scenario(void) {
    u32 count = 0;

    CHECK(CreateDirectoryW(L"C:\\folder", 0));
    handle directory = open_file(L"C:\\folder", SHARE_READ_WRITE, OPEN_EXISTING,
                                 BACKUP_SEMANTICS);
    CHECK(directory != INVALID_HANDLE);
    EMPTY(directory);
    CHECK(!SetEndOfFile(directory) && GetLastError() == ERROR_ACCESS_DENIED);
    CHECK(!ReadFile(directory, buffer, 1, &count, 0) &&
          GetLastError() == ERROR_ACCESS_DENIED);
    CHECK(CloseHandle(directory));

    handle device = open_file(L"NUL", SHARE_READ_WRITE, OPEN_EXISTING,
                              ATTRIBUTE_NORMAL);
    CHECK(device != INVALID_HANDLE);
    EMPTY(device);
    CHECK(!SetEndOfFile(device) && GetLastError() == ERROR_INVALID_PARAMETER);
    CHECK(WriteFile(device, "x", 1, &count, 0) && count == 1);
    CHECK(ReadFile(device, buffer, 1, &count, 0) && count == 0);
    CHECK(CloseHandle(device));

    handle target = ten_bytes(L"C:\\target.txt");
    CHECK(CloseHandle(target));
    CHECK(CreateSymbolicLinkW(L"C:\\link.txt", L"C:\\target.txt", 0));
    handle link = open_file(L"C:\\link.txt", SHARE_READ_WRITE, OPEN_EXISTING,
                            OPEN_REPARSE_POINT);
    CHECK(link != INVALID_HANDLE);
    EMPTY(link);
    CHECK(!ReadFile(link, buffer, 1, &count, 0) &&
          GetLastError() == ERROR_ACCESS_DENIED);
    CHECK(!WriteFile(link, "x", 1, &count, 0) &&
          GetLastError() == ERROR_ACCESS_DENIED);
    CHECK(!SetEndOfFile(link) && GetLastError() == ERROR_ACCESS_DENIED);
    CHECK(CloseHandle(link));
}

// The C runtime does not remove or rename a file a kernel handle holds.
static void held_scenario(void) {
    i64 size = 0;
    u32 read = 0;
    int high = 0;
    handle file = ten_bytes(L"C:\\held.txt");

    CHECK(remove("C:\\held.txt") == -1 && *_errno() == EACCES_VALUE);
    CHECK(_unlink("C:\\HELD.TXT") == -1 && *_errno() == EACCES_VALUE);
    CHECK(_wunlink(L"C:\\held.txt") == -1 && *_errno() == EACCES_VALUE);
    CHECK(rename("C:\\held.txt", "C:\\moved.txt") == -1 &&
          *_errno() == EACCES_VALUE);
    CHECK(GetFileSizeEx(file, &size) && size == 10);
    CHECK(SetFilePointer(file, 0, &high, FILE_BEGIN) == 0);
    CHECK(ReadFile(file, buffer, 10, &read, 0) && read == 10 && buffer[9] == '9');
    CHECK(CloseHandle(file));
    CHECK(rename("C:\\held.txt", "C:\\moved.txt") == 0);
    CHECK(remove("C:\\moved.txt") == 0);
}

// A temporary descriptor removes its file when it closes, even under a kernel
// handle. What that handle then asks for fails; ERROR_FILE_NOT_FOUND is
// Xenora's choice.
static void orphaned_scenario(void) {
    i64 size = 0, position = 0;
    u32 count = 0;
    int high = 0;
    // _O_RDWR | _O_CREAT | _O_TEMPORARY | _O_BINARY
    int descriptor = _open("C:\\temp.bin", 0x8142, 0x180);
    CHECK(descriptor >= 3);
    CHECK(_write(descriptor, "abc", 3) == 3);
    handle file = open_file(L"C:\\temp.bin", SHARE_READ_WRITE, OPEN_EXISTING,
                            ATTRIBUTE_NORMAL);
    CHECK(file != INVALID_HANDLE);
    CHECK(GetFileSizeEx(file, &size) && size == 3);
    CHECK(_close(descriptor) == 0);

#define GONE(call) CHECK(!(call) && GetLastError() == ERROR_FILE_NOT_FOUND)
    GONE(GetFileSizeEx(file, &size));
    CHECK(GetFileSize(file, 0) == INVALID_SIZE &&
          GetLastError() == ERROR_FILE_NOT_FOUND);
    GONE(SetFilePointerEx(file, 0, &position, FILE_END));
    CHECK(SetFilePointer(file, 0, &high, FILE_END) == INVALID_POSITION &&
          GetLastError() == ERROR_FILE_NOT_FOUND);
    GONE(ReadFile(file, buffer, 3, &count, 0));
    GONE(WriteFile(file, "x", 1, &count, 0));
    GONE(SetEndOfFile(file));
    CHECK(SetFilePointer(file, 1, &high, FILE_BEGIN) == 1);
    CHECK(CloseHandle(file));
}

static int named(const char *left, const char *right) {
    while (*left && *left == *right) {
        left++;
        right++;
    }
    return *left == *right;
}

void entry(void) {
    static const struct {
        const char *name;
        void (*run)(void);
    } scenarios[] = {
        {"seek", seek_scenario},
        {"devices", devices_scenario},
        {"held", held_scenario},
        {"orphaned", orphaned_scenario},
    };
    static char selected[32];
    u32 length = GetEnvironmentVariableA("XENORA_SCENARIO", selected,
                                         sizeof selected);
    CHECK(length && length < sizeof selected);
    for (u32 index = 0; index < sizeof scenarios / sizeof *scenarios; index++)
        if (named(selected, scenarios[index].name)) {
            scenarios[index].run();
            ExitProcess(0);
        }
    ExitProcess(__LINE__);
}
