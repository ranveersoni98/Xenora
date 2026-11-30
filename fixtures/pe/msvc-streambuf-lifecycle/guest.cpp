// SPDX-License-Identifier: GPL-3.0-or-later
// Original Microsoft x64 guest exercising the narrow basic_streambuf<char>
// lifetime, default empty ranges, caller-owned populated ranges, cursor
// movement, base xsgetn/xsputn copying and default virtual responses.
// Exit codes identify the first failed expectation; zero is success.

using u64 = unsigned long long;
using u32 = unsigned int;
using i64 = long long;
using size_t = unsigned long long;

extern "C" __declspec(dllimport) void ExitProcess(u32);
extern "C" __declspec(dllimport) void* malloc(size_t);
extern "C" __declspec(dllimport) void free(void*);

void* operator new(size_t size) { return malloc(size); }
void operator delete(void* pointer) noexcept { free(pointer); }
void operator delete(void* pointer, size_t) noexcept { free(pointer); }
void* operator new(size_t, void* pointer) noexcept { return pointer; }
void operator delete(void*, void*) noexcept {}

struct _Mbstatet {
    unsigned long _Wchar;
    unsigned short _Byte;
    unsigned short _State;
};

namespace std {
using streamsize = long long;
template <class State> class fpos {
public:
    long long _Myoff;
    long long _Fpos;
    State _Mystate;
    fpos(long long offset = 0) : _Myoff(offset), _Fpos(0), _Mystate{} {}
};
using streampos = fpos<_Mbstatet>;
class locale;
template <class Elem> struct char_traits;
template <> struct char_traits<char> {
    using int_type = int;
    using pos_type = streampos;
    using off_type = long long;
};

template <class Elem, class Traits> class basic_streambuf {
public:
    using char_type = Elem;
    using traits_type = Traits;
    using int_type = typename Traits::int_type;
    using pos_type = typename Traits::pos_type;
    using off_type = typename Traits::off_type;

    virtual ~basic_streambuf() noexcept;
    virtual void _Lock();
    virtual void _Unlock();

protected:
    basic_streambuf();

    Elem* eback() const;
    Elem* gptr() const;
    Elem* pbase() const;
    Elem* pptr() const;
    Elem* egptr() const;
    void gbump(int);
    void setg(Elem*, Elem*, Elem*);
    Elem* epptr() const;
    Elem* _Gndec();
    Elem* _Gninc();
    Elem* _Gnpreinc();
    streamsize _Gnavail() const;
    void pbump(int);
    void setp(Elem*, Elem*);
    void setp(Elem*, Elem*, Elem*);
    Elem* _Pninc();
    streamsize _Pnavail() const;
    void _Init();
    void _Init(Elem**, Elem**, int*, Elem**, Elem**, int*);

    virtual int_type overflow(int_type);
    virtual int_type pbackfail(int_type);
    virtual streamsize showmanyc();
    virtual int_type underflow();
    virtual int_type uflow();
    virtual streamsize xsgetn(Elem*, streamsize);
    virtual streamsize xsputn(const Elem*, streamsize);
    virtual pos_type seekoff(off_type, int, int);
    virtual pos_type seekpos(pos_type, int);
    virtual basic_streambuf* setbuf(Elem*, streamsize);
    virtual int sync();
    virtual void imbue(const locale&);

private:
    Elem* _Gfirst{};
    Elem* _Pfirst{};
    Elem** _IGfirst{};
    Elem** _IPfirst{};
    Elem* _Gnext{};
    Elem* _Pnext{};
    Elem** _IGnext{};
    Elem** _IPnext{};
    int _Gcount{};
    int _Pcount{};
    int* _IGcount{};
    int* _IPcount{};

protected:
    locale* _Plocale{};
};

extern template class __declspec(dllimport) basic_streambuf<char, char_traits<char>>;
using narrow_streambuf = basic_streambuf<char, char_traits<char>>;
} // namespace std

using B = std::narrow_streambuf;
using std::streamsize;
constexpr int EOF_CHAR = -1;

static_assert(sizeof(B) == 104, "Microsoft x64 narrow streambuf object size");
static_assert(sizeof(std::streampos) == 24, "Microsoft x64 streampos size");

static char get_storage[8] = {'g', 'e', 't', 'd', 'a', 'G', 'H', 'I'};
static char put_storage[6] = {'p', 'q', 'r', 'S', 'T', 'U'};

static bool same_bytes(const char* left, const char* right, size_t count) {
    for (size_t index = 0; index < count; ++index) {
        if (left[index] != right[index]) return false;
    }
    return true;
}

[[maybe_unused]] static u32 load_u32(const void* pointer) {
    u32 value;
    __builtin_memcpy(&value, pointer, sizeof(value));
    return value;
}

