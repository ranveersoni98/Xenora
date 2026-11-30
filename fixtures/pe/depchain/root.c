// SPDX-License-Identifier: GPL-3.0-or-later
//
// Dependent module of the Xenora dependency-chain fixture. This no-CRT DLL
// imports the dependency's function and its initialization evidence variable,
// and records what it observed during its own process attach so the consumer
// can prove dependency ordering end-to-end. Nothing here is derived from any
// commercial binary.

typedef unsigned int u32;
typedef unsigned long long u64;

__declspec(dllimport) u32 XenoraDepBase(void);
__declspec(dllimport) u32 XenoraDepInit;

__declspec(dllexport) u32 XenoraRootInit;
__declspec(dllexport) u32 XenoraRootDepInitSeen;

__declspec(dllexport) u32 XenoraRootCompute(u32 value) {
    /* The dependency's IAT binding must be live for this call. */
    return XenoraDepBase() + value;
}

static u32 *root_probe_slot;
static u32 *root_probe_counter;

__declspec(dllexport) void XenoraRootArm(u32 *slot, u32 *counter) {
    root_probe_slot = slot;
    root_probe_counter = counter;
    if (slot != (u32 *)0) {
        *slot = 0;
    }
}

__declspec(allocate(".data")) static unsigned char root_tls_template[8] = {
    1, 1, 2, 3, 5, 8, 13, 21,
};
static u32 root_tls_index;
static u32 root_tls_seen;

static void root_tls_callback(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) {
        root_tls_seen = 7;
    }
}

__declspec(allocate(".data")) static void *root_tls_callbacks[2] = {
    (void *)root_tls_callback,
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
    (u64)root_tls_template,
    (u64)root_tls_template + sizeof(root_tls_template),
    (u64)&root_tls_index,
    (u64)root_tls_callbacks,
    0,
    0,
};

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1) {
        /* The dependency's initialization must already be complete: recording
           its evidence variable proves dependency-first ordering. */
        XenoraRootDepInitSeen = XenoraDepInit;
        XenoraRootInit = root_tls_seen == 7 ? 7 : 0xBAD;
    } else if (reason == 0) {
        if (root_probe_slot != (u32 *)0 && root_probe_counter != (u32 *)0) {
            *root_probe_counter += 1;
            *root_probe_slot = *root_probe_counter;
        }
    }
    return 1;
}
