// SPDX-License-Identifier: GPL-3.0-or-later

extern "C" __declspec(dllimport) void Log(char);
extern "C" __declspec(dllimport) void ExitIfNested();
extern "C" __declspec(dllimport) void ExitIfLoading();
extern "C" int DllMain(void *, unsigned int reason, void *reserved) {
    if (reason == 1) {
        Log(ROOT_TAG + 32);
#if ROOT_TAG == 65
        ExitIfLoading();
#endif
    }
    if (reason == 0) {
        Log(reserved ? ROOT_TAG : '?');
        ExitIfNested();
    }
    return 1;
}
