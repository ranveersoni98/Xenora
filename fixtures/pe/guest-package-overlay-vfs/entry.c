// SPDX-License-Identifier: GPL-3.0-or-later
//
// An original freestanding x86-64 guest for the opt-in package drive P:. The
// scenario is named by XENORA_SCENARIO. Every failed expectation exits with
// the line it stands on, so a nonzero status names the check. Expected values
// follow the public Win32 and C runtime documentation, and the files the test
// puts in the package directory before the guest starts.

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef long long i64;
typedef unsigned long long u64;
typedef u16 wchar;
typedef void *handle;
typedef struct stream stream;

struct filetime {
    u32 low, high;
};

struct attribute_data {
    u32 attributes;
    struct filetime created, accessed, written;
    u32 size_high, size_low;
};

struct handle_information {
    u32 attributes;
    struct filetime created, accessed, written;
    u32 volume, size_high, size_low, links, index_high, index_low;
};

struct find_data {
    u32 attributes;
    struct filetime created, accessed, written;
    u32 size_high, size_low, reserved0, reserved1;
    wchar name[260];
    wchar alternate[14];
};

struct stat64 {
    u32 device;
    u16 inode, mode;
    short links, user, group;
    u32 raw_device;
    i64 size, accessed, modified, changed;
};

_Static_assert(sizeof(struct find_data) == 592, "WIN32_FIND_DATAW");
_Static_assert(sizeof(struct stat64) == 56, "struct _stat64");

#define IMPORT __declspec(dllimport)
IMPORT __declspec(noreturn) void ExitProcess(u32);
IMPORT u32 GetEnvironmentVariableA(const char *, char *, u32);
IMPORT u32 GetLastError(void);
IMPORT handle CreateFileA(const char *, u32, u32, void *, u32, u32, handle);
IMPORT handle CreateFileW(const wchar *, u32, u32, void *, u32, u32, handle);
IMPORT int ReadFile(handle, void *, u32, u32 *, void *);
IMPORT int WriteFile(handle, const void *, u32, u32 *, void *);
IMPORT int CloseHandle(handle);
IMPORT int SetFilePointerEx(handle, i64, i64 *, u32);
IMPORT int SetEndOfFile(handle);
IMPORT int FlushFileBuffers(handle);
IMPORT int GetFileSizeEx(handle, i64 *);
IMPORT u32 GetFileSize(handle, u32 *);
IMPORT u32 SetFilePointer(handle, int, int *, u32);
IMPORT u32 GetFileType(handle);
IMPORT int GetFileInformationByHandle(handle, struct handle_information *);
IMPORT u32 GetFileAttributesW(const wchar *);
IMPORT int GetFileAttributesExW(const wchar *, int, struct attribute_data *);
IMPORT int SetFileAttributesW(const wchar *, u32);
IMPORT handle FindFirstFileW(const wchar *, struct find_data *);
IMPORT int FindNextFileW(handle, struct find_data *);
IMPORT int FindClose(handle);
IMPORT int CreateDirectoryW(const wchar *, void *);
IMPORT int DeleteFileW(const wchar *);
IMPORT int MoveFileExW(const wchar *, const wchar *, u32);
IMPORT handle CreateFileMappingW(handle, void *, u32, u32, u32, const wchar *);
IMPORT void *MapViewOfFile(handle, u32, u32, u32, u64);
IMPORT int UnmapViewOfFile(const void *);
IMPORT int CopyFileW(const wchar *, const wchar *, int);
IMPORT int CreateHardLinkW(const wchar *, const wchar *, void *);
IMPORT int RemoveDirectoryW(const wchar *);
IMPORT u32 GetFullPathNameW(const wchar *, u32, wchar *, wchar **);

IMPORT stream *fopen(const char *, const char *);
IMPORT stream *_wfopen(const wchar *, const wchar *);
IMPORT u64 fread(void *, u64, u64, stream *);
IMPORT u64 fwrite(const void *, u64, u64, stream *);
IMPORT int fclose(stream *);
IMPORT int fseek(stream *, int, int);
IMPORT int ftell(stream *);
IMPORT int _open(const char *, int, ...);
IMPORT int _read(int, void *, u32);
IMPORT int _write(int, const void *, u32);
IMPORT int _commit(int);
IMPORT int _close(int);
IMPORT int _wstat64(const wchar *, struct stat64 *);
IMPORT int _waccess(const wchar *, int);
IMPORT int _mkdir(const char *);
IMPORT int _chdir(const char *);
IMPORT int rename(const char *, const char *);
IMPORT int remove(const char *);
IMPORT int _wunlink(const wchar *);
IMPORT int *_errno(void);

#define INVALID_HANDLE ((handle)(i64) - 1)
#define INVALID_ATTRIBUTES 0xffffffffu

#define GENERIC_READ 0x80000000u
#define GENERIC_WRITE 0x40000000u
#define SHARE_READ 1u
#define SHARE_WRITE 2u

