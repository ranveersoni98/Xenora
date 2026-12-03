// SPDX-License-Identifier: GPL-3.0-or-later
// Authored test DLL. Its zero versions are fixture values, not GDK versions.
typedef unsigned int u32;
typedef unsigned long long u64;
struct runtime_info { u64 runtime_version; u64 available_version; };
struct runtime_options { u32 source; u32 padding; const char *config; };
static u32 attached;
static u32 initialized;

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) attached = 1;
    if (reason == 0) attached = 0;
    return 1;
}

u32 XGameRuntimeInitialize(void) {
    if (!attached) return 0x80004005u;
    initialized = 1;
    return 0;
}

u32 XGameRuntimeInitializeWithOptions(const struct runtime_options *options) {
    if (!options) return 0x80070057u;
    if (options->source != 0) return 0x8924010au;
    if (options->config) return 0x80070057u;
    return XGameRuntimeInitialize();
}

void XGameRuntimeUninitialize(void) { initialized = 0; }

struct runtime_info XSystemGetRuntimeInfo(void) {
    struct runtime_info result = {0, 0};
    return result;
}

u32 XenoraFixtureInitialized(void) { return initialized; }
