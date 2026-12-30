/* Pure Mind OS: ядро как ELF, фиксированный базовый адрес.
   Код позиционно-независимый; выравнивание статиков (4 КиБ у таблиц
   страниц) сохраняется выравниванием выходных секций. */
OUTPUT_FORMAT(elf64-x86-64)
ENTRY(efi_main)
SECTIONS
{
    . = 0x10000000;    /* база в свободной области RAM: прошивка грузит образ именно сюда, перемещения не нужны */
    .text : ALIGN(4096) { *(.text .text.*) }
    .rodata : ALIGN(4096) { *(.rodata .rodata.*) }
    .data : ALIGN(4096) { *(.data .data.*) }
    .bss : ALIGN(4096) { __bss_start = .; *(.bss .bss.*) *(COMMON) __bss_end = .; }
    /DISCARD/ : { *(.eh_frame) *(.comment) *(.note .note.*) }
}
