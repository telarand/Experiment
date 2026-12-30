//! Identity-map (PML4/PDPT/PDT, страницы 2 MiB) + загрузка собственного CR3.
//!
//! Идентичное отображение VA == PA строится по карте памяти UEFI. RAM — с
//! атрибутом write-back, MMIO — uncacheable (PCD|PWT). LAPIC (0xFEE00000)
//! вмапливается явно: прошивка может не отдать его отдельным дескриптором.

pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
pub const PWT: u64 = 1 << 3;
pub const PCD: u64 = 1 << 4;
pub const HUGE: u64 = 1 << 7; // PS: 2 MiB-страница в записи PDT
const USER: u64 = 1 << 2;
const NX: u64 = 1 << 63;      // запрет исполнения (EFER.NXE включается в enable_nxe)     // US: доступ из Ring 3 на всех уровнях таблиц

/// Флаги 2 MiB-страницы: RAM (write-back).
const WB_2M: u64 = PRESENT | WRITABLE | HUGE;
/// Флаги 2 MiB-страницы: MMIO (uncacheable).
const UC_2M: u64 = PRESENT | WRITABLE | HUGE | PWT | PCD;

const MEM_MMIO: u32 = 11; // EFI MemoryMappedIO
const TWO_MB: u64 = 0x20_0000;
/// Число PDT: покрывает 0..4 ГиБ (RAM 512 MiB + MMIO < 4G в QEMU).
const PDT_COUNT: usize = 4;

// ── Регион пользователя (Ring 3) ────────────────────────────────────────────
// Окно PML4[128]: 2 МиБ адресов, страницы 4 КиБ через USER_PT. Каждая
// программа Ring 3 получает своё окно внутри региона; кадры для неё берёт
// `alloc_frame` из свободной памяти карты UEFI (тип 7, Conventional) —
// она принадлежит ядру после ExitBootServices. Права задаются на страницу:
// код — чтение+исполнение, данные и стек — запись+NX.
use core::sync::atomic::{AtomicU64, Ordering};

pub const USER_VA_BASE: u64 = 0x0000_4000_0000_0000;
pub const USER_VA_SIZE: u64 = TWO_MB;
/// Окно одной программы внутри региона и размер её стека.
pub const USER_PROGRAM_WINDOW: u64 = 512 * 1024;
pub const USER_STACK_BYTES: u64 = 32 * 1024;

static mut USER_PDPT: PageTable = ZERO_TABLE;
static mut USER_PD: PageTable = ZERO_TABLE;
static mut USER_PT: PageTable = ZERO_TABLE;

static FRAME_NEXT: AtomicU64 = AtomicU64::new(0);
static FRAME_END: AtomicU64 = AtomicU64::new(0);
const EFI_CONVENTIONAL: u32 = 7;

/// Выделить один кадр 4 КиБ из области, выбранной в карте памяти.
pub fn alloc_frame() -> Option<u64> {
    let mut next = FRAME_NEXT.load(Ordering::Relaxed);
    loop {
        if next + 4096 > FRAME_END.load(Ordering::Relaxed) {
            return None;
        }
        match FRAME_NEXT.compare_exchange_weak(next, next + 4096, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(next),
            Err(actual) => next = actual,
        }
    }
}

pub fn frames_free() -> u64 {
    (FRAME_END.load(Ordering::Relaxed) - FRAME_NEXT.load(Ordering::Relaxed)) / 4096
}

/// Кадр доступен ядру по физическому адресу (identity-map: VA == PA).
pub fn frame_ptr(frame: u64) -> *mut u8 {
    frame as *mut u8
}

/// Лежит ли диапазон пользовательских адресов `[ptr, ptr+len)` в регионе Ring 3.
pub fn user_range_ok(ptr: u64, len: u64) -> bool {
    ptr >= USER_VA_BASE && len <= USER_VA_SIZE && ptr - USER_VA_BASE <= USER_VA_SIZE - len
}