#define CREATE_NEW 1u
#define CREATE_ALWAYS 2u
#define OPEN_EXISTING 3u
#define OPEN_ALWAYS 4u
#define TRUNCATE_EXISTING 5u

#define ATTRIBUTE_DIRECTORY 0x10u
#define ATTRIBUTE_NORMAL 0x80u

#define ERROR_FILE_NOT_FOUND 2u
#define ERROR_PATH_NOT_FOUND 3u
#define ERROR_ACCESS_DENIED 5u
#define ERROR_NOT_ENOUGH_MEMORY 8u
#define ERROR_NO_MORE_FILES 18u
#define ERROR_SHARING_VIOLATION 32u
#define ERROR_NOT_SUPPORTED 50u
#define ERROR_FILE_EXISTS 80u
#define ERROR_DISK_FULL 112u
#define ERROR_INVALID_NAME 123u
#define ERROR_ALREADY_EXISTS 183u

#define MOVE_REPLACE 1u

#define ENOENT_VALUE 2
#define EACCES_VALUE 13
#define EEXIST_VALUE 17

#define CHECK(condition)                                                       \
    do {                                                                       \
        if (!(condition))                                                      \
            ExitProcess(__LINE__);                                             \
    } while (0)

#define MEBIBYTE ((i64)1 << 20)
#define LEVEL_BYTES 12345u
#define MAX_NAMES 24

static u8 buffer[16384];
static wchar names[MAX_NAMES][64];

static u8 level_byte(u32 offset) { return (u8)((offset * 31u + 7u) % 251u); }

static u32 text_length(const char *text) {
    u32 length = 0;
    while (text[length])
        length++;
    return length;
}

static int same_bytes(const u8 *bytes, const char *text, u32 length) {
    for (u32 index = 0; index < length; index++)
        if (bytes[index] != (u8)text[index])
            return 0;
    return 1;
}

static int same_name(const wchar *left, const wchar *right) {
    while (*left && *left == *right) {
        left++;
        right++;
    }
    return *left == *right;
}

static int named(const char *left, const char *right) {
    while (*left && *left == *right) {
        left++;
        right++;
    }
    return *left == *right;
}

static handle open_file(const wchar *name, u32 access, u32 share, u32 disposition) {
    return CreateFileW(name, access, share, 0, disposition, ATTRIBUTE_NORMAL, 0);
}

static void refuse_open(const wchar *name, u32 access, u32 disposition, u32 error,
                        u32 line) {
    if (open_file(name, access, SHARE_READ | SHARE_WRITE, disposition) !=
            INVALID_HANDLE ||
        GetLastError() != error)
        ExitProcess(line);
}
#define REFUSE(name, access, disposition, error)                               \
    refuse_open(name, access, disposition, error, __LINE__)

static void close_file(handle file) { CHECK(CloseHandle(file)); }

static void put(handle file, const char *text) {
    u32 written = 0;
    CHECK(WriteFile(file, text, text_length(text), &written, 0));
    CHECK(written == text_length(text));
}

static void create_with(const wchar *name, const char *text, u32 disposition) {
    handle file = open_file(name, GENERIC_WRITE, 0, disposition);
    CHECK(file != INVALID_HANDLE);
    put(file, text);
    close_file(file);
}

static void expect_content(const wchar *name, const char *expected, u32 line) {
    u32 read = 0;
    handle file = open_file(name, GENERIC_READ, SHARE_READ, OPEN_EXISTING);
    if (file == INVALID_HANDLE ||
        !ReadFile(file, buffer, sizeof buffer, &read, 0) ||
        read != text_length(expected) || !same_bytes(buffer, expected, read) ||
        !CloseHandle(file))
        ExitProcess(line);
}
#define CONTENT(name, expected) expect_content(name, expected, __LINE__)

static void expect_missing(const wchar *name, u32 line) {
    struct find_data found;
    if (GetFileAttributesW(name) != INVALID_ATTRIBUTES ||
        GetLastError() != ERROR_FILE_NOT_FOUND)
        ExitProcess(line);
    refuse_open(name, GENERIC_READ, OPEN_EXISTING, ERROR_FILE_NOT_FOUND, line);
    if (FindFirstFileW(name, &found) != INVALID_HANDLE ||
        GetLastError() != ERROR_FILE_NOT_FOUND)
        ExitProcess(line);
}
#define MISSING(name) expect_missing(name, __LINE__)

// The names a pattern matches, without the dot entries.
static u32 list(const wchar *pattern) {
    static struct find_data found;
    u32 count = 0;
    handle search = FindFirstFileW(pattern, &found);
    CHECK(search != INVALID_HANDLE);
    do {
        const wchar *name = found.name;
        if (name[0] == '.' && (!name[1] || (name[1] == '.' && !name[2])))
            continue;
        CHECK(count < MAX_NAMES);
        u32 index = 0;
        for (; name[index] && index < 63; index++)
            names[count][index] = name[index];
        names[count][index] = 0;
        count++;
    } while (FindNextFileW(search, &found));
    CHECK(GetLastError() == ERROR_NO_MORE_FILES);
    CHECK(FindClose(search));
    return count;
}

