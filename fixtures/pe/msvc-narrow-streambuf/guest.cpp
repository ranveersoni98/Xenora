// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest exercising the three narrow basic_ios stream buffer
// accessors through one source-built output stream: the borrowed pointer,
// the replacing setter with its clear() update, the silent setter, a
// switched put area, independent streams, the null buffer and original
// buffer lifetime.
#include "ios.hpp"

extern "C" void buffer_lock(Buffer* buffer) { ++buffer->locks; }
extern "C" void buffer_unlock(Buffer* buffer) { ++buffer->unlocks; }
extern "C" i64 buffer_write(Buffer* buffer, const char* text, i64 count) {
    ++buffer->writes;
    for (i64 i = 0; i < count && i < 8; ++i) {
        buffer->bytes[i] = text[i];
    }
    return buffer->result;
}

extern "C" void entry() {
#ifdef XENORA_INVALID
    reinterpret_cast<std::ostream*>(~u64(0))->rdbuf();
    ExitProcess(20);
#else
    void* table1[15];
    Buffer b1;
    init_buffer(&b1, table1);
    void* table2[15];
    Buffer b2;
    init_buffer(&b2, table2);

    char storage[sizeof(std::ostream)];
    std::ostream* stream = new (storage) std::ostream(reinterpret_cast<Streambuf*>(&b1));
    Mirror* mirror = reinterpret_cast<Mirror*>(stream);

    // Construction over the non-null buffer leaves a good stream borrowing it.
    if (mirror->state != 0) ExitProcess(1);
    if (stream->rdbuf() != reinterpret_cast<Streambuf*>(&b1)) ExitProcess(2);

#ifdef XENORA_EXCEPTION
    // An exception mask intersecting the documented update stops the guest.
    mirror->exceptions = 4;
    stream->rdbuf(nullptr);
    ExitProcess(21);
#endif

    // The replacing setter answers the previous pointer, installs the
    // replacement and clears the state because the buffer is non-null.
    if (stream->rdbuf(reinterpret_cast<Streambuf*>(&b2)) != reinterpret_cast<Streambuf*>(&b1)) ExitProcess(3);
    if (stream->rdbuf() != reinterpret_cast<Streambuf*>(&b2)) ExitProcess(4);
    if (mirror->state != 0) ExitProcess(5);

    // The switched put area: output reaches only the replacement buffer.
    stream->write("xy", 2);
    if (b2.writes != 1 || b2.bytes[0] != 'x' || b2.bytes[1] != 'y') ExitProcess(6);
    if (b1.writes != 0) ExitProcess(7);

    // The null buffer sets badbit through the documented clear() update.
    if (stream->rdbuf(nullptr) != reinterpret_cast<Streambuf*>(&b2)) ExitProcess(8);
    if (mirror->state != 4) ExitProcess(9);
    if (stream->rdbuf() != nullptr) ExitProcess(10);

    // set_rdbuf changes the pointer silently: the badbit state is preserved.
    stream->set_rdbuf(reinterpret_cast<Streambuf*>(&b1));
    if (stream->rdbuf() != reinterpret_cast<Streambuf*>(&b1)) ExitProcess(11);
    if (mirror->state != 4) ExitProcess(12);

    // An independent stream over the original buffer is unaffected by the
    // first stream's state and shares nothing of it.
    char storage2[sizeof(std::ostream)];
    std::ostream* other = new (storage2) std::ostream(reinterpret_cast<Streambuf*>(&b1));
    Mirror* mirror2 = reinterpret_cast<Mirror*>(other);
    if (other->rdbuf() != reinterpret_cast<Streambuf*>(&b1)) ExitProcess(13);
    if (mirror2->state != 0) ExitProcess(14);
    if (mirror->state != 4) ExitProcess(15);
    ExitProcess(0);
#endif
}