[[maybe_unused]] static u64 load_u64(const void* pointer) {
    u64 value;
    __builtin_memcpy(&value, pointer, sizeof(value));
    return value;
}

struct Probe : B {
    char feed[1]{};
    char overflowed[8]{};
    unsigned overflow_count{};
    unsigned underflow_count{};
    unsigned lock_count{};
    unsigned unlock_count{};
    const char* supply{};
    size_t supply_length{};
    size_t supply_position{};

    void _Lock() override {
        ++lock_count;
        B::_Lock();
    }
    void _Unlock() override {
        ++unlock_count;
        B::_Unlock();
    }
    int overflow(int character) override {
        if (character != EOF_CHAR && overflow_count < sizeof(overflowed)) {
            overflowed[overflow_count++] = static_cast<char>(character);
        }
        return character;
    }
    int underflow() override {
        ++underflow_count;
        if (supply_position < supply_length) {
            feed[0] = supply[supply_position++];
            setg(feed, feed, feed + 1);
            return static_cast<unsigned char>(feed[0]);
        }
        return EOF_CHAR;
    }

    void* locale_object() const { return _Plocale; }

    bool own_indirect_layout() const {
        const unsigned char* object = reinterpret_cast<const unsigned char*>(this);
        const u64 base = reinterpret_cast<u64>(object);
        return load_u64(object) != 0 && load_u64(object + 24) == base + 8 &&
            load_u64(object + 32) == base + 16 && load_u64(object + 56) == base + 40 &&
            load_u64(object + 64) == base + 48 && load_u64(object + 80) == base + 72 &&
            load_u64(object + 88) == base + 76 && load_u64(object + 96) == reinterpret_cast<u64>(_Plocale);
    }

    bool initially_empty() const {
        return eback() == nullptr && gptr() == nullptr && pbase() == nullptr && pptr() == nullptr &&
            egptr() == nullptr && epptr() == nullptr && _Gnavail() == 0 && _Pnavail() == 0;
    }

    bool external_init_fields() {
        struct ExternalRanges {
            char* get_first{};
            char* get_next{};
            int get_count{};
            char* put_first{};
            char* put_next{};
            int put_count{};
        } external;
        char external_get[2] = {'m', 'n'};
        char external_put[2] = {};
        _Init(&external.get_first, &external.get_next, &external.get_count,
            &external.put_first, &external.put_next, &external.put_count);
        setg(external_get, external_get, external_get + 2);
        setp(external_put, external_put + 2);
        bool ok = eback() == external_get && gptr() == external_get && egptr() == external_get + 2 &&
            _Gnavail() == 2 && pbase() == external_put && pptr() == external_put &&
            epptr() == external_put + 2 && _Pnavail() == 2;
        gbump(1);
        pbump(1);
        ok = ok && external.get_next == external_get + 1 && external.get_count == 1 &&
            external.put_next == external_put + 1 && external.put_count == 1;
        _Init();
        // The default initializer restores the object's own empty fields and
        // does not rewrite the caller-owned indirect fields it previously used.
        ok = ok && initially_empty() && external.get_next == external_get + 1 &&
            external.get_count == 1 && external.put_next == external_put + 1 && external.put_count == 1;
        return ok;
    }

    void install_populated_ranges() {
        setg(get_storage, get_storage + 1, get_storage + 5);
        setp(put_storage, put_storage + 6);
    }

    bool populated_ranges() const {
        return eback() == get_storage && gptr() == get_storage + 1 && egptr() == get_storage + 5 &&
            _Gnavail() == 4 && pbase() == put_storage && pptr() == put_storage &&
            epptr() == put_storage + 6 && _Pnavail() == 6;
    }

    bool cursor_movement() {
        bool ok = true;
        gbump(2);
        ok = ok && gptr() == get_storage + 3 && _Gnavail() == 2;
        ok = ok && _Gndec() == get_storage + 2 && gptr() == get_storage + 2 && _Gnavail() == 3;
        ok = ok && _Gninc() == get_storage + 2 && gptr() == get_storage + 3 && _Gnavail() == 2;
        ok = ok && _Gnpreinc() == get_storage + 4 && gptr() == get_storage + 4 && _Gnavail() == 1;
        ok = ok && egptr() == get_storage + 5;

        pbump(2);
        ok = ok && pptr() == put_storage + 2 && _Pnavail() == 4;
        ok = ok && _Pninc() == put_storage + 2 && pptr() == put_storage + 3 && _Pnavail() == 3;
        setp(put_storage, put_storage + 1, put_storage + 6);
        ok = ok && pbase() == put_storage && pptr() == put_storage + 1 &&
            epptr() == put_storage + 6 && _Pnavail() == 5;
        return ok;
    }