static u32 occurrences(u32 count, const wchar *name) {
    u32 seen = 0;
    for (u32 index = 0; index < count; index++)
        seen += (u32)same_name(names[index], name);
    return seen;
}

static void expect_level(handle file) {
    u32 total = 0;
    for (;;) {
        u32 read = 0;
        CHECK(ReadFile(file, buffer, 1000, &read, 0));
        if (!read)
            break;
        for (u32 index = 0; index < read; index++)
            CHECK(buffer[index] == level_byte(total + index));
        total += read;
    }
    CHECK(total == LEVEL_BYTES);
}

// A package asset read through a read-only mount.
static void read_scenario(void) {
    struct attribute_data data;
    struct handle_information information;
    i64 size = 0, position = 0;
    u32 read = 0, written = 0;

    CHECK(GetFileAttributesW(L"P:\\") == ATTRIBUTE_DIRECTORY);
    CHECK(GetFileAttributesW(L"P:\\assets") == ATTRIBUTE_DIRECTORY);
    CHECK(GetFileAttributesW(L"P:\\assets\\level.bin") == ATTRIBUTE_NORMAL);
    CHECK(GetFileAttributesExW(L"p:/ASSETS/LEVEL.BIN", 0, &data));
    CHECK(data.size_high == 0 && data.size_low == LEVEL_BYTES);

    handle file = open_file(L"P:\\assets\\level.bin", GENERIC_READ, SHARE_READ,
                            OPEN_EXISTING);
    CHECK(file != INVALID_HANDLE);
    CHECK(GetFileType(file) == 1);
    CHECK(GetFileSizeEx(file, &size) && size == LEVEL_BYTES);
    CHECK(GetFileInformationByHandle(file, &information));
    CHECK(information.size_low == LEVEL_BYTES &&
          !(information.attributes & ATTRIBUTE_DIRECTORY));
    expect_level(file);
    CHECK(SetFilePointerEx(file, 8000, &position, 0) && position == 8000);
    CHECK(ReadFile(file, buffer, 16, &read, 0) && read == 16);
    CHECK(buffer[0] == level_byte(8000) && buffer[15] == level_byte(8015));
    CHECK(SetFilePointerEx(file, -5, &position, 2) && position == LEVEL_BYTES - 5);
    CHECK(ReadFile(file, buffer, 100, &read, 0) && read == 5);
    CHECK(!WriteFile(file, "x", 1, &written, 0) &&
          GetLastError() == ERROR_ACCESS_DENIED);
    close_file(file);

    file = CreateFileA("\\\\?\\P:\\assets\\level.bin", GENERIC_READ, SHARE_READ,
                       0, OPEN_EXISTING, ATTRIBUTE_NORMAL, 0);
    CHECK(file != INVALID_HANDLE);
    expect_level(file);
    close_file(file);

    u32 count = list(L"P:\\assets\\*");
    CHECK(count == 2);
    CHECK(occurrences(count, L"level.bin") == 1);
    CHECK(occurrences(count, L"Notes.TXT") == 1);
    count = list(L"p:/Assets/*.BIN");
    CHECK(count == 1 && occurrences(count, L"level.bin") == 1);
    count = list(L"P:\\*");
    CHECK(count == 9);
    CHECK(occurrences(count, L"assets") == 1 && occurrences(count, L"crt") == 1);
    CHECK(occurrences(count, L"config.ini") == 1);
    CHECK(occurrences(count, L"link-out") == 0);
    CHECK(occurrences(count, L"linkdir") == 0);

    CONTENT(L"P:\\docs\\README.TXT", "readme\n");
    MISSING(L"P:\\absent.bin");
    REFUSE(L"P:\\nowhere\\file.bin", GENERIC_READ, OPEN_EXISTING,
           ERROR_PATH_NOT_FOUND);

    // The synthetic drive is a separate, writable namespace.
    create_with(L"C:\\separate.txt", "separate", CREATE_ALWAYS);
    CONTENT(L"C:\\separate.txt", "separate");
    MISSING(L"C:\\config.ini");
    MISSING(L"P:\\separate.txt");
}

