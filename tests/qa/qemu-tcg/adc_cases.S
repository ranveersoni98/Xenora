// SPDX-License-Identifier: GPL-3.0-or-later
// The same linked bytes run in QEMU, the interpreter and the DBT.
// RDI points to an aligned record. Each case changes only its middle word.
.section .text.adc_cases,"ax",@progbits
.code64
.balign 32, 0x90
.globl adc_cases_start, adc_cases_end
adc_cases_start:

.macro adc_case width, left, right, carry_threshold
    movabsq $\left, %rax
    movabsq $\right, %rbx
    // Unsigned comparison sets CF exactly when RBX is below the threshold.
    cmpq $\carry_threshold, %rbx
.if \width == 32
    adcl %ebx, %eax
.else
    adcq %rbx, %rax
.endif
    movq %rax, 8(%rdi)
    ret
    .balign 32, 0x90
.endm

adc_case 32, 0xa5a5a5a5ffffffff, 0,                  1
adc_case 64, 0x7fffffffffffffff, 0,                  1
adc_case 64, 0x000000000000000f, 0,                  1
adc_case 32, 0xaaaa55557ffffffe, 0xdeadbeef00000001, 0
adc_case 64, 0xfffffffffffffffe, 1,                  0
adc_cases_end:

.section .note.GNU-stack,"",@progbits
