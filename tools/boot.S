/* Pure Mind OS: собственный загрузчик (WP-25).
 *
 * Сектор 0 (BIOS, 0x7C00, реальный режим): настраивает COM1,
 *   читает stage2 (LBA 2..) в 0x8000 через int 13h 42h.
 * Stage2 (0x8000, реальный режим): e820 → 0x500, A20, unreal mode (плоский GS),
 *   файл ядра (LBA 64.., 1536 сектора ≈ LOAD-часть 768 КиБ) — сектор читается
 *   в буфер 0xC000 и копируется через плоский GS в 0x100000+512*i (выше 1 МиБ:
 *   ниже 1 МиБ столько места нет),
 *   затем PE → pm32 → long mode.
 * pm32: PAE, identity-таблицы страниц в 0x90000..0x94000 (2 МиБ × 512 = 1 ГиБ), PG.
 * lm64: разбирает ELF ядра из буфера 0x100000 и копирует сегменты по адресам
 *   линковки, передаёт управление `_bios_start` (адрес вписывает mkdisk.py).
 *
 * Раскладка (согласовано с PureMind_Kernel/src/bios.rs):
 *   0x500     карта e820 (dword-счётчик + записи по 24 байта, до 0x14F0)
 *   0x7C00    загрузочный сектор (стек под ним)
 *   0x8000..0xC000   stage2 (32 сектора; буфер сектора 0xC000)
 *   0x100000..0x1C0000  файл ядра (1536 сектора, LOAD-часть 768 КиБ)
 *   0x90000..0x94000 таблицы страниц: PML4 0x90000, PDPT 0x91000, PD 0x92000
 *   0x8F800   заголовок boot info
 *   0x9C000   вершина стека (растёт вниз, до 0x94000 запас)
 *
 * Адреса согласованы с PureMind_Kernel/src/bios.rs.
 * DL от SeaBIOS = 0xF8 — не использовать, диск всегда 0x80.
 */
.intel_syntax noprefix
.code16

.set KERNEL_LBA, 64
.set KERNEL_SECTORS, 1536
.set STAGE2_SECTORS, 32

.section .boot, "ax"
.globl _start
_start:
    # COM1: 115200 8N1
    mov dx, 0x3F9
    mov al, 0x00
    out dx, al
    mov dx, 0x3FB
    mov al, 0x80
    out dx, al
    mov dx, 0x3F8
    mov al, 0x01
    out dx, al
    mov dx, 0x3F9
    mov al, 0x00
    out dx, al
    mov dx, 0x3FB
    mov al, 0x03
    out dx, al
    mov dx, 0x3FA
    mov al, 0xC7
    out dx, al
    cli
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov sp, 0x7c00
    sti
    mov si, offset msg_boot
    call print16
    mov dl, 0x80
    mov si, offset dap_stage2
    mov ah, 0x42
    int 0x13
    jnc boot_rd_ok
    mov al, ah
    call hex8
    mov si, offset msg_crlf
    call print16
    jmp boot_fail
boot_rd_ok:
    .byte 0xEA                  # far jump: offset=stage2, segment=0
    .word stage2
    .word 0x0000

boot_fail:
    mov si, offset msg_fail
    call print16
halt_loop:
    hlt
    jmp halt_loop

print16:
    lodsb
    test al, al
    jz print16_done
    push ax
    mov dx, 0x3FD
pw16:
    in al, dx
    test al, 0x20
    jz pw16
    pop ax
    mov dx, 0x3F8
    out dx, al
    jmp print16
print16_done:
    ret

hex8:
    push ax
    mov cl, al
    shr al, 4
    call hexn
    mov al, cl
    and al, 0x0F
    call hexn
    pop ax
    ret
hexn:
    cmp al, 10
    jb hexn_digit
    add al, 7
hexn_digit:
    add al, 0x30
    push ax
    mov dx, 0x3FD
pw8:
    in al, dx
    test al, 0x20
    jz pw8
    pop ax
    mov dx, 0x3F8
    out dx, al
    ret

dap_stage2:
    .word 16, STAGE2_SECTORS
    .word 0x0000, 0x0800        # буфер 0x8000
    .quad 2                     # stage2 лежит с LBA 2 (между 0x7C00 и 0x8000 подкладка)

msg_boot:
    .asciz "PMOS boot\r\n"
msg_fail:
    .asciz "PMOS: boot fail\r\n"
msg_crlf:
    .asciz "\r\n"
