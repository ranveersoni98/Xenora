// SPDX-License-Identifier: GPL-3.0-or-later
//
// The minimal per-DLL runtime, written from the documented Microsoft startup
// conventions: initializer pointers between .CRT$XCA and .CRT$XCZ, atexit for
// static destructors, and placement new.

#ifndef XENORA_ACCEPTANCE_MODULES_RUNTIME_H
#define XENORA_ACCEPTANCE_MODULES_RUNTIME_H

#include "common.h"

int _fltused = 0;

typedef void (*initializer)(void);
#pragma section(".CRT$XCA", read)
#pragma section(".CRT$XCZ", read)
__declspec(allocate(".CRT$XCA")) extern const initializer xc_first = 0;
__declspec(allocate(".CRT$XCZ")) extern const initializer xc_last = 0;

static void (*exit_list[8])(void);
static u32 exit_count;

extern "C" int atexit(void (*function)(void)) {
    if (exit_count == 8) return 1;
    exit_list[exit_count++] = function;
    return 0;
}

static void run_static_constructors(void) {
    for (const initializer *next = &xc_first + 1; next < &xc_last; ++next) {
        if (*next) (*next)();
    }
}

static void run_static_destructors(void) {
    while (exit_count) exit_list[--exit_count]();
}

inline void *operator new(decltype(sizeof 0), void *where) noexcept { return where; }

// MSVC ABI deleting destructors reference this even though nothing deletes.
void operator delete(void *, decltype(sizeof 0)) noexcept {}

#define DLL_PROCESS_DETACH 0
#define DLL_PROCESS_ATTACH 1

#endif