/// Отобразить страницу Ring 3: `va` → `frame`; без `executable` ставится NX.
pub fn map_user_page(va: u64, frame: u64, executable: bool) -> Result<(), &'static str> {
    let off = va.checked_sub(USER_VA_BASE).ok_or("va below user region")?;
    if off >= USER_VA_SIZE || off % 4096 != 0 || frame % 4096 != 0 {
        return Err("va or frame misaligned");
    }
    let flags = PRESENT | WRITABLE | USER | if executable { 0 } else { NX };
    unsafe {
        USER_PT.0[(off / 4096) as usize] = frame | flags;
        core::arch::asm!("invlpg [{}]", in(reg) va, options(nostack, preserves_flags));
    }
    Ok(())
}

/// Запомнить самую большую свободную область карты под кадры (до ExitBootServices).
unsafe fn reserve_frames(map: &MemoryMap) {
    let base = map.descriptor_ptr as *const u8;
    let mut best = (0u64, 0u64);
    for i in 0..map.descriptor_count {
        let d = core::ptr::read_unaligned(base.add(i * map.descriptor_size) as *const MemoryDescriptor);
        let d = &d;
        if d.typ == EFI_CONVENTIONAL && d.num_pages * 0x1000 > best.1 {
            best = (d.phys_start, d.num_pages * 0x1000);
        }
    }
    FRAME_NEXT.store(best.0, Ordering::Relaxed);
    FRAME_END.store(best.0 + best.1, Ordering::Relaxed);
}

pub fn user_pt_addr() -> u64 {
    unsafe { USER_PT.0.as_ptr() as u64 }
}

/// Запись PT для пользовательского адреса (диагностика сбоев Ring 3).
pub fn user_pt_entry(va: u64) -> u64 {
    let off = va.saturating_sub(USER_VA_BASE);
    if off >= USER_VA_SIZE {
        return 0;
    }
    unsafe { USER_PT.0[(off / 4096) as usize] }
}

/// Диагностика: записи таблиц региона и остаток кадров.
pub fn debug_dump() {
    unsafe {
        let idx = ((USER_VA_BASE >> 39) & 0x1FF) as usize;
        crate::console::uart_write_str("paging: user pml4[..]=");
        crate::console::uart_write_hex(PML4.0[idx]);
        crate::console::uart_write_str(" pt[1]=");
        crate::console::uart_write_hex(USER_PT.0[1]);
        crate::console::uart_write_str(" frames free=");
        crate::console::uart_write_dec(frames_free());
        crate::console::uart_write_str("\r\n");
    }
}

/// Отметить регион Ring 3 в таблицах (вызывается из `build_identity_map`).
unsafe fn map_user_region() {
    let pml4_idx = ((USER_VA_BASE >> 39) & 0x1FF) as usize;
    PML4.0[pml4_idx] = (USER_PDPT.0.as_ptr() as u64) | PRESENT | WRITABLE | USER;
    USER_PDPT.0[0] = (USER_PD.0.as_ptr() as u64) | PRESENT | WRITABLE | USER;
    USER_PD.0[0] = (USER_PT.0.as_ptr() as u64) | PRESENT | WRITABLE | USER;
}

#[repr(C, align(4096))]
struct PageTable([u64; 512]);
const ZERO_TABLE: PageTable = PageTable([0; 512]);

static mut PML4: PageTable = ZERO_TABLE;
/// PDPT для PML4[0] (0..512 ГиБ).
static mut PDPT: PageTable = ZERO_TABLE;
/// PDT для PDPT[0..4] (0..4 ГиБ).
static mut PDTS: [PageTable; PDT_COUNT] = [ZERO_TABLE; PDT_COUNT];

use crate::efi::{MemoryDescriptor, MemoryMap};

/// Мапить ли тип памяти. Пропускаем IOPortSpace и PalCode — это не адресная
/// память (I/O-порты / IA32-легаси). Остальное мапим с запасом: over-map
/// резервированных/неиспользуемых областей безвреден, т.к. ядро их не трогает.
fn should_map(t: u32) -> bool {
    t != 12 && t != 13
}

