// SPDX-License-Identifier: GPL-3.0-or-later
#include "ios.hpp"

inline void* operator new(u64, void* address) noexcept { return address; }
void operator delete(void*, void*) noexcept {}
void operator delete(void*, u64) noexcept {}

extern "C" Probe* XenoraConstructIos(void* storage, Streambuf* buffer) {
    auto* object = new (storage) ProbeDerived();
    object->initialize(buffer, false);
    return object;
}
