// SPDX-License-Identifier: GPL-3.0-or-later

extern "C" {
__declspec(dllimport) void *CreateThread(void *, unsigned long long, void *, void *, unsigned int, unsigned int *);
__declspec(dllimport) unsigned long ResumeThread(void *);
__declspec(dllimport) unsigned long WaitForSingleObject(void *, unsigned long);
__declspec(dllimport) int CloseHandle(void *);
__declspec(dllimport) void *CreateEventA(void *, int, int, const char *);
__declspec(dllimport) int SetEvent(void *);
__declspec(dllimport) int TerminateThread(void *, unsigned int);
__declspec(dllimport) unsigned long GetCurrentThreadId();
__declspec(dllimport) __declspec(noreturn) void ExitThread(unsigned int);
__declspec(dllimport) void *LoadLibraryA(const char *);
__declspec(dllimport) void *GetProcAddress(void *, const char *);
__declspec(dllimport) int FreeLibrary(void *);
__declspec(dllimport) unsigned long GetEnvironmentVariableA(const char *, char *, unsigned long);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned int);
}

using Read = unsigned int (*)();
using Write = void (*)(unsigned int);
using Record = unsigned int (*)(unsigned int);
static Read read_value, count;
static Write write_value;
static Record record;
static void *ready, *hold;

static unsigned long old_worker(void *) {
    // Thread attach for the late-loaded DLL ran before this routine and
    // its DllMain set the thread-local value to 20.
    if (read_value() != 20)
        ExitProcess(10);
    write_value(31);
    return 0;
}

static unsigned long new_worker(void *parameter) {
    if (read_value() != 20)
        ExitProcess(11);
    write_value(32);
    if (parameter)
        ExitThread(73);
    return 74;
}

static unsigned long doomed_worker(void *) {
    if (read_value() != 20)
        ExitProcess(12);
    if (!SetEvent(ready))
        ExitProcess(13);
    WaitForSingleObject(hold, 0xffffffff);
    ExitProcess(14);
}

static void join(void *thread, unsigned int error) {
    if (!thread || WaitForSingleObject(thread, 0xffffffff) != 0 || !CloseHandle(thread))
        ExitProcess(error);
}

static void check(unsigned int index, unsigned int kind, unsigned int reason, unsigned int thread,
                  unsigned int value, unsigned int error) {
    if (record(index * 4) != kind || record(index * 4 + 1) != reason ||
        record(index * 4 + 2) != thread || record(index * 4 + 3) != value)
        ExitProcess(error);
}

extern "C" void entry() {
    char main_exit[2];
    if (GetEnvironmentVariableA("XENORA_MAIN_EXIT_ONLY", main_exit, sizeof(main_exit)) == 1) {
        void *module = LoadLibraryA("xenora_runtime_thread_notifications.dll");
        if (!module)
            ExitProcess(50);
        write_value = (Write)GetProcAddress(module, "WriteValue");
        if (!write_value)
            ExitProcess(51);
        write_value(51);
        ExitThread(75);
    }
    unsigned int existing_id, new_id, returning_id, doomed_id;
    void *existing = CreateThread(nullptr, 0, (void *)&old_worker, nullptr, 4, &existing_id);
    void *module = LoadLibraryA("xenora_runtime_thread_notifications.dll");
    if (!existing || !module)
        ExitProcess(1);
    read_value = (Read)GetProcAddress(module, "ReadValue");
    write_value = (Write)GetProcAddress(module, "WriteValue");
    count = (Read)GetProcAddress(module, "Count");
    record = (Record)GetProcAddress(module, "Record");
    if (!read_value || !write_value || !count || !record || count() != 2)
        ExitProcess(2);
    check(0, 1, 1, GetCurrentThreadId(), 7, 3);
    check(1, 2, 1, GetCurrentThreadId(), 7, 4);

    if (ResumeThread(existing) != 1)
        ExitProcess(5);
    join(existing, 6);
    if (count() != 6)
        ExitProcess(7);
    check(2, 1, 2, existing_id, 7, 8);
    check(3, 2, 2, existing_id, 12, 9);
    check(4, 1, 3, existing_id, 31, 45);
    check(5, 2, 3, existing_id, 131, 46);

    join(CreateThread(nullptr, 0, (void *)&new_worker, (void *)1, 0, &new_id), 20);
    if (count() != 10 || read_value() != 7)
        ExitProcess(21);
    check(6, 1, 2, new_id, 7, 22);
    check(7, 2, 2, new_id, 12, 23);
    check(8, 1, 3, new_id, 32, 24);
    check(9, 2, 3, new_id, 132, 25);

    join(CreateThread(nullptr, 0, (void *)&new_worker, nullptr, 0, &returning_id), 26);
    if (count() != 14)
        ExitProcess(27);
    check(10, 1, 2, returning_id, 7, 28);
    check(11, 2, 2, returning_id, 12, 29);
    check(12, 1, 3, returning_id, 32, 43);
    check(13, 2, 3, returning_id, 132, 44);

    ready = CreateEventA(nullptr, 1, 0, nullptr);
    hold = CreateEventA(nullptr, 1, 0, nullptr);
    void *doomed = CreateThread(nullptr, 0, (void *)&doomed_worker, nullptr, 0, &doomed_id);
    if (!ready || !hold || !doomed || WaitForSingleObject(ready, 0xffffffff) != 0 ||
        !TerminateThread(doomed, 80))
        ExitProcess(30);
    join(doomed, 31);
    if (!CloseHandle(ready) || !CloseHandle(hold) || count() != 16)
        ExitProcess(32);
    check(14, 1, 2, doomed_id, 7, 33);
    check(15, 2, 2, doomed_id, 12, 34);

    // The unload must send process detach alone even though this worker exists.
    void *unstarted = CreateThread(nullptr, 0, (void *)&old_worker, nullptr, 4, nullptr);
    if (!unstarted || !FreeLibrary(module) || !TerminateThread(unstarted, 81))
        ExitProcess(40);
    join(unstarted, 41);
    char result[3];
    if (GetEnvironmentVariableA("XENORA_THREAD_DETACH_WITNESS", result, sizeof(result)) != 2 ||
        result[0] != 'o' || result[1] != 'k')
        ExitProcess(42);
    ExitProcess(0);
}
