/* SPDX-License-Identifier: GPL-3.0-or-later */
OUTPUT_FORMAT(elf32-i386)
ENTRY(_start)

PHDRS
{
    code PT_LOAD FLAGS(5);
    data PT_LOAD FLAGS(6);
}

SECTIONS
{
    . = 0x100000;
    .multiboot : { KEEP(*(.multiboot)) } :code
    .text : { *(.text.boot) } :code
    .text.adc_cases : { *(.text.adc_cases) } :code
    .rodata : { *(.rodata.boot) } :code
    .bss ALIGN(4096) (NOLOAD) : { *(.bss.boot) } :data

    ASSERT(. <= 0x200000, "Multiboot image exceeds the identity map")
    ASSERT(adc_cases_end - adc_cases_start == 5 * 32, "expected five 32-byte ADC cases")
}
