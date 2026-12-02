// SPDX-License-Identifier: GPL-3.0-or-later

extern "C" __declspec(dllimport) void *LoadLibraryA(const char *);
extern "C" __declspec(dllimport) int GetModuleHandleExA(unsigned long, const char *, void **);
extern "C" __declspec(dllimport) void *GetProcAddress(void *, const char *);
extern "C" __declspec(dllimport) unsigned long GetEnvironmentVariableA(const char *, char *, unsigned long);
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned int);
extern "C" __declspec(dllimport) int TerminateProcess(void *, unsigned int);

using WorkerStart = unsigned long (*)(void *);
extern "C" __declspec(dllimport) void *CreateThread(void *, unsigned long long, WorkerStart, void *, unsigned long, unsigned long *);
extern "C" __declspec(dllimport) unsigned long WaitForSingleObject(void *, unsigned long);

static unsigned long WorkerExit(void *parameter) {
    ExitProcess(parameter ? 98 : 37);
}

extern "C" int entry() {
    void *b = LoadLibraryA("xenora_shutdown_b.dll");
    void *a = LoadLibraryA("xenora_shutdown_a.dll");
    void *handle = nullptr;
    if (!b || !a || LoadLibraryA("xenora_shutdown_b.dll") != b ||
        !GetModuleHandleExA(1, "xenora_shutdown_provider.dll", &handle) || !handle)
        return 99;
    char mode[2];
    if (GetEnvironmentVariableA("XENORA_SHUTDOWN_MODE", mode, sizeof(mode)) != 1)
        return 99;
    if (mode[0] == 'W') {
        void *worker = CreateThread(nullptr, 0, WorkerExit, nullptr, 0, nullptr);
        if (!worker)
            return 99;
        WaitForSingleObject(worker, 0xFFFFFFFF);
        return 98;
    }
    if (mode[0] == 'E' || mode[0] == 'N' || mode[0] == 'F') {
        // A suspended thread must be discarded before process detach; its
        // WorkerExit entry must never run.
        void *worker = CreateThread(nullptr, 0, WorkerExit, reinterpret_cast<void *>(1), 4, nullptr);
        auto arm = reinterpret_cast<void (*)(void *)>(GetProcAddress(handle, "ArmWorker"));
        if (!worker || !arm)
            return 99;
        arm(worker);
        ExitProcess(37);
    }
    if (mode[0] == 'T') {
        TerminateProcess(reinterpret_cast<void *>(-1), 37);
        return 98;
    }
    return 37;
}
