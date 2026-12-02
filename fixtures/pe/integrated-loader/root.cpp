// SPDX-License-Identifier: GPL-3.0-or-later
#include "fixture.h"

extern "C" {
__declspec(dllimport) unsigned int NamedValue(unsigned int);
__declspec(dllimport) unsigned int OrdinalValue(unsigned int);
}

static thread_local volatile unsigned int value = 7;
static unsigned int records[64];
static unsigned int count;
static void *handle;

static void record(void *module, unsigned int reason, void *reserved, unsigned int kind) {
    if (reason == 1 && kind == 1)
        handle = module;
    if (module != handle || ((reason != 0 || kind == 1) && reserved) || count >= 16)
        ExitProcess(80);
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
    record(module, reason, reserved, 2);
    if (reason == 1)
        return !environment_is("XENORA_INTEGRATED_REFUSE", '1');
    if (reason == 2)
        value = 20;
    if (reason == 0 && count == 12 && records[40] == 1 && records[41] == 0 &&
        records[42] == GetCurrentThreadId() && records[43] == 23)
        SetEnvironmentVariableA("XENORA_INTEGRATED_ROOT", reserved ? "s" : "d");
    return 1;
}

extern "C" __declspec(dllexport) unsigned int ReadValue() { return value; }
extern "C" __declspec(dllexport) void WriteValue(unsigned int input) { value = input; }
extern "C" __declspec(dllexport) unsigned int Count() { return count; }
extern "C" __declspec(dllexport) unsigned int Record(unsigned int index) {
    return index < 64 ? records[index] : 0;
}
extern "C" __declspec(dllexport) unsigned int DelayedNamed(unsigned int input) {
    return NamedValue(input);
}
extern "C" __declspec(dllexport) unsigned int DelayedOrdinal(unsigned int input) {
    return OrdinalValue(input);
}
