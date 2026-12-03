// SPDX-License-Identifier: GPL-3.0-or-later
typedef unsigned int u32;
typedef unsigned long long u64;
struct runtime_info { u64 runtime_version; u64 available_version; };
struct runtime_options { u32 source; u32 padding; const char *config; };
__declspec(dllimport) u32 XGameRuntimeInitialize(void);
__declspec(dllimport) u32 XGameRuntimeInitializeWithOptions(const struct runtime_options *);
__declspec(dllimport) void XGameRuntimeUninitialize(void);
__declspec(dllimport) struct runtime_info XSystemGetRuntimeInfo(void);

int entry(void) {
    struct runtime_options defaults = {0, 0, 0};
    if (XGameRuntimeInitializeWithOptions(&defaults) || XGameRuntimeInitialize()) return 1;
    struct runtime_info versions = XSystemGetRuntimeInfo();
    if (versions.runtime_version || versions.available_version) return 2;
    XGameRuntimeUninitialize();
    return 0;
}