/// Построить identity-map по карте памяти. Возвращает физический адрес PML4.
pub unsafe fn build_identity_map(map: &MemoryMap) -> u64 {
    unsafe {
        for e in PML4.0.iter_mut() {
            *e = 0;
        }
        for e in USER_PDPT.0.iter_mut() {
            *e = 0;
        }
        for e in USER_PD.0.iter_mut() {
            *e = 0;
        }
        for e in USER_PT.0.iter_mut() {
            *e = 0;
        }
        for e in PDPT.0.iter_mut() {
            *e = 0;
        }
        for t in PDTS.iter_mut() {
            for e in t.0.iter_mut() {
                *e = 0;
            }
        }

        // PML4[0] -> PDPT (0..512 ГиБ — для наших адресов достаточно).
        PML4.0[0] = (PDPT.0.as_ptr() as u64) | PRESENT | WRITABLE;

        // Проход по карте с шагом descriptor_size (может быть 48 на EDK2).
        let base = map.descriptor_ptr as *const u8;
        for i in 0..map.descriptor_count {
            let d = core::ptr::read_unaligned(base.add(i * map.descriptor_size) as *const MemoryDescriptor);
        let d = &d;
            if !should_map(d.typ) {
                continue;
            }
            let flags = if d.typ == MEM_MMIO { UC_2M } else { WB_2M };
            let end = d.phys_start + d.num_pages * 0x1000;
            map_range(d.phys_start, end, flags);
        }

        // Защитная подстраховка: LAPIC вмапливаем всегда (uncacheable).
        map_range(0xFEE0_0000, 0xFEE0_0000 + 0x1000, UC_2M);
        map_user_region();
        reserve_frames(map);

        // VA == PA (UEFI грузит приложение identity-mapped), поэтому адрес
        // статической таблицы и есть её физический адрес для CR3.
        PML4.0.as_ptr() as u64
    }
}

/// Вмапить диапазон [start, end) страницами 2 MiB (с округлением по 2 MiB).
unsafe fn map_range(start: u64, end: u64, flags: u64) {
    if end <= start {
        return;
    }
    let mut addr = start & !(TWO_MB - 1);
    let end_aligned = (end + TWO_MB - 1) & !(TWO_MB - 1);
    while addr < end_aligned {
        unsafe {
            set_2m(addr, flags);
        }
        addr += TWO_MB;
    }
}

/// Поставить 2 MiB-запись для выровненного по 2 MiB адреса.
unsafe fn set_2m(addr: u64, flags: u64) {
    let pml4_idx = ((addr >> 39) & 0x1FF) as usize;
    let pdpt_idx = ((addr >> 30) & 0x1FF) as usize;
    let pdt_idx = ((addr >> 21) & 0x1FF) as usize;
    if pml4_idx != 0 || pdpt_idx >= PDT_COUNT {
        // За пределами 0..4 ГиБ — в QEMU таких адресов не будет.
        return;
    }
    unsafe {
        PDPT.0[pdpt_idx] = (PDTS[pdpt_idx].0.as_ptr() as u64) | PRESENT | WRITABLE;
        PDTS[pdpt_idx].0[pdt_idx] = addr | flags;
    }
}

/// Загрузить собственный CR3 (загрузка CR3 сама инвалидирует TLB).
pub unsafe fn load_cr3(pml4_phys: u64) {
    // SAFETY: pml4_phys — физический адрес PML4, построенной build_identity_map.
    unsafe {
        core::arch::asm!("mov cr3, {}", in(reg) pml4_phys, options(nostack));
    }
}

/// Вмапить 2 MiB-страницу, содержащую `addr`, как uncacheable MMIO.
///
/// Добавляет запись поверх уже построенной identity-map (таблицы не обнуляет).
/// Используется для e1000 BAR0 — прошивка может не отдать PCI MMIO-окно
/// отдельным дескриптором карты.
pub unsafe fn map_mmio_2m(addr: u64) {
    unsafe {
        set_2m(addr & !(TWO_MB - 1), UC_2M);
    }
}

/// Включить бит NXE в EFER — без него бит NX в записи страницы означает
/// «зарезервировано» и даёт #PF на любом обращении. Адрес EFER — 0xC0000080;
/// в UEFI-режиме прошивка уже включила NXE, поэтому ошибочный 0xC0 годами
/// был незаметен, а на BIOS-пути это ломало все NX-страницы.
pub unsafe fn enable_nxe() {
    unsafe {
        core::arch::asm!(
            "rdmsr", "or eax, 0x800", "wrmsr",
            inout("ecx") 0xC000_0080u32 => _,
            out("eax") _,
            out("edx") _,
            options(nostack),
        );
    }
}
