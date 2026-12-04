// SPDX-License-Identifier: GPL-3.0-or-later
// Original fixture for Xenora's session-local synthetic runtime provider.
// The class and interface identities are Xenora's own, not Microsoft GUIDs.
typedef unsigned long long u64;

__declspec(dllimport) u64 DllCanUnloadNow(void);
__declspec(dllimport) u64 InitializeApiImplEx2(u64, u64, u64, void *);
__declspec(dllimport) u64 QueryApiImpl(const void *, const void *, void **);
__declspec(dllimport) u64 UninitializeApiImpl(void);

static const unsigned char diagnostics_class[16] = {
    0x58, 0x45, 0x4e, 0x4f, 0x52, 0x41, 0x52, 0x54,
    0x44, 0x49, 0x41, 0x47, 0x00, 0x00, 0x00, 0x01,
};
static const unsigned char diagnostics_iid[16] = {
    0x58, 0x45, 0x4e, 0x4f, 0x52, 0x41, 0x52, 0x54,
    0x49, 0x44, 0x45, 0x4e, 0x54, 0x00, 0x00, 0x02,
};
static const unsigned char unknown_iid[16] = {
    0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee,
    0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee,
};

typedef u64 (*method_get)(void *, unsigned int *);
typedef u64 (*method_u64)(void *, u64 *);
typedef unsigned int (*method_ref)(void *);

int launch_entry(void) {
    void *object = (void *)1;
    // Before initialization the authored contract owns no interface.
    if (QueryApiImpl(diagnostics_class, diagnostics_iid, &object) != 0x80070032ULL
        || object != 0) return 1;
    if (InitializeApiImplEx2(1, 2, 2, 0) != 0) return 2;
    // An unregistered interface identity is refused, not invented.
    if (QueryApiImpl(diagnostics_class, unknown_iid, &object) != 0x80070032ULL
        || object != 0) return 3;
    if (QueryApiImpl(diagnostics_class, diagnostics_iid, &object) != 0
        || object == 0) return 4;

    void **vtable = *(void ***)object;
    unsigned int active = 0xffffffffu;
    if (((method_get)vtable[3])(object, &active) != 0 || active != 0) return 5;
    if (((method_ref)vtable[1])(object) != 2) return 6;
    if (((method_ref)vtable[2])(object) != 1) return 7;

    unsigned int live = 0;
    if (((method_get)vtable[4])(object, &live) != 0 || live != 1) return 8;
    u64 identity = 0;
    if (((method_u64)vtable[5])(object, &identity) != 0
        || identity != 0x58454e4f52525446ULL) return 9;

    // The initialized library and an owned interface both keep it loaded.
    if (DllCanUnloadNow() != 1) return 10;
    if (((method_ref)vtable[2])(object) != 0) return 11;
    if (DllCanUnloadNow() != 1) return 12;
    if (UninitializeApiImpl() != 0) return 13;
    if (DllCanUnloadNow() != 0) return 14;
    return 0;
}
