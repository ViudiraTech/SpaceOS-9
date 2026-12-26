/*
 *       arch/x86_64/vdso/vdso.lds
 *       ELF64 shared object linker script for the x86_64 vDSO (Linux layout)
 *
 *       2026/12/21 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

PHDRS {
    text PT_LOAD FLAGS(5) FILEHDR PHDRS;
    dynamic PT_DYNAMIC FLAGS(4);
    eh_frame_hdr PT_GNU_EH_FRAME;
}

SECTIONS {
    . = 0;
    /* [vvar] is always mapped immediately below [vdso]. */
    _vdso_data = -4096;

    . = SIZEOF_HEADERS;

    .hash           : { *(.hash) }          :text
    .gnu.hash       : { *(.gnu.hash) }      :text
    .dynsym         : { *(.dynsym) }        :text
    .dynstr         : { *(.dynstr) }        :text
    .gnu.version    : { *(.gnu.version) }   :text
    .gnu.version_d  : { *(.gnu.version_d) } :text
    .gnu.version_r  : { *(.gnu.version_r) } :text

    .rodata         : { *(.rodata .rodata.* .gnu.linkonce.r.*) } :text

    .dynamic        : { *(.dynamic) }       :text :dynamic

    .eh_frame_hdr   : { *(.eh_frame_hdr) }  :text :eh_frame_hdr
    .eh_frame       : { KEEP(*(.eh_frame)) } :text

    . = ALIGN(16);
    .text           : { *(.text .text.* .gnu.linkonce.t.*) } :text

    .got            : { *(.got .got.plt) }  :text
    .rela.dyn       : { *(.rela.*) }        :text

    /DISCARD/ : {
        *(.comment)
        *(.note.*)
        *(.data .data.* .bss .bss.*)
    }
}

ASSERT(SIZEOF(.got) == 0, "vDSO must not contain GOT entries");
ASSERT(SIZEOF(.rela.dyn) == 0, "vDSO must not contain dynamic relocations");

VERSION {
    LINUX_2.6 {
    global:
        clock_gettime;
        __vdso_clock_gettime;
        clock_getres;
        __vdso_clock_getres;
        gettimeofday;
        __vdso_gettimeofday;
        time;
        __vdso_time;
        getcpu;
        __vdso_getcpu;
    local: *;
    };
}
