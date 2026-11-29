// SPDX-License-Identifier: GPL-3.0-or-later
//
// engine.dll of the V4 application: the lifecycle journal, with its own TLS
// callback and DllMain.

typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT __declspec(dllimport)
#define EXPORT __declspec(dllexport)

IMPORT u64 CreateFileW(const u16 *path, u32 access, u32 share, void *security, u32 disposition,
                       u32 flags, u64 template_file);
IMPORT int SetFilePointerEx(u64 file, long long distance, u64 *position, u32 origin);
IMPORT int WriteFile(u64 file, const void *bytes, u32 size, u32 *written, void *overlapped);
IMPORT int CloseHandle(u64 handle);

EXPORT void EngineLog(const char *line) {
    static const u16 path[] = {'C', ':', '\\', 'v', '4', '.', 't', 'x', 't', 0};
    char buffer[96];
    u32 length = 0;
    while (line[length] && length < 94) {
        buffer[length] = line[length];
        ++length;
    }
    buffer[length++] = '\n';
    const u64 file = CreateFileW(path, 0x40000000u, 0, 0, 4, 0, 0);
    if (file == ~0ull) return;
    u32 written = 0;
    SetFilePointerEx(file, 0, 0, 2);
    WriteFile(file, buffer, length, &written, 0);
    CloseHandle(file);
}

__declspec(allocate(".data")) static u32 tls_template[2] = {0x454e474eu, 0};
static u32 tls_index;
static void tls_callback(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) EngineLog("engine:tls-attach");
    if (reason == 0) EngineLog("engine:tls-detach");
}
__declspec(allocate(".data")) static void *tls_callbacks[2] = {(void *)tls_callback, 0};
struct tls_directory {
    u64 start, end, index, callbacks;
    u32 zero_fill, characteristics;
};
#pragma section(".rdata$T", read)
__declspec(allocate(".rdata$T")) const struct tls_directory _tls_used = {
    (u64)tls_template, (u64)(tls_template + 2), (u64)&tls_index, (u64)tls_callbacks, 0, 0};

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) EngineLog("engine:attach");
    if (reason == 0) EngineLog("engine:detach");
    return 1;
}
