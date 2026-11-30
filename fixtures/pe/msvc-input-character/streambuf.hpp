// SPDX-License-Identifier: GPL-3.0-or-later
// Original declarations for the bounded Microsoft x64 input-character guests.
// The class shapes and member order follow only the pinned public Microsoft
// STL sources at commit 0cabaf3c7e0a73fe3040aabce40cd8833e80392b. No vendor
// header is included and no member function has a body, so the compiler calls
// the runtime's exports exactly as an ordinary dllimport caller does.
#pragma once

using u8 = unsigned char;
using u16 = unsigned short;
using u32 = unsigned int;
using u64 = unsigned long long;
using i64 = long long;
using size_t = decltype(sizeof(0));

extern "C" {
__declspec(dllimport) void ExitProcess(u32);
}

namespace std {

template <class Elem>
struct char_traits {};

class locale;

template <class Elem, class Traits>
class __declspec(dllimport) basic_streambuf {
public:
    virtual ~basic_streambuf() noexcept;

    int sputc(Elem ch);
    i64 sputn(const Elem* text, i64 count);
    int sgetc();
    int sbumpc();

protected:
    basic_streambuf();
    void setp(Elem* first, Elem* next, Elem* end) {
        // Inline in the public header: installs the put range through the
        // in-object indirection fields. Written here exactly as the pinned
        // source documents the effect.
        _IPfirst = &_Pfirst;
        _IPnext = &_Pnext;
        _IGcount = &_Gcount;
        _IPcount = &_Pcount;
        _Pfirst = first;
        _Pnext = next;
        _Pcount = static_cast<int>(end - next);
    }
    void setg(Elem* first, Elem* next, Elem* end) {
        // Inline in the public header: installs the get range through the
        // in-object indirection fields.
        _IGfirst = &_Gfirst;
        _IGnext = &_Gnext;
        _IGcount = &_Gcount;
        _IPcount = &_Pcount;
        _Gfirst = first;
        _Gnext = next;
        _Gcount = static_cast<int>(end - next);
    }

public:
    virtual void _Lock();
    virtual void _Unlock();

protected:
    virtual int overflow(int ch = -1);
    virtual int pbackfail(int ch = -1);
    virtual i64 showmanyc();
    virtual int underflow();
    virtual int uflow();
    virtual i64 xsgetn(Elem* text, i64 count);
    virtual i64 xsputn(const Elem* text, i64 count);
    virtual void* seekoff(i64 offset, u32 way, u32 mode);
    virtual void* seekpos(void* position, u32 mode);
    virtual basic_streambuf* setbuf(Elem* first, i64 count);
    virtual int sync();
    virtual void imbue(const locale& loc);

private:
    Elem* _Gfirst;
    Elem* _Pfirst;
    Elem** _IGfirst;
    Elem** _IPfirst;
    Elem* _Gnext;
    Elem* _Pnext;
    Elem** _IGnext;
    Elem** _IPnext;
    int _Gcount;
    int _Pcount;
    int* _IGcount;
    int* _IPcount;
    locale* _Plocale;
};

class __declspec(dllimport) ios_base {
public:
    virtual ~ios_base() noexcept;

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
    ~basic_ios() noexcept override;

protected:
    basic_ios();

private:
    basic_streambuf<Elem, Traits>* buffer_;
    void* tie_;
    Elem fill_;
};

#pragma vtordisp(push, 2)
template <class Elem, class Traits>
class basic_istream : virtual public basic_ios<Elem, Traits> {
public:
    explicit basic_istream(basic_streambuf<Elem, Traits>* buffer, bool standard = false);
    ~basic_istream() noexcept override;
    int peek();
    int get();
    basic_istream& get(Elem& ch);
    i64 gcount() const {
        return chcount_; // inline in the public header
    }

private:
    i64 chcount_;
};

#pragma vtordisp(pop)

extern template class __declspec(dllimport) basic_ios<char, char_traits<char>>;
// The istream vbtable is emitted by the compiler in this translation unit:
// the runtime answers the member services, and the exact displacement values
// are the compiler's own ABI fact rather than a data import.
using istream = basic_istream<char, char_traits<char>>;
} // namespace std

using Streambuf = std::basic_streambuf<char, std::char_traits<char>>;

// Mirror of the streambuf fields the runtime answers through: the indirection
// pointers and the in-object cursor/count storage.
struct SbufMirror {
    void** vtable; // 0
    u64 gfirst; // 8
    u64 pfirst; // 16
    u64 igfirst; // 24
    u64 ipfirst; // 32
    u64 gnext; // 40
    u64 pnext; // 48
    u64 ignext; // 56
    u64 ipnext; // 64
    u32 gcount; // 72
    u32 pcount; // 76
    u64 igcount; // 80
    u64 ipcount; // 88
    u64 plocale; // 96
};

// Mirror of the complete x64 basic_istream<char> under the pinned STL's
// vtordisp pragma: virtual base displacement 24 and the vtordisp word
// immediately before that base.
struct Mirror {
    const int* vbtable; // 0
    i64 chcount; // 8
    u32 padding_before_vtordisp; // 16
    u32 vtordisp; // 20
    void** vftable; // 24
    u64 standard; // 32
    u32 state; // 40
    u32 exceptions; // 44
    u32 flags; // 48
    u32 reserved_flags; // 52
    u64 precision; // 56
    u64 width; // 64
    u64 array; // 72
    u64 callbacks; // 80
    u64 locale; // 88
    u64 streambuf; // 96
    u64 tie; // 104
    u8 fill; // 112
    u8 padding[7];
};

inline void check(bool condition, u32 status) {
    if (!condition) {
        ExitProcess(status);
    }
}
