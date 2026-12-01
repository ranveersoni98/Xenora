// SPDX-License-Identifier: GPL-3.0-or-later

// Original freestanding Win64 storage witnesses. Public declarations follow
// Microsoft's documented Win32 fileapi.h, handleapi.h, minwinbase.h,
// errhandlingapi.h and processthreadsapi.h contracts. Separate CASE values
// ensure a missing large-file feature cannot conceal an enumeration result.
// Public references:
// https://github.com/MicrosoftDocs/sdk-api/blob/docs/sdk-api-src/content/fileapi/nf-fileapi-setfilepointerex.md
// https://github.com/MicrosoftDocs/sdk-api/blob/docs/sdk-api-src/content/minwinbase/ns-minwinbase-win32_find_dataw.md
// https://github.com/MicrosoftDocs/win32/blob/docs/desktop-src/FileIO/file-buffering.md

typedef unsigned char BYTE;
typedef unsigned short WORD;
typedef unsigned int DWORD;
typedef int BOOL;
typedef __WCHAR_TYPE__ WCHAR;
typedef void *HANDLE;

typedef union {
    struct {
        DWORD low;
        int high;
    } parts;
    long long quad;
} LARGE_INTEGER;

_Static_assert(sizeof(DWORD) == 4 && sizeof(BOOL) == 4, "Win64 DWORD/BOOL");
_Static_assert(sizeof(WCHAR) == 2 && sizeof(HANDLE) == 8, "Win64 WCHAR/HANDLE");
_Static_assert(sizeof(LARGE_INTEGER) == 8, "Win64 LARGE_INTEGER");

#define WINAPI __declspec(dllimport)
#define INVALID_HANDLE ((HANDLE)(~0ULL))
#define GENERIC_READ 0x80000000u
#define GENERIC_WRITE 0x40000000u
#define CREATE_ALWAYS 2u
#define OPEN_EXISTING 3u
#define FILE_ATTRIBUTE_NORMAL 0x80u
#define FILE_ATTRIBUTE_DIRECTORY 0x10u
#define FILE_FLAG_NO_BUFFERING 0x20000000u
#define FILE_BEGIN 0u
#define ERROR_FILE_NOT_FOUND 2u
#define ERROR_NO_MORE_FILES 18u
#define ERROR_INVALID_PARAMETER 87u

WINAPI HANDLE CreateFileW(const WCHAR *, DWORD, DWORD, void *, DWORD, DWORD, HANDLE);
WINAPI BOOL ReadFile(HANDLE, void *, DWORD, DWORD *, void *);
WINAPI BOOL WriteFile(HANDLE, const void *, DWORD, DWORD *, void *);
WINAPI BOOL SetFilePointerEx(HANDLE, LARGE_INTEGER, LARGE_INTEGER *, DWORD);
WINAPI BOOL GetFileSizeEx(HANDLE, LARGE_INTEGER *);
WINAPI BOOL CloseHandle(HANDLE);
WINAPI DWORD GetLastError(void);
WINAPI BOOL GetDiskFreeSpaceW(const WCHAR *, DWORD *, DWORD *, DWORD *, DWORD *);
WINAPI BOOL CreateDirectoryW(const WCHAR *, void *);
WINAPI __declspec(noreturn) void ExitProcess(DWORD);

typedef struct {
    DWORD low;
    DWORD high;
} FILETIME;

typedef struct {
    DWORD attributes;
    FILETIME creation;
    FILETIME access;
    FILETIME write;
    DWORD size_high;
    DWORD size_low;
    DWORD reserved0;
    DWORD reserved1;
    WCHAR name[260];
    WCHAR alternate_name[14];
} WIN32_FIND_DATAW;

_Static_assert(sizeof(FILETIME) == 8 && sizeof(WIN32_FIND_DATAW) == 592,
               "Win64 FINDFILE data layout");

