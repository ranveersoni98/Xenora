// SPDX-License-Identifier: GPL-3.0-or-later
// Original cabinet.dll Compression API and Cabinet reader witness. It uses no
// CRT and reports progress through the process exit code.

typedef unsigned long long u64;
typedef unsigned int u32;
typedef unsigned short u16;
typedef unsigned char u8;
typedef int i32;
typedef u64 SIZE_T;
typedef void *PVOID;
typedef const void *LPCVOID;
typedef void *HANDLE;
typedef u64 COMPRESSOR_HANDLE;
typedef u64 DECOMPRESSOR_HANDLE;
typedef u64 HFDI;
typedef i32 BOOL;
typedef u32 DWORD;
typedef u16 USHORT;
typedef i32 LONG;

#define TRUE 1
#define FALSE 0
#define INFINITE_CHECK 0xffffffffu
#define GENERIC_READ 0x80000000u
#define GENERIC_WRITE 0x40000000u
#define CREATE_ALWAYS 2u
#define OPEN_EXISTING 3u
#define FILE_ATTRIBUTE_NORMAL 0x80u
#define ERROR_INSUFFICIENT_BUFFER 122u

#define COMPRESS_ALGORITHM_MSZIP 2u
#define COMPRESS_ALGORITHM_XPRESS 3u
#define COMPRESS_ALGORITHM_XPRESS_HUFF 4u
#define COMPRESS_ALGORITHM_LZMS 5u
#define COMPRESS_INFORMATION_CLASS_BLOCK_SIZE 1u
#define COMPRESS_INFORMATION_CLASS_LEVEL 2u

__declspec(dllimport) BOOL __stdcall CreateCompressor(DWORD, PVOID, COMPRESSOR_HANDLE *);
__declspec(dllimport) BOOL __stdcall SetCompressorInformation(COMPRESSOR_HANDLE, DWORD, LPCVOID, SIZE_T);
__declspec(dllimport) BOOL __stdcall QueryCompressorInformation(COMPRESSOR_HANDLE, DWORD, PVOID, SIZE_T);
__declspec(dllimport) BOOL __stdcall Compress(COMPRESSOR_HANDLE, LPCVOID, SIZE_T, PVOID, SIZE_T, SIZE_T *);
__declspec(dllimport) BOOL __stdcall ResetCompressor(COMPRESSOR_HANDLE);
__declspec(dllimport) BOOL __stdcall CloseCompressor(COMPRESSOR_HANDLE);
__declspec(dllimport) BOOL __stdcall CreateDecompressor(DWORD, PVOID, DECOMPRESSOR_HANDLE *);
__declspec(dllimport) BOOL __stdcall SetDecompressorInformation(DECOMPRESSOR_HANDLE, DWORD, LPCVOID, SIZE_T);
__declspec(dllimport) BOOL __stdcall QueryDecompressorInformation(DECOMPRESSOR_HANDLE, DWORD, PVOID, SIZE_T);
__declspec(dllimport) BOOL __stdcall Decompress(DECOMPRESSOR_HANDLE, LPCVOID, SIZE_T, PVOID, SIZE_T, SIZE_T *);
__declspec(dllimport) BOOL __stdcall ResetDecompressor(DECOMPRESSOR_HANDLE);
__declspec(dllimport) BOOL __stdcall CloseDecompressor(DECOMPRESSOR_HANDLE);
__declspec(dllimport) HFDI __stdcall FDICreate(PVOID, PVOID, PVOID, PVOID, PVOID, PVOID, PVOID, i32, PVOID);
__declspec(dllimport) BOOL __stdcall FDIIsCabinet(HFDI, HANDLE, PVOID);
__declspec(dllimport) BOOL __stdcall FDICopy(HFDI, const char *, const char *, i32, PVOID, PVOID, PVOID);
__declspec(dllimport) BOOL __stdcall FDIDestroy(HFDI);

