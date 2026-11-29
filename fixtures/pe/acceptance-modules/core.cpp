// SPDX-License-Identifier: GPL-3.0-or-later
//
// core.dll: the leaf provider. It appends every lifecycle step to a guest file
// and owns the shared heap allocations, counting the live ones.

#define BUILDING_CORE
#include "runtime.h"

IMPORT u64 CreateFileW(const u16 *path, u32 access, u32 share, void *security, u32 disposition,
                       u32 flags, u64 template_file);
IMPORT int SetFilePointerEx(u64 file, long long distance, u64 *position, u32 origin);
IMPORT int WriteFile(u64 file, const void *bytes, u32 size, u32 *written, void *overlapped);
IMPORT int CloseHandle(u64 handle);
IMPORT u64 GetProcessHeap(void);
IMPORT void *HeapAlloc(u64 heap, u32 flags, u64 bytes);
IMPORT int HeapFree(u64 heap, u32 flags, void *block);

static const u16 journal[] = {'C', ':', '\\', 'v', '2', '.', 't', 'x', 't', 0};
static u32 live;

EXPORT void XcLog(const char *line) {
    char buffer[64];
    u32 length = 0;
    while (line[length] && length < 62) {
        buffer[length] = line[length];
        ++length;
    }
    buffer[length++] = '\n';
    // OPEN_ALWAYS, then append.
    u64 file = CreateFileW(journal, 0x40000000u, 0, 0, 4, 0, 0);
    if (file == ~0ull) return;
    u32 written = 0;
    SetFilePointerEx(file, 0, 0, 2);
    WriteFile(file, buffer, length, &written, 0);
    CloseHandle(file);
}

EXPORT void *XcAlloc(u64 bytes) {
    void *block = HeapAlloc(GetProcessHeap(), 0, bytes);
    if (block) ++live;
    return block;
}

EXPORT void XcFree(void *block) {
    if (block && HeapFree(GetProcessHeap(), 0, block)) --live;
}

EXPORT u32 XcLive(void) { return live; }

struct CoreState {
    CoreState() { XcLog("core:ctor"); }
    ~CoreState() { XcLog("core:dtor"); }
};
static CoreState core_state;

extern "C" int DllMain(void *, u32 reason, void *) {
    if (reason == DLL_PROCESS_ATTACH) {
        run_static_constructors();
        XcLog("core:attach");
    } else if (reason == DLL_PROCESS_DETACH) {
        run_static_destructors();
        XcLog(live == 0 ? "core:detach live=0" : "core:detach LEAK");
    }
    return 1;
}
