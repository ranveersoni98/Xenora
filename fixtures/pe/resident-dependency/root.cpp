// SPDX-License-Identifier: GPL-3.0-or-later

extern "C" __declspec(dllimport) unsigned int SharedValue();
extern "C" __declspec(dllimport) unsigned int AttachCount();
extern "C" __declspec(dllimport) void RecordRootDetach();
extern "C" __declspec(dllimport) unsigned long GetEnvironmentVariableA(const char *, char *, unsigned long);

extern "C" __declspec(dllexport) unsigned int RootValue() {
    return SharedValue() + AttachCount() + ROOT_TAG;
}

extern "C" int DllMain(void *, unsigned int reason, void *) {
    if (reason == 1) {
        if (AttachCount() != 1)
            return 0;
#if ROOT_TAG == 20
        char flag[2];
        if (GetEnvironmentVariableA("XENORA_ROOT_REFUSE", flag, sizeof(flag)) == 1 && flag[0] == '1')
            return 0;
#endif
    }
#if ROOT_TAG == 20
    if (reason == 0)
        RecordRootDetach();
#endif
    return 1;
}
