// SPDX-License-Identifier: GPL-3.0-or-later

// The EXE carries a distinct static TLS template. Two scheduled workers must
// each find the initialized template values in independent storage, while the
// initial thread keeps its own mutated copies.
extern "C" __declspec(dllimport) unsigned int DllRead();
extern "C" __declspec(dllimport) void DllWrite(unsigned int);

extern "C" {
__declspec(dllimport) void *CreateThread(void *attributes, unsigned long long stack,
                                         void *start, void *parameter, unsigned int flags,
                                         unsigned int *id);
__declspec(dllimport) unsigned long WaitForSingleObject(void *handle, unsigned long millis);
__declspec(dllimport) int CloseHandle(void *handle);
__declspec(dllimport) void ExitProcess(unsigned int code);
}

static thread_local volatile unsigned int exe_value = 41;

static unsigned long __stdcall worker(void *parameter) {
    const unsigned long long tag = (unsigned long long)parameter;
    // A fresh copy reads the template initializer, never the value the
    // initial thread or a sibling worker stored in its own copy. A failed
    // control ends the process with a distinct code because worker return
    // values do not reach the initial thread in this witness.
    if (exe_value != 41)
        ExitProcess(20 + (unsigned int)tag);
    if (DllRead() != 7)
        ExitProcess(30 + (unsigned int)tag);
    exe_value = 100 + (unsigned int)tag;
    DllWrite(200 + (unsigned int)tag);
    if (exe_value != 100 + (unsigned int)tag)
        ExitProcess(40 + (unsigned int)tag);
    if (DllRead() != 200 + (unsigned int)tag)
        ExitProcess(50 + (unsigned int)tag);
    return 0;
}

extern "C" unsigned int entry() {
    if (exe_value != 41 || DllRead() != 7)
        return 10;
    // Mutate the initial thread's copies before any worker starts: a worker
    // reading 77 or 17 proves shared rather than independent storage.
    exe_value = 77;
    DllWrite(17);

    void *handles[2];
    for (unsigned long long tag = 1; tag <= 2; ++tag) {
        handles[tag - 1] = CreateThread(nullptr, 0, (void *)&worker, (void *)tag, 0, nullptr);
        if (handles[tag - 1] == nullptr)
            return 11 + (unsigned int)tag;
    }
    for (unsigned long index = 0; index < 2; ++index) {
        if (WaitForSingleObject(handles[index], 0xFFFFFFFF) != 0)
            return 14 + (unsigned int)index;
        if (!CloseHandle(handles[index]))
            return 16 + (unsigned int)index;
    }
    // The initial thread's own copies are untouched by the workers.
    if (exe_value != 77)
        return 18;
    if (DllRead() != 17)
        return 19;
    return 0;
}