// Every change to a package mounted without an overlay is refused.
static void deny_scenario(void) {
    REFUSE(L"P:\\config.ini", GENERIC_WRITE, OPEN_EXISTING, ERROR_ACCESS_DENIED);
    REFUSE(L"P:\\config.ini", GENERIC_READ | GENERIC_WRITE, OPEN_ALWAYS,
           ERROR_ACCESS_DENIED);
    REFUSE(L"P:\\config.ini", GENERIC_WRITE, CREATE_ALWAYS, ERROR_ACCESS_DENIED);
    REFUSE(L"P:\\config.ini", GENERIC_WRITE, TRUNCATE_EXISTING,
           ERROR_ACCESS_DENIED);
    REFUSE(L"P:\\new.txt", GENERIC_WRITE, CREATE_NEW, ERROR_ACCESS_DENIED);
    REFUSE(L"P:\\new.txt", GENERIC_READ, OPEN_ALWAYS, ERROR_ACCESS_DENIED);
    CHECK(!DeleteFileW(L"P:\\config.ini") &&
          GetLastError() == ERROR_ACCESS_DENIED);
    CHECK(!CreateDirectoryW(L"P:\\fresh", 0) &&
          GetLastError() == ERROR_ACCESS_DENIED);
    CHECK(!MoveFileExW(L"P:\\config.ini", L"P:\\renamed.ini", MOVE_REPLACE) &&
          GetLastError() == ERROR_ACCESS_DENIED);
    CHECK(!SetFileAttributesW(L"P:\\config.ini", ATTRIBUTE_NORMAL) &&
          GetLastError() == ERROR_ACCESS_DENIED);
    CONTENT(L"P:\\config.ini", "mode=package\n");
    MISSING(L"P:\\new.txt");

    CHECK(!fopen("P:\\config.ini", "r+b") && *_errno() == EACCES_VALUE);
    CHECK(!fopen("P:\\fresh.txt", "wb") && *_errno() == EACCES_VALUE);
    CHECK(_open("P:\\config.ini", 1) == -1 && *_errno() == EACCES_VALUE);
    CHECK(remove("P:\\config.ini") == -1 && *_errno() == EACCES_VALUE);
    CHECK(rename("P:\\config.ini", "P:\\renamed.ini") == -1 &&
          *_errno() == EACCES_VALUE);
    CHECK(_mkdir("P:\\fresh") == -1 && *_errno() == EACCES_VALUE);
    stream *file = fopen("P:\\config.ini", "rb");
    CHECK(file && fread(buffer, 1, 64, file) == 13);
    CHECK(same_bytes(buffer, "mode=package\n", 13));
    CHECK(fclose(file) == 0);
}

// Copy-on-write: partial writes, appends, truncation, replacement, creation and
// a mapped view, all into the overlay.
static void write_scenario(void) {
    i64 position = 0, size = 0;
    u32 read = 0;

    handle file = open_file(L"P:\\config.ini", GENERIC_READ | GENERIC_WRITE, 0,
                            OPEN_EXISTING);
    CHECK(file != INVALID_HANDLE);
    CHECK(ReadFile(file, buffer, 64, &read, 0) && read == 13);
    CHECK(same_bytes(buffer, "mode=package\n", 13));
    CHECK(SetFilePointerEx(file, 5, &position, 0) && position == 5);
    put(file, "OVERLAY");
    CHECK(FlushFileBuffers(file));
    close_file(file);
    CONTENT(L"P:\\config.ini", "mode=OVERLAY\n");

    CHECK(CreateDirectoryW(L"P:\\saves", 0));
    CHECK(!CreateDirectoryW(L"P:\\SAVES", 0) &&
          GetLastError() == ERROR_ALREADY_EXISTS);
    CHECK(!CreateDirectoryW(L"P:\\missing\\child", 0) &&
          GetLastError() == ERROR_PATH_NOT_FOUND);
    file = open_file(L"P:\\saves\\Settings.cfg", GENERIC_WRITE, 0, CREATE_ALWAYS);
    CHECK(file != INVALID_HANDLE && GetLastError() == 0);
    put(file, "volume=7\ntrailing bytes");
    CHECK(SetFilePointerEx(file, 9, &position, 0));
    CHECK(SetEndOfFile(file));
    CHECK(GetFileSizeEx(file, &size) && size == 9);
    close_file(file);

    file = open_file(L"P:\\Docs\\Readme.txt", GENERIC_WRITE, 0, OPEN_ALWAYS);
    CHECK(file != INVALID_HANDLE && GetLastError() == ERROR_ALREADY_EXISTS);
    CHECK(SetFilePointerEx(file, 0, &position, 2) && position == 7);
    put(file, "appended\n");
    close_file(file);

    file = open_file(L"P:\\scratch.dat", GENERIC_WRITE, 0, TRUNCATE_EXISTING);
    CHECK(file != INVALID_HANDLE);
    CHECK(GetFileSizeEx(file, &size) && size == 0);
    put(file, "short");
    close_file(file);

    file = open_file(L"P:\\assets\\notes.txt", GENERIC_WRITE, 0, CREATE_ALWAYS);
    CHECK(file != INVALID_HANDLE && GetLastError() == ERROR_ALREADY_EXISTS);
    put(file, "replaced");
    close_file(file);

    // A writer that changes nothing leaves the package copy in charge.
    file = open_file(L"P:\\untouched.bin", GENERIC_READ | GENERIC_WRITE, 0,
                     OPEN_EXISTING);
    CHECK(file != INVALID_HANDLE);
    CHECK(ReadFile(file, buffer, 64, &read, 0) && read == 64);
    close_file(file);

    // A change made only through a mapped view reaches the overlay too.
    file = open_file(L"P:\\mapped.src", GENERIC_READ | GENERIC_WRITE, 0,
                     OPEN_EXISTING);
    CHECK(file != INVALID_HANDLE);
    handle mapping = CreateFileMappingW(file, 0, 4, 0, 0, 0);
    CHECK(mapping);
    u8 *view = MapViewOfFile(mapping, 2, 0, 0, 0);
    CHECK(view && view[0] == 'm');
    view[0] = 'M';
    CHECK(UnmapViewOfFile(view));
    CHECK(CloseHandle(mapping));
    close_file(file);

    u32 count = list(L"P:\\*");
    CHECK(count == 10);
    CHECK(occurrences(count, L"saves") == 1);
    CHECK(occurrences(count, L"config.ini") == 1);
    count = list(L"P:\\Docs\\*");
    CHECK(count == 1 && occurrences(count, L"Readme.txt") == 1);
}

