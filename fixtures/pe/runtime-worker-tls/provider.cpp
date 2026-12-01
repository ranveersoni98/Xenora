// SPDX-License-Identifier: GPL-3.0-or-later

// Compiler-emitted, statically initialized TLS in a runtime-loaded DLL.
static thread_local volatile unsigned int value = 7;

extern "C" __declspec(dllexport) unsigned int ReadValue() {
    return value;
}

extern "C" __declspec(dllexport) void WriteValue(unsigned int input) {
    value = input;
}

extern "C" __declspec(dllimport) unsigned long GetEnvironmentVariableA(const char *, char *, unsigned long);

extern "C" int DllMain(void *, unsigned int reason, void *) {
    if (reason == 1) {
        char flag[2];
        // The executable can make an initial attach refuse, then retry the
        // same immutable provisioned image with the environment flag cleared.
        if (GetEnvironmentVariableA("XENORA_TLS_REFUSE", flag, sizeof(flag)) == 1 && flag[0] == '1')
            return 0;
    }
    return 1;
}
