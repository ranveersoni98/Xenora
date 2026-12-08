// SPDX-License-Identifier: GPL-3.0-or-later

typedef unsigned int u32;
typedef unsigned long long u64;
typedef void (*TlsCallback)(void *, u32, void *);

__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);

static volatile u32 attached;
static volatile u32 detached;

static void first(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1)
        attached = 1;
    else if (reason == 0)
        detached = 1;
}

static void second(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1)
        attached = attached * 10 + 2;
    else if (reason == 0) {
        detached = detached * 10 + 2;
#if DETACH_MODE == 1
        detached = *(volatile const u32 *)0x1000;
#elif DETACH_MODE == 2
        ExitProcess(61);
#endif
    }
}

static void third(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    if (reason == 1)
        attached = attached * 10 + 3;
    else if (reason == 0)
        detached = detached * 10 + 3;
}

static unsigned char tls_template[] = {1};
static u32 tls_index;
static TlsCallback callbacks[] = {first, second, third, 0};

struct TlsDirectory {
    u64 start, end, index, callbacks;
    u32 zero_fill, characteristics;
};

__declspec(allocate(".rdata$T")) const struct TlsDirectory _tls_used = {
    (u64)tls_template, (u64)(tls_template + sizeof tls_template),
    (u64)&tls_index, (u64)callbacks, 0, 0,
};

__declspec(dllexport) u32 AttachTrace(void) {
    return attached;
}

int DllMain(void *module, u32 reason, void *reserved) {
    (void)module;
    (void)reserved;
    return reason == 0 ? (int)detached : attached == 123;
}