// A later session over the same overlay sees every committed change.
static void reread_scenario(void) {
    struct attribute_data data;
    u32 read = 0;

    CONTENT(L"P:\\config.ini", "mode=OVERLAY\n");
    CONTENT(L"P:\\SAVES\\settings.CFG", "volume=7\n");
    CHECK(GetFileAttributesExW(L"P:\\saves\\Settings.cfg", 0, &data));
    CHECK(data.size_low == 9);
    CONTENT(L"P:\\Docs\\Readme.txt", "readme\nappended\n");
    CONTENT(L"P:\\scratch.dat", "short");
    CONTENT(L"P:\\assets\\Notes.TXT", "replaced");

    handle file = open_file(L"P:\\mapped.src", GENERIC_READ, SHARE_READ,
                            OPEN_EXISTING);
    CHECK(file != INVALID_HANDLE);
    CHECK(ReadFile(file, buffer, 64, &read, 0) && read == 32);
    CHECK(buffer[0] == 'M' && buffer[1] == 'm' && buffer[31] == 'm');
    close_file(file);

    file = open_file(L"P:\\untouched.bin", GENERIC_READ, SHARE_READ,
                     OPEN_EXISTING);
    CHECK(file != INVALID_HANDLE);
    CHECK(ReadFile(file, buffer, 128, &read, 0) && read == 64 && buffer[63] == 'U');
    close_file(file);

    u32 count = list(L"P:\\saves\\*");
    CHECK(count == 1 && occurrences(count, L"Settings.cfg") == 1);
}

// Deletion hides a package file behind a whiteout, and a move is a copy into
// the overlay plus a whiteout.
static void delete_scenario(void) {
    CONTENT(L"P:\\doomed.txt", "doomed\n");
    CHECK(DeleteFileW(L"P:\\doomed.txt"));
    MISSING(L"P:\\doomed.txt");
    CHECK(!DeleteFileW(L"P:\\doomed.txt") &&
          GetLastError() == ERROR_FILE_NOT_FOUND);
    u32 count = list(L"P:\\*");
    CHECK(count == 8 && occurrences(count, L"doomed.txt") == 0);

    CHECK(MoveFileExW(L"P:\\moved\\from.txt", L"P:\\moved\\to.txt", 0));
    MISSING(L"P:\\moved\\from.txt");
    CONTENT(L"P:\\moved\\to.txt", "travel\n");
    create_with(L"P:\\moved\\other.txt", "other", CREATE_NEW);
    CHECK(!MoveFileExW(L"P:\\moved\\other.txt", L"P:\\moved\\to.txt", 0) &&
          GetLastError() == ERROR_ALREADY_EXISTS);
    CHECK(MoveFileExW(L"P:\\moved\\other.txt", L"P:\\moved\\to.txt",
                      MOVE_REPLACE));
    CONTENT(L"P:\\moved\\to.txt", "other");
    MISSING(L"P:\\moved\\other.txt");
    CHECK(!MoveFileExW(L"P:\\moved\\from.txt", L"P:\\moved\\again.txt", 0) &&
          GetLastError() == ERROR_FILE_NOT_FOUND);

    // A deleted name can be created again, and deleted again.
    create_with(L"P:\\doomed.txt", "reborn", CREATE_NEW);
    CONTENT(L"P:\\doomed.txt", "reborn");
    CHECK(DeleteFileW(L"P:\\doomed.txt"));
    MISSING(L"P:\\doomed.txt");
    create_with(L"P:\\temporary.bin", "t", CREATE_ALWAYS);
    CHECK(DeleteFileW(L"P:\\temporary.bin"));
    MISSING(L"P:\\temporary.bin");
}

