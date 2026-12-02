// SPDX-License-Identifier: GPL-3.0-or-later

extern "C" {
__declspec(dllimport) void *LoadLibraryA(const char *);
__declspec(dllimport) void *GetModuleHandleA(const char *);
__declspec(dllimport) int GetModuleHandleExA(unsigned int, const char *, void **);
__declspec(dllimport) void *GetProcAddress(void *, const char *);
__declspec(dllimport) int FreeLibrary(void *);
__declspec(dllimport) int SetEnvironmentVariableA(const char *, const char *);
__declspec(dllimport) unsigned long GetLastError();
__declspec(dllimport) __declspec(noreturn) void ExitProcess(unsigned int);
}

using Value = unsigned int (*)();
using Arm = void (*)(unsigned int *);
static const char provider_name[] = "xenora_shared_dep.dll";
static const char a_name[] = "xenora_shared_a.dll";
static const char b_name[] = "xenora_shared_b.dll";

static Value resolve(void *module, const char *name, unsigned int error) {
    Value value = (Value)GetProcAddress(module, name);
    if (!value)
        ExitProcess(error);
    return value;
}

extern "C" void entry() {
    unsigned int detaches = 0;
    for (unsigned int cycle = 0; cycle < 2; ++cycle) {
        void *a = LoadLibraryA(a_name);
        if (!a)
            ExitProcess(11);
        void *provider = GetModuleHandleA(provider_name);
        if (!provider || resolve(a, "RootValue", 12)() != 48)
            ExitProcess(13);
        Value count = resolve(provider, "AttachCount", 14);
        Arm arm = (Arm)GetProcAddress(provider, "ArmDetach");
        if (!arm || count() != 1)
            ExitProcess(15);
        arm(&detaches);
        if (!SetEnvironmentVariableA("XENORA_ROOT_REFUSE", "1"))
            ExitProcess(16);
        if (LoadLibraryA(b_name) || GetLastError() != 1114)
            ExitProcess(17);
        if (GetModuleHandleA(b_name) || GetModuleHandleA(provider_name) != provider || count() != 1 || detaches != cycle ||
            resolve(provider, "RootDetachCount", 26)() != 1)
            ExitProcess(18);
        if (!SetEnvironmentVariableA("XENORA_ROOT_REFUSE", nullptr))
            ExitProcess(19);
        void *b = LoadLibraryA(b_name);
        if (!b || GetModuleHandleA(provider_name) != provider || count() != 1)
            ExitProcess(20);
        if (resolve(b, "RootValue", 21)() != 58)
            ExitProcess(22);
        // Release each root first in one cycle. Either surviving root must
        // still see the same initialized dependency.
        void *first = cycle == 0 ? a : b;
        void *second = cycle == 0 ? b : a;
        const char *first_name = cycle == 0 ? a_name : b_name;
        unsigned int expected = cycle == 0 ? 58 : 48;
        if (!FreeLibrary(first) || GetModuleHandleA(first_name) ||
            GetModuleHandleA(provider_name) != provider || detaches != cycle ||
            resolve(second, "RootValue", 23)() != expected)
            ExitProcess(24);
        if (!FreeLibrary(second) || GetModuleHandleA(provider_name) || detaches != cycle + 1)
            ExitProcess(25);
    }
    // A forwarded import through a resident forwarder must own the terminal
    // provider as well. Loading the forwarding DLL by itself must not load
    // an unused export target.
    const char forwarder_name[] = "xenora_shared_forwarder.dll";
    const char forwarded_root[] = "xenora_forwarded_root.dll";
    for (unsigned int preloaded = 0; preloaded < 2; ++preloaded) {
        void *explicit_provider = preloaded ? LoadLibraryA(provider_name) : nullptr;
        void *forwarder = LoadLibraryA(forwarder_name);
        if (!forwarder || (preloaded && !explicit_provider) ||
            GetModuleHandleA(provider_name) != explicit_provider)
            ExitProcess(30);
        void *root = LoadLibraryA(forwarded_root);
        void *provider = GetModuleHandleA(provider_name);
        if (!root || !provider || GetModuleHandleA(forwarder_name) != forwarder ||
            (preloaded && provider != explicit_provider))
            ExitProcess(31);
        Value value = resolve(root, "ForwardedRootValue", 32);
        if (value() != 37 || resolve(provider, "AttachCount", 33)() != 1)
            ExitProcess(34);
        if (!FreeLibrary(forwarder) || (preloaded && !FreeLibrary(explicit_provider)) ||
            GetModuleHandleA(provider_name) != provider || GetModuleHandleA(forwarder_name) != forwarder ||
            value() != 37)
            ExitProcess(35);
        if (!FreeLibrary(root) || GetModuleHandleA(provider_name) || GetModuleHandleA(forwarder_name))
            ExitProcess(36);
    }
    // Nested loads of a provider during its own transition are outside
    // Microsoft's documented DllMain-safe calls; Xenora refuses this case
    // before publishing an importer with a dangling address.
    const char pending_name[] = "xenora_transition_root.dll";
    const char consumer_name[] = "xenora_transition_consumer.dll";
    void *pending = LoadLibraryA(pending_name);
    if (!pending || GetModuleHandleA(consumer_name) ||
        resolve(pending, "NestedRefused", 40)() != 1)
        ExitProcess(41);
    void *consumer = LoadLibraryA(consumer_name);
    if (!consumer || resolve(consumer, "UseTransition", 42)() != 91 || !FreeLibrary(consumer))
        ExitProcess(43);
    unsigned int detach_refused = 0;
    Arm arm_transition = (Arm)GetProcAddress(pending, "ArmTransition");
    if (!arm_transition)
        ExitProcess(44);
    arm_transition(&detach_refused);
    if (!FreeLibrary(pending) || detach_refused != 1 || GetModuleHandleA(consumer_name))
        ExitProcess(45);
    // A documented pin is an independent reason to keep a DLL resident.
    void *pin_root = LoadLibraryA(a_name);
    void *pin_provider = GetModuleHandleA(provider_name);
    void *pinned = nullptr;
    if (!pin_root || !pin_provider || !GetModuleHandleExA(1, provider_name, &pinned) || pinned != pin_provider)
        ExitProcess(46);
    if (!FreeLibrary(pin_root) || GetModuleHandleA(provider_name) != pin_provider ||
        resolve(pin_provider, "AttachCount", 47)() != 1)
        ExitProcess(48);
    ExitProcess(0);
}
