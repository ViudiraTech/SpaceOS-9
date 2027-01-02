SECTIONS
{
    .text : { *(.text .text.*) }
    .spk_module : { KEEP(*(.spk_module)) }
    .rodata : { *(.rodata .rodata.*) *(.srodata .srodata.*) }
    .data.rel.ro : { *(.data.rel.ro .data.rel.ro.*) }
    .data : { *(.data .data.*) *(.sdata .sdata.*) }
    .bss : { *(.bss .bss.*) *(.sbss .sbss.*) *(COMMON) }
    /DISCARD/ : { *(.eh_frame .eh_frame_hdr .gcc_except_table .gcc_except_table.*) }
}