.space (510 - (. - _start)), 0
    .word 0xAA55

.section .stage2, "ax"
stage2:
    mov si, offset msg_stage2
    call print16
    # Карта памяти e820 → счётчик (dword) в 0x500, записи с 0x504 по 24 байта
    mov dword ptr [0x500], 0
    mov di, 0x504
    xor ebx, ebx
e820_loop:
    mov eax, 0xE820
    mov edx, 0x534D4150         # 'SMAP'
    mov ecx, 24
    int 0x15
    jc e820_done
    add di, 24
    inc word ptr [0x500]
    test ebx, ebx
    jz e820_done
    cmp di, 0x14F0
    jae e820_done
    jmp e820_loop
e820_done:
    mov si, offset msg_e820
    call print16
    # A20
    in al, 0x92
    or al, 2
    and al, 0xFE
    out 0x92, al
    # Unreal mode: на миг PE, GS получает плоский дескриптор (base 0, limit 4G),
    # обратно в реальный режим — кэш GS остаётся плоским. Теперь GS:[edi] в
    # реальном режиме пишет выше 1 МиБ (A20 уже включена).
    cli
    lgdt [gdtr]                 # кэш сегментов не зависит от GDTR после загрузки
    mov eax, cr0
    or eax, 1                   # PE
    mov cr0, eax
    .byte 0xEA                  # far jump: 16-битный PM-код, selector 0x20
    .word unreal_pm
    .word 0x0020
unreal_pm:
    mov ax, 0x10                # плоские данные
    mov gs, ax
    mov eax, cr0
    and eax, 0xFFFFFFFE         # обратно в реальный режим
    mov cr0, eax
    .byte 0xEA
    .word unreal_rm
    .word 0x0000
unreal_rm:
    sti
    # Ядро: сектор читается в буфер 0xC000 (ES:BX) и копируется через плоский GS
    # в 0x100000+512*kdone — ниже 1 МиБ для LOAD-части (641 КиБ) места нет.
    mov dword ptr [kdone], 0
    mov dword ptr [kcount], KERNEL_SECTORS
ksector:
    mov ax, 0xC00
    mov es, ax                  # буфер-стейджинг всегда 0xC000 (копию делает kcopy)
    xor bx, bx
    # CHS из LBA: SPT=63, HEADS=16 (остаток первого деления — номер сектора!)
    mov eax, [kdone]
    add eax, KERNEL_LBA
    xor edx, edx
    mov ebx, 63
    div ebx                     # eax = C*16+H, edx = lba%63
    mov ecx, edx
    inc ecx                     # сектор (1-based)
    mov ebx, 16
    xor edx, edx
    div ebx                     # eax = C, edx = H
    mov ch, al                  # цилиндр (младшие 8 бит)
    mov dh, dl                  # головка
    mov dl, 0x80
    xor bx, bx                  # ← смещение буфера 0: BX был уничтожен делителями CHS!
    mov al, 1                   # ← один сектор (AX перезаписан — счётчик ставится здесь!)
    mov ah, 0x02
    int 0x13
    xor ax, ax
    mov es, ax                  # ES=0 для остального кода (печать/e820)
    jnc ksec_ok
    mov al, ah
    call hex8
    mov si, offset msg_crlf
    call print16
    jmp boot_fail
ksec_ok:
    # Копия сектора: буфер 0xC000 → 0x100000+512*kdone через плоский GS
    mov edi, [kdone]
    shl edi, 9                  # *512
    add edi, 0x100000
    mov si, 0xC000
    mov ecx, 128                # 512 байт = 128 dword
kcopy:
    mov eax, [si]               # источник — 16-битная адресация (SI < 64K)
    .byte 0x67                  # адрес-размер 32: плоский GS и EDI выше 1 МиБ
    mov gs:[edi], eax
    add si, 4
    add edi, 4
    dec ecx
    jnz kcopy
    add dword ptr [kdone], 1
    mov eax, [kcount]
    dec eax
    mov [kcount], eax
    test eax, eax
    jnz ksector
    mov si, offset msg_kernel
    call print16
    lgdt [gdtr]                 # GDT — ПОСЛЕ всех BIOS-вызовов
    cli
    mov eax, cr0
    or eax, 1                   # PE
    mov cr0, eax
    .byte 0x66, 0xEA            # far jump 32-битного смещения (CS ещё 16-битный)
    .long pm32
    .word 0x0008

kdone:
    .long 0
kcount:
    .long 0