static void after_delete_scenario(void) {
    MISSING(L"P:\\doomed.txt");
    MISSING(L"P:\\moved\\from.txt");
    MISSING(L"P:\\moved\\other.txt");
    MISSING(L"P:\\temporary.bin");
    CONTENT(L"P:\\moved\\to.txt", "other");
    u32 count = list(L"P:\\moved\\*");
    CHECK(count == 1 && occurrences(count, L"to.txt") == 1);
}

// Refusals that must leave the overlay without any file.
static void guards_scenario(void) {
    static const wchar *const escapes[] = {
        L"P:\\..\\..\\etc\\passwd",
        L"P:/../../etc/passwd",
        L"p:\\assets\\..\\..\\outside\\secret.txt",
        L"\\\\?\\P:\\..\\config.ini",
        L"P:\\.xnwhiteout-config.ini",
        L"P:\\.XNWHITEOUT-config.ini",
        L"P:\\.xnwrite-1-0.tmp",
        L"P:\\assets\\.XnWrite-9.tmp",
        L"P:\\assets\\.xnwhiteout-level.bin",
    };
    for (u32 index = 0; index < sizeof escapes / sizeof *escapes; index++) {
        REFUSE(escapes[index], GENERIC_READ, OPEN_EXISTING, ERROR_INVALID_NAME);
        REFUSE(escapes[index], GENERIC_WRITE, CREATE_ALWAYS, ERROR_INVALID_NAME);
        CHECK(GetFileAttributesW(escapes[index]) == INVALID_ATTRIBUTES &&
              GetLastError() == ERROR_INVALID_NAME);
        CHECK(!DeleteFileW(escapes[index]) &&
              GetLastError() == ERROR_INVALID_NAME);
        CHECK(!CreateDirectoryW(escapes[index], 0) &&
              GetLastError() == ERROR_INVALID_NAME);
        CHECK(!MoveFileExW(L"P:\\config.ini", escapes[index], MOVE_REPLACE) &&
              GetLastError() == ERROR_INVALID_NAME);
    }
    CHECK(!fopen("P:\\..\\escape.txt", "wb"));
    CHECK(!fopen("P:\\.xnwrite-crt.tmp", "wb"));

    // Links inside the package are never followed.
    REFUSE(L"P:\\link-out", GENERIC_READ, OPEN_EXISTING, ERROR_ACCESS_DENIED);
    REFUSE(L"P:\\link-out", GENERIC_WRITE, CREATE_ALWAYS, ERROR_ACCESS_DENIED);
    REFUSE(L"P:\\linkdir\\secret.txt", GENERIC_READ, OPEN_EXISTING,
           ERROR_ACCESS_DENIED);
    REFUSE(L"P:\\linkdir\\planted.txt", GENERIC_WRITE, CREATE_ALWAYS,
           ERROR_ACCESS_DENIED);
    CHECK(!DeleteFileW(L"P:\\link-out") && GetLastError() == ERROR_ACCESS_DENIED);
    CHECK(!fopen("P:\\link-out", "rb"));

    // Sharing between handles on one package file.
    handle first = open_file(L"P:\\config.ini", GENERIC_READ, 0, OPEN_EXISTING);
    CHECK(first != INVALID_HANDLE);
    REFUSE(L"p:\\CONFIG.INI", GENERIC_READ, OPEN_EXISTING,
           ERROR_SHARING_VIOLATION);
    CHECK(!DeleteFileW(L"P:\\config.ini") &&
          GetLastError() == ERROR_SHARING_VIOLATION);
    CHECK(!MoveFileExW(L"P:\\config.ini", L"P:\\elsewhere.ini", 0) &&
          GetLastError() == ERROR_SHARING_VIOLATION);
    close_file(first);
    first = open_file(L"P:\\config.ini", GENERIC_READ, SHARE_READ, OPEN_EXISTING);
    handle second =
        open_file(L"P:\\config.ini", GENERIC_READ, SHARE_READ, OPEN_EXISTING);
    CHECK(first != INVALID_HANDLE && second != INVALID_HANDLE);
    REFUSE(L"P:\\config.ini", GENERIC_WRITE, OPEN_EXISTING,
           ERROR_SHARING_VIOLATION);
    close_file(second);
    close_file(first);
    first = open_file(L"P:\\config.ini", GENERIC_WRITE, SHARE_READ | SHARE_WRITE,
                      OPEN_EXISTING);
    CHECK(first != INVALID_HANDLE);
    CHECK(open_file(L"P:\\config.ini", GENERIC_READ, SHARE_READ, OPEN_EXISTING) ==
              INVALID_HANDLE &&
          GetLastError() == ERROR_SHARING_VIOLATION);
    close_file(first);

    REFUSE(L"P:\\config.ini", GENERIC_WRITE, CREATE_NEW, ERROR_FILE_EXISTS);
    REFUSE(L"P:\\assets", GENERIC_READ, OPEN_EXISTING, ERROR_ACCESS_DENIED);
    REFUSE(L"P:\\nowhere\\file.txt", GENERIC_WRITE, CREATE_ALWAYS,
           ERROR_PATH_NOT_FOUND);
}

