// SPDX-License-Identifier: GPL-3.0-or-later
// Multiboot v1 starts this ELF32 image in 32-bit protected mode.
.section .multiboot,"a",@progbits
.p2align 2
.long 0x1badb002
.long 0
.long -0x1badb002

.section .text.boot,"ax",@progbits
.code32
.globl _start
_start:
    cli
    cld
    movl $stack_top, %esp

    // Identity map the first 2 MiB with one large page.
    movl $pml4, %edi
    xorl %eax, %eax
    movl $(3 * 4096 / 4), %ecx
    rep stosl
    movl $(pdpt + 3), pml4
    movl $(page_directory + 3), pdpt
    movl $0x83, page_directory

    lgdt gdt_pointer
    movl %cr4, %eax
    orl $(1 << 5), %eax
    movl %eax, %cr4
    movl $pml4, %eax
    movl %eax, %cr3

    movl $0xc0000080, %ecx
    rdmsr
    orl $(1 << 8), %eax
    wrmsr
    movl %cr0, %eax
    orl $(1 << 31), %eax
    movl %eax, %cr0
    ljmp $0x08, $long_mode

.code64
long_mode:
    movw $0x10, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    movl $stack_top, %esp
    leaq adc_cases_start(%rip), %r12
    leaq adc_cases_end(%rip), %r13

next_case:
    leaq scratch(%rip), %rdi
    movabsq $0x1122334455667788, %rax
    movq %rax, (%rdi)
    movabsq $0xdeadbeefdeadbeef, %rax
    movq %rax, 8(%rdi)
    movabsq $0x8877665544332211, %rax
    movq %rax, 16(%rdi)

    // Start each case with only the fixed RFLAGS bit set.
    pushq $2
    popfq
    call *%r12
    pushfq
    popq %rcx
    movq %rax, result(%rip)
    movq %rbx, result+8(%rip)
    movq %rcx, result+16(%rip)

    // The register snapshot and scratch words form one contiguous record.
    leaq result(%rip), %rsi
    movl $48, %ecx
    movw $0xe9, %dx
    rep outsb

    addq $32, %r12
    cmpq %r13, %r12
    jb next_case

    movl $0x10, %eax
    outl %eax, $0xf4
halt:
    hlt
    jmp halt

.section .rodata.boot,"a",@progbits
.p2align 3
gdt:
    .quad 0
    .quad 0x00af9a000000ffff
    .quad 0x00cf92000000ffff
gdt_end:
gdt_pointer:
    .word gdt_end - gdt - 1
    .long gdt

.section .bss.boot,"aw",@nobits
.p2align 12
pml4:
    .skip 4096
pdpt:
    .skip 4096
page_directory:
    .skip 4096
.p2align 3
result:
    .skip 24
scratch:
    .skip 24
.p2align 4
stack:
    .skip 4096
stack_top:

.section .note.GNU-stack,"",@progbits
