// SPDX-License-Identifier: GPL-3.0-or-later

// Capture both callbacks' actual Win64 thread and TLS context.
extern "C" {
__declspec(dllimport) unsigned long GetCurrentThreadId();
__declspec(dllimport) unsigned long GetLastError();
__declspec(dllimport) void *LoadLibraryA(const char *);
__declspec(dllimport) void *LoadLibraryExA(const char *, void *, unsigned int);
__declspec(dllimport) int FreeLibrary(void *);
__declspec(dllimport) int SetEnvironmentVariableA(const char *, const char *);
}
static thread_local volatile unsigned int value = 7;
static unsigned int records[128];
static unsigned int count;
static void *handle;

static void record(void *module, unsigned int reason, void *reserved, unsigned int kind) {
    if (reason == 1 && kind == 1)
        handle = module;
    if (module != handle || reserved || count >= 32)
        return;
    records[count * 4] = kind;
    records[count * 4 + 1] = reason;
    records[count * 4 + 2] = GetCurrentThreadId();
    records[count * 4 + 3] = value;
    ++count;
}

extern "C" void TlsCallback(void *module, unsigned int reason, void *reserved) {
    record(module, reason, reserved, 1);
    if (reason == 2)
        value = 12;
    if (reason == 3)
        value += 100;
}

extern "C" int DllMain(void *module, unsigned int reason, void *reserved) {
    // Process detach must happen once even if an unstarted worker exists.
    if (reason == 0) {
        if (count == 17 && records[64] == 1 && records[65] == 0)
            SetEnvironmentVariableA("XENORA_THREAD_DETACH_WITNESS", "ok");
        return 1;
    }
    if (reason == 2) {
        // Reentering any loader transition while a thread notification is
        // active must fail without changing the module's owning reference.
        if (LoadLibraryA("xenora_runtime_thread_notifications.dll") || GetLastError() != 50 ||
            LoadLibraryExA("xenora_runtime_thread_notifications.dll", nullptr, 0) || GetLastError() != 50 ||
            FreeLibrary(module) || GetLastError() != 50)
            return 0;
    }
    record(module, reason, reserved, 2);
    if (reason == 2)
        value = 20;
    if (reason == 3 && count == 4 && records[2] == GetCurrentThreadId() &&
        records[11] == 51 && value == 151)
        SetEnvironmentVariableA("XENORA_MAIN_EXIT_WITNESS", "ok");
    return reason == 1; // Only process attach may act on FALSE.
}

extern "C" __declspec(dllexport) unsigned int ReadValue() { return value; }
extern "C" __declspec(dllexport) void WriteValue(unsigned int input) { value = input; }
extern "C" __declspec(dllexport) unsigned int Count() { return count; }
extern "C" __declspec(dllexport) unsigned int Record(unsigned int index) {
    return index < 64 ? records[index] : 0;
}