// The test fills the overlay with 240 MiB beforehand. The documented bounds are
// 64 MiB for a file and 256 MiB for the overlay.
static void bounds_scenario(void) {
    i64 position = 0, size = 0;
    u32 written = 0;
    handle file = open_file(L"P:\\extra.bin", GENERIC_READ | GENERIC_WRITE, 0,
                            CREATE_NEW);
    CHECK(file != INVALID_HANDLE);
    CHECK(SetFilePointerEx(file, 20 * MEBIBYTE, &position, 0));
    CHECK(!SetEndOfFile(file) && GetLastError() == ERROR_DISK_FULL);
    CHECK(SetFilePointerEx(file, 64 * MEBIBYTE, &position, 0));
    CHECK(!WriteFile(file, "x", 1, &written, 0) &&
          GetLastError() == ERROR_DISK_FULL);
    CHECK(GetFileSizeEx(file, &size) && size == 0);
    CHECK(SetFilePointerEx(file, MEBIBYTE, &position, 0));
    CHECK(SetEndOfFile(file));
    CHECK(GetFileSizeEx(file, &size) && size == MEBIBYTE);
    close_file(file);
}

// Open writable files fill the 512-file content cache. A handle on a file the
// cache had to drop still answers for its size, and reading it fails until
// there is room again.
static void crowded_scenario(void) {
    static handle writers[512];
    static wchar name[] = L"P:\\many\\f000";
    struct handle_information information;
    i64 size = 0, position = 0;
    u32 read = 0;

    handle reader = open_file(L"P:\\assets\\level.bin", GENERIC_READ, SHARE_READ,
                              OPEN_EXISTING);
    CHECK(reader != INVALID_HANDLE);
    CHECK(CreateDirectoryW(L"P:\\many", 0));
    for (u32 index = 0; index < 512; index++) {
        name[9] = (wchar)('0' + index / 100);
        name[10] = (wchar)('0' + index / 10 % 10);
        name[11] = (wchar)('0' + index % 10);
        writers[index] = open_file(name, GENERIC_WRITE, 0, CREATE_NEW);
        CHECK(writers[index] != INVALID_HANDLE);
    }

    CHECK(!ReadFile(reader, buffer, 16, &read, 0) &&
          GetLastError() == ERROR_NOT_ENOUGH_MEMORY);
    CHECK(GetFileSize(reader, 0) == LEVEL_BYTES);
    CHECK(GetFileSizeEx(reader, &size) && size == LEVEL_BYTES);
    CHECK(GetFileInformationByHandle(reader, &information) &&
          information.size_low == LEVEL_BYTES);
    CHECK(SetFilePointerEx(reader, -1, &position, 2) &&
          position == LEVEL_BYTES - 1);
    int high = -1;
    CHECK(SetFilePointer(reader, -2, &high, 2) == LEVEL_BYTES - 2 && high == 0);

    close_file(writers[0]);
    CHECK(ReadFile(reader, buffer, 16, &read, 0) && read == 2);
    CHECK(buffer[0] == level_byte(LEVEL_BYTES - 2));
    for (u32 index = 1; index < 512; index++)
        close_file(writers[index]);
    close_file(reader);
}

