// SPDX-License-Identifier: GPL-3.0-or-later
// Original compiled guest for the bounded Microsoft x64 output-character
// path. Ordinary C++ writes single characters through sputc and ostream::put;
// the compiler chooses every runtime call. Exit status 0 means every check
// passed; each other status names the first failed check.
#include "streambuf.hpp"

// Capture sink: the derived streambuf override counts overflow invocations and
// records the written characters in order.
struct Capture : Streambuf {
    char captured[64];
    int length;
    int overflows;
    bool fail;

    Capture() : length(0), overflows(0), fail(false) {}

    int overflow(int ch) override {
        overflows += 1;
        if (fail || ch == -1) {
            return -1;
        }
        captured[length++] = static_cast<char>(ch);
        return ch;
    }

    // Real stream buffer implementations override the extraction and seeking
    // virtuals they do not support; these answers are the documented failure
    // values compiled into the derived vtable.
    int pbackfail(int) override { return -1; }
    int underflow() override { return -1; }
    void* seekoff(i64, u32, u32) override { return nullptr; }
    void* seekpos(void*, u32) override { return nullptr; }

    // setp is protected; the derived class exposes it exactly as a real
    // stream buffer implementation would for its own storage.
    void install_put_area(char* first, int capacity) {
        setp(first, first, first + capacity);
    }
};

static Capture* sink;
static char put_storage[8];

void operator delete(void*, unsigned long long) noexcept {}

extern "C" void entry() {
    Capture buffer;
    sink = &buffer;

    // 1. No put area: sputc falls to the virtual overflow override.
    int answer = buffer.sputc('A');
    check(answer == 'A', 2);
    check(buffer.overflows == 1 && buffer.length == 1 && buffer.captured[0] == 'A', 3);

    // 2. With a put area installed the characters go directly into the buffer:
    // no overflow, the cursor advances and the count shrinks.
    buffer.install_put_area(put_storage, 4);
    answer = buffer.sputc('B');
    check(answer == 'B' && buffer.overflows == 1, 4);
    check(put_storage[0] == 'B', 5);
    SbufMirror* fields = reinterpret_cast<SbufMirror*>(&buffer);
    u64 cursor = *reinterpret_cast<u64*>(fields->ipnext);
    u32 count = *reinterpret_cast<u32*>(fields->ipcount);
    check(cursor == reinterpret_cast<u64>(put_storage) + 1 && count == 3, 6);

    // 3. Fill the area: three more direct writes, then one overflow.
    buffer.sputc('C');
    buffer.sputc('D');
    buffer.sputc('E');
    check(buffer.overflows == 1, 7);
    answer = buffer.sputc('F');
    check(answer == 'F' && buffer.overflows == 2 && buffer.captured[1] == 'F', 8);

    // 4. overflow answering EOF propagates exactly.
    buffer.fail = true;
    answer = buffer.sputc('G');
    check(answer == -1, 9);
    buffer.fail = false;

    // 5. A null-object read boundary stays outside the positive path: the
    // stream construction exercises the full put lifecycle below.
    Capture stream_buffer;
    Capture* saved = sink;
    sink = &stream_buffer;
    {
        std::ostream stream(&stream_buffer);
        Mirror* mirror = reinterpret_cast<Mirror*>(&stream);

        // 6. put with width zero writes exactly one character.
        stream.put('x');
        check(stream_buffer.length == 1 && stream_buffer.captured[0] == 'x', 10);
        check(mirror->state == 0, 11);

        // 7. Width four right-adjusts with the space fill, then resets width.
        mirror->width = 4;
        stream.put('y');
        check(stream_buffer.length == 5, 12);
        check(stream_buffer.captured[1] == ' ' && stream_buffer.captured[2] == ' ' &&
                  stream_buffer.captured[3] == ' ' && stream_buffer.captured[4] == 'y',
              13);
        check(mirror->width == 0, 14);

        // 8. Left-adjusted padding follows the character.
        mirror->flags |= 0x40;
        mirror->width = 3;
        stream.put('z');
        check(stream_buffer.captured[5] == 'z' && stream_buffer.captured[6] == ' ' &&
                  stream_buffer.captured[7] == ' ',
              15);
        mirror->flags &= ~0x40u;

        // 9. unitbuf flushes through sync after the insertion: the base sync is
        // a no-op success, and the stream still answers the insertion.
        mirror->flags |= 0x2;
        stream.put('u');
        check(stream_buffer.captured[8] == 'u' && mirror->state == 0, 16);
        mirror->flags &= ~0x2u;

        // 10. A failing overflow merges badbit and stops the insertion.
        stream_buffer.fail = true;
        stream.put('q');
        check((mirror->state & 4) != 0, 17);
    }
    sink = saved;
    ExitProcess(0);
}
