// SPDX-License-Identifier: GPL-3.0-or-later
// Original global allocation functions and stream-buffer callbacks shared by
// the basic_ostream<char> lifecycle guests. The allocation functions use the
// CRT heap, as a Microsoft-toolchain program's do.
#include "ostream.hpp"

void* operator new(size_t size) {
    return malloc(size);
}

void operator delete(void* address) noexcept {
    free(address);
}

void operator delete(void* address, size_t) noexcept {
    free(address);
}

extern "C" void buffer_lock(Buffer* buffer) {
    ++buffer->locks;
}

extern "C" void buffer_unlock(Buffer* buffer) {
    ++buffer->unlocks;
}

extern "C" i64 buffer_write(Buffer* buffer, const char* text, i64 count) {
    ++buffer->writes;
    for (i64 i = 0; i < count && i < 8; ++i) {
        buffer->bytes[i] = text[i];
    }
    return buffer->result;
}

extern "C" int buffer_sync(Buffer* buffer) {
    ++buffer->syncs;
    return 0;
}
