// SPDX-License-Identifier: GPL-3.0-or-later
//
// Shared pieces of the original V2 package. No CRT is linked, so each DLL
// carries the few startup duties it needs: running its static constructors,
// keeping its atexit list and declaring its TLS directory.

#ifndef XENORA_ACCEPTANCE_MODULES_COMMON_H
#define XENORA_ACCEPTANCE_MODULES_COMMON_H

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT extern "C" __declspec(dllimport)
#define EXPORT extern "C" __declspec(dllexport)

// core.dll: the journal and the allocations every module shares.
#ifndef BUILDING_CORE
IMPORT void XcLog(const char *line);
IMPORT void *XcAlloc(u64 bytes);
IMPORT void XcFree(void *block);
IMPORT u32 XcLive(void);
#endif

// A shape crosses DLL boundaries as an interface. release() returns its memory
// to the module that allocated it.
struct Shape {
    virtual u32 area() const = 0;
    virtual void release() = 0;
};

#endif