WINAPI HANDLE FindFirstFileW(const WCHAR *, WIN32_FIND_DATAW *);
WINAPI BOOL FindNextFileW(HANDLE, WIN32_FIND_DATAW *);
WINAPI BOOL FindClose(HANDLE);

#ifndef CASE
#error "Select storage witness CASE=0, 1, 2 or 3"
#endif

static void require(BOOL condition, DWORD diagnostic) {
    if (!condition)
        ExitProcess(diagnostic);
}

#if CASE == 0 || CASE == 1 || CASE == 2
static BOOL seek(HANDLE file, long long offset, LARGE_INTEGER *actual) {
    LARGE_INTEGER distance;
    distance.quad = offset;
    return SetFilePointerEx(file, distance, actual, FILE_BEGIN);
}
#endif

#if CASE == 0

// Ordinary-file positive control. Every operation below uses a small file.
static void run(void) {
    static const WCHAR path[] = L"C:\\xenora-storage-control.bin";
    static const BYTE original[] = {1, 0, 255, 128, 42, 9, 173};
    HANDLE file = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, 0,
                              CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, 0);
    require(file != INVALID_HANDLE, 10);
    DWORD count;
    require(WriteFile(file, original, sizeof(original), &count, 0) &&
                count == sizeof(original),
            11);
    LARGE_INTEGER size;
    require(GetFileSizeEx(file, &size) && size.quad == sizeof(original), 12);
    LARGE_INTEGER actual;
    require(seek(file, 2, &actual) && actual.quad == 2, 13);
    BYTE result[8];
    require(ReadFile(file, result, sizeof(result), &count, 0) && count == 5, 14);
    for (DWORD i = 0; i < count; ++i)
        require(result[i] == original[2 + i], 15);
    require(ReadFile(file, result, sizeof(result), &count, 0) && count == 0, 16);
    require(CloseHandle(file), 17);
}

#elif CASE == 1

// SetFilePointerEx documents zero initialization of the intervening bytes
// when a write extends the file past its previous end. This test checks the
// logical extent, reopen, gap and partial-read behavior. Physical sparse
// allocation is outside the guest witness; no FSCTL_SET_SPARSE is required.
static void run(void) {
    static const WCHAR path[] = L"C:\\xenora-storage-sparse.bin";
    static const BYTE prefix[] = {0x19, 0x80, 0x00, 0xff};
    static const BYTE marker[] = {0xfe, 0x00, 0x80, 0x61, 0x42, 0x00, 0x99, 0xff};
    const long long offset = 0x100001234LL;
    HANDLE file = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, 0,
                              CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, 0);
    require(file != INVALID_HANDLE, 20);
    DWORD count;
    require(WriteFile(file, prefix, sizeof(prefix), &count, 0) &&
                count == sizeof(prefix),
            21);
    LARGE_INTEGER actual;
    require(seek(file, offset, &actual) && actual.quad == offset, 22);
    require(WriteFile(file, marker, sizeof(marker), &count, 0) &&
                count == sizeof(marker),
            23);
    LARGE_INTEGER size;
    require(GetFileSizeEx(file, &size) && size.quad == offset + sizeof(marker), 24);
    require(CloseHandle(file), 25);

    file = CreateFileW(path, GENERIC_READ, 0, 0, OPEN_EXISTING,
                       FILE_ATTRIBUTE_NORMAL, 0);
    require(file != INVALID_HANDLE, 26);
    require(GetFileSizeEx(file, &size) && size.quad == offset + sizeof(marker), 27);
    BYTE received[16];
    require(ReadFile(file, received, sizeof(prefix), &count, 0) &&
                count == sizeof(prefix),
            28);
    for (DWORD i = 0; i < count; ++i)
        require(received[i] == prefix[i], 29);

    require(seek(file, offset - 3, &actual) && actual.quad == offset - 3, 30);
    require(ReadFile(file, received, 6, &count, 0) && count == 6, 31);
    require(received[0] == 0 && received[1] == 0 && received[2] == 0, 32);
    for (DWORD i = 0; i < 3; ++i)
        require(received[i + 3] == marker[i], 33);

    require(seek(file, offset + 6, &actual) && actual.quad == offset + 6, 34);
    require(ReadFile(file, received, sizeof(received), &count, 0) && count == 2 &&
                received[0] == marker[6] && received[1] == marker[7],
            35);
    require(ReadFile(file, received, sizeof(received), &count, 0) && count == 0, 36);
    require(CloseHandle(file), 37);
}

