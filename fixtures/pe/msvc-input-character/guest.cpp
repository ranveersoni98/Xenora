// SPDX-License-Identifier: GPL-3.0-or-later
// Original compiled guest for the bounded Microsoft x64 input-character
// path. Ordinary C++ reads single characters through sgetc, sbumpc, istream
// peek and both single-character get overloads; the compiler chooses every
// runtime call. Exit status 0 means every check passed; each other status
// names the first failed check.
#include "streambuf.hpp"

// Feed source: the derived streambuf override answers underflow and uflow
// from a scripted byte sequence and counts every invocation.
struct Feed : Streambuf {
    static const int SOURCE_LEN = 4;
    char source[4];
    int position;
    int underflows;
    int uflows;
    bool dry;

    Feed() : position(0), underflows(0), uflows(0), dry(false) {
        source[0] = 'a';
        source[1] = 'b';
        source[2] = 'c';
        source[3] = 'd';
    }

    int underflow() override {
        underflows += 1;
        if (dry || position >= SOURCE_LEN) {
            return -1;
        }
        return static_cast<unsigned char>(source[position]);
    }

    int uflow() override {
        uflows += 1;
        if (dry || position >= SOURCE_LEN) {
            return -1;
        }
        return static_cast<unsigned char>(source[position++]);
    }

    int overflow(int) override { return -1; }
    int pbackfail(int) override { return -1; }
    void* seekoff(i64, u32, u32) override { return nullptr; }
    void* seekpos(void*, u32) override { return nullptr; }

    void install_get_area(char* first, int capacity) {
        setg(first, first, first + capacity);
    }
};

void operator delete(void*, unsigned long long) noexcept {}

extern "C" void dummy_destructor_slot() {}

extern "C" void entry() {
    Feed buffer;
    char get_storage[8];

    // 1. With a get area installed, sgetc reads without consuming: the answer
    // repeats and neither cursor nor count move.
    get_storage[0] = 'x';
    get_storage[1] = 'y';
    buffer.install_get_area(get_storage, 2);
    check(buffer.sgetc() == 'x', 2);
    check(buffer.sgetc() == 'x', 3);
    SbufMirror* fields = reinterpret_cast<SbufMirror*>(&buffer);
    u64 cursor = *reinterpret_cast<u64*>(fields->ignext);
    u32 count = *reinterpret_cast<u32*>(fields->igcount);
    check(cursor == reinterpret_cast<u64>(get_storage) && count == 2, 4);

    // 2. sbumpc reads and consumes: the cursor advances, the count shrinks,
    // and the answer walks the buffer.
    check(buffer.sbumpc() == 'x', 5);
    check(buffer.sbumpc() == 'y', 6);
    cursor = *reinterpret_cast<u64*>(fields->ignext);
    count = *reinterpret_cast<u32*>(fields->igcount);
    check(cursor == reinterpret_cast<u64>(get_storage) + 2 && count == 0, 7);

    // 3. An empty area falls to the virtual overrides: sgetc to underflow
    // without consuming, sbumpc to uflow consuming the feed.
    check(buffer.sgetc() == 'a' && buffer.underflows == 1 && buffer.position == 0, 8);
    check(buffer.sbumpc() == 'a' && buffer.uflows == 1 && buffer.position == 1, 9);

    // 4. A dry feed answers EOF exactly.
    buffer.dry = true;
    check(buffer.sgetc() == -1, 10);
    check(buffer.sbumpc() == -1, 11);
    buffer.dry = false;

    // 5. The istream path: peek returns without consuming, get consumes and
    // counts, the reference overload writes its answer.
    Feed stream_buffer;
    // Guest-owned virtual tables: the documented bounded contract leaves the
    // vbtable and virtual-table words to the guest. The values are the
    // compiler's ABI facts for a standalone narrow basic_istream: virtual base
    // displacement 16, one valid virtual-table slot.
    static u32 istream_vbtable[2] = {0, 24};
    static void* istream_vftable[1] = {reinterpret_cast<void*>(&dummy_destructor_slot)};
    {
        std::istream stream(&stream_buffer);
        Mirror* stream_mirror = reinterpret_cast<Mirror*>(&stream);
        stream_mirror->vbtable = reinterpret_cast<const int*>(istream_vbtable);
        stream_mirror->vftable = istream_vftable;

        check(stream.peek() == 'a', 12);
        check(stream.peek() == 'a' && stream_buffer.uflows == 0, 13);
        check(stream.get() == 'a' && stream_buffer.position == 1, 14);
        check(stream.gcount() == 1, 15);

        char out = 0;
        std::istream& back = stream.get(out);
        check(&back == &stream && out == 'b' && stream_buffer.position == 2, 16);
        check(stream.gcount() == 1, 17);

        // 6. Extraction to the end of the feed: two more characters, then EOF.
        check(stream.get() == 'c', 18);
        check(stream.get() == 'd', 19);
        check(stream.get() == -1, 20);
        check(stream.gcount() == 0, 21);
        Mirror* mirror = reinterpret_cast<Mirror*>(&stream);
        check((mirror->state & 3) == 3, 22); // eofbit | failbit

        // 7. peek at the end merges eofbit alone: failbit was already set by
        // the get above, so a fresh stream proves the distinction.
    }
    {
        Feed empty_feed;
        empty_feed.dry = true;
        std::istream fresh(&empty_feed);
        Mirror* fresh_fields = reinterpret_cast<Mirror*>(&fresh);
        fresh_fields->vbtable = reinterpret_cast<const int*>(istream_vbtable);
        fresh_fields->vftable = istream_vftable;
        check(fresh.peek() == -1, 23);
        Mirror* fresh_mirror = reinterpret_cast<Mirror*>(&fresh);
        check((fresh_mirror->state & 3) == 1, 24); // eofbit only
    }
    ExitProcess(0);
}
