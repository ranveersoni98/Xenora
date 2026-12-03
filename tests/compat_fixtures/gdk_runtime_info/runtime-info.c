// SPDX-License-Identifier: GPL-3.0-or-later
// Original synthetic Win64 guest fixture. No Microsoft headers or binaries.
typedef unsigned long long u64;
typedef struct { u64 runtimeVersion; u64 availableVersion; } XSystemRuntimeInfo;
__declspec(dllimport) XSystemRuntimeInfo XSystemGetRuntimeInfo(void);
__declspec(dllimport) long XGameRuntimeInitialize(void);
__declspec(dllimport) void XGameRuntimeUninitialize(void);

int launch_entry(void) {
    XSystemRuntimeInfo before = XSystemGetRuntimeInfo();
    if (before.runtimeVersion || before.availableVersion) return 1;
    if (XGameRuntimeInitialize() != 0) return 2;
    XSystemRuntimeInfo after = XSystemGetRuntimeInfo();
    if (after.runtimeVersion || after.availableVersion) return 3;
    XGameRuntimeUninitialize();
    return 0;
}