    bool exercise_write() {
        overflow_count = 0;
        for (char& byte : overflowed) byte = 0;
        setp(put_storage, put_storage + 3);
        const streamsize written = xsputn("ABCDEFG", 7);
        return written == 7 && same_bytes(put_storage, "ABC", 3) &&
            same_bytes(overflowed, "DEFG", 4) && overflow_count == 4 &&
            pptr() == put_storage + 3 && _Pnavail() == 0 &&
            put_storage[3] == 'S' && put_storage[4] == 'T' && put_storage[5] == 'U';
    }

    bool exercise_read(char* output) {
        static char input[2] = {'x', 'y'};
        static const char fallback[] = {'z', 'w'};
        supply = fallback;
        supply_length = 2;
        supply_position = 0;
        underflow_count = 0;
        for (size_t index = 0; index < 5; ++index) output[index] = '?';
        setg(input, input, input + 2);
        const streamsize received = xsgetn(output, 5);
        return received == 4 && same_bytes(output, "xyzw", 4) && output[4] == '?' &&
            underflow_count == 3 && _Gnavail() == 0;
    }

    bool lock_delegation() {
        const unsigned before_lock = lock_count;
        const unsigned before_unlock = unlock_count;
        _Lock();
        _Unlock();
        return lock_count == before_lock + 1 && unlock_count == before_unlock + 1;
    }
};

struct Plain : B {
    static bool invalid_position(std::streampos position) {
        return position._Myoff == -1 && position._Fpos == 0 && position._Mystate._Wchar == 0 &&
            position._Mystate._Byte == 0 && position._Mystate._State == 0;
    }

    bool base_defaults() {
        if (overflow('a') != EOF_CHAR || pbackfail('a') != EOF_CHAR || showmanyc() != 0 ||
            underflow() != EOF_CHAR || uflow() != EOF_CHAR || sync() != 0) {
            return false;
        }
        if (setbuf(nullptr, 0) != this) return false;
        if (!invalid_position(seekoff(1, 0, 0))) return false;
        if (!invalid_position(seekpos(std::streampos(7), 0))) return false;
        char output = 'q';
        if (xsgetn(&output, 1) != 0 || output != 'q') return false;
        if (xsputn("Z", 1) != 0) return false;
        _Lock();
        _Unlock();
        return true;
    }

    void install_invalid_get_range() {
        char* invalid = reinterpret_cast<char*>(static_cast<u64>(0x41414141));
        setg(invalid, invalid, invalid + 1);
    }
    streamsize read_one(char* output) { return xsgetn(output, 1); }
};

[[maybe_unused]] static bool caller_storage_initially_preserved() {
    return same_bytes(get_storage, "getdaGHI", 8) && same_bytes(put_storage, "pqrSTU", 6);
}

extern "C" void entry() {
#ifdef XENORA_INVALID_CTOR
    void* invalid = reinterpret_cast<void*>(static_cast<u64>(0x41414141));
    new (invalid) Plain;
    ExitProcess(30);
#else
#ifdef XENORA_INVALID_RANGE
    char object_storage[sizeof(Plain)];
    Plain* plain = new (object_storage) Plain;
    char output = 0;
    plain->install_invalid_get_range();
    plain->read_one(&output);
    ExitProcess(31);
#else
    Probe* probe = new Probe;
    if (!probe->initially_empty()) ExitProcess(1);
    if (!probe->own_indirect_layout()) ExitProcess(13);
    if (!probe->locale_object()) ExitProcess(2);
    const u64 locimp = load_u64(probe->locale_object());
    if (!locimp) ExitProcess(3);
    const u32 references_before = load_u32(reinterpret_cast<const void*>(locimp + 8));

    if (!probe->external_init_fields()) ExitProcess(4);
    probe->install_populated_ranges();
    if (!probe->populated_ranges()) ExitProcess(12);
    if (!probe->cursor_movement()) ExitProcess(5);
    if (!caller_storage_initially_preserved()) ExitProcess(6);

    char read_output[5];
    if (!probe->exercise_write()) ExitProcess(7);
    if (!probe->exercise_read(read_output)) ExitProcess(8);
    if (!probe->lock_delegation()) ExitProcess(9);

    B* base = probe;
    delete base;
    const u32 references_after = load_u32(reinterpret_cast<const void*>(locimp + 8));
    if (references_before - references_after != 1) ExitProcess(10);

    char plain_storage[sizeof(Plain)];
    Plain* plain = new (plain_storage) Plain;
    if (!plain->base_defaults()) ExitProcess(11);
    plain->~Plain();
    ExitProcess(0);
#endif
#endif
}
