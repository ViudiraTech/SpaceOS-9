/* SPDX-License-Identifier: Apache-2.0 */
/* Relocatable linker script for SpaceKernel xjgpu.ko (ET_REL).
 * Consolidates COMDAT/inline .text.*, .rodata.*, .data.*, .bss.* sections so
 * the module stays well within src/module/elf.rs MAX_SECTIONS (256) and avoids
 * per-inline-function 4 KiB page rounding. Does NOT discard .init_array so any
 * accidental global constructor is caught during verification.
 */
SECTIONS
{
    .text 0 : { *(.text .text.*) }
    .rodata 0 : { *(.rodata .rodata.*) }
    .spk_module 0 : { KEEP(*(.spk_module)) }
    .data 0 : { *(.data .data.*) }
    .bss 0 : { *(.bss .bss.* COMMON) }
    /DISCARD/ : {
        *(.comment)
        *(.note*)
        *(.eh_frame*)
        *(.gcc_except_table*)
    }
}
