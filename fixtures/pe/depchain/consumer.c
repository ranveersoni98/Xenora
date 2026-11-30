// SPDX-License-Identifier: GPL-3.0-or-later
//
// Dependency-chain fixture consumer. This no-CRT EXE loads the dependent
// module by name, expecting the runtime loader to map and initialize its
// in-store dependency first. Distinct small statuses identify failed steps;
// success exits with the exact checksum 125. Nothing here is derived from
// any commercial binary.

typedef unsigned int u32;
typedef unsigned long long u64;

__declspec(dllimport) void *LoadLibraryA(const char *name);
__declspec(dllimport) void *GetProcAddress(void *module, const char *name);
__declspec(dllimport) void ExitProcess(u32 status);

typedef u32 (*XenoraRootComputeFn)(u32);

static XenoraRootComputeFn as_function(void *address) {
    union {
        void *object;
        XenoraRootComputeFn function;
    } convert;
    convert.object = address;
    return convert.function;
}

void entry(void) {
    void *module = LoadLibraryA("xenora_root.dll");
    if (module == 0) {
        ExitProcess(31);
    }

    XenoraRootComputeFn compute = as_function(GetProcAddress(module, "XenoraRootCompute"));
    if (compute == (XenoraRootComputeFn)0) {
        ExitProcess(32);
    }
    u32 *init = (u32 *)GetProcAddress(module, "XenoraRootInit");
    if (init == (u32 *)0) {
        ExitProcess(33);
    }
    u32 *dep_seen = (u32 *)GetProcAddress(module, "XenoraRootDepInitSeen");
    if (dep_seen == (u32 *)0) {
        ExitProcess(34);
    }

    /* 105 + 7 + 13 = 125: the cross-module call bound live, the root's own
       TLS ran before its DllMain, and the dependency's initialization had
       already completed when the root attached. */
    u32 checksum = compute(5) + *init + *dep_seen;
    if (checksum != 125) {
        ExitProcess(35);
    }
    ExitProcess(checksum);
}
