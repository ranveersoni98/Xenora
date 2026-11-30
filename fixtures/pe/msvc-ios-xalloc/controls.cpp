// SPDX-License-Identifier: GPL-3.0-or-later
// Original raw-ABI controls for the bounded Microsoft x64 ios_base sparse
// storage. Each mode meets the runtime with an array chain or object the
// supported contract must not accept and must stop with a memory fault or an
// explicit refusal; reaching ExitProcess(9) means the runtime accepted an
// input it must not accept.
#include "xalloc.hpp"

extern "C" {
__declspec(dllimport) long* raw_iword(void* object, int index)
    __asm("?iword@ios_base@std@@QEAAAEAJH@Z");
__declspec(dllimport) void raw_base_destroy(void* object)
    __asm("??1ios_base@std@@UEAA@XZ");
}

[[maybe_unused]] alignas(8) static u8 storage[sizeof(ProbeDerived)];
// A node-shaped record the runtime never allocated: foreign by construction.
[[maybe_unused]] alignas(8) static u8 foreign[24];

[[maybe_unused]] static Mirror* view(void* object) {
    return reinterpret_cast<Mirror*>(object);
}

[[maybe_unused]] static ProbeDerived* initialized() {
    auto* stream = new (storage) ProbeDerived();
    stream->initialize(nullptr, false);
    return stream;
}

extern "C" void entry() {
#if defined(XENORA_UNKNOWN_ARRAY)
    ProbeDerived* stream = initialized();
    view(stream)->array = reinterpret_cast<u64>(foreign);
    raw_base_destroy(stream);
#elif defined(XENORA_CORRUPT_CYCLE)
    ProbeDerived* stream = initialized();
    long* lo = raw_iword(stream, 3);
    *lo = 1;
    // Point the node's next link at itself: a cycle of runtime-owned nodes.
    *reinterpret_cast<u64*>(reinterpret_cast<u8*>(lo) - NODE_LO_OFFSET) =
        reinterpret_cast<u64>(lo) - NODE_LO_OFFSET;
    raw_base_destroy(stream);
#elif defined(XENORA_FOREIGN_ACCESS)
    ProbeDerived* stream = initialized();
    view(stream)->array = reinterpret_cast<u64>(foreign);
    raw_iword(stream, 3);
#elif defined(XENORA_UNKNOWN_CALLBACKS)
    ProbeDerived* stream = initialized();
    raw_iword(stream, 3);
    view(stream)->callbacks = reinterpret_cast<u64>(foreign);
    raw_base_destroy(stream);
#elif defined(XENORA_FAULT_ACCESS)
    raw_iword(reinterpret_cast<void*>(~u64(0)), 3);
#elif defined(XENORA_FAULT_DESTROY)
    raw_base_destroy(reinterpret_cast<void*>(~u64(0)));
#else
#error "select one control mode"
#endif
    ExitProcess(9);
}
