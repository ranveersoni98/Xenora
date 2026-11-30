// SPDX-License-Identifier: GPL-3.0-or-later
// Original x86-64 guests for import diagnostics. Missing-import guests are
// expected to be refused at binding time; the trap guest calls a deliberately
// registered unsupported service and must receive its explicit refusal.
#include <stdint.h>

using u32 = uint32_t;

extern "C" {
__declspec(dllimport) void ExitProcess(u32);
}

#if defined(XENORA_MISSING)
extern "C" {
__declspec(dllimport) void AbsentName()
    __asm("AbsentName");
}

extern "C" void entry() {
    AbsentName();
    ExitProcess(99); // never reached when binding refuses the image
}
#elif defined(XENORA_TRAP)
extern "C" {
__declspec(dllimport) void TrapMe() __asm("TrapMe");
}

extern "C" void entry() {
    TrapMe();
    ExitProcess(0); // the trap must refuse before this is reached
}
#endif
