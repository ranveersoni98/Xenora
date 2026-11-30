// SPDX-License-Identifier: GPL-3.0-or-later
// Original global allocation functions shared by the ios_base sparse storage
// guests. The allocation functions use the CRT heap, as a
// Microsoft-toolchain program's do. Only the virtual deleting destructor the
// compiler emits references them; the guests themselves never delete.
#include "xalloc.hpp"

void* operator new(u64 size) {
    return malloc(size);
}

void operator delete(void* address) noexcept {
    free(address);
}

void operator delete(void* address, u64) noexcept {
    free(address);
}