__declspec(dllimport) HANDLE __stdcall CreateFileA(const char *, DWORD, DWORD, PVOID, DWORD, DWORD, HANDLE);
__declspec(dllimport) BOOL __stdcall WriteFile(HANDLE, LPCVOID, DWORD, DWORD *, PVOID);
__declspec(dllimport) BOOL __stdcall ReadFile(HANDLE, PVOID, DWORD, DWORD *, PVOID);
__declspec(dllimport) BOOL __stdcall CloseHandle(HANDLE);
__declspec(dllimport) BOOL __stdcall CreateDirectoryA(const char *, PVOID);
__declspec(dllimport) DWORD __stdcall GetLastError(void);
__declspec(dllimport) void __stdcall ExitProcess(u32);

#include "sample_cab.h"

static unsigned char input_data[2048];
static unsigned char compressed_data[4096];
static unsigned char output_data[2048];
static unsigned char file_data[128];
static const char first_text[] = "first cabinet file\n";
static const char second_text[] = "second cabinet file: deterministic payload\n";

static unsigned int length_of(const char *s) {
    unsigned int n = 0;
    while (s[n]) n++;
    return n;
}

static int same_bytes(const unsigned char *a, const unsigned char *b, unsigned int n) {
    for (unsigned int i = 0; i < n; i++) {
        if (a[i] != b[i]) return 0;
    }
    return 1;
}

static void exit_code(unsigned int code) {
    ExitProcess(code);
    for (;;) {}
}

static int notify_never_called(void *notification) {
    (void)notification;
    return 0;
}

static unsigned int exercise_algorithm(DWORD algorithm) {
    COMPRESSOR_HANDLE compressor = 0;
    DECOMPRESSOR_HANDLE decompressor = 0;
    SIZE_T needed = 0;
    SIZE_T produced = 0;
    DWORD level = 1;
    DWORD queried = 0;

    if (!CreateCompressor(algorithm, 0, &compressor) || compressor == 0) return 10;
    if (algorithm == COMPRESS_ALGORITHM_XPRESS || algorithm == COMPRESS_ALGORITHM_XPRESS_HUFF) {
        if (!SetCompressorInformation(compressor, COMPRESS_INFORMATION_CLASS_LEVEL, &level, sizeof(level))) return 11;
        if (!QueryCompressorInformation(compressor, COMPRESS_INFORMATION_CLASS_LEVEL, &queried, sizeof(queried)) || queried != 1) return 12;
    }
    if (algorithm == COMPRESS_ALGORITHM_LZMS) {
        DWORD block = 65536;
        if (!SetCompressorInformation(compressor, COMPRESS_INFORMATION_CLASS_BLOCK_SIZE, &block, sizeof(block))) return 13;
        if (!QueryCompressorInformation(compressor, COMPRESS_INFORMATION_CLASS_BLOCK_SIZE, &queried, sizeof(queried)) || queried != 65536) return 14;
    }

    needed = 0;
    if (Compress(compressor, input_data, sizeof(input_data), 0, 0, &needed)) return 15;
    if (GetLastError() != ERROR_INSUFFICIENT_BUFFER || needed == 0 || needed > sizeof(compressed_data)) return 16;
    if (!Compress(compressor, input_data, sizeof(input_data), compressed_data, sizeof(compressed_data), &produced)) return 17;
    if (produced == 0 || produced > sizeof(compressed_data)) return 18;

    if (!CreateDecompressor(algorithm, 0, &decompressor) || decompressor == 0) return 19;
    needed = 0;
    if (Decompress(decompressor, compressed_data, produced, 0, 0, &needed)) return 20;
    if (GetLastError() != ERROR_INSUFFICIENT_BUFFER || needed != sizeof(input_data)) return 21;
    for (unsigned int i = 0; i < sizeof(output_data); i++) output_data[i] = 0xa5;
    if (!Decompress(decompressor, compressed_data, produced, output_data, sizeof(output_data), &needed)) return 22;
    if (needed != sizeof(input_data) || !same_bytes(output_data, input_data, sizeof(input_data))) return 23;

    compressed_data[6] ^= 1;
    needed = 0;
    if (Decompress(decompressor, compressed_data, produced, output_data, sizeof(output_data), &needed)) return 24;
    compressed_data[6] ^= 1;

    if (!ResetCompressor(compressor) || !ResetDecompressor(decompressor)) return 25;
    if (!CloseCompressor(compressor) || !CloseDecompressor(decompressor)) return 26;
    if (CloseCompressor(compressor) || CloseDecompressor(decompressor)) return 27;
    return 0;
}

