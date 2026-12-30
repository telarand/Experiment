/* Кора Ring 3: статический образ по фиксированному адресу внутри
   региона пользователя (paging::USER_VA_BASE + 0x1000). */
OUTPUT_FORMAT(elf64-x86-64)
ENTRY(_start)
SECTIONS
{
    . = 0x400000001000;
    .text : { *(.text .text.*) }
    .rodata : { *(.rodata .rodata.*) }
    .data : { *(.data .data.*) }
    .bss : { *(.bss .bss.*) *(COMMON) }
    /DISCARD/ : { *(.eh_frame) *(.comment) *(.note .note.*) *(.debug*) }
}