.align 8
gdtr:
    .word (gdt_end - gdt - 1)
    .long gdt
gdt:
    .quad 0                     # null
    .quad 0x00CF9A000000FFFF    # 0x08: код, base 0, limit 4G
    .quad 0x00CF92000000FFFF    # 0x10: данные
    .quad 0x00209A0000000000    # 0x18: код long mode (L=1)
    .quad 0x00009A000000FFFF    # 0x20: 16-битный код для unreal mode (base 0, limit 64K)
gdt_end:

msg_stage2:
    .asciz "PMOS stage2\r\n"
msg_e820:
    .asciz "PMOS e820\r\n"
msg_kernel:
    .asciz "PMOS kernel loaded\r\n"
msg_ph:
    .asciz "PMOS ph\r\n"
msg_lm:
    .asciz "PMOS long mode\r\n"

.code32
pm32:
    mov ax, 0x10                # плоские сегменты (base 0, limit 4G)
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov fs, ax
    mov gs, ax
    mov esp, 0x9C000
    mov eax, cr4
    or eax, 0x20                # PAE
    mov cr4, eax
    mov dword ptr [0x90000], 0x91003     # PML4[0] → PDPT
    mov dword ptr [0x91000], 0x92003     # PDPT[0] → PD
    mov edi, 0x92000
    mov eax, 0x83               # P|RW|PS: страница 2 МиБ
    mov ecx, 512                # identity: первые 1 ГиБ
fill_pd:
    mov [edi], eax              # младший dword записи PD
    mov dword ptr [edi+4], 0    # старший dword
    add eax, 0x200000
    add edi, 8                  # запись PD — 8 байт!
    loop fill_pd
    mov eax, 0x90000
    mov cr3, eax
    mov ecx, 0xC0000080
    rdmsr
    or eax, 0x100               # EFER.LME
    wrmsr
    mov eax, cr0
    or eax, 0x80000000          # PG
    mov cr0, eax
    .byte 0xEA                  # far jump: offset=lm64, selector=0x18 (L=1)
    .long lm64
    .word 0x0018

.code64
lm64:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov rsp, 0x9C000
    mov si, offset msg_lm
    call print16_lm
    # Разбор ELF ядра из буфера 0x100000 и копирование PT_LOAD по адресам линковки
    mov rsi, 0x100000
    movzx ecx, word ptr [rsi+0x36]
    mov r9, rcx                 # e_phentsize
    movzx r11d, word ptr [rsi+0x38]
    mov r8, [rsi+0x20]          # e_phoff
    add r8, rsi
ph_loop:
    test r11d, r11d
    jz ph_done
    cmp dword ptr [r8], 1       # PT_LOAD
    jne ph_next
    mov rdi, [r8+16]            # p_vaddr
    mov rcx, [r8+40]            # p_memsz
    xor eax, eax
    push rcx
    push rdi
    rep stosb                   # обнулить p_memsz (включая .bss)
    pop rdi
    pop rcx
    mov r10, [r8+32]            # p_filesz
    push rsi
    push rdi
    push rcx
    mov rcx, r10
    mov r10, [r8+8]             # p_offset
    add r10, rsi
    mov rsi, r10
    rep movsb                   # скопировать p_filesz
    pop rcx
    pop rdi
    pop rsi
ph_next:
    add r8, r9
    dec r11d
    jnz ph_loop
ph_done:
    mov si, offset msg_ph
    call print16_lm
    # Заголовок boot info (bios.rs читает его): файл ядра — в нижней памяти
    mov qword ptr [0x8F800], 0x504D4F53        # magic "PMOS"
    mov qword ptr [0x8F808], 0x500             # блок e820
    mov qword ptr [0x8F810], 0x100000          # файл ядра
    mov rdi, 0x8F800
    mov rax, qword ptr [bios_entry_ptr]        # адрес _bios_start (вписывает mkdisk.py)
    call rax
    hlt
    jmp lm64_halt
lm64_halt:
    hlt
    jmp lm64_halt
print16_lm:
    push rax
lm_loop:
    lodsb
    test al, al
    jz lm_done
    push rax
    mov dx, 0x3FD
pwlm:
    in al, dx
    test al, 0x20
    jz pwlm
    pop rax
    mov dx, 0x3F8
    out dx, al
    jmp lm_loop
lm_done:
    pop rax
    ret
bios_entry_ptr:
    .quad 0xDEADBEEFDEADBEEF                   # замещается mkdisk.py
