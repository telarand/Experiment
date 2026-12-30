/* Загрузчик Pure Mind OS: сектор 0 на 0x7C00, stage2 с 0x8000. */
OUTPUT_FORMAT(elf64-x86-64)
ENTRY(_start)
SECTIONS
{
    . = 0x7C00;
    .boot : { *(.boot) }
    . = 0x8000;
    .stage2 : { *(.stage2) }
    /DISCARD/ : { *(.eh_frame) *(.comment) *(.note .note.*) }
}
