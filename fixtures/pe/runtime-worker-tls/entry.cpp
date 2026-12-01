// SPDX-License-Identifier: GPL-3.0-or-later

// Two workers are created before any DLL has been loaded. The first loads the
// DLL; the second remains suspended throughout the load. Both and the main
// thread must get distinct initialized storage. A later worker exercises the
// normal replication path, and each unload must permit a fresh initialization.
extern "C" {
__declspec(dllimport) void *CreateThread(void *, unsigned long long, void *, void *, unsigned int, unsigned int *);
__declspec(dllimport) unsigned long ResumeThread(void *);
__declspec(dllimport) unsigned long WaitForSingleObject(void *, unsigned long);
__declspec(dllimport) int CloseHandle(void *);
__declspec(dllimport) void *LoadLibraryA(const char *);
__declspec(dllimport) void *GetModuleHandleA(const char *);
__declspec(dllimport) void *GetProcAddress(void *, const char *);
__declspec(dllimport) int FreeLibrary(void *);
__declspec(dllimport) int SetEnvironmentVariableA(const char *, const char *);
__declspec(dllimport) unsigned long GetLastError();
__declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned int);
}

using Read = unsigned int (*)();
using Write = void (*)(unsigned int);
static void *module;
static Read read_value;
static Write write_value;
static const char name[] = "xenora_runtime_worker_tls.dll";

static unsigned long load_on_worker(void *) {
    module = LoadLibraryA(name);
    if (!module)
        ExitProcess(11);
    read_value = (Read)GetProcAddress(module, "ReadValue");
    write_value = (Write)GetProcAddress(module, "WriteValue");
    if (!read_value || !write_value || read_value() != 7)
        ExitProcess(12);
    write_value(19);
    if (read_value() != 19)
        ExitProcess(13);
    return 0;
}

static unsigned long check_worker(void *parameter) {
    unsigned int tag = (unsigned int)(unsigned long long)parameter;
    if (read_value() != 7)
        ExitProcess(20 + tag);
    write_value(30 + tag);
    if (read_value() != 30 + tag)
        ExitProcess(40 + tag);
    return 0;
}

static void join(void *handle, unsigned int error) {
    if (!handle || WaitForSingleObject(handle, 0xffffffff) != 0 || !CloseHandle(handle))
        ExitProcess(error);
}

extern "C" void entry() {
    // A suspended worker survives a failed initialization, a successful load,
    // an unload, and the next successful load. Its subsequent first access
    // detects stale TLS slots or storage from either earlier lifecycle.
    void *survivor = CreateThread(nullptr, 0, (void *)&check_worker, (void *)3, 4, nullptr);
    if (!survivor || !SetEnvironmentVariableA("XENORA_TLS_REFUSE", "1"))
        ExitProcess(50);
    if (LoadLibraryA(name) || GetLastError() != 1114 || GetModuleHandleA(name))
        ExitProcess(51);
    if (!SetEnvironmentVariableA("XENORA_TLS_REFUSE", nullptr))
        ExitProcess(52);
    for (unsigned int cycle = 0; cycle < 3; ++cycle) {
        if (GetModuleHandleA(name))
            ExitProcess(1);
        void *existing = CreateThread(nullptr, 0, (void *)&check_worker, (void *)1, 4, nullptr);
        if (!existing)
            ExitProcess(2);
        join(CreateThread(nullptr, 0, (void *)&load_on_worker, nullptr, 0, nullptr), 3);
        if (GetModuleHandleA(name) != module || read_value() != 7)
            ExitProcess(4);
        write_value(23);
        if (ResumeThread(existing) != 1)
            ExitProcess(5);
        join(existing, 6);
        join(CreateThread(nullptr, 0, (void *)&check_worker, (void *)2, 0, nullptr), 7);
        if (cycle == 1) {
            if (ResumeThread(survivor) != 1)
                ExitProcess(53);
            join(survivor, 54);
        }
        if (read_value() != 23)
            ExitProcess(8);
        if (!FreeLibrary(module) || GetModuleHandleA(name))
            ExitProcess(9);
    }
    ExitProcess(0);
}
