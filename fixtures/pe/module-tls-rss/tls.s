// SPDX-License-Identifier: GPL-3.0-or-later

        .section .tls,"dw"
        .p2align 2
tls_template:
        .long 0, 7, 0
tls_template_end:

        .data
        .p2align 2
tls_index:
        .long 0

        // IMAGE_TLS_DIRECTORY64. The four address fields are image VAs.
        // https://learn.microsoft.com/en-us/windows/win32/debug/pe-format#the-tls-section
        .section .rdata,"dr"
        .p2align 3
        .globl _tls_used
_tls_used:
        .quad tls_template, tls_template_end, tls_index, 0
        .long 0, 0
