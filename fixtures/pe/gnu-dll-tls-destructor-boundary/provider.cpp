// SPDX-License-Identifier: GPL-3.0-or-later

#include <cstdint>

namespace {
unsigned attached;
unsigned initialized;
unsigned destroyed;

__attribute__((noinline)) unsigned seed() {
    ++initialized;
    return attached + initialized;
}

struct Sample {
    unsigned value = seed();
#ifdef NONTRIVIAL_TLS
    ~Sample() { ++destroyed; }
#endif
};

thread_local Sample current;
}

extern "C" int DllMain(void *, unsigned reason, void *) {
    if (reason == 1)
        attached = 40;
    return 1;
}

extern "C" __declspec(dllexport) unsigned ReadAndReplaceTls(unsigned replacement,
                                                           std::uintptr_t *address) {
    *address = reinterpret_cast<std::uintptr_t>(&current);
    const unsigned old = current.value;
    current.value = replacement;
    return old;
}

extern "C" __declspec(dllexport) unsigned TlsLifecycle(unsigned *count, unsigned *destructions) {
    *count = initialized;
    *destructions = destroyed;
    return attached;
}
