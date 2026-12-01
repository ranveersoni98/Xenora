// SPDX-License-Identifier: GPL-3.0-or-later
#include "fixture.h"

using Read = unsigned int (*)();
using Write = void (*)(unsigned int);
using Query = unsigned int (*)(unsigned int);
using Release = int (*)();

static void *module;
static Read read_value, count, resolutions;
static Write write_value;
static Query record, delayed_named, delayed_ordinal;
static Release release_provider;
static unsigned int loading_id, old_id, new_id;

static void check_record(unsigned int index, unsigned int kind, unsigned int reason,
                         unsigned int thread, unsigned int value) {
    if (record(index * 4) != kind || record(index * 4 + 1) != reason ||
        record(index * 4 + 2) != thread || record(index * 4 + 3) != value)
        ExitProcess(30 + index);
}

static unsigned long loading_worker(void *) {
    loading_id = GetCurrentThreadId();
    if (!SetEnvironmentVariableA("XENORA_INTEGRATED_REFUSE", "1"))
        ExitProcess(10);
    if (LoadLibraryExA(root_name, nullptr, 0) || GetLastError() != 1114 ||
        GetModuleHandleA(root_name) || GetModuleHandleA(provider_name))
        ExitProcess(11);
    if (!SetEnvironmentVariableA("XENORA_INTEGRATED_REFUSE", nullptr))
        ExitProcess(12);
    module = LoadLibraryExA(root_name, nullptr, 0);
    if (!module || GetModuleHandleA(root_name) != module || GetModuleHandleA(provider_name))
        ExitProcess(13);
    read_value = (Read)GetProcAddress(module, "ReadValue");
    write_value = (Write)GetProcAddress(module, "WriteValue");
    count = (Read)GetProcAddress(module, "Count");
    record = (Query)GetProcAddress(module, "Record");
    resolutions = (Read)GetProcAddress(module, "Resolutions");
    delayed_named = (Query)GetProcAddress(module, "DelayedNamed");
    delayed_ordinal = (Query)GetProcAddress(module, "DelayedOrdinal");
    release_provider = (Release)GetProcAddress(module, "ReleaseProvider");
    if (!read_value || !write_value || !count || !record || !resolutions ||
        !delayed_named || !delayed_ordinal || !release_provider || count() != 2 ||
        resolutions() != 0 || read_value() != 7)
        ExitProcess(14);
    check_record(0, 1, 1, loading_id, 7);
    check_record(1, 2, 1, loading_id, 7);
    write_value(19);
    if (read_value() != 19)
        ExitProcess(15);
    return 0;
}

static unsigned long old_worker(void *) {
    old_id = GetCurrentThreadId();
    if (read_value() != 7)
        ExitProcess(16);
    write_value(31);
    if (read_value() != 31)
        ExitProcess(17);
    return 0;
}

static unsigned long new_worker(void *) {
    new_id = GetCurrentThreadId();
    if (read_value() != 20)
        ExitProcess(18);
    write_value(32);
    if (read_value() != 32)
        ExitProcess(19);
    return 0;
}

static void join(void *thread) {
    if (!thread || WaitForSingleObject(thread, 0xffffffff) != 0 || !CloseHandle(thread))
        ExitProcess(20);
}

extern "C" void entry() {
    for (unsigned int cycle = 0; cycle < 3; ++cycle) {
        if (GetModuleHandleA(root_name) || GetModuleHandleA(provider_name) ||
            !SetEnvironmentVariableA("XENORA_INTEGRATED_ROOT", nullptr) ||
            !SetEnvironmentVariableA("XENORA_INTEGRATED_PROVIDER", nullptr))
            ExitProcess(1);
        // LOAD_LIBRARY_AS_DATAFILE and LOAD_LIBRARY_AS_IMAGE_RESOURCE use
        // independent nonexecuting views of the same provisioned root.
        void *data = LoadLibraryExA(root_name, nullptr, 2);
        void *image = LoadLibraryExW(L"xenora_integrated_root.dll", nullptr, 0x20);
        if (!data || !image || data == image ||
            GetModuleHandleA(root_name) || GetModuleHandleA(provider_name))
            ExitProcess(23);
        void *existing = CreateThread(nullptr, 0, (void *)&old_worker, nullptr, 4, nullptr);
        if (!existing)
            ExitProcess(2);
        join(CreateThread(nullptr, 0, (void *)&loading_worker, nullptr, 0, nullptr));
        if (data == module || image == module || !FreeLibrary(data) ||
            GetModuleHandleA(root_name) != module || GetModuleHandleA(provider_name))
            ExitProcess(24);
        if (count() != 4 || read_value() != 7)
            ExitProcess(3);
        check_record(2, 1, 3, loading_id, 19);
        check_record(3, 2, 3, loading_id, 119);
        write_value(23);
        if (ResumeThread(existing) != 1)
            ExitProcess(4);
        join(existing);
        if (count() != 6 || read_value() != 23)
            ExitProcess(5);
        check_record(4, 1, 3, old_id, 31);
        check_record(5, 2, 3, old_id, 131);
        join(CreateThread(nullptr, 0, (void *)&new_worker, nullptr, 0, nullptr));
        if (count() != 10 || read_value() != 23)
            ExitProcess(6);
        check_record(6, 1, 2, new_id, 7);
        check_record(7, 2, 2, new_id, 12);
        check_record(8, 1, 3, new_id, 32);
        check_record(9, 2, 3, new_id, 132);
        if (GetModuleHandleA(provider_name) || resolutions() != 0 ||
            environment_is("XENORA_INTEGRATED_PROVIDER", 'a'))
            ExitProcess(7);
        if (delayed_named(9) != 28 || resolutions() != 1 ||
            !GetModuleHandleA(provider_name) || !environment_is("XENORA_INTEGRATED_PROVIDER", 'a') ||
            delayed_named(21) != 40 || resolutions() != 1)
            ExitProcess(8);
        if (delayed_ordinal(7) != 21 || resolutions() != 2 ||
            delayed_ordinal(8) != 24 || resolutions() != 2)
            ExitProcess(9);
        if (!release_provider() || GetModuleHandleA(provider_name) ||
            !environment_is("XENORA_INTEGRATED_PROVIDER", 'd') || count() != 10)
            ExitProcess(21);
        if (cycle != 2) {
            if (!FreeLibrary(module) || GetModuleHandleA(root_name) ||
                GetModuleHandleA(provider_name) || !environment_is("XENORA_INTEGRATED_ROOT", 'd'))
                ExitProcess(22);
            if (!FreeLibrary(image) || GetModuleHandleA(root_name))
                ExitProcess(25);
        }
    }
    // The final root and image-resource view remain resident until shutdown.
    ExitProcess(0);
}
