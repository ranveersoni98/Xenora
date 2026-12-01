// SPDX-License-Identifier: GPL-3.0-or-later
//
// Dependency-chain fixture consumer. This no-CRT EXE loads the dependent
// module by name, expecting the runtime loader to map and initialize its
// in-store dependency first. Distinct small statuses identify failed steps;
// the load checksum must equal 125 before the cascade proof exits 99. Nothing here is derived from
// any commercial binary.

typedef unsigned int u32;
typedef unsigned long long u64;

__declspec(dllimport) void *LoadLibraryA(const char *name);
__declspec(dllimport) void *GetProcAddress(void *module, const char *name);
__declspec(dllimport) void *GetModuleHandleA(const char *name);
__declspec(dllimport) int FreeLibrary(void *module);
__declspec(dllimport) void ExitProcess(u32 status);

typedef void (*XenoraArmFn)(u32 *slot, u32 *counter);

static XenoraArmFn as_arm(void *address) {
    union {
        void *object;
        XenoraArmFn function;
    } convert;
    convert.object = address;
    return convert.function;
}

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

    /* Cascade ordering proof: arm both modules against one shared counter
       in this image's memory, then free the root. The root's detach must
       complete before the dependency's — reverse initialization order —
       while the cascade drops the dependency's batch reference. */
    u32 root_position = 0;
    u32 dep_position = 0;
    u32 counter = 0;
    XenoraArmFn root_arm = as_arm(GetProcAddress(module, "XenoraRootArm"));
    if (root_arm == (XenoraArmFn)0) {
        ExitProcess(36);
    }
    root_arm(&root_position, &counter);
    /* GetModuleHandle does not count a reference, so arming the dependency
       does not perturb the cascade. */
    void *dep = GetModuleHandleA("xenora_dep.dll");
    if (dep == (void *)0) {
        ExitProcess(37);
    }
    XenoraArmFn dep_arm = as_arm(GetProcAddress(dep, "XenoraDepArm"));
    if (dep_arm == (XenoraArmFn)0) {
        ExitProcess(38);
    }
    dep_arm(&dep_position, &counter);

    if (FreeLibrary(module) == 0) {
        ExitProcess(39);
    }
    /* Positions are one-based counter samples: the root must detach first. */
    if (root_position == 0 || dep_position == 0) {
        ExitProcess(40);
    }
    if (root_position != 1 || dep_position != 2 || counter != 2) {
        ExitProcess(41);
    }
    if (GetModuleHandleA("xenora_root.dll") != (void *)0 ||
        GetModuleHandleA("xenora_dep.dll") != (void *)0) {
        ExitProcess(47);
    }
    ExitProcess(99);
}

/* Second experiment entry: the consumer counts the dependency itself, so the
   cascade must leave it alive when the root unloads. */
void entry_survive(void) {
    void *root = LoadLibraryA("xenora_root.dll");
    if (root == (void *)0) {
        ExitProcess(31);
    }
    /* The consumer's own reference: count rises above the batch reference. */
    void *dep_counted = LoadLibraryA("xenora_dep.dll");
    if (dep_counted == (void *)0) {
        ExitProcess(42);
    }
    if (FreeLibrary(root) == 0) {
        ExitProcess(39);
    }
    if (GetModuleHandleA("xenora_root.dll") != (void *)0) {
        ExitProcess(47);
    }
    /* The cascade dropped only the batch reference: the dependency survives
       and its exports remain callable. */
    typedef u32 (*XenoraDepBaseFn)(void);
    union {
        void *object;
        XenoraDepBaseFn function;
    } convert;
    convert.object = GetProcAddress(dep_counted, "XenoraDepBase");
    if (convert.function == (XenoraDepBaseFn)0) {
        ExitProcess(43);
    }
    if (convert.function() != 100) {
        ExitProcess(44);
    }
    if (FreeLibrary(dep_counted) == 0) {
        ExitProcess(45);
    }
    /* Fully released now: the handle must no longer resolve. */
    if (GetModuleHandleA("xenora_dep.dll") != (void *)0) {
        ExitProcess(46);
    }
    ExitProcess(98);
}
