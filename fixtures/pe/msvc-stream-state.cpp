// SPDX-License-Identifier: GPL-3.0-or-later
// Original guest checking the bounded Microsoft x64 signed iostate mutators.
// Names and semantics come only from the pinned public Microsoft STL
// xiosbase and ios headers at commit 0cabaf3c7e0a73fe3040aabce40cd8833e80392b.
using u32 = unsigned int;
using u64 = unsigned long long;
extern "C" {
__declspec(dllimport) void ios_clear(void *, int) __asm("?clear@ios_base@std@@QEAAXH@Z");
__declspec(dllimport) void ios_clear2(void *, int, bool) __asm("?clear@ios_base@std@@QEAAXH_N@Z");
__declspec(dllimport) void ios_setstate(void *, int) __asm("?setstate@ios_base@std@@QEAAXH@Z");
__declspec(dllimport) void ios_setstate2(void *, int, bool) __asm("?setstate@ios_base@std@@QEAAXH_N@Z");
__declspec(dllimport) int ios_except_get(const void *) __asm("?exceptions@ios_base@std@@QEBAHXZ");
__declspec(dllimport) void ios_except_set(void *, int) __asm("?exceptions@ios_base@std@@QEAAXH@Z");
__declspec(dllimport) void bios_clear(void *, int, bool) __asm("?clear@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z");
__declspec(dllimport) void bios_setstate(void *, int, bool) __asm("?setstate@?$basic_ios@DU?$char_traits@D@std@@@std@@QEAAXH_N@Z");
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
}

// Mirror of the x64 ios_base fields the mutators touch. The state word sits
// at offset 16, the exceptions mask at 20 and the stream buffer pointer at
// 72, matching the virtual basic_ios base of the stream mirrors.
struct IosObj {
    u64 vtable; // 0
    u64 standard; // 8
    u32 state; // 16
    u32 exceptions; // 20
    u64 reserved[6]; // 24
    u64 buffer; // 72
};
static_assert(__builtin_offsetof(IosObj, state) == 16, "state");
static_assert(__builtin_offsetof(IosObj, exceptions) == 20, "exceptions");
static_assert(__builtin_offsetof(IosObj, buffer) == 72, "stream buffer");

extern "C" void entry() {
#if defined(XENORA_FAULT_SETTER)
    IosObj obj{};
    ios_clear(&obj, 2);
    ios_except_set(&obj, 2); // re-clearing the intersecting state must throw
    ExitProcess(90);
#elif defined(XENORA_FAULT_CLEAR)
    IosObj obj{};
    ios_except_set(&obj, 2);
    ios_clear(&obj, 2); // the intersecting replacement must throw
    ExitProcess(91);
#elif defined(XENORA_FAULT_RERAISE)
    IosObj obj{};
    ios_except_set(&obj, 4);
    ios_clear2(&obj, 4, true); // the reraise form shares the throw boundary
    ExitProcess(92);
#elif defined(XENORA_FAULT_RECEIVER)
    ios_clear(reinterpret_cast<void *>(~u64(0)), 1);
    ExitProcess(93);
#else
    IosObj obj{};
    obj.buffer = 1; // non-null stream buffer sentinel, never dereferenced

    // ios_base::clear replaces the state and normalizes through 0x17.
    ios_clear(&obj, 2);
    if (obj.state != 2) ExitProcess(1);
    ios_clear(&obj, 0xff);
    if (obj.state != 0x17) ExitProcess(2);
    ios_clear(&obj, 1);
    if (obj.state != 1) ExitProcess(3); // replacement, not merging

    // ios_base::setstate merges into the current state.
    ios_clear(&obj, 2);
    ios_setstate(&obj, 1);
    if (obj.state != 3) ExitProcess(4);
    ios_setstate2(&obj, 4, false);
    if (obj.state != 7) ExitProcess(5);

    // The exceptions mask normalizes, reads back and leaves the state alone.
    ios_clear(&obj, 0);
    ios_except_set(&obj, 6);
    if (obj.exceptions != 6 || ios_except_get(&obj) != 6) ExitProcess(6);
    if (obj.state != 0) ExitProcess(7);
    ios_except_set(&obj, 0xff);
    if (obj.exceptions != 0x17) ExitProcess(8);
    ios_except_set(&obj, 0);

    // ios_base::clear never merges badbit for a null buffer, while the narrow
    // basic_ios::clear does exactly that before delegating.
    obj.buffer = 0;
    ios_clear(&obj, 0);
    if (obj.state != 0) ExitProcess(9);
    bios_clear(&obj, 0, false);
    if (obj.state != 4) ExitProcess(10);
    bios_clear(&obj, 0, false);
    if (obj.state != 4) ExitProcess(11); // replacement keeps exactly badbit

    // A real buffer again: the basic_ios replacement drops the null bit.
    obj.buffer = 1;
    bios_clear(&obj, 1, false);
    if (obj.state != 1) ExitProcess(12);

    // basic_ios::setstate merges, including the null-buffer badbit.
    obj.buffer = 0;
    bios_clear(&obj, 0, false);
    if (obj.state != 4) ExitProcess(13);
    bios_setstate(&obj, 1, false);
    if (obj.state != 5) ExitProcess(14);
    obj.buffer = 1;
    bios_setstate(&obj, 2, false);
    if (obj.state != 7) ExitProcess(15);

    // The reraise form without an intersecting mask behaves identically.
    ios_except_set(&obj, 0);
    ios_clear2(&obj, 2, true);
    if (obj.state != 2) ExitProcess(16);

    ExitProcess(0);
#endif
}
