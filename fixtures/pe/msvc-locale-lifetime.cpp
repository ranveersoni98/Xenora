// SPDX-License-Identifier: GPL-3.0-or-later
// Original MSVC-ABI guest exercises the classic locale lifetime exactly as
// compiled callers reach it: _Init for default construction, the virtual
// reference-count slots for copy, assignment and destruction, and classic()
// for the immutable shared wrapper.
using u8 = unsigned char;
using u32 = unsigned int;
using u64 = unsigned long long;
extern "C" {
__declspec(dllimport) void *init_locale(bool) __asm("?_Init@locale@std@@SAPEAV_Locimp@12@_N@Z");
__declspec(dllimport) void *get_global() __asm("?_Getgloballocale@locale@std@@SAPEAV_Locimp@12@XZ");
__declspec(dllimport) void set_global(void *) __asm("?_Setgloballocale@locale@std@@CAXPEAX@Z");
__declspec(dllimport) const void *classic_locale() __asm("?classic@locale@std@@SAAEBV12@XZ");
__declspec(dllimport) void *new_locimp(bool) __asm("?_New_Locimp@_Locimp@locale@std@@SAPEAV123@_N@Z");
__declspec(dllimport) void *new_locimp_copy(const void *) __asm("?_New_Locimp@_Locimp@locale@std@@SAPEAV123@AEBV123@@Z");
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
}
using Incref = void (*)(void *);
using Decref = void *(*)(void *);
using DeleteDtor = void *(*)(void *, u32);
static u64 *vtable_of(void *object) { return *reinterpret_cast<u64 **>(object); }
static u32 *refs_of(void *object) { return reinterpret_cast<u32 *>(static_cast<char *>(object) + 8); }
extern "C" void entry() {
    // std::locale loc; — the first construction creates the shared pair.
    void *p = init_locale(true);
    if (p == nullptr) ExitProcess(1);
    // Two baseline references (global cell and classic wrapper) plus ours.
    if (*refs_of(p) != 3) ExitProcess(2);
    // The "C" category mask and name document the initialized global.
    if (*reinterpret_cast<u32 *>(static_cast<char *>(p) + 32) != 63) ExitProcess(3);
    char *gname = *reinterpret_cast<char **>(static_cast<char *>(p) + 40);
    if (gname == nullptr || gname[0] != 'C') ExitProcess(4);
    // A second default construction shares the implementation: identity.
    void *q = init_locale(true);
    if (q != p || *refs_of(p) != 4) ExitProcess(5);
    // Copy construction: virtual _Incref through slot 1.
    reinterpret_cast<Incref>(vtable_of(p)[1])(p);
    if (*refs_of(p) != 5) ExitProcess(6);
    // Assignment's release half: virtual _Decref through slot 2, nonzero count.
    if (reinterpret_cast<Decref>(vtable_of(p)[2])(p) != nullptr || *refs_of(p) != 4) ExitProcess(7);
    // The classic wrapper is one immutable object answering the shared implementation.
    const void *c1 = classic_locale();
    const void *c2 = classic_locale();
    if (c1 != c2 || c1 == nullptr) ExitProcess(8);
    if (*reinterpret_cast<const u64 *>(c1) != reinterpret_cast<u64>(p)) ExitProcess(9);
    // The raw global cell reads as the same implementation.
    if (get_global() != p) ExitProcess(10);
    // A fresh transparent implementation carries one reference, the flag and "*".
    void *t = new_locimp(true);
    if (t == nullptr || *refs_of(t) != 1) ExitProcess(11);
    if (*reinterpret_cast<u8 *>(static_cast<char *>(t) + 36) != 1) ExitProcess(12);
    char *tname = *reinterpret_cast<char **>(static_cast<char *>(t) + 40);
    if (tname == nullptr || tname[0] != '*') ExitProcess(13);
    // Copying a non-classic implementation produces a distinct twin.
    void *twin = new_locimp_copy(t);
    if (twin == nullptr || twin == t) ExitProcess(14);
    if (*reinterpret_cast<u8 *>(static_cast<char *>(twin) + 36) != 1) ExitProcess(15);
    if (*refs_of(twin) != 1) ExitProcess(16);
    // Destroy the twin exactly as ~locale does: decref, then delete through slot 0.
    if (reinterpret_cast<Decref>(vtable_of(twin)[2])(twin) != twin) ExitProcess(17);
    reinterpret_cast<DeleteDtor>(vtable_of(twin)[0])(twin, 1);
    // Destroy the transparent original the same way.
    if (reinterpret_cast<Decref>(vtable_of(t)[2])(t) != t) ExitProcess(18);
    reinterpret_cast<DeleteDtor>(vtable_of(t)[0])(t, 1);
    // Dropping our two construction references leaves exactly the baseline two.
    if (reinterpret_cast<Decref>(vtable_of(p)[2])(p) != nullptr) ExitProcess(19);
    if (reinterpret_cast<Decref>(vtable_of(p)[2])(p) != nullptr) ExitProcess(20);
    if (*refs_of(p) != 2) ExitProcess(21);
    // The shared implementation survives: the classic is immutable for the process.
    if (*reinterpret_cast<const u64 *>(classic_locale()) != reinterpret_cast<u64>(p)) ExitProcess(22);
    ExitProcess(0);
}