#elif CASE == 2

// The buffer address is page aligned. The transfer size and file position
// must be multiples of the volume's reported logical sector size.
__declspec(align(4096)) static BYTE buffer[8192];

static BYTE pattern(DWORD position, DWORD sector_size) {
    DWORD within = position % sector_size;
    DWORD sector = position / sector_size;
    return (BYTE)(within * 17u + (within >> 4)) ^ (BYTE)(sector * 0x5bu);
}

static void run(void) {
    static const WCHAR path[] = L"C:\\xenora-storage-unbuffered.bin";
    DWORD sectors_per_cluster, sector_size, free_clusters, total_clusters;
    require(GetDiskFreeSpaceW(L"C:\\", &sectors_per_cluster, &sector_size,
                              &free_clusters, &total_clusters),
            40);
    require(sector_size >= 2 && sector_size <= 4096 &&
                (sector_size & (sector_size - 1u)) == 0 &&
                ((unsigned long long)buffer & (sector_size - 1u)) == 0,
            41);

    HANDLE file = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, 0,
                              CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, 0);
    require(file != INVALID_HANDLE, 42);
    for (DWORD i = 0; i < sector_size * 2u; ++i)
        buffer[i] = pattern(i, sector_size);
    DWORD count;
    require(WriteFile(file, buffer, sector_size * 2u, &count, 0) &&
                count == sector_size * 2u,
            43);
    require(CloseHandle(file), 44);

    file = CreateFileW(path, GENERIC_READ, 0, 0, OPEN_EXISTING,
                       FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING, 0);
    require(file != INVALID_HANDLE, 45);
    LARGE_INTEGER position;
    require(seek(file, sector_size, &position) && position.quad == sector_size, 46);
    require(ReadFile(file, buffer, sector_size, &count, 0) && count == sector_size, 47);
    for (DWORD i = 0; i < sector_size; ++i)
        require(buffer[i] == pattern(sector_size + i, sector_size), 48);

    require(!seek(file, 1, &position) && GetLastError() == ERROR_INVALID_PARAMETER, 49);
    require(seek(file, 0, &position) && position.quad == 0, 50);
    require(!ReadFile(file, buffer, sector_size - 1u, &count, 0) &&
                GetLastError() == ERROR_INVALID_PARAMETER,
            51);

    // Reestablish a valid aligned position after the rejected operations.
    require(seek(file, 0, &position) && position.quad == 0, 52);
    require(ReadFile(file, buffer, sector_size, &count, 0) && count == sector_size, 53);
    for (DWORD i = 0; i < sector_size; ++i)
        require(buffer[i] == pattern(i, sector_size), 54);
    require(CloseHandle(file), 55);
}

#elif CASE == 3

// Original tree with files at three depths and an empty leaf directory.
// Enumerate by walking each actual directory returned by FindFirst/Next,
// excluding only the conventional "." and ".." entries. Reject unknown
// nodes, duplicate nodes, wrong types and incomplete recursive coverage.
static const WCHAR root[] = L"C:\\xenora-storage-tree";
static const WCHAR *const names[] = {
    L"C:\\xenora-storage-tree\\root.bin",
    L"C:\\xenora-storage-tree\\alpha",
    L"C:\\xenora-storage-tree\\alpha\\alpha.bin",
    L"C:\\xenora-storage-tree\\alpha\\beta",
    L"C:\\xenora-storage-tree\\alpha\\beta\\leaf.bin",
    L"C:\\xenora-storage-tree\\alpha\\beta\\empty",
};
static const BYTE directory_node[] = {0, 1, 0, 1, 0, 1};
#define NODE_COUNT ((DWORD)(sizeof(names) / sizeof(names[0])))

