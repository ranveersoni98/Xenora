// SPDX-License-Identifier: GPL-3.0-or-later
// Original compiled guest for the bounded Microsoft x64 basic_ostream<char>
// lifecycle. Ordinary C++ constructs, writes, flushes and destroys output
// streams; the compiler chooses every runtime call. Exit status 0 means every
// check passed; each other status names the first failed check.
#include "ostream.hpp"

extern "C" __declspec(dllimport) const int ostream_vbtable[2] __asm(
    "??_8?$basic_ostream@DU?$char_traits@D@std@@@std@@7B@");

static Mirror* view(void* object) {
    return reinterpret_cast<Mirror*>(object);
}

static void poison(void* object, u64 bytes) {
    u64* words = reinterpret_cast<u64*>(object);
    for (u64 i = 0; i < bytes / 8; ++i) {
        words[i] = 0xA5A500000000ull + i;
    }
}

static void check(bool condition, u32 status) {
    if (!condition) {
        ExitProcess(status);
    }
}

static u64 locale_implementation(u64 locale) {
    return *reinterpret_cast<u64*>(locale);
}

static u32 locale_references(u64 implementation) {
    return *reinterpret_cast<u32*>(implementation + 8);
}

// Every word except the four alignment bytes before vtordisp is written: the
// vbtable and virtual-table pointers and vtordisp by the most-derived
// constructor, the rest by basic_ios::init.
static void check_complete(void* object, Buffer* buffer, u32 state, u32 status) {
    Mirror* fields = view(object);
    check(fields->vbtable == ostream_vbtable, status);
    check(ostream_vbtable[0] == 0 && ostream_vbtable[1] == 16 && fields->vtordisp == 0,
          status + 1);
    check(fields->vftable != nullptr && fields->vftable[0] != nullptr, status + 2);
    check(fields->standard == 0 && fields->state == state && fields->exceptions == 0 &&
              fields->flags == 0x0201 && fields->reserved_flags == 0 &&
              fields->precision == 6 && fields->width == 0 && fields->array == 0 &&
              fields->callbacks == 0 && fields->locale != 0 &&
              fields->streambuf == reinterpret_cast<u64>(buffer) && fields->tie == 0 &&
              fields->fill == 0x20,
          status + 3);
    check(heap_live(fields->locale) && locale_references(locale_implementation(fields->locale)) == 3,
          status + 4);
}

// An ordinary derived stream with a data member before the virtual base, so
// the base lives at 24 after the member, alignment padding and vtordisp, and
// only the derived vbtable says so.
struct Tagged : std::ostream {
    u64 tag;
    explicit Tagged(Streambuf* buffer) : std::ostream(buffer), tag(0x7A66) {}
};

static void* const* stack_vftable;

static void automatic_object() {
    void* table[15];
    Buffer buffer;
    init_buffer(&buffer, table);
    u64 locale;
    u64 implementation;
    {
        std::ostream stream(reinterpret_cast<Streambuf*>(&buffer));
        check_complete(&stream, &buffer, 0, 10);
        locale = view(&stream)->locale;
        implementation = locale_implementation(locale);
        stack_vftable = view(&stream)->vftable;
        check(&stream.write("abc", 3) == &stream, 15);
        check(buffer.locks == 1 && buffer.writes == 1 && buffer.unlocks == 1, 16);
        check(buffer.bytes[0] == 'a' && buffer.bytes[1] == 'b' && buffer.bytes[2] == 'c', 17);
        check(&stream.flush() == &stream, 18);
        check(buffer.syncs == 1 && buffer.locks == 2 && buffer.unlocks == 2, 19);
        check(view(&stream)->state == 0, 20);
    }
    check(!heap_live(locale), 21);
    check(locale_references(implementation) == 2, 22);
}

static void null_buffer() {
    u64 locale;
    {
        std::ostream stream(nullptr);
        check_complete(&stream, nullptr, 4, 30);
        locale = view(&stream)->locale;
        check(view(&stream)->vftable == stack_vftable, 35);
    }
    check(!heap_live(locale), 36);
}

static void heap_objects() {
    void* table[15];
    Buffer buffer;
    init_buffer(&buffer, table);

    std::ostream* stream = new std::ostream(reinterpret_cast<Streambuf*>(&buffer));
    check(stream != nullptr && heap_live(reinterpret_cast<u64>(stream)), 40);
    check_complete(stream, &buffer, 0, 41);
    u64 locale = view(stream)->locale;
    u64 storage = reinterpret_cast<u64>(stream);
    delete stream;
    check(!heap_live(locale), 46);
    check(!heap_live(storage), 47);

    // Deleting through the base class pointer dispatches through the same
    // virtual table entry with `this` at the basic_ios subobject.
    std::ios_base* base = new std::ostream(reinterpret_cast<Streambuf*>(&buffer));
    Mirror* fields = reinterpret_cast<Mirror*>(reinterpret_cast<u8*>(base) - 16);
    check(fields->streambuf == reinterpret_cast<u64>(&buffer), 48);
    locale = fields->locale;
    storage = reinterpret_cast<u64>(fields);
    delete base;
    check(!heap_live(locale), 49);
    check(!heap_live(storage), 50);
}

static void storage_reuse() {
    void* table[15];
    Buffer buffer;
    init_buffer(&buffer, table);
    alignas(8) static u8 storage[sizeof(std::ostream)];

    for (u32 round = 0; round < 2; ++round) {
        poison(storage, sizeof(storage));
        std::ostream* stream = new (storage) std::ostream(reinterpret_cast<Streambuf*>(&buffer));
        check(reinterpret_cast<u8*>(stream) == storage, 60);
        check_complete(stream, &buffer, 0, 61);
        u64 locale = view(stream)->locale;
        // A virtual destructor call without deletion: the storage stays.
        stream->~basic_ostream();
        check(!heap_live(locale), 66);
    }
}

static void derived_object() {
    void* table[15];
    Buffer buffer;
    init_buffer(&buffer, table);
    u64 locale;
    {
        Tagged stream(reinterpret_cast<Streambuf*>(&buffer));
        u8* top = reinterpret_cast<u8*>(&stream);
        u8* ios = reinterpret_cast<u8*>(static_cast<std::ios_base*>(&stream));
        check(ios - top == 24 && stream.tag == 0x7A66, 70);
        // Aligning the mirror's virtual base overlays the vtordisp and every
        // virtual-base member; the derived data member remains outside it.
        Mirror* fields = reinterpret_cast<Mirror*>(ios - 16);
        const int* vbtable = *reinterpret_cast<const int* const*>(top);
        // The derived class owns its vbtable and its final virtual table, and
        // leaves vtordisp at zero for the complete derived object.
        check(vbtable != ostream_vbtable && vbtable[1] == 24 && fields->vtordisp == 0 &&
                  fields->vftable != stack_vftable,
              71);
        check(fields->state == 0 && fields->flags == 0x0201 && fields->precision == 6 &&
                  fields->streambuf == reinterpret_cast<u64>(&buffer) && fields->fill == 0x20,
              72);
        locale = fields->locale;
        check(heap_live(locale), 73);
        check(&stream.write("xyz", 3) == &stream && buffer.bytes[0] == 'x', 74);
        check(&stream.flush() == &stream && buffer.syncs == 1, 75);
    }
    check(!heap_live(locale), 76);
}

extern "C" void entry() {
    automatic_object();
    null_buffer();
    heap_objects();
    storage_reuse();
    derived_object();
    ExitProcess(0);
}
