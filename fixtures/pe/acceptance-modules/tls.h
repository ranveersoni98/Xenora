// SPDX-License-Identifier: GPL-3.0-or-later
//
// An explicit static TLS directory with one callback. The template holds the
// module's tag; the block is found through the TEB's TLS array at gs:[0x58]
// and the index the loader writes.

#ifndef XENORA_ACCEPTANCE_MODULES_TLS_H
#define XENORA_ACCEPTANCE_MODULES_TLS_H

#include "common.h"

#ifndef TLS_TAG
#error "define TLS_TAG and TLS_NAME before including tls.h"
#endif

__declspec(allocate(".data")) static u32 tls_template[4] = {TLS_TAG, 0, 0, 0};
static u32 tls_slot_index;

static void tls_callback(void *, u32 reason, void *) {
    if (reason == 1) XcLog(TLS_NAME ":tls-attach");
    if (reason == 0) XcLog(TLS_NAME ":tls-detach");
}

__declspec(allocate(".data")) static void *tls_callbacks[2] = {(void *)tls_callback, 0};

struct TlsDirectory {
    u64 start;
    u64 end;
    u64 index;
    u64 callbacks;
    u32 zero_fill;
    u32 characteristics;
};

#pragma section(".rdata$T", read)
extern "C" __declspec(allocate(".rdata$T")) const TlsDirectory _tls_used = {
    (u64)tls_template, (u64)(tls_template + 4), (u64)&tls_slot_index, (u64)tls_callbacks, 0, 0};

static volatile u32 *tls_block(void) {
    u64 array;
    __asm__ volatile("movq %%gs:0x58, %0" : "=r"(array));
    return ((volatile u32 **)array)[tls_slot_index];
}

#endif