static BOOL equals(const WCHAR *left, const WCHAR *right) {
    while (*left == *right) {
        if (*left == 0)
            return 1;
        ++left;
        ++right;
    }
    return 0;
}

static DWORD length(const WCHAR *path) {
    DWORD n = 0;
    while (path[n] != 0)
        ++n;
    return n;
}

static void make_file(const WCHAR *path) {
    static const BYTE data = 0xa1;
    HANDLE file = CreateFileW(path, GENERIC_WRITE, 0, 0, CREATE_ALWAYS,
                              FILE_ATTRIBUTE_NORMAL, 0);
    require(file != INVALID_HANDLE, 61);
    DWORD count;
    require(WriteFile(file, &data, 1, &count, 0) && count == 1, 62);
    require(CloseHandle(file), 63);
}

static void walk(WCHAR *path, DWORD depth, DWORD *seen) {
    require(depth <= 3, 64);
    DWORD parent_len = length(path);
    require(parent_len + 2u < 260u, 65);
    path[parent_len] = L'\\';
    path[parent_len + 1] = L'*';
    path[parent_len + 2] = 0;
    WIN32_FIND_DATAW data;
    HANDLE search = FindFirstFileW(path, &data);
    path[parent_len] = 0;
    if (search == INVALID_HANDLE) {
        DWORD error = GetLastError();
        // An implementation can return "."/".." in an empty directory,
        // or report no matching entries from FindFirstFileW.
        require(equals(path, names[5]) && error == ERROR_FILE_NOT_FOUND, 66);
        return;
    }

    DWORD entries = 0;
    do {
        require(++entries <= NODE_COUNT + 2u, 76);
        if (equals(data.name, L".") || equals(data.name, L".."))
            continue;
        DWORD i = 0;
        path[parent_len] = L'\\';
        while (i < 260u && data.name[i] != 0) {
            require(parent_len + 1u + i < 259u, 67);
            path[parent_len + 1u + i] = data.name[i];
            ++i;
        }
        require(i != 0 && i < 260u, 68);
        path[parent_len + 1u + i] = 0;

        DWORD index = 0;
        while (index < NODE_COUNT && !equals(path, names[index]))
            ++index;
        require(index < NODE_COUNT, 69);
        DWORD bit = 1u << index;
        require((*seen & bit) == 0, 70);
        *seen |= bit;
        BOOL is_directory = (data.attributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
        require(is_directory == directory_node[index], 71);
        if (is_directory)
            walk(path, depth + 1u, seen);
        else
            require(data.size_high == 0 && data.size_low == 1, 72);
        path[parent_len] = 0;
    } while (FindNextFileW(search, &data));

    require(GetLastError() == ERROR_NO_MORE_FILES, 73);
    require(FindClose(search), 74);
}

static void run(void) {
    require(CreateDirectoryW(root, 0), 60);
    for (DWORD i = 0; i < NODE_COUNT; ++i) {
        if (directory_node[i])
            require(CreateDirectoryW(names[i], 0), 60);
        else
            make_file(names[i]);
    }
    WCHAR path[260];
    DWORD root_len = length(root);
    for (DWORD i = 0; i <= root_len; ++i)
        path[i] = root[i];
    DWORD seen = 0;
    walk(path, 0, &seen);
    require(seen == (1u << NODE_COUNT) - 1u, 75);
}

#else
#error "CASE must be 0, 1, 2 or 3"
#endif

void entry(void) {
    run();
    ExitProcess(0);
}
