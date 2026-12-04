// SPDX-License-Identifier: GPL-3.0-or-later
// Original fixture for Xenora's explicitly admitted synthetic provider.
// The private runtime export signatures remain candidate fixture contracts.
typedef unsigned long long u64;
__declspec(dllimport) u64 DllCanUnloadNow(void);
__declspec(dllimport) u64 InitializeApiImpl(u64, u64);
__declspec(dllimport) u64 InitializeApiImplEx(u64, u64, u64);
__declspec(dllimport) u64 InitializeApiImplEx2(u64, u64, u64, void *);
__declspec(dllimport) u64 QueryApiImpl(const void *, const void *, void **);
__declspec(dllimport) u64 UninitializeApiImpl(void);
__declspec(dllimport) u64 XErrorReport(u64, const char *);
__declspec(dllimport) u64 OrdinalUnload(void);
__declspec(dllimport) u64 OrdinalInitialize(u64, u64);

int launch_entry(void) {
    static const unsigned char id[16] = {0};
    void *object = (void *)1;
    if (DllCanUnloadNow() != 0 || OrdinalUnload() != 0) return 1;
    if (InitializeApiImpl(123, 456) != 0) return 2;
    if (OrdinalInitialize(123, 456) != 0) return 3;
    if (InitializeApiImplEx(123, 456, 2) != 0) return 4;
    if (InitializeApiImplEx2(123, 456, 2, 0) != 0) return 5;
    if (DllCanUnloadNow() != 1) return 6;
    if (QueryApiImpl(id, id, &object) != 0x80070032ULL || object != 0) return 7;
    if (XErrorReport(0x80004005ULL, "authored guest") != 0) return 8;
    for (int i = 0; i < 4; ++i) if (UninitializeApiImpl() != 0) return 9;
    if (DllCanUnloadNow() != 0 || OrdinalUnload() != 0) return 10;
    return 0;
}