static unsigned int exercise_cabinet(void) {
    DWORD written = 0;
    DWORD count = 0;
    HANDLE file;
    HFDI fdi;
    unsigned char info[16];

    if (!CreateDirectoryA("C:\\xencab", 0) && GetLastError() != 183) return 40;
    file = CreateFileA("C:\\xencab\\sample.cab", GENERIC_WRITE, 0, 0, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, 0);
    if (file == (HANDLE)(u64)0xffffffffffffffffull) return 41;
    if (!WriteFile(file, SAMPLE_CAB, SAMPLE_CAB_SIZE, &written, 0) || written != SAMPLE_CAB_SIZE) return 42;
    if (!CloseHandle(file)) return 43;

    fdi = FDICreate(0, 0, 0, 0, 0, 0, 0, -1, 0);
    if (fdi == 0) return 44;
    file = CreateFileA("C:\\xencab\\sample.cab", GENERIC_READ, 0, 0, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, 0);
    if (file == (HANDLE)(u64)0xffffffffffffffffull) return 45;
    for (unsigned int i = 0; i < sizeof(info); i++) info[i] = 0;
    if (!FDIIsCabinet(fdi, file, info)) return 46;
    if (*(u32 *)(info + 0) != SAMPLE_CAB_SIZE || *(u16 *)(info + 6) != 2) return 47;
    if (!CloseHandle(file)) return 48;

    if (!FDICopy(fdi, "sample.cab", "C:\\xencab", 0, (PVOID)notify_never_called, 0, 0)) return 49;

    file = CreateFileA("C:\\xencab\\one.txt", GENERIC_READ, 0, 0, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, 0);
    if (file == (HANDLE)(u64)0xffffffffffffffffull) return 50;
    if (!ReadFile(file, file_data, sizeof(file_data), &count, 0)) return 51;
    if (!same_bytes(file_data, (const unsigned char *)first_text, length_of(first_text))) return 52;
    if (!CloseHandle(file)) return 53;

    file = CreateFileA("C:\\xencab\\two.txt", GENERIC_READ, 0, 0, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, 0);
    if (file == (HANDLE)(u64)0xffffffffffffffffull) return 54;
    if (!ReadFile(file, file_data, sizeof(file_data), &count, 0)) return 55;
    if (!same_bytes(file_data, (const unsigned char *)second_text, length_of(second_text))) return 56;
    if (!CloseHandle(file)) return 57;
    if (!FDIDestroy(fdi) || FDIDestroy(fdi)) return 58;
    return 0;
}

void entry(void) {
    for (unsigned int i = 0; i < sizeof(input_data); i++) {
        input_data[i] = (unsigned char)((i * 37u + (i / 11u)) & 0xffu);
    }
    static const DWORD algorithms[4] = {
        COMPRESS_ALGORITHM_MSZIP,
        COMPRESS_ALGORITHM_XPRESS,
        COMPRESS_ALGORITHM_XPRESS_HUFF,
        COMPRESS_ALGORITHM_LZMS,
    };
    for (unsigned int i = 0; i < 4; i++) {
        unsigned int code = exercise_algorithm(algorithms[i]);
        if (code) exit_code(code);
    }
    unsigned int cabinet = exercise_cabinet();
    exit_code(cabinet);
}
