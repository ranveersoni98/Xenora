// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest exercising the classic ctype vector and ASCII case mapping:
// the hidden result pointer, actual classification flags, independent
// allocation ownership and signed int conversion arguments.
using u16 = unsigned short;
using u32 = unsigned int;
using u64 = unsigned long long;

struct _Ctypevec {
    u32 page;
    u32 pad0;
    const u16* table;
    int delfl;
    u32 pad1;
    wchar_t* name;
};
static_assert(sizeof(_Ctypevec) == 32, "x64 _Ctypevec size");

extern "C" {
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) _Ctypevec _Getctype() noexcept;
__declspec(dllimport) int _Tolower(int, const _Ctypevec*) noexcept;
__declspec(dllimport) int _Toupper(int, const _Ctypevec*) noexcept;
__declspec(dllimport) void free(void*);
}

extern "C" void entry() {
#ifdef XENORA_NONCLASSIC
    _Ctypevec forged{};
    wchar_t named[2] = {L'x', 0};
    forged.name = named;
    _Tolower('A', &forged);
    ExitProcess(20);
#else
    _Ctypevec vec = _Getctype();
    if (vec.table == nullptr || vec.delfl != 1 || vec.name != nullptr) ExitProcess(1);
    // Actual classification flags across the ASCII range.
    if ((vec.table[u32('A')] & 0x81) != 0x81) ExitProcess(2); // UPPER|HEX
    if ((vec.table[u32('G')] & 0x1) != 0x1) ExitProcess(3);
    if ((vec.table[u32('a')] & 0x82) != 0x82) ExitProcess(4); // LOWER|HEX
    if ((vec.table[u32('g')] & 0x2) != 0x2) ExitProcess(5);
    if ((vec.table[u32('0')] & 0x84) != 0x84) ExitProcess(6); // DIGIT|HEX
    if ((vec.table[u32(' ')] & 0x48) != 0x48) ExitProcess(7); // SPACE|BLANK
    if ((vec.table[9] & 0x28) != 0x28) ExitProcess(8); // tab: CONTROL|SPACE
    if ((vec.table[u32('!')] & 0x10) != 0x10) ExitProcess(9); // PUNCT
    if (vec.table[0] != 0x20 || vec.table[127] != 0x20) ExitProcess(10); // CONTROL
    if (vec.table[128] != 0 || vec.table[255] != 0) ExitProcess(11);
    // Independent allocation ownership: two vectors own distinct tables and
    // both are released through the guest CRT.
    _Ctypevec second = _Getctype();
    if (second.table == nullptr || second.table == vec.table) ExitProcess(12);
    if ((second.table[u32('Z')] & 0x1) != 0x1) ExitProcess(13);
    free(const_cast<u16*>(vec.table));
    free(const_cast<u16*>(second.table));
    // ASCII case mapping across the signed int argument, vector and default.
    if (_Tolower('A', &vec) != 'a' || _Tolower('Z', &vec) != 'z') ExitProcess(14);
    if (_Tolower('a', &vec) != 'a' || _Tolower('0', &vec) != '0') ExitProcess(15);
    if (_Toupper('a', &vec) != 'A' || _Toupper('A', &vec) != 'A') ExitProcess(16);
    if (_Tolower(-1, &vec) != -1 || _Toupper(-1, &vec) != -1) ExitProcess(17);
    if (_Tolower('Q', nullptr) != 'q' || _Toupper('q', nullptr) != 'Q') ExitProcess(18);
    if (_Tolower(256 + 'A', &vec) != 256 + 'A') ExitProcess(19);
    ExitProcess(0);
#endif
}
