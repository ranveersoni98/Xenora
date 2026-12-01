// SPDX-License-Identifier: GPL-3.0-or-later
extern "C" __declspec(dllimport) void *LoadLibraryA(const char *);
extern "C" __declspec(dllimport) unsigned long GetLastError();
static unsigned int attach_refused;
static unsigned int *detach_probe;
extern "C" __declspec(dllexport) unsigned int TransitionValue() { return 91; }
extern "C" __declspec(dllexport) unsigned int NestedRefused() { return attach_refused; }
extern "C" __declspec(dllexport) void ArmTransition(unsigned int *probe) { detach_probe = probe; }
extern "C" int DllMain(void *, unsigned int reason, void *) {
    if (reason == 1 || reason == 0) {
        unsigned int refused = !LoadLibraryA("xenora_transition_consumer.dll") && GetLastError() == 50;
        if (reason == 1)
            attach_refused = refused;
        else if (detach_probe)
            *detach_probe = refused;
    }
    return 1;
}
