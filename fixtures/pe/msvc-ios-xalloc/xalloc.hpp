// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest declarations for the bounded Microsoft x64 ios_base xalloc
// and sparse iword/pword storage. Names, member order, access specifiers and
// the documented algorithm come only from the pinned public Microsoft STL
// sources at commit 0cabaf3c7e0a73fe3040aabce40cd8833e80392b and the
// Microsoft x64 ABI. No vendor header is included.
//
// xalloc, iword and pword carry their small documented bodies exactly as the
// public header does, so the compiler chooses per optimization level between
// importing the member functions and inlining them: inlined xalloc reaches
// the exported _Index data cell directly, and inlined iword/pword call the
// imported private _Findarr, which is deliberately declared without a body so
// no optimization level can inline the sparse walk itself.
#pragma once

using u8 = unsigned char;
using u32 = unsigned int;
using u64 = unsigned long long;
using i32 = int;
#define offsetof(type, member) __builtin_offsetof(type, member)

extern "C" {
__declspec(dllimport) void ExitProcess(u32);
__declspec(dllimport) void* GetProcessHeap();
__declspec(dllimport) u64 HeapSize(void* heap, u32 flags, const void* address);
__declspec(dllimport) void* malloc(u64);
__declspec(dllimport) void free(void*);
}

inline void* operator new(u64, void* address) noexcept { return address; }
inline void operator delete(void*, void*) noexcept {}

namespace std {
template <class Elem>
struct char_traits {};
template <class Elem, class Traits>
class basic_streambuf;
class locale;

class __declspec(dllimport) ios_base {
public:
    virtual ~ios_base() noexcept;

    // allocate new iword/pword index
    static int xalloc() { return _Index++; }

    long& iword(int _Idx) { return _Findarr(_Idx)._Lo; }
    void*& pword(int _Idx) { return _Findarr(_Idx)._Vp; }

    u64 standard_;

protected:
    ios_base();

private:
    // list element for open-ended sparse array of longs/pointers
    struct _Iosarray {
        _Iosarray* _Next;
        int _Index;
        long _Lo;
        void* _Vp;
    };

    // locate or make a variable array element; the runtime owns this body
    _Iosarray& _Findarr(int _Idx);

    u32 state_;
    u32 exceptions_;
    u32 flags_;
    long long precision_;
    long long width_;
    _Iosarray* array_;
    void* callbacks_;
    locale* locale_;

    static int _Index;
};

template <class Elem, class Traits>
class __declspec(dllimport) basic_ios : public ios_base {
public:
    ~basic_ios() noexcept override;

protected:
    basic_ios();
    void init(basic_streambuf<Elem, Traits>*, bool);

private:
    basic_streambuf<Elem, Traits>* buffer_;
    void* tie_;
    Elem fill_;
};
} // namespace std

using Probe = std::basic_ios<char, std::char_traits<char>>;
using Streambuf = std::basic_streambuf<char, std::char_traits<char>>;

struct ProbeDerived final : Probe {
    ProbeDerived() {}
    ~ProbeDerived() noexcept override {}
    void initialize(Streambuf* buffer, bool standard) { init(buffer, standard); }
};

// Public x64 field offsets of the ios_base subobject. The vptr is guest
// owned. The structure is a read-only mirror, not a vendor header.
struct Mirror {
    u64 vptr;
    u64 standard;
    u32 state;
    u32 exceptions;
    u32 flags;
    u32 reserved_flags;
    u64 precision;
    u64 width;
    u64 array;
    u64 callbacks;
    u64 locale;
    u64 streambuf;
    u64 tie;
    u8 fill;
    u8 padding[7];
};
static_assert(sizeof(Mirror) == 96, "x64 basic_ios<char> size");
static_assert(offsetof(Mirror, array) == 48, "_Arr");
static_assert(offsetof(Mirror, callbacks) == 56, "_Calls");
static_assert(offsetof(Mirror, locale) == 64, "_Ploc");

// The documented Microsoft x64 _Iosarray node layout the sparse entries
// agree on: 24 bytes with the signed index at 8, the 32-bit long at 12 and
// the pointer at 16.
static_assert(sizeof(std::ios_base) == 72, "x64 ios_base size");
constexpr u64 NODE_LO_OFFSET = 12;
constexpr u64 NODE_VP_OFFSET = 16;

inline bool heap_live(u64 address) {
    return HeapSize(GetProcessHeap(), 0, reinterpret_cast<const void*>(address)) != ~u64(0);
}
