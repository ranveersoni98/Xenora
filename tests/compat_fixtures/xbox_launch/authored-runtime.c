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
#ifdef AUTHORED_VALUE_PROVIDER
__declspec(dllimport) u64 CoInitializeEx(void *, unsigned int);
__declspec(dllimport) void CoUninitialize(void);
static const unsigned char value_class[16] = {
    0x51, 0x37, 0x71, 0x58, 0x90, 0x74, 0x4e, 0x41,
    0xa0, 0x58, 0x63, 0x6f, 0x6d, 0x00, 0x00, 0x02,
};
static const unsigned char value_iid[16] = {
    0x52, 0x37, 0x71, 0x58, 0x90, 0x74, 0x4e, 0x41,
    0xa0, 0x58, 0x63, 0x6f, 0x6d, 0x00, 0x00, 0x02,
};
#endif

int launch_entry(void) {
    static const unsigned char id[16] = {0};
    void *object = (void *)1;
    if (QueryApiImpl(id, id, &object) != 0x80070032ULL || object != 0) return 11;
    if (InitializeApiImpl(999, 456) != 0x89240102ULL) return 12;
    if (DllCanUnloadNow() != 0 || OrdinalUnload() != 0) return 1;
    if (InitializeApiImpl(123, 456) != 0) return 2;
    if (OrdinalInitialize(123, 456) != 0) return 3;
    if (InitializeApiImplEx(123, 456, 2) != 0) return 4;
    if (InitializeApiImplEx2(123, 456, 2, 0) != 0) return 5;
    if (DllCanUnloadNow() != 1) return 6;
#ifdef AUTHORED_VALUE_PROVIDER
    if (CoInitializeEx(0, 0) != 0) return 13;
    if (QueryApiImpl(value_class, value_iid, &object) != 0 || object == 0) return 14;
    if (DllCanUnloadNow() != 1) return 15;
    void **vtable = *(void ***)object;
    unsigned int value = 0;
    if (((u64 (*)(void *, unsigned int *))vtable[3])(object, &value) != 0 || value != 42) return 16;
    if (((unsigned int (*)(void *))vtable[2])(object) != 0) return 17;
    CoUninitialize();
#else
    if (QueryApiImpl(id, id, &object) != 0x80070032ULL || object != 0) return 7;
#endif
    if (XErrorReport(0x80004005ULL, "authored guest") != 0) return 8;
    for (int i = 0; i < 4; ++i) if (UninitializeApiImpl() != 0) return 9;
    if (DllCanUnloadNow() != 0 || OrdinalUnload() != 0) return 10;
    return 0;
}
