// SPDX-License-Identifier: GPL-3.0-or-later
//
// Dependency module of the Xenora dependency-chain fixture. This no-CRT DLL
// exports one function and two initialization evidence variables. A TLS
// callback and DllMain write distinct markers so the dependent module can
// prove dependency initialization completed before its own. Nothing here is
// derived from any commercial binary.

typedef unsigned int u32;
typedef unsigned long long u64;

__declspec(dllexport) u32 XenoraDepInit;
__declspec(dllexport) u32 XenoraDepTls;

__declspec(dllexport) u32 XenoraDepBase(void) {
    return 100;
}

__declspec(allocate(".data")) static unsigned char dep_tls_template[8] = {
    8, 7, 6, 5, 4, 3, 2, 1,
};
static u32 dep_tls_index;

static void dep_tls_callback(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) {
        XenoraDepTls = 11;
    }
}

__declspec(allocate(".data")) static void *dep_tls_callbacks[2] = {
    (void *)dep_tls_callback,
    0,
};

typedef struct {
    u64 start;
    u64 end;
    u64 index;
    u64 callbacks;
    u32 zero_fill;
    u32 characteristics;
} TlsDirectory;

__declspec(allocate(".rdata$T")) const TlsDirectory _tls_used = {
    (u64)dep_tls_template,
    (u64)dep_tls_template + sizeof(dep_tls_template),
    (u64)&dep_tls_index,
    (u64)dep_tls_callbacks,
    0,
    0,
};

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) {
        /* TLS process-attach callbacks must run before DllMain. */
        XenoraDepInit = XenoraDepTls == 11 ? 13 : 0xBAD;
    }
    return 1;
}
