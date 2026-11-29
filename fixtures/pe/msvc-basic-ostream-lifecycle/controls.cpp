// SPDX-License-Identifier: GPL-3.0-or-later
// Original raw-ABI controls for the bounded Microsoft x64 basic_ostream<char>
// lifecycle. Each mode passes exact register values the compiled guest never
// produces and must stop with a memory fault or an explicit refusal; reaching
// ExitProcess(9) means the runtime accepted an input it must not accept.
#include "ostream.hpp"

extern "C" {
__declspec(dllimport) void* raw_construct(void* object, void* buffer, u64 standard,
                                          u64 most_derived)
    __asm("??0?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z");
__declspec(dllimport) void raw_destroy_complete(void* object)
    __asm("??_D?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAXXZ");
}

using Deleting = void* (*)(void* ios, u32 flags);

[[maybe_unused]] alignas(8) static u8 storage[sizeof(Mirror)];

extern "C" void entry() {
#if defined(XENORA_FAULT_CONSTRUCT)
    raw_construct(reinterpret_cast<void*>(~u64(0)), nullptr, 0, 1);
#elif defined(XENORA_FAULT_DERIVED)
    // Not most derived: the base must be found through the caller's vbtable.
    reinterpret_cast<Mirror*>(storage)->vbtable = reinterpret_cast<const int*>(0x7FF000000000ull);
    raw_construct(storage, nullptr, 0, 0);
#elif defined(XENORA_FAULT_DESTROY)
    raw_destroy_complete(reinterpret_cast<void*>(~u64(0)));
#elif defined(XENORA_UNSUPPORTED_STANDARD)
    raw_construct(storage, nullptr, 1, 1);
#elif defined(XENORA_UNSUPPORTED_TIDY)
    raw_construct(storage, nullptr, 0, 1);
    reinterpret_cast<Mirror*>(storage)->callbacks = reinterpret_cast<u64>(storage);
    raw_destroy_complete(storage);
#elif defined(XENORA_UNSUPPORTED_ARRAY_DELETE)
    raw_construct(storage, nullptr, 0, 1);
    Deleting slot = reinterpret_cast<Deleting>(reinterpret_cast<Mirror*>(storage)->vftable[0]);
    slot(storage + 16, 3);
#else
#error "select one control mode"
#endif
    ExitProcess(9);
}
