// SPDX-License-Identifier: GPL-3.0-or-later

extern "C" __declspec(dllimport) unsigned long GetEnvironmentVariableA(const char *, char *, unsigned long);
extern "C" __declspec(dllimport) int SetEnvironmentVariableA(const char *, const char *);
extern "C" __declspec(dllimport) void *LoadLibraryA(const char *);
extern "C" __declspec(dllimport) void *GetModuleHandleA(const char *);
extern "C" __declspec(dllimport) int GetModuleHandleExA(unsigned long, const char *, void **);
extern "C" __declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned int);
extern "C" __declspec(dllimport) int GetExitCodeThread(void *, unsigned long *);
extern "C" __declspec(dllimport) void RaiseException(unsigned long, unsigned long, unsigned long, const unsigned long long *);

static void *observed_worker;
extern "C" __declspec(dllexport) void ArmWorker(void *handle) { observed_worker = handle; }

extern "C" __declspec(dllexport) void Log(char tag) {
    char log[32] = {};
    unsigned long size = GetEnvironmentVariableA("XENORA_SHUTDOWN_LOG", log, sizeof(log));
    if (size < sizeof(log) - 1) {
        log[size] = tag;
        log[size + 1] = 0;
        SetEnvironmentVariableA("XENORA_SHUTDOWN_LOG", log);
    }
}

extern "C" __declspec(dllexport) void ExitIfLoading() {
    char mode[2];
    if (GetEnvironmentVariableA("XENORA_SHUTDOWN_MODE", mode, sizeof(mode)) == 1 && mode[0] == 'I')
        ExitProcess(37);
}

extern "C" __declspec(dllexport) void ExitIfNested() {
    char mode[2];
    if (GetEnvironmentVariableA("XENORA_SHUTDOWN_MODE", mode, sizeof(mode)) == 1) {
        if (mode[0] == 'N')
            ExitProcess(99);
        if (mode[0] == 'F')
            RaiseException(0xC0001234UL, 0, 0, nullptr);
    }
}

static thread_local volatile unsigned int tls_value = 19;
static void TlsNotify(void *, unsigned int reason, void *reserved) {
    if (reason == 0)
        Log(!reserved && tls_value == 19 ? 'T' : '?');
}

#pragma section(".tls", read, write)
#pragma section(".tls$ZZZ", read, write)
extern "C" {
__declspec(allocate(".tls")) unsigned char start_tls = 0;
__declspec(allocate(".tls$ZZZ")) unsigned char end_tls = 0;
unsigned int _tls_index = 0;
struct TlsDirectory {
    const void *template_start;
    const void *template_end;
    unsigned int *index;
    const void *callbacks;
    unsigned int zero_fill;
    unsigned int characteristics;
};
static_assert(sizeof(TlsDirectory) == 40);
using Callback = void (*)(void *, unsigned int, void *);
static Callback const callbacks[] = {TlsNotify, nullptr};
extern const TlsDirectory _tls_used = {&start_tls, &end_tls, &_tls_index, callbacks, 0, 0};
}

extern "C" int DllMain(void *, unsigned int reason, void *reserved) {
    if (reason == 1)
        Log('p');
    if (reason == 0) {
        void *handle = nullptr;
        bool query = GetModuleHandleExA(2, "xenora_shutdown_provider.dll", &handle) && handle;
        bool own = GetModuleHandleExA(0, "xenora_shutdown_provider.dll", &handle) != 0;
        bool load = LoadLibraryA("xenora_shutdown_provider.dll") != nullptr;
        bool visible = GetModuleHandleA("xenora_shutdown_provider.dll") != nullptr;
        unsigned long worker_status = 0;
        bool stopped = !observed_worker || (GetExitCodeThread(observed_worker, &worker_status) && worker_status == 37);
        Log(reserved && query && !own && !load && visible && stopped ? 'P' : '?');
    }
    return 1;
}
