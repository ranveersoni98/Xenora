// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest for the Microsoft x64 narrow stream formatting controls.
// Ordinary C++ sets and reads flags, precision, width and fill through the
// exact public member functions; the compiler chooses every runtime call.
// Exit status 0 means every check passed; each other status names the first
// failed check.
#include "../msvc-basic-ostream-lifecycle/ostream.hpp"

extern "C" void buffer_lock(Buffer* buffer) { ++buffer->locks; }
extern "C" void buffer_unlock(Buffer* buffer) { ++buffer->unlocks; }
extern "C" i64 buffer_write(Buffer* buffer, const char* text, i64 count) {
    ++buffer->writes;
    for (i64 i = 0; i < count; ++i) {
        buffer->bytes[i] = text[i];
    }
    return buffer->result;
}
extern "C" int buffer_sync(Buffer* buffer) {
    ++buffer->syncs;
    return 0;
}

#ifndef XENORA_INVALID
extern "C" void entry() {
    void* table[15];
    Buffer buffer;
    init_buffer(&buffer, table);
    char storage[sizeof(std::ostream)];
    std::ostream* stream = new (storage) std::ostream(reinterpret_cast<Streambuf*>(&buffer));
    Mirror* mirror = reinterpret_cast<Mirror*>(stream);
    if (mirror->flags != 0x0201) ExitProcess(1);

    // flags replaces under the 16-bit mask and answers the prior value.
    if (stream->flags(0x1FFFF) != 0x0201) ExitProcess(2);
    if (mirror->flags != 0xFFFF) ExitProcess(3);
    if (stream->flags(0) != 0xFFFF) ExitProcess(4);
    if (mirror->flags != 0) ExitProcess(5);

    // setf merges under the mask; the masked overload merges under both.
    if (stream->setf(0x40) != 0) ExitProcess(6);
    if (mirror->flags != 0x40) ExitProcess(7);
    if (stream->setf(0xFFFF0002) != 0x40) ExitProcess(8);
    if (mirror->flags != 0x42) ExitProcess(9);
    if (stream->setf(0x30, 0xF0) != 0x42) ExitProcess(10);
    if (mirror->flags != 0x32) ExitProcess(11);

    // unsetf clears under its mask only.
    stream->unsetf(0x12);
    if (mirror->flags != 0x20) ExitProcess(12);

    // precision and width replace the signed stream sizes, answering prior.
    if (stream->precision(-1) != 6) ExitProcess(13);
    if ((i64)mirror->precision != -1) ExitProcess(14);
    if (stream->width(-7) != 0) ExitProcess(15);
    if ((i64)mirror->width != -7) ExitProcess(16);

    // fill replaces the one-byte member, even with a non-ASCII byte.
    if (stream->fill('\xE9') != 0x20) ExitProcess(17);
    if (mirror->fill != 0xE9) ExitProcess(18);

    // A second object keeps an independent copy of every control.
    char storage2[sizeof(std::ostream)];
    std::ostream* second = new (storage2) std::ostream(reinterpret_cast<Streambuf*>(&buffer));
    Mirror* mirror2 = reinterpret_cast<Mirror*>(second);
    if (mirror2->flags != 0x0201 || mirror2->precision != 6 || mirror2->width != 0 ||
        mirror2->fill != 0x20)
        ExitProcess(19);
    second->~basic_ostream();

    // The unitbuf setter goes through the same flags word: after it, a write
    // flushes the buffer exactly as the output path documents. The width is
    // zeroed first so no padding path is exercised here.
    stream->width(0);
    stream->precision(0);
    stream->setf(0x2);
    if ((mirror->flags & 0x2) == 0) ExitProcess(20);
#ifndef XENORA_NOWRITE
    buffer.result = 2;
    stream->write("ab", 2);
    if (buffer.syncs == 0) ExitProcess(21);
#endif

    stream->~basic_ostream();
    ExitProcess(0);
}
#else
extern "C" void entry() {
    reinterpret_cast<std::ostream*>(~u64(0))->setf(1);
    ExitProcess(22);
}
#endif
