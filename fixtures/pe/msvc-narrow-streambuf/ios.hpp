// SPDX-License-Identifier: GPL-3.0-or-later
// Original declarations for the Microsoft x64 narrow basic_ios stream buffer
// accessor guest. The class shapes and member order follow only the pinned
// public Microsoft STL sources at commit 0cabaf3c7e0a73fe3040aabce40cd8833e80392b.
// No vendor header is included and no member function has a body, so the
// compiler calls the runtime's exports exactly as an ordinary dllimport
// caller does, including the hidden most-derived constructor flag.
#pragma once

using u8 = unsigned char;
using u32 = unsigned int;
using u64 = unsigned long long;
using i64 = long long;
using size_t = decltype(sizeof(0));

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
}

inline void* operator new(size_t, void* place) noexcept {
    return place;
}

namespace std {
template <class Elem>
struct char_traits {};
template <class Elem, class Traits>
class basic_streambuf;

class __declspec(dllimport) ios_base {
public:
    typedef int fmtflags;
    typedef i64 streamsize;

    virtual ~ios_base() noexcept;

    fmtflags flags(fmtflags);
    fmtflags setf(fmtflags);
    fmtflags setf(fmtflags, fmtflags);
    void unsetf(fmtflags);
    streamsize precision(streamsize);
    streamsize width(streamsize);

protected:
    ios_base();

private:
    u64 standard_;
    u32 state_;
    u32 exceptions_;
    u32 flags_;
    i64 precision_;
    i64 width_;
    void* array_;
    void* callbacks_;
    void* locale_;
};

template <class Elem, class Traits>
class basic_ios : public ios_base {
public:
    typedef Elem char_type;

    ~basic_ios() noexcept override;
    char_type fill(char_type);
    basic_streambuf<Elem, Traits>* rdbuf() const;
    basic_streambuf<Elem, Traits>* rdbuf(basic_streambuf<Elem, Traits>* buffer);
    void set_rdbuf(basic_streambuf<Elem, Traits>* buffer);

protected:
    basic_ios();

private:
    basic_streambuf<Elem, Traits>* buffer_;
    void* tie_;
    Elem fill_;
};

#pragma vtordisp(push, 2)
template <class Elem, class Traits>
class basic_ostream : virtual public basic_ios<Elem, Traits> {
public:
    explicit basic_ostream(basic_streambuf<Elem, Traits>* buffer, bool standard = false);
    ~basic_ostream() noexcept override;
    basic_ostream& write(const Elem* text, i64 count);
};
#pragma vtordisp(pop)

extern template class __declspec(dllimport) basic_ios<char, char_traits<char>>;
extern template class __declspec(dllimport) basic_ostream<char, char_traits<char>>;
using ostream = basic_ostream<char, char_traits<char>>;
} // namespace std

using Streambuf = std::basic_streambuf<char, std::char_traits<char>>;

// Read-only mirror of a complete x64 basic_ostream<char>, exactly as the
// lifecycle fixture mirrors it: vbtable at 0, virtual basic_ios base at 8.
struct Mirror {
    const int* vbtable; // 0
    u32 padding_before_vtordisp; // 8
    u32 vtordisp; // 12
    void** vftable; // 16
    u64 standard; // 24
    u32 state; // 32
    u32 exceptions; // 36
    u32 flags; // 40
    u32 reserved_flags; // 44
    u64 precision; // 48
    u64 width; // 56
    u64 array; // 64
    u64 callbacks; // 72
    u64 locale; // 80
    u64 streambuf; // 88
    u64 tie; // 96
    u8 fill; // 104
    u8 padding[7];
};
static_assert(sizeof(Mirror) == 112, "x64 basic_ostream<char> size");
static_assert(sizeof(std::ostream) == sizeof(Mirror), "compiler layout");

// A guest-owned stand-in for a stream buffer: only the virtual slots the
// bounded write service calls are populated.
struct Buffer {
    void** vtable;
    u32 locks;
    u32 unlocks;
    u32 writes;
    u32 syncs;
    i64 result;
    char bytes[8];
};

extern "C" void buffer_lock(Buffer* buffer);
extern "C" void buffer_unlock(Buffer* buffer);
extern "C" i64 buffer_write(Buffer* buffer, const char* text, i64 count);

inline void init_buffer(Buffer* buffer, void** table) {
    for (int i = 0; i < 15; ++i) {
        table[i] = nullptr;
    }
    table[1] = reinterpret_cast<void*>(&buffer_lock);
    table[2] = reinterpret_cast<void*>(&buffer_unlock);
    table[9] = reinterpret_cast<void*>(&buffer_write);
    buffer->vtable = table;
    buffer->locks = buffer->unlocks = buffer->writes = buffer->syncs = 0;
    buffer->result = 3;
    for (int i = 0; i < 8; ++i) {
        buffer->bytes[i] = 0;
    }
}