// The C runtime reaches the same drive.
static void crt_scenario(void) {
    struct stat64 status;

    stream *file = fopen("P:\\crt\\read.txt", "rb");
    CHECK(file && fread(buffer, 1, 64, file) == 11);
    CHECK(same_bytes(buffer, "alpha\nbeta\n", 11));
    CHECK(fseek(file, 6, 0) == 0 && ftell(file) == 6);
    CHECK(fread(buffer, 1, 4, file) == 4 && same_bytes(buffer, "beta", 4));
    CHECK(fclose(file) == 0);

    file = _wfopen(L"P:/crt/Made.txt", L"wb");
    CHECK(file && fwrite("crt-made", 1, 8, file) == 8);
    CHECK(fclose(file) == 0);
    CHECK(_wstat64(L"P:\\crt\\made.txt", &status) == 0);
    CHECK(status.size == 8 && (status.mode & 0x8000));
    CHECK(_wstat64(L"P:\\crt", &status) == 0 && (status.mode & 0x4000));
    CONTENT(L"P:\\crt\\made.txt", "crt-made");

    int descriptor = _open("P:\\crt\\read.txt", 0x8002);
    CHECK(descriptor >= 3);
    CHECK(_read(descriptor, buffer, 5) == 5);
    CHECK(_write(descriptor, "+", 1) == 1);
    CHECK(_commit(descriptor) == 0);
    CHECK(_close(descriptor) == 0);
    CONTENT(L"P:\\crt\\read.txt", "alpha+beta\n");

    CHECK(rename("P:\\crt\\read.txt", "P:\\config.ini") == -1 &&
          *_errno() == EEXIST_VALUE);
    CHECK(rename("P:\\crt\\Made.txt", "P:\\crt\\renamed.txt") == 0);
    CHECK(_wstat64(L"P:\\crt\\made.txt", &status) == -1 &&
          *_errno() == ENOENT_VALUE);
    CHECK(_waccess(L"P:\\crt\\renamed.txt", 0) == 0);

    CHECK(_mkdir("P:\\crt\\Folder") == 0);
    CHECK(_mkdir("P:\\crt\\folder") == -1 && *_errno() == EEXIST_VALUE);
    CHECK(remove("P:\\crt\\renamed.txt") == 0);
    CHECK(_waccess(L"P:\\crt\\renamed.txt", 0) == -1 && *_errno() == ENOENT_VALUE);
    CHECK(remove("P:\\crt\\renamed.txt") == -1 && *_errno() == ENOENT_VALUE);
    CHECK(_wunlink(L"P:\\config.ini") == 0);
    CHECK(!fopen("P:\\config.ini", "rb") && *_errno() == ENOENT_VALUE);
    MISSING(L"P:\\config.ini");
}

// Without a mount nothing changes: the file services and the C runtime read
// another drive letter as the synthetic drive.
static void unmounted_scenario(void) {
    create_with(L"C:\\plain.txt", "plain", CREATE_ALWAYS);
    CONTENT(L"P:\\plain.txt", "plain");
    REFUSE(L"P:\\config.ini", GENERIC_READ, OPEN_EXISTING, ERROR_FILE_NOT_FOUND);
    create_with(L"P:\\new.txt", "new", CREATE_ALWAYS);
    CONTENT(L"C:\\new.txt", "new");
    stream *file = fopen("P:\\new.txt", "rb");
    CHECK(file && fread(buffer, 1, 64, file) == 3 && same_bytes(buffer, "new", 3));
    CHECK(fclose(file) == 0);
}

// Services without a package drive route refuse its names. None of them may act
// on the synthetic drive instead.
static void unrouted_scenario(void) {
    static wchar full[128];

    create_with(L"C:\\config.ini", "synthetic", CREATE_ALWAYS);
    create_with(L"C:\\source.txt", "source", CREATE_ALWAYS);
    CHECK(CreateDirectoryW(L"C:\\assets", 0));
    CHECK(!CopyFileW(L"P:\\config.ini", L"C:\\copy.txt", 0));
    MISSING(L"C:\\copy.txt");
    CHECK(!CopyFileW(L"C:\\source.txt", L"P:\\config.ini", 0));
    CONTENT(L"C:\\config.ini", "synthetic");
    CHECK(!CreateHardLinkW(L"C:\\linked.txt", L"P:\\config.ini", 0));
    MISSING(L"C:\\linked.txt");
    CHECK(!RemoveDirectoryW(L"P:\\assets") &&
          GetLastError() == ERROR_NOT_SUPPORTED);
    CHECK(GetFileAttributesW(L"C:\\assets") == ATTRIBUTE_DIRECTORY);
    CHECK(_chdir("P:\\assets") == -1 && *_errno() == ENOENT_VALUE);
    CONTENT(L"source.txt", "source");

    // A full path stays on the drive it names.
    u32 length = GetFullPathNameW(L"P:\\assets\\..\\config.ini", 128, full, 0);
    CHECK(length == 13 && (full[0] | 32) == 'p');
    CONTENT(full, "mode=package\n");
}

// Exit with a written handle still open: process exit closes it.
static void leave_open_scenario(void) {
    handle file = open_file(L"P:\\left-open.txt", GENERIC_WRITE, 0, CREATE_NEW);
    CHECK(file != INVALID_HANDLE);
    put(file, "left open");
}

// Write, then run until the instruction budget stops the guest. Only the
// host's synchronization can commit the content.
static void interrupted_scenario(void) {
    leave_open_scenario();
    for (;;)
        GetLastError();
}

void entry(void) {
    static const struct {
        const char *name;
        void (*run)(void);
    } scenarios[] = {
        {"read", read_scenario},
        {"deny", deny_scenario},
        {"write", write_scenario},
        {"reread", reread_scenario},
        {"delete", delete_scenario},
        {"after-delete", after_delete_scenario},
        {"guards", guards_scenario},
        {"bounds", bounds_scenario},
        {"crowded", crowded_scenario},
        {"crt", crt_scenario},
        {"unmounted", unmounted_scenario},
        {"unrouted", unrouted_scenario},
        {"leave-open", leave_open_scenario},
        {"interrupted", interrupted_scenario},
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
